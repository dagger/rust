//! Cargo runs this while it plans, in place of the compiler (RUSTC_WRAPPER),
//! of rustdoc, of a test runner and of a build script: the name it is run
//! under says which. It writes the exact invocation (working directory,
//! Cargo's environment, arguments) as a canonical JSON action spec, and leaves
//! what Cargo expects in return: placeholders for a compiler's outputs, or
//! what a build script printed when it ran in a step of its own.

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

/// What belongs to this recording, to the shell and the job server of the
/// moment, or to the engine's tracing of this one step. Everything else
/// Cargo passes is kept, including variables a build script sets with
/// cargo:rustc-env.
const OWN: &[&str] = &[
    "CARGO_MAKEFLAGS", "MAKEFLAGS", "MFLAGS", "MAKELEVEL", "RUSTC_WRAPPER", "RUSTDOC", "REC", "TRACE_SCRIPTS_OUT", "PWD", "OLDPWD",
    "SHLVL", "_", "HOSTNAME", "TRACEPARENT", "TRACESTATE", "BAGGAGE",
];
const OWN_PREFIXES: &[&str] = &["OTEL_", "DAGGER_", "_DAGGER_"];

/// What rustup and Clippy's launcher add to the environment (plan.rs).
const LAUNCHER: &[&str] = &["CLIPPY_ARGS", "RUSTC_WORKSPACE_WRAPPER", "RUSTUP_TOOLCHAIN_SOURCE", "RUST_RECURSION_COUNT"];

pub fn entry() {
    let mut args: Vec<OsString> = env::args_os().collect();
    let name = Path::new(&args.remove(0)).file_name().map(|n| n.to_owned()).unwrap_or_default();
    match name.to_str() {
        // Cargo also passes the probe runner to rustdoc. The default runner
        // replays the command, as Cargo would use without the recording.
        Some("record-rustdoc") => {
            let mut kept = Vec::new();
            let mut i = 0;
            while i < args.len() {
                if args[i] == "--test-runtool" && args.get(i + 1).is_some_and(|a| a == "/tmp/record-runner") {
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
    }
}

/// Record a compiler, rustdoc or test runner invocation.
fn compiler(kind: &str, program: OsString, args: Vec<OsString>) -> ! {
    let records = PathBuf::from(env::var_os("REC").expect("REC is not set"));
    let after = |flag: &str| args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).cloned();
    let mut name = after("--crate-name").unwrap_or_default();
    let out = after("--out-dir").map(PathBuf::from);
    if kind == "rustc" && !args.iter().any(|a| a.as_bytes().starts_with(b"--json=")) {
        name = OsString::new();
    }
    let stem = match (kind, name.is_empty(), &out) {
        ("run", _, _) => join(&[b"run-", Path::new(&program).file_name().unwrap_or_default().as_bytes()]),
        ("rustdoc", false, _) => join(&[name.as_bytes(), b"-doctest"]),
        (_, false, Some(out)) => {
            let unit = out.parent().and_then(Path::file_name).unwrap_or_default();
            join(&[name.as_bytes(), b"-", unit.as_bytes()])
        }
        _ => run(&program, &args),
    };
    fs::create_dir_all(&records).unwrap();
    let file = records.join(OsStr::from_bytes(&join(&[&stem, b".json"])));
    let recorded_bytes = record(&file, kind, &program, &args, &[]);
    if kind != "rustc" {
        exit(0);
    }
    let out = out.unwrap();
    let built = Path::new("/built").join(OsStr::from_bytes(&stem));
    let given = fs::read("/built/sums").is_ok_and(|sums| {
        let sum_hex = sha256::hex(&recorded_bytes);
        sums.split(|b| *b == b'\n')
            .filter_map(|line| line.strip_prefix(&stem[..])?.strip_prefix(b" "))
            .any(|sum| sum == sum_hex.as_bytes())
    });
    if !given
        && fs::read("/boot/required")
            .is_ok_and(|list| list.split(|b| *b == b'\n').any(|line| line == out.as_os_str().as_bytes()))
    {
        fs::write(with_suffix(&file, ".real"), b"").unwrap();
        let status = Command::new(&program).args(&args).status();
        if status.as_ref().is_ok_and(|status| status.success()) {
            if name.as_bytes().starts_with(b"build_script_") && Path::new("/w/planner").is_file() {
                let mut extra = Vec::new();
                let mut prev: &[u8] = b"";
                for arg in &args {
                    let a = arg.as_bytes();
                    if prev == b"-C" {
                        if let Some(value) = a.strip_prefix(b"extra-filename=") {
                            extra = value.to_vec();
                        }
                    }
                    prev = a;
                }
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
            exit(0);
        }
        fs::write(with_suffix(&file, ".failed"), b"").unwrap();
        exit(status.ok().and_then(|status| status.code()).unwrap_or(1));
    }

    let mut extra = Vec::new();
    let mut emit: &[u8] = b"";
    let mut types: Vec<&[u8]> = Vec::new();
    let mut harness = false;
    let mut root: Option<PathBuf> = None;
    let mut previous: &[u8] = b"";
    for arg in &args {
        let a = arg.as_bytes();
        if let Some(modes) = a.strip_prefix(b"--emit=") {
            emit = modes;
        }
        harness |= a == b"--test";
        if root.is_none() && a.ends_with(b".rs") && Path::new(arg).is_file() {
            root = Some(env::current_dir().unwrap().join(arg));
        }
        match previous {
            b"-C" => {
                if let Some(value) = a.strip_prefix(b"extra-filename=") {
                    extra = value.to_vec();
                }
            }
            b"--crate-type" => types.push(a),
            _ => {}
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
    fs::create_dir_all(&out).unwrap();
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
    .unwrap();
    if given {
        for entry in fs::read_dir(&built).unwrap() {
            let entry = entry.unwrap();
            if entry.file_name().as_bytes().ends_with(b".d") {
                continue;
            }
            let link = out.join(entry.file_name());
            let _ = fs::remove_file(&link);
            symlink(entry.path(), &link).unwrap();
        }
        fs::write(with_suffix(&file, ".served"), b"").unwrap();
        exit(0);
    }
    let emits = |mode: &[u8]| emit.split(|b| *b == b',').any(|m| m == mode);
    if emits(b"metadata") {
        fs::write(named("lib", ".rmeta"), b"").unwrap();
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
                    fs::write(&program, stub).unwrap();
                    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
                }
                b"lib" | b"rlib" => fs::write(named("lib", ".rlib"), b"").unwrap(),
                b"proc-macro" | b"dylib" | b"cdylib" => fs::write(named("lib", ".so"), b"").unwrap(),
                b"staticlib" => fs::write(named("lib", ".a"), b"").unwrap(),
                _ => {}
            }
        }
    }
    exit(0)
}

/// Stand in for a build script: record how Cargo started it, and print what
/// the script printed when it ran in a step of its own, if it has.
fn script(program: OsString, args: Vec<OsString>) -> ! {
    let records = PathBuf::from(env::var_os("REC").expect("REC is not set")).join("scripts");
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR is not set"));
    let unit = out.parent().unwrap();
    let package = unit.parent().and_then(Path::file_name).unwrap_or_default();
    let stem = join(&[
        package.as_bytes(),
        b"-",
        unit.file_name().unwrap_or_default().as_bytes(),
    ]);
    fs::create_dir_all(&records).unwrap();
    let file = records.join(OsStr::from_bytes(&join(&[&stem, b".json"])));
    let mut directory = env::current_dir().unwrap().into_os_string().into_vec();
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
    let recorded_bytes = record(&file, "script", &program, &args, &dropped);
    let key = &sha256::hex(&recorded_bytes)[..32];
    fs::write(with_suffix(&file, ".key"), format!("{key}\n")).unwrap();
    let served = with_suffix(&file, ".served");
    match fs::read(Path::new("/answers").join(key)) {
        Ok(answer) => {
            fs::write(&served, b"").unwrap();
            std::io::stdout().write_all(&answer).unwrap();
        }
        Err(_) => {
            let _ = fs::remove_file(&served);
        }
    }
    exit(0)
}

/// Write an invocation as a canonical JSON action spec and return its bytes.
fn record(file: &Path, kind: &str, program: &OsStr, args: &[OsString], dropped: &[&str]) -> Vec<u8> {
    let cwd = env::current_dir().unwrap().to_string_lossy().into_owned();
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
    fs::write(file, &bytes).unwrap();
    bytes
}

fn sh_quote(word: &[u8]) -> Vec<u8> {
    let mut out = vec![b'\''];
    for b in word {
        if *b == b'\'' {
            out.extend_from_slice(b"'\\''");
        } else {
            out.push(*b);
        }
    }
    out.push(b'\'');
    out
}

/// Run the real program in place of this one.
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
