//! Cargo invocation recorder for `RUSTC_WRAPPER`, `RUSTDOC`, test runners, and build scripts.

use std::collections::BTreeMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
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
    record(&file, kind, &program, &args, &[])?;
    if kind != "rustc" {
        return Ok(0);
    }
    let out = out.ok_or("rustc invocation missing --out-dir")?;
    emit_placeholders(&program, &out, &name, &args)
}

pub(crate) fn emit_placeholders(
    compiler: &OsStr,
    out: &Path,
    name: &OsStr,
    args: &[OsString],
) -> Result<i32, String> {
    let extra = extra_filename(args);
    let mut emit: &[u8] = b"";
    let mut types: Vec<&[u8]> = Vec::new();
    let mut has_target = false;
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
        has_target |= a == b"--target" || a.starts_with(b"--target=");
        if root.is_none() && a.ends_with(b".rs") && Path::new(arg).is_file() {
            root = Some(cwd.join(arg));
        }
        if previous == b"--crate-type" {
            types.extend(a.split(|b| *b == b','));
        } else if let Some(kinds) = a.strip_prefix(b"--crate-type=") {
            types.extend(kinds.split(|b| *b == b','));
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

    let emits = |mode: &[u8]| emit.split(|b| *b == b',').any(|m| m == mode);
    if emits(b"metadata") {
        let p = named("lib", ".rmeta");
        fs::write(&p, b"").map_err(|e| format!("write {}: {e}", p.display()))?;
    }
    if emits(b"link") {
        let binary = harness || types.is_empty() || types.contains(&b"bin".as_slice());
        let target_dependent_library = types
            .iter()
            .any(|kind| matches!(*kind, b"cdylib" | b"dylib" | b"staticlib"));
        // Ask rustc once per target-sensitive invocation, keeping implicit host builds
        // and ordinary rlibs free of extra compiler processes.
        let paths = if has_target && (binary || target_dependent_library) {
            target_link_paths(compiler, args, out)?
        } else if binary {
            vec![named("", "")]
        } else {
            types
                .into_iter()
                .filter_map(|kind| match kind {
                    b"lib" | b"rlib" => Some(named("lib", ".rlib")),
                    b"proc-macro" | b"dylib" | b"cdylib" => Some(named("lib", ".so")),
                    b"staticlib" => Some(named("lib", ".a")),
                    _ => None,
                })
                .collect()
        };
        for path in paths {
            if binary {
                let stub: &[u8] = if name.as_bytes().starts_with(b"build_script_") {
                    b"#!/bin/sh\nexec /tmp/record-script \"$0\" \"$@\"\n"
                } else {
                    b"#!/bin/sh\nexit 0\n"
                };
                fs::write(&path, stub).map_err(|e| format!("write {}: {e}", path.display()))?;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
                    .map_err(|e| format!("chmod {}: {e}", path.display()))?;
            } else {
                fs::write(&path, b"").map_err(|e| format!("write {}: {e}", path.display()))?;
            }
        }
    }
    Ok(0)
}

fn target_link_paths(
    compiler: &OsStr,
    args: &[OsString],
    out: &Path,
) -> Result<Vec<PathBuf>, String> {
    let output = Command::new(compiler)
        .args(args)
        .arg("--print=file-names")
        .output()
        .map_err(|e| format!("run rustc --print=file-names: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "rustc --print=file-names failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    output
        .stdout
        .split(|b| *b == b'\n')
        .filter(|s| !s.is_empty())
        .map(|line| {
            let name = OsStr::from_bytes(line);
            if Path::new(name).file_name() != Some(name) {
                return Err(format!("unexpected rustc output filename: {name:?}"));
            }
            Ok(out.join(name))
        })
        .collect()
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
    let reads_launcher =
        fs::read("/boot/launcher-readers").is_ok_and(|readers| contains(&readers, &directory));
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
    let mut recorded_bytes = record(&file, "script", &program, &args, &dropped)?;
    let mut key = sha256::hex(&recorded_bytes)[..32].to_string();
    let answers_dir = Path::new("/answers");
    // If a cached answer explicitly watches a launcher env var that is set in this
    // invocation (e.g. CLIPPY_ARGS), keep LAUNCHER vars in the key so it re-runs.
    if !reads_launcher && LAUNCHER.iter().any(|k| env::var_os(k).is_some()) {
        if let Ok(prev) = fs::read(answers_dir.join(&key)) {
            if answer_watches_launcher(&prev) {
                recorded_bytes = record(&file, "script", &program, &args, &["NUM_JOBS"])?;
                key = sha256::hex(&recorded_bytes)[..32].to_string();
            }
        }
    }
    let key_file = with_suffix(&file, ".key");
    fs::write(&key_file, format!("{key}\n"))
        .map_err(|e| format!("write {}: {e}", key_file.display()))?;
    let served = with_suffix(&file, ".served");
    match fs::read(answers_dir.join(&key)) {
        Ok(answer) => {
            fs::write(&served, b"").map_err(|e| format!("write {}: {e}", served.display()))?;
            std::io::stdout()
                .write_all(&answer)
                .map_err(|e| format!("write answer stdout: {e}"))?;
            if let Ok(err_bytes) = fs::read(answers_dir.join(format!("{key}.stderr"))) {
                let _ = std::io::stderr().write_all(&err_bytes);
            }
        }
        Err(_) => {
            let _ = fs::remove_file(&served);
        }
    }
    Ok(0)
}

fn answer_watches_launcher(stdout: &[u8]) -> bool {
    let text = String::from_utf8_lossy(stdout);
    text.lines().any(|line| {
        line.strip_prefix("cargo::rerun-if-env-changed=")
            .or_else(|| line.strip_prefix("cargo:rerun-if-env-changed="))
            .is_some_and(|var| LAUNCHER.contains(&var) && env::var_os(var).is_some())
    })
}

pub(crate) fn filter_env<I>(vars: I, kind: &str, dropped: &[&str]) -> BTreeMap<String, String>
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    let mut env_map = BTreeMap::new();
    for (name, value) in vars {
        let k = name.to_string_lossy().into_owned();
        if kind == "script" && k == "RUSTDOC" {
            let v = value.to_string_lossy();
            let normalized = if v == "/tmp/record-rustdoc"
                || Path::new(v.as_ref()).file_name() == Some(OsStr::new("rustdoc"))
            {
                "rustdoc"
            } else {
                v.as_ref()
            };
            env_map.insert(k, normalized.to_string());
            continue;
        }
        // Strip the container's internal target dir from test/doctest specs so test binaries
        // see an unset CARGO_TARGET_DIR unless explicitly overridden via packageEnv.
        if matches!(kind, "run" | "rustdoc")
            && k == "CARGO_TARGET_DIR"
            && value.to_string_lossy() == crate::plan::DEFAULT_TARGET
        {
            continue;
        }
        if OWN.contains(&k.as_str())
            || dropped.contains(&k.as_str())
            || OWN_PREFIXES.iter().any(|p| k.starts_with(p))
        {
            continue;
        }
        env_map.insert(k, value.to_string_lossy().into_owned());
    }
    env_map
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
    let env_map = filter_env(env::vars_os(), kind, dropped);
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

pub(crate) fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    let Some((&first, rest)) = needle.split_first() else {
        return true;
    };
    if needle.len() > haystack.len() {
        return false;
    }
    let last = haystack.len() - needle.len();
    let mut pos = 0;
    while pos <= last {
        let Some(offset) = haystack[pos..=last].iter().position(|&b| b == first) else {
            return false;
        };
        let start = pos + offset;
        if &haystack[start + 1..start + needle.len()] == rest {
            return true;
        }
        pos = start + 1;
    }
    false
}
