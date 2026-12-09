//! Unified pure-Rust planning helper binary (/w/planner):
//!   planner plan <kind> <wave|partial|full> <cargo args...>
//!   planner stub [names-file]
//!   planner fetch [cargo fetch args...]
//!   planner registry
//!   planner registry-cache <name> <version>
//!   planner script-cache <index|restore> <records> <cache>
//!   planner trace <program> [args...]
//!
//! When invoked through a symlink named `record`, `record-script`,
//! `record-runner`, or `record-rustdoc`, dispatches directly to `record::entry`.

mod json;
mod package_files;
mod plan;
mod plan_inputs;
mod record;
mod registry;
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

fn main() {
    let args: Vec<OsString> = env::args_os().collect();
    let prog = Path::new(&args[0])
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("planner");
    if prog == "record" || prog.starts_with("record-") {
        record::entry();
        return;
    }
    match args.get(1).and_then(|a| a.to_str()) {
        Some("plan") => cmd_plan(&args[2..]),
        Some("stub") => cmd_stub(args.get(2).map(PathBuf::from)),
        Some("fetch") => cmd_fetch(&args[2..]),
        Some("registry") => registry::print_locked_crates_json(),
        Some("registry-cache") => cmd_registry_cache(&args[2..]),
        Some("script-cache") => {
            if let Err(err) = script_cache::run_cli(&args[2..]) {
                eprintln!("planner script-cache: {err}");
                exit(1);
            }
        }
        Some("trace") => trace::run(&args[2..]),
        _ => {
            eprintln!("usage: planner <plan|stub|fetch|registry|registry-cache|script-cache|trace> [args...]");
            exit(2);
        }
    }
}

/// Write empty stub files at each listed path under /src (if not already present).
fn cmd_stub(names_file: Option<PathBuf>) {
    let path = names_file.unwrap_or_else(|| PathBuf::from("/view/stub-names"));
    let text = fs::read_to_string(&path).unwrap_or_else(|e| {
        eprintln!("planner stub {}: {e}", path.display());
        exit(1);
    });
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
            fs::create_dir_all(parent).expect("mkdir stub parent");
        }
        if f.ends_with(".rs") {
            fs::write(&dest, stub).expect("write rs stub");
        } else {
            fs::write(&dest, b"").expect("write empty stub");
        }
    }
}

/// Download pinned Cargo.lock sources and survey dependency build scripts.
fn cmd_fetch(args: &[OsString]) {
    let ok = Command::new("cargo")
        .arg("fetch")
        .arg("--locked")
        .args(args)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok {
        exit(0);
    }
    let env_cfg = PlanEnv::default();
    if let Err(err) = plan::survey(&env_cfg) {
        eprintln!("Cargo replay: {err}");
    }
}

/// Discover Cargo's crates.io archive cache directory for an exact crate version.
fn cmd_registry_cache(args: &[OsString]) {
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
        .expect("cargo info");
    if !st.success() {
        exit(1);
    }
    let cargo_home = env::var("CARGO_HOME").unwrap_or_else(|_| "/usr/local/cargo".to_string());
    let cache_root = Path::new(&cargo_home).join("registry/cache");
    let target_file = format!("{name}-{version}.crate");
    let mut found = Vec::new();
    if let Ok(entries) = fs::read_dir(&cache_root) {
        for entry in entries.flatten() {
            let candidate = entry.path().join(&target_file);
            if candidate.is_file() {
                found.push(entry.path());
            }
        }
    }
    if found.len() != 1 {
        exit(1);
    }
    println!("{}", found[0].display());
}

fn write_unsupported() -> ! {
    let _ = fs::write(
        "/rec/actions/plan.json",
        "{\"supported\":false,\"units\":[],\"crates\":[],\"prebuilt\":[]}\n",
    );
    let _ = fs::write(
        "/rec/actions/wave.json",
        "{\"supported\":false,\"units\":[],\"crates\":[],\"scripts\":[],\"serve\":[]}\n",
    );
    exit(0);
}

fn touch(path: &str) {
    let _ = fs::OpenOptions::new().create(true).append(true).open(path);
}

fn ensure_symlink(target: &str, link: &str) {
    let _ = fs::remove_file(link);
    symlink(target, link).expect("symlink recorder");
}

/// Run one Cargo planning pass (wave, partial, or full).
fn cmd_plan(args: &[OsString]) {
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
    fs::create_dir_all(rec_path).expect("mkdir REC");
    fs::create_dir_all("/t").expect("mkdir /t");
    fs::write(stamp, b"").expect("touch pass-start");

    if coverage == "wave" {
        let start = Instant::now();
        let res = plan::begin(rec_path, &env_cfg);
        eprintln!("rust planner begin: {:.3} s", start.elapsed().as_secs_f64());
        if let Err(err) = res {
            eprintln!("Cargo replay: {err}");
            write_unsupported();
        }
    }

    ensure_symlink("/w/planner", "/tmp/record");
    ensure_symlink("/w/planner", "/tmp/record-script");
    if kind == "test" {
        ensure_symlink("/w/planner", "/tmp/record-runner");
        ensure_symlink("/w/planner", "/tmp/record-rustdoc");
        env::set_var("RUSTDOC", "/tmp/record-rustdoc");
        let rest = if cargo_args.len() >= 2 { &cargo_args[2..] } else { &[] };
        let mut rebuilt = vec![OsString::from("test"), OsString::from("--no-fail-fast")];
        rebuilt.extend_from_slice(rest);
        rebuilt.push(OsString::from("--config"));
        rebuilt.push(OsString::from(
            "target.\"cfg(all())\".runner=[\"/tmp/record-runner\"]",
        ));
        cargo_args = rebuilt;
    }

    let run_cargo = |c_args: &[OsString]| -> bool {
        let jsonl = File::create("/rec/actions/cargo.jsonl").expect("create cargo.jsonl");
        Command::new("cargo")
            .args(c_args)
            .arg("--message-format=json-render-diagnostics")
            .env("RUSTC_WRAPPER", "/tmp/record")
            .stdout(Stdio::from(jsonl))
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    };

    if coverage == "wave" {
        if !run_cargo(&cargo_args) {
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

    cmd_stub(Some(PathBuf::from("/view/rust-files")));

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
        .expect("cp /view/files");
    if !cp.success() {
        exit(1);
    }

    if !run_cargo(&cargo_args) {
        if coverage == "partial" {
            if let Err(err) = plan::run_failed(rec_path, stamp, &env_cfg) {
                eprintln!("Cargo replay: {err}");
                let _ = fs::write("/rec/actions/needs-source", b"");
            }
            exit(0);
        }
        write_unsupported();
    }

    fs::write("/rec/actions/cargo-complete", b"").expect("touch cargo-complete");
    if let Err(err) = plan::work(rec_path, stamp, &env_cfg) {
        eprintln!("Cargo replay: {err}");
    }

    let start = Instant::now();
    let res = plan::run_project(rec_path, &coverage, stamp, &env_cfg);
    eprintln!("rust planner project: {:.3} s", start.elapsed().as_secs_f64());
    match res {
        Ok(0) => {}
        Ok(2) if coverage == "partial" => touch("/rec/actions/needs-source"),
        Ok(_) => write_unsupported(),
        Err(err) => {
            eprintln!("Cargo replay: {err}");
            write_unsupported();
        }
    }
}
