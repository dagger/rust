//! Pure-Rust Cargo planning helper binary (`/w/planner`).
//!
//! Subcommands: `plan`, `stub`, `fetch`, `registry`, `registry-cache`,
//! `script-cache`, `trace`. Symlinked invocations named `record` or `record-*`
//! dispatch directly to `record::entry`.

mod graph;
mod json;
mod package_files;
mod plan;
mod plan_inputs;
mod record;
mod registry;
mod schema;
mod script_cache;
mod sha256;
mod tar;
mod toml;
mod trace;

#[cfg(test)]
mod tests;

use std::env;
use std::ffi::OsString;
use std::fs::{self, File};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{exit, Command, Stdio};
use std::time::Instant;

use plan::PlanEnv;
use schema::{Plan, WavePlan};

fn main() {
    let args: Vec<OsString> = env::args_os().collect();
    let prog = args
        .first()
        .and_then(|a| Path::new(a).file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("planner");
    if prog == "record" || prog.starts_with("record-") {
        record::entry();
        return;
    }

    let result = match args.get(1).and_then(|a| a.to_str()) {
        Some("plan") => cmd_plan(&args[2..]),
        Some("stub") => cmd_stub(args.get(2).map(PathBuf::from)),
        Some("fetch") => {
            cmd_fetch(&args[2..]);
            Ok(())
        }
        Some("registry") => {
            registry::print_locked_crates_json();
            Ok(())
        }
        Some("registry-cache") => cmd_registry_cache(&args[2..]),
        Some("script-cache") => script_cache::run_cli(&args[2..]),
        Some("trace") => trace::run(&args[2..]),
        _ => {
            eprintln!("usage: planner <plan|stub|fetch|registry|registry-cache|script-cache|trace> [args...]");
            exit(2);
        }
    };

    if let Err(err) = result {
        eprintln!("planner: {err}");
        exit(1);
    }
}

fn cmd_stub(names_file: Option<PathBuf>) -> Result<(), String> {
    let path = names_file.unwrap_or_else(|| PathBuf::from("/view/stub-names"));
    let text =
        fs::read_to_string(&path).map_err(|e| format!("stub {}: {e}", path.display()))?;
    let stub = "#![allow(warnings)]\nfn main() {}\n";
    for line in text.lines() {
        let f = line.trim();
        if f.is_empty() || f.ends_with('/') {
            continue;
        }
        let dest = Path::new("/src").join(f);
        if dest.exists() || fs::symlink_metadata(&dest).is_ok() {
            continue;
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
        }
        let content = if f.ends_with(".rs") { stub.as_bytes() } else { b"" };
        fs::write(&dest, content).map_err(|e| format!("write {}: {e}", dest.display()))?;
    }
    Ok(())
}

fn cmd_fetch(args: &[OsString]) {
    let ok = Command::new("cargo")
        .arg("fetch")
        .arg("--locked")
        .args(args)
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        exit(0);
    }
    let env_cfg = PlanEnv::default();
    if let Err(err) = plan::survey(&env_cfg) {
        eprintln!("Cargo replay: {err}");
    }
}

fn cmd_registry_cache(args: &[OsString]) -> Result<(), String> {
    if args.len() < 2 {
        eprintln!("usage: planner registry-cache <name> <version>");
        exit(2);
    }
    let name = args[0].to_string_lossy();
    let version = args[1].to_string_lossy();
    let st = Command::new("cargo")
        .args(["info", "--registry", "crates-io", &format!("{name}@{version}")])
        .stdout(Stdio::null())
        .status()
        .map_err(|e| format!("cargo info: {e}"))?;
    if !st.success() {
        exit(1);
    }
    let cargo_home = env::var("CARGO_HOME").unwrap_or_else(|_| "/usr/local/cargo".to_string());
    let cache_root = Path::new(&cargo_home).join("registry/cache");
    let target_file = format!("{name}-{version}.crate");
    let mut found = Vec::new();
    if let Ok(entries) = fs::read_dir(&cache_root) {
        for entry in entries.flatten() {
            if entry.path().join(&target_file).is_file() {
                found.push(entry.path());
            }
        }
    }
    if found.len() != 1 {
        exit(1);
    }
    println!("{}", found[0].display());
    Ok(())
}

fn write_unsupported() -> ! {
    let _ = fs::write(
        "/rec/actions/plan.json",
        format!("{}\n", Plan::unsupported().to_json_string()),
    );
    let _ = fs::write(
        "/rec/actions/wave.json",
        format!("{}\n", WavePlan::empty(false).to_json_string()),
    );
    exit(0);
}

fn touch(path: &str) {
    let _ = fs::OpenOptions::new().create(true).append(true).open(path);
}

fn ensure_symlink(target: &str, link: &str) -> Result<(), String> {
    let _ = fs::remove_file(link);
    symlink(target, link).map_err(|e| format!("symlink {link} -> {target}: {e}"))
}

fn run_cargo(c_args: &[OsString]) -> Result<bool, String> {
    let jsonl = File::create("/rec/actions/cargo.jsonl")
        .map_err(|e| format!("create cargo.jsonl: {e}"))?;
    Ok(Command::new("cargo")
        .args(c_args)
        .arg("--message-format=json-render-diagnostics")
        .env("RUSTC_WRAPPER", "/tmp/record")
        .stdout(Stdio::from(jsonl))
        .status()
        .is_ok_and(|s| s.success()))
}

fn cmd_plan(args: &[OsString]) -> Result<(), String> {
    if args.len() < 2 {
        eprintln!("usage: planner plan <kind> <wave|partial|full> [cargo args...]");
        exit(2);
    }
    let kind = args[0].to_string_lossy().into_owned();
    let coverage = args[1].to_string_lossy().into_owned();
    let mut cargo_args: Vec<OsString> = args[2..].to_vec();

    let rec = "/rec/actions";
    let rec_path = Path::new(rec);
    let stamp = Path::new("/tmp/pass-start");
    let env_cfg = PlanEnv::default();

    env::set_var("REC", rec);
    fs::create_dir_all(rec_path).map_err(|e| format!("mkdir {rec}: {e}"))?;
    fs::create_dir_all("/t").map_err(|e| format!("mkdir /t: {e}"))?;
    fs::write(stamp, b"").map_err(|e| format!("write pass-start: {e}"))?;

    if coverage == "wave" {
        let start = Instant::now();
        let res = plan::begin(rec_path, &env_cfg);
        eprintln!("rust planner begin: {:.3} s", start.elapsed().as_secs_f64());
        if let Err(err) = res {
            eprintln!("Cargo replay: {err}");
            write_unsupported();
        }
    }

    ensure_symlink("/w/planner", "/tmp/record")?;
    ensure_symlink("/w/planner", "/tmp/record-script")?;
    if kind == "test" {
        ensure_symlink("/w/planner", "/tmp/record-runner")?;
        ensure_symlink("/w/planner", "/tmp/record-rustdoc")?;
        env::set_var("RUSTDOC", "/tmp/record-rustdoc");
        let rest = cargo_args.get(2..).unwrap_or(&[]);
        let mut rebuilt = vec![OsString::from("test"), OsString::from("--no-fail-fast")];
        rebuilt.extend_from_slice(rest);
        rebuilt.push(OsString::from("--config"));
        rebuilt.push(OsString::from(
            "target.\"cfg(all())\".runner=[\"/tmp/record-runner\"]",
        ));
        cargo_args = rebuilt;
    }

    if coverage == "wave" {
        if !run_cargo(&cargo_args)? {
            write_unsupported();
        }
        let start = Instant::now();
        let res = plan::run_wave(rec_path, &env_cfg);
        eprintln!("rust planner wave: {:.3} s", start.elapsed().as_secs_f64());
        if let Err(err) = res {
            eprintln!("Cargo replay: {err}");
            write_unsupported();
        }
        exit(0);
    }

    if !Path::new("/boot/required").is_file() {
        write_unsupported();
    }
    let _ = fs::remove_file("/rec/actions/needs-source");
    let _ = fs::remove_file("/rec/actions/script-reads");
    if coverage == "partial" && Path::new("/view/named").is_file() {
        env::set_var("TRACE_SCRIPTS_OUT", "/rec/actions/script-reads");
    } else {
        env::remove_var("TRACE_SCRIPTS_OUT");
    }

    cmd_stub(Some(PathBuf::from("/view/rust-files")))?;

    if coverage == "partial" && Path::new("/boot/needs-source").is_file() {
        if let Err(err) = plan::run_required(rec_path, Path::new("/boot/needs-source"), &env_cfg) {
            eprintln!("Cargo replay: {err}");
            touch("/rec/actions/needs-source");
        }
        if Path::new("/rec/actions/needs-source").exists() {
            exit(0);
        }
    }

    let cp = Command::new("cp")
        .args(["-a", "/view/files/.", "/src/"])
        .status()
        .map_err(|e| format!("cp /view/files: {e}"))?;
    if !cp.success() {
        exit(1);
    }

    if !run_cargo(&cargo_args)? {
        if coverage == "partial" {
            if let Err(err) = plan::run_failed(rec_path, stamp, &env_cfg) {
                eprintln!("Cargo replay: {err}");
                let _ = fs::write("/rec/actions/needs-source", b"");
            }
            exit(0);
        }
        write_unsupported();
    }

    fs::write("/rec/actions/cargo-complete", b"")
        .map_err(|e| format!("write cargo-complete: {e}"))?;
    if let Err(err) = plan::work(rec_path, stamp, &env_cfg) {
        eprintln!("Cargo replay: {err}");
    }

    let start = Instant::now();
    let res = plan::run_project(rec_path, &coverage, stamp, &env_cfg);
    eprintln!("rust planner project: {:.3} s", start.elapsed().as_secs_f64());
    match res {
        Ok(0) => Ok(()),
        Ok(2) if coverage == "partial" => {
            touch("/rec/actions/needs-source");
            Ok(())
        }
        Ok(_) => write_unsupported(),
        Err(err) => {
            eprintln!("Cargo replay: {err}");
            write_unsupported();
        }
    }
}
