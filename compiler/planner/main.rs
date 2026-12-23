//! Pure-Rust Cargo planning helper binary (`/w/planner`).
//!
//! Subcommands: `plan`, `stub`, `fetch`, `unpack-bundle`, `lockfile`,
//! `git-credential`, `registry`, `registry-cache`, `script-run`, `trace`,
//! `scan-roots`, `scan-member`. Symlinked invocations named `record` or
//! `record-*` dispatch directly to `record::entry`; `git-credential-dagger`
//! dispatches to `git_auth::cmd_git_credential`.

mod git_auth;
mod graph;
mod json;
mod package_files;
mod plan;
mod plan_inputs;
mod record;
mod registry;
mod rust_scan;
mod schema;
mod sha256;
mod tar;
mod toml;
mod trace;

#[cfg(test)]
mod tests;

use std::env;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{exit, Command, Stdio};
use std::time::Instant;

use json::ActionSpec;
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
    if prog == "git-credential-dagger" {
        if let Err(err) = git_auth::cmd_git_credential(&args[1..]) {
            eprintln!("git-credential-dagger: {err}");
            exit(1);
        }
        return;
    }

    let result = match args.get(1).and_then(|a| a.to_str()) {
        Some("plan") => cmd_plan(&args[2..]),
        Some("stub") => cmd_stub(args.get(2).map(PathBuf::from)),
        Some("fetch") => cmd_fetch(&args[2..]),
        Some("unpack-bundle") => cmd_unpack_bundle(&args[2..]),
        Some("lockfile") => cmd_lockfile(),
        Some("git-credential") => git_auth::cmd_git_credential(&args[2..]),
        Some("registry") => {
            registry::print_locked_crates_json();
            Ok(())
        }
        Some("registry-cache") => cmd_registry_cache(&args[2..]),
        Some("script-run") => cmd_script_run(&args[2..]),
        Some("trace") => trace::run(&args[2..]),
        Some("scan-roots") => rust_scan::cmd_scan_roots(&args[2..]),
        Some("scan-member") => rust_scan::cmd_scan_member(&args[2..]),
        _ => {
            eprintln!("usage: planner <plan|stub|fetch|unpack-bundle|lockfile|git-credential|registry|registry-cache|script-run|trace|scan-roots|scan-member> [args...]");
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
    stub_into(Path::new("/src"), &path)
}

pub(crate) fn stub_into(src_root: &Path, names_file: &Path) -> Result<(), String> {
    let text = fs::read_to_string(names_file)
        .map_err(|e| format!("stub {}: {e}", names_file.display()))?;
    let stub = "#![allow(warnings)]\nfn main() {}\n";
    let write_stub = |dest: &Path, is_rs: bool| -> Result<(), String> {
        if dest.exists() || fs::symlink_metadata(dest).is_ok() {
            return Ok(());
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
        }
        let content = if is_rs { stub.as_bytes() } else { b"" };
        fs::write(dest, content).map_err(|e| format!("write {}: {e}", dest.display()))
    };
    for line in text.lines() {
        let f = line.trim();
        if f.is_empty() || f.ends_with('/') {
            continue;
        }
        write_stub(&src_root.join(f), f.ends_with(".rs"))?;
    }
    for explicit in manifest_target_paths(src_root) {
        write_stub(&explicit, true)?;
    }
    Ok(())
}

/// Collect explicit `.rs` target paths (`package.build`, `[lib]`, `[[bin]]`,
/// `[[test]]`, `[[example]]`, `[[bench]]`) declared in staged `Cargo.toml` files
/// so target-root-only stubbing covers custom target locations without listing
/// every submodule `.rs` file.
pub(crate) fn manifest_target_paths(src_root: &Path) -> Vec<PathBuf> {
    let mut manifests = Vec::new();
    collect_manifests(src_root, &mut manifests);
    manifests.sort();
    let mut targets = Vec::new();
    for manifest in manifests {
        let Ok(text) = fs::read_to_string(&manifest) else { continue };
        let Ok(parsed) = toml::parse(&text) else { continue };
        let Some(pkg_dir) = manifest.parent() else { continue };
        let mut push_rel = |rel: &str| {
            let joined = package_files::norm_path(&pkg_dir.join(rel));
            if joined.starts_with(src_root) && joined.extension().and_then(|e| e.to_str()) == Some("rs") {
                targets.push(joined);
            }
        };
        if let Some(build) = parsed
            .get("package")
            .and_then(toml::TomlValue::as_table)
            .and_then(|pkg| pkg.get("build"))
            .and_then(toml::TomlValue::as_str)
        {
            push_rel(build);
        }
        if let Some(path) = parsed
            .get("lib")
            .and_then(toml::TomlValue::as_table)
            .and_then(|lib| lib.get("path"))
            .and_then(toml::TomlValue::as_str)
        {
            push_rel(path);
        }
        for section in ["bin", "test", "example", "bench"] {
            if let Some(entries) = parsed.get(section).and_then(toml::TomlValue::as_array) {
                for entry in entries {
                    if let Some(path) = entry.get("path").and_then(toml::TomlValue::as_str) {
                        push_rel(path);
                    }
                }
            }
        }
    }
    targets
}

fn collect_manifests(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let p = entry.path();
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() {
            collect_manifests(&p, out);
        } else if ft.is_file() && p.file_name().and_then(|n| n.to_str()) == Some("Cargo.toml") {
            out.push(p);
        }
    }
}

fn cmd_fetch(args: &[OsString]) -> Result<(), String> {
    let mut unlocked = false;
    let mut chunks_dir: Option<PathBuf> = None;
    let mut cargo_args: Vec<OsString> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].to_str() {
            Some("--unlocked") => {
                unlocked = true;
                i += 1;
            }
            Some("--chunks") => {
                let Some(path) = args.get(i + 1) else {
                    return Err("fetch --chunks requires a directory path".to_string());
                };
                chunks_dir = Some(PathBuf::from(path));
                i += 2;
            }
            _ => {
                cargo_args.push(args[i].clone());
                i += 1;
            }
        }
    }

    let _ = fs::create_dir_all(plan::DEFAULT_GIT_ARCHIVES);
    let env_cfg = PlanEnv::default();
    let preloaded_cache = if chunks_dir.is_some() {
        git_auth::snapshot_registry_cache(&env_cfg.cargo_home)
    } else {
        std::collections::BTreeSet::new()
    };

    let auth_home = git_auth::GitAuthHome::setup()?;
    let mut cmd = Command::new("cargo");
    cmd.arg("fetch");
    if !unlocked {
        cmd.arg("--locked");
    }
    cmd.args(&cargo_args);
    if let Some(ref auth) = auth_home {
        auth.apply(&mut cmd);
    }
    let ok = cmd.status().is_ok_and(|s| s.success());
    drop(auth_home);
    if !ok {
        if chunks_dir.is_some() {
            return Err("cargo fetch failed".to_string());
        }
        return Ok(());
    }
    if let Some(dir) = chunks_dir {
        git_auth::normalize_git_cache(&env_cfg)?;
        git_auth::write_fetched_chunks(&env_cfg, &dir, &preloaded_cache, unlocked)?;
        return Ok(());
    }
    if let Err(err) = plan::survey(&env_cfg) {
        eprintln!("Cargo replay: {err}");
    }
    if let Err(err) = plan::archive_git_checkouts(&env_cfg) {
        eprintln!("Cargo replay: {err}");
    }
    Ok(())
}

fn cmd_unpack_bundle(args: &[OsString]) -> Result<(), String> {
    let Some(chunks_arg) = args.first() else {
        return Err("usage: planner unpack-bundle <chunks-dir> [--unlocked] [cargo fetch args...]".to_string());
    };
    let mut unlocked = false;
    let mut cargo_args: Vec<OsString> = Vec::new();
    for arg in &args[1..] {
        if arg == "--unlocked" {
            unlocked = true;
        } else {
            cargo_args.push(arg.clone());
        }
    }

    git_auth::unpack_fetched_chunks(Path::new(chunks_arg))?;
    let _ = fs::create_dir_all(plan::DEFAULT_GIT_ARCHIVES);
    let mut cmd = Command::new("cargo");
    cmd.args(["fetch", "--offline"]);
    if !unlocked {
        cmd.arg("--locked");
    }
    cmd.args(&cargo_args);
    let st = cmd
        .status()
        .map_err(|e| format!("cargo fetch --offline: {e}"))?;
    if !st.success() {
        return Err(format!("cargo fetch --offline exited with {st}"));
    }
    let env_cfg = PlanEnv::default();
    if let Err(err) = plan::survey(&env_cfg) {
        eprintln!("Cargo replay: {err}");
    }
    if let Err(err) = plan::archive_git_checkouts(&env_cfg) {
        eprintln!("Cargo replay: {err}");
    }
    Ok(())
}

fn cmd_lockfile() -> Result<(), String> {
    let auth_home = git_auth::GitAuthHome::setup()?;
    let mut cmd = Command::new("cargo");
    cmd.args(["metadata", "--format-version=1"]);
    if let Some(ref auth) = auth_home {
        auth.apply(&mut cmd);
    }
    let st = cmd
        .stdout(Stdio::null())
        .status()
        .map_err(|e| format!("cargo metadata: {e}"))?;
    drop(auth_home);
    if !st.success() {
        return Err(format!("cargo metadata exited with {st}"));
    }
    Ok(())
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

fn ensure_symlink(target: &str, link: &str) -> Result<(), String> {
    let _ = fs::remove_file(link);
    symlink(target, link).map_err(|e| format!("symlink {link} -> {target}: {e}"))
}

pub(crate) fn cargo_command_args(c_args: &[OsString]) -> Vec<OsString> {
    // Insert `--message-format` before any `--` separator so Cargo (not clippy-driver
    // or a test harness) consumes it.
    let insert_at = c_args
        .iter()
        .position(|a| a == "--")
        .unwrap_or(c_args.len());
    let mut out = Vec::with_capacity(c_args.len() + 1);
    out.extend_from_slice(&c_args[..insert_at]);
    out.push(OsString::from("--message-format=json-render-diagnostics"));
    out.extend_from_slice(&c_args[insert_at..]);
    out
}

fn run_cargo(c_args: &[OsString]) -> Result<bool, String> {
    let jsonl = File::create("/rec/actions/cargo.jsonl")
        .map_err(|e| format!("create cargo.jsonl: {e}"))?;
    let args = cargo_command_args(c_args);
    Ok(Command::new("cargo")
        .args(&args)
        .env("RUSTC_WRAPPER", "/tmp/record")
        .stdout(Stdio::from(jsonl))
        .status()
        .is_ok_and(|s| s.success()))
}

fn cmd_plan(args: &[OsString]) -> Result<(), String> {
    if args.len() < 2 {
        eprintln!("usage: planner plan <kind> <wave|wave-ext> [cargo args...]");
        exit(2);
    }
    let kind = args[0].to_string_lossy().into_owned();
    let external_only = args[1].to_string_lossy() == "wave-ext";
    let mut cargo_args: Vec<OsString> = args[2..].to_vec();

    let rec = "/rec/actions";
    let rec_path = Path::new(rec);
    let env_cfg = PlanEnv::default();

    env::set_var("REC", rec);
    fs::create_dir_all(rec_path).map_err(|e| format!("mkdir {rec}: {e}"))?;
    fs::create_dir_all("/t").map_err(|e| format!("mkdir /t: {e}"))?;

    let start = Instant::now();
    let res = plan::begin(rec_path, &env_cfg);
    eprintln!("rust planner begin: {:.3} s", start.elapsed().as_secs_f64());
    if let Err(err) = res {
        eprintln!("Cargo replay: {err}");
        write_unsupported();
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

    if !run_cargo(&cargo_args)? {
        write_unsupported();
    }
    let start = Instant::now();
    let res = plan::run_wave(rec_path, external_only, &env_cfg);
    eprintln!("rust planner wave: {:.3} s", start.elapsed().as_secs_f64());
    if let Err(err) = res {
        eprintln!("Cargo replay: {err}");
        write_unsupported();
    }
    Ok(())
}

fn unpack_view_tar() -> Result<(), String> {
    if !Path::new("/view/inputs.tar").is_file() {
        return Ok(());
    }
    let st = Command::new("tar")
        .args(["-xf", "/view/inputs.tar", "-C", "/"])
        .status()
        .map_err(|e| format!("unpack /view/inputs.tar: {e}"))?;
    if !st.success() {
        return Err(format!("unpack /view/inputs.tar exited with {st}"));
    }
    Ok(())
}

const PACKAGE_ENV_KEYS_VAR: &str = "DAGGER_RUST_PACKAGE_ENV_KEYS";
const TOOL_ENV_KEYS_VAR: &str = "DAGGER_RUST_TOOL_ENV_KEYS";
const TOOL_PATHS_VAR: &str = "DAGGER_RUST_TOOL_PATHS";

fn apply_scoped_tool_env(spec: &mut ActionSpec) {
    for var in [PACKAGE_ENV_KEYS_VAR, TOOL_ENV_KEYS_VAR] {
        if let Ok(keys) = env::var(var) {
            for key in keys.split(',').filter(|k| !k.is_empty()) {
                if let Ok(val) = env::var(key) {
                    spec.env.insert(key.to_string(), val);
                }
            }
        }
        spec.env.remove(var);
    }
    if let Ok(prefix) = env::var(TOOL_PATHS_VAR) {
        if !prefix.is_empty() {
            let fallback = env::var("PATH").ok();
            let existing = spec
                .env
                .get("PATH")
                .map(String::as_str)
                .filter(|p| !p.is_empty())
                .or_else(|| fallback.as_deref().filter(|p| !p.is_empty()));
            let next = match existing {
                Some(base) if base == prefix || base.starts_with(&format!("{prefix}:")) => {
                    base.to_string()
                }
                Some(base) => format!("{prefix}:{base}"),
                None => prefix,
            };
            spec.env.insert("PATH".to_string(), next);
        }
    }
    spec.env.remove(TOOL_PATHS_VAR);
}

fn cmd_script_run(args: &[OsString]) -> Result<(), String> {
    if args.len() < 5 {
        eprintln!("usage: planner script-run <spec> <out> <package-dir> <named> <traced|full>");
        exit(2);
    }
    let spec_path = Path::new(&args[0]);
    let out = args[1].to_string_lossy().into_owned();
    let pkg_dir = Path::new(&args[2]);
    let named_file = Path::new(&args[3]);
    let mode = args[4].to_string_lossy();

    fs::create_dir_all("/res").map_err(|e| format!("mkdir /res: {e}"))?;
    fs::create_dir_all(&out).map_err(|e| format!("mkdir {out}: {e}"))?;
    unpack_view_tar()?;

    let raw = fs::read_to_string(spec_path)
        .map_err(|e| format!("read {}: {e}", spec_path.display()))?;
    let mut spec = ActionSpec::from_json_str(&raw)
        .map_err(|e| format!("parse {}: {e}", spec_path.display()))?;
    apply_scoped_tool_env(&mut spec);
    let jobs = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .to_string();
    let trace_path = Path::new("/res/trace");
    let _ = fs::remove_file(trace_path);

    let mut cmd = if mode == "traced" {
        let mut c = Command::new("/w/planner");
        c.arg("trace")
            .args(&spec.argv)
            .env("TRACE_SCRIPTS_OUT", trace_path);
        c
    } else {
        let mut c = Command::new(&spec.argv[0]);
        c.args(&spec.argv[1..]);
        c
    };
    let output = cmd
        .current_dir(&spec.cwd)
        .envs(&spec.env)
        .env_remove(PACKAGE_ENV_KEYS_VAR)
        .env_remove(TOOL_ENV_KEYS_VAR)
        .env_remove(TOOL_PATHS_VAR)
        .env("NUM_JOBS", &jobs)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("spawn build script {}: {e}", spec.argv[0]))?;

    fs::write("/res/stdout", &output.stdout).map_err(|e| format!("write stdout: {e}"))?;
    fs::write("/res/stderr", &output.stderr).map_err(|e| format!("write stderr: {e}"))?;

    let code = output.status.code().unwrap_or(1);
    if mode == "traced" {
        let paths = plan_inputs::Paths {
            source: Path::new("/src"),
        };
        match paths.script_needed(pkg_dir, &output.stdout, trace_path, named_file, code != 0) {
            None => {
                fs::write("/res/needs", b"").map_err(|e| format!("write needs: {e}"))?;
                fs::write("/res/status", b"full\n").map_err(|e| format!("write status: {e}"))?;
                return Ok(());
            }
            Some(needs) if !needs.is_empty() => {
                let body: String = needs.iter().map(|g| format!("{g}\n")).collect();
                fs::write("/res/needs", body).map_err(|e| format!("write needs: {e}"))?;
                fs::write("/res/status", b"widen\n").map_err(|e| format!("write status: {e}"))?;
                return Ok(());
            }
            Some(_) => {}
        }
    }

    if code != 0 {
        let _ = std::io::stderr().write_all(&output.stderr);
        fs::write("/res/status", format!("{code}\n"))
            .map_err(|e| format!("write status: {e}"))?;
        return Ok(());
    }

    tar::write_archive(Path::new("/res/out.tar"), std::slice::from_ref(&out))
        .map_err(|e| format!("archive {out}: {e}"))?;
    fs::write("/res/status", b"0\n").map_err(|e| format!("write status: {e}"))?;
    Ok(())
}
