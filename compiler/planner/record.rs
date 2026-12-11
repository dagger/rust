//! Cargo invocation recorder for `RUSTC_WRAPPER`, `RUSTDOC`, test runners, and build scripts.

use std::collections::BTreeMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{exit, Command};

use crate::json::ActionSpec;
use crate::sha256;

const OWN: &[&str] = &[
    "CARGO_MAKEFLAGS", "MAKEFLAGS", "MFLAGS", "MAKELEVEL",
    "RUSTC_WRAPPER", "RUSTDOC", "REC", "TRACE_SCRIPTS_OUT",
    "PWD", "OLDPWD", "SHLVL", "_", "HOSTNAME",
    "TRACEPARENT", "TRACESTATE", "BAGGAGE",
];
const OWN_PREFIXES: &[&str] = &["OTEL_", "DAGGER_", "_DAGGER_"];
const LAUNCHER: &[&str] = &[
    "CLIPPY_ARGS",
    "RUSTC_WORKSPACE_WRAPPER",
    "RUSTUP_TOOLCHAIN_SOURCE",
    "RUST_RECURSION_COUNT",
];

pub fn entry() {
    let mut args: Vec<OsString> = env::args_os().collect();
    let argv0 = args.remove(0);
    let name = Path::new(&argv0)
        .file_name()
        .map(OsStr::to_owned)
        .unwrap_or_default();
    let res = match name.to_str() {
        // Cargo passes our probe runner to rustdoc via `--test-runtool`; strip it
        // so replayed doctests use the default runner.
        Some("record-rustdoc") => {
            let mut kept = Vec::new();
            let mut i = 0;
            while i < args.len() {
                if args[i] == "--test-runtool"
                    && args.get(i + 1).is_some_and(|a| a == "/tmp/record-runner")
                {
                    i += 2;
                } else {
                    kept.push(args[i].clone());
                    i += 1;
                }
            }
            compiler("rustdoc", "rustdoc".into(), kept)
        }
        Some("record-runner") => {
            let program = args.remove(0);
            compiler("run", program, args)
        }
        Some("record-script") => {
            let program = args.remove(0);
            script(program, args)
        }
        _ => {
            let program = args.remove(0);
            compiler("rustc", program, args)
        }
    };
    match res {
        Ok(code) => exit(code),
        Err(err) => {
            eprintln!("record: {err}");
            exit(1);
        }
    }
}

fn compiler(kind: &str, program: OsString, args: Vec<OsString>) -> Result<i32, String> {
    let records = PathBuf::from(env::var_os("REC").ok_or("REC is not set")?);
    let after = |flag: &str| {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let mut name = after("--crate-name").unwrap_or_default();
    let out = after("--out-dir").map(PathBuf::from);
    if kind == "rustc" && !args.iter().any(|a| a.as_bytes().starts_with(b"--json=")) {
        name = OsString::new();
    }
    let stem = match (kind, name.is_empty(), &out) {
        ("run", _, _) => join(&[
            b"run-",
            Path::new(&program)
                .file_name()
                .unwrap_or_default()
                .as_bytes(),
        ]),
        ("rustdoc", false, _) => join(&[name.as_bytes(), b"-doctest"]),
        (_, false, Some(out)) => {
            let unit = out.parent().and_then(Path::file_name).unwrap_or_default();
            join(&[name.as_bytes(), b"-", unit.as_bytes()])
        }
        _ => run(&program, &args),
    };
    fs::create_dir_all(&records).map_err(|e| format!("mkdir {}: {e}", records.display()))?;
    let file = records.join(OsStr::from_bytes(&join(&[&stem, b".json"])));
    let recorded_bytes = record(&file, kind, &program, &args, &[])?;
    if kind != "rustc" {
        return Ok(0);
    }
    let out = out.ok_or("rustc invocation missing --out-dir")?;
    let built = Path::new("/built").join(OsStr::from_bytes(&stem));
    let given = fs::read("/built/sums").is_ok_and(|sums| {
        let sum_hex = sha256::hex(&recorded_bytes);
        sums.split(|b| *b == b'\n')
            .filter_map(|line| line.strip_prefix(&stem[..])?.strip_prefix(b" "))
            .any(|sum| sum == sum_hex.as_bytes())
    });

    if !given
        && fs::read("/boot/required").is_ok_and(|list| {
            list.split(|b| *b == b'\n')
                .any(|line| line == out.as_os_str().as_bytes())
        })
    {
        return compile_real(&file, &out, &name, &program, &args);
    }

    emit_placeholders(&file, &out, &built, &name, &args, given)
}

fn compile_real(
    file: &Path,
    out: &Path,
    name: &OsStr,
    program: &OsStr,
    args: &[OsString],
) -> Result<i32, String> {
    let real_marker = with_suffix(file, ".real");
    fs::write(&real_marker, b"").map_err(|e| format!("write {}: {e}", real_marker.display()))?;
    let status = Command::new(program).args(args).status();
    if status.as_ref().is_ok_and(|s| s.success()) {
        if name.as_bytes().starts_with(b"build_script_") && Path::new("/w/planner").is_file() {
            wrap_traced_build_script(out, name, args);
        }
        return Ok(0);
    }
    let failed_marker = with_suffix(file, ".failed");
    fs::write(&failed_marker, b"")
        .map_err(|e| format!("write {}: {e}", failed_marker.display()))?;
    Ok(status.ok().and_then(|s| s.code()).unwrap_or(1))
}

fn wrap_traced_build_script(out: &Path, name: &OsStr, args: &[OsString]) {
    let extra = extra_filename(args);
    let bin = out.join(OsStr::from_bytes(&join(&[name.as_bytes(), &extra])));
    let real_bin = PathBuf::from(OsString::from_vec(join(&[
        bin.as_os_str().as_bytes(),
        b".real-bin",
    ])));
    let _ = fs::remove_file(&real_bin);
    if bin.is_file() && fs::rename(&bin, &real_bin).is_ok() {
        let wrapper = join(&[
            b"#!/bin/sh\nexec /w/planner trace ",
            &sh_quote(real_bin.as_os_str().as_bytes()),
            b" \"$@\"\n",
        ]);
        let _ = fs::write(&bin, wrapper);
        let _ = fs::set_permissions(&bin, fs::Permissions::from_mode(0o755));
    }
}

fn emit_placeholders(
    file: &Path,
    out: &Path,
    built: &Path,
    name: &OsStr,
    args: &[OsString],
    given: bool,
) -> Result<i32, String> {
    let extra = extra_filename(args);
    let mut emit: &[u8] = b"";
    let mut types: Vec<&[u8]> = Vec::new();
    let mut harness = false;
    let mut root: Option<PathBuf> = None;
    let mut previous: &[u8] = b"";
    let cwd = env::current_dir().map_err(|e| format!("current_dir: {e}"))?;
    for arg in args {
        let a = arg.as_bytes();
        if let Some(modes) = a.strip_prefix(b"--emit=") {
            emit = modes;
        }
        harness |= a == b"--test";
        if root.is_none() && a.ends_with(b".rs") && Path::new(arg).is_file() {
            root = Some(cwd.join(arg));
        }
        if previous == b"--crate-type" {
            types.push(a);
        }
        previous = a;
    }

    let named = |prefix: &str, suffix: &str| {
        out.join(OsStr::from_bytes(&join(&[
            prefix.as_bytes(),
            name.as_bytes(),
            &extra,
            suffix.as_bytes(),
        ])))
    };
    fs::create_dir_all(out).map_err(|e| format!("mkdir {}: {e}", out.display()))?;
    let root = root.unwrap_or_default();
    let dep_info = named("", ".d");
    fs::write(
        &dep_info,
        join(&[
            dep_info.as_os_str().as_bytes(),
            b": ",
            root.as_os_str().as_bytes(),
            b"\n\n",
            root.as_os_str().as_bytes(),
            b":\n",
        ]),
    )
    .map_err(|e| format!("write {}: {e}", dep_info.display()))?;

    if given {
        let rd = fs::read_dir(built).map_err(|e| format!("read_dir {}: {e}", built.display()))?;
        for entry in rd {
            let entry = entry.map_err(|e| format!("read_dir entry: {e}"))?;
            if entry.file_name().as_bytes().ends_with(b".d") {
                continue;
            }
            let link = out.join(entry.file_name());
            let _ = fs::remove_file(&link);
            symlink(entry.path(), &link)
                .map_err(|e| format!("symlink {}: {e}", link.display()))?;
        }
        let served = with_suffix(file, ".served");
        fs::write(&served, b"").map_err(|e| format!("write {}: {e}", served.display()))?;
        return Ok(0);
    }

    let emits = |mode: &[u8]| emit.split(|b| *b == b',').any(|m| m == mode);
    if emits(b"metadata") {
        let p = named("lib", ".rmeta");
        fs::write(&p, b"").map_err(|e| format!("write {}: {e}", p.display()))?;
    }
    if emits(b"link") {
        if harness || types.is_empty() {
            types = vec![b"bin"];
        }
        for kind in types {
            match kind {
                b"bin" => {
                    let program = named("", "");
                    let stub: &[u8] = if name.as_bytes().starts_with(b"build_script_") {
                        b"#!/bin/sh\nexec /tmp/record-script \"$0\" \"$@\"\n"
                    } else {
                        b"#!/bin/sh\nexit 0\n"
                    };
                    fs::write(&program, stub)
                        .map_err(|e| format!("write {}: {e}", program.display()))?;
                    fs::set_permissions(&program, fs::Permissions::from_mode(0o755))
                        .map_err(|e| format!("chmod {}: {e}", program.display()))?;
                }
                b"lib" | b"rlib" => {
                    let p = named("lib", ".rlib");
                    fs::write(&p, b"").map_err(|e| format!("write {}: {e}", p.display()))?;
                }
                b"proc-macro" | b"dylib" | b"cdylib" => {
                    let p = named("lib", ".so");
                    fs::write(&p, b"").map_err(|e| format!("write {}: {e}", p.display()))?;
                }
                b"staticlib" => {
                    let p = named("lib", ".a");
                    fs::write(&p, b"").map_err(|e| format!("write {}: {e}", p.display()))?;
                }
                _ => {}
            }
        }
    }
    Ok(0)
}

fn script(program: OsString, args: Vec<OsString>) -> Result<i32, String> {
    let records = PathBuf::from(env::var_os("REC").ok_or("REC is not set")?).join("scripts");
    let out = PathBuf::from(env::var_os("OUT_DIR").ok_or("OUT_DIR is not set")?);
    let unit = out.parent().ok_or("OUT_DIR has no parent")?;
    let package = unit.parent().and_then(Path::file_name).unwrap_or_default();
    let stem = join(&[
        package.as_bytes(),
        b"-",
        unit.file_name().unwrap_or_default().as_bytes(),
    ]);
    fs::create_dir_all(&records).map_err(|e| format!("mkdir {}: {e}", records.display()))?;
    let file = records.join(OsStr::from_bytes(&join(&[&stem, b".json"])));
    let mut directory = env::current_dir()
        .map_err(|e| format!("current_dir: {e}"))?
        .into_os_string()
        .into_vec();
    directory.push(b'/');
    let reads_launcher = directory.starts_with(b"/src/")
        || fs::read("/boot/launcher-readers").is_ok_and(|readers| contains(&readers, &directory));
    let mut dropped = vec!["NUM_JOBS"];
    if !reads_launcher {
        dropped.extend_from_slice(LAUNCHER);
    }
    if let Some(path) = env::var_os("LD_LIBRARY_PATH") {
        let artifacts = out
            .ancestors()
            .filter(|a| a.file_name().is_some_and(|n| n == "build"))
            .last()
            .and_then(Path::parent);
        let kept: Vec<PathBuf> = env::split_paths(&path)
            .filter(|entry| Some(entry.as_path()) != artifacts)
            .collect();
        match env::join_paths(kept) {
            Ok(kept) if !kept.is_empty() => env::set_var("LD_LIBRARY_PATH", kept),
            _ => env::remove_var("LD_LIBRARY_PATH"),
        }
    }
    let recorded_bytes = record(&file, "script", &program, &args, &dropped)?;
    let key = &sha256::hex(&recorded_bytes)[..32];
    let key_file = with_suffix(&file, ".key");
    fs::write(&key_file, format!("{key}\n"))
        .map_err(|e| format!("write {}: {e}", key_file.display()))?;
    let served = with_suffix(&file, ".served");
    match fs::read(Path::new("/answers").join(key)) {
        Ok(answer) => {
            fs::write(&served, b"").map_err(|e| format!("write {}: {e}", served.display()))?;
            std::io::stdout()
                .write_all(&answer)
                .map_err(|e| format!("write answer stdout: {e}"))?;
        }
        Err(_) => {
            let _ = fs::remove_file(&served);
        }
    }
    Ok(0)
}

fn record(
    file: &Path,
    kind: &str,
    program: &OsStr,
    args: &[OsString],
    dropped: &[&str],
) -> Result<Vec<u8>, String> {
    let cwd = env::current_dir()
        .map_err(|e| format!("current_dir: {e}"))?
        .to_string_lossy()
        .into_owned();
    let mut env_map = BTreeMap::new();
    for (name, value) in env::vars_os() {
        let k = name.to_string_lossy().into_owned();
        if OWN.contains(&k.as_str())
            || dropped.contains(&k.as_str())
            || OWN_PREFIXES.iter().any(|p| k.starts_with(p))
        {
            continue;
        }
        env_map.insert(k, value.to_string_lossy().into_owned());
    }
    let mut argv = Vec::with_capacity(args.len() + 1);
    argv.push(program.to_string_lossy().into_owned());
    for arg in args {
        argv.push(arg.to_string_lossy().into_owned());
    }
    let spec = ActionSpec {
        kind: kind.to_string(),
        cwd,
        env: env_map,
        argv,
    };
    let mut json = spec.to_canonical_json();
    json.push('\n');
    let bytes = json.into_bytes();
    fs::write(file, &bytes).map_err(|e| format!("write {}: {e}", file.display()))?;
    Ok(bytes)
}

fn extra_filename(args: &[OsString]) -> Vec<u8> {
    let mut extra = Vec::new();
    let mut prev: &[u8] = b"";
    for arg in args {
        let a = arg.as_bytes();
        if prev == b"-C" {
            if let Some(value) = a.strip_prefix(b"extra-filename=") {
                extra = value.to_vec();
            }
        }
        prev = a;
    }
    extra
}

fn sh_quote(word: &[u8]) -> Vec<u8> {
    let mut out = vec![b'\''];
    for &b in word {
        if b == b'\'' {
            out.extend_from_slice(b"'\\''");
        } else {
            out.push(b);
        }
    }
    out.push(b'\'');
    out
}

fn run(program: &OsStr, args: &[OsString]) -> ! {
    let error = Command::new(program).args(args).exec();
    eprintln!("{}: {error}", Path::new(program).display());
    exit(127)
}

fn join(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

pub(crate) fn contains(text: &[u8], part: &[u8]) -> bool {
    if part.is_empty() {
        return true;
    }
    text.windows(part.len()).any(|window| window == part)
}
