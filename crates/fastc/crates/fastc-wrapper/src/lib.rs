pub mod classify;
pub mod probe;

use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use fastc_cas::{repack_rlib_mode_a, CasStore, ModeAConfig};
use serde::Serialize;

use crate::classify::{classify_invocation, parse_rustc_args, Action, ClassifierEnv, ParsedRustcArgs};
use crate::probe::{check_prelink_pass_probe, resolve_rustc_info, RustcInfo};

#[derive(Debug, Serialize)]
struct WrapperTelemetry<'a> {
    #[serde(rename = "crate")]
    crate_name: &'a str,
    mode: &'a str,
    wall_ms: u64,
    thinlto_before: usize,
    thinlto_after: usize,
    thinlto_new: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    cas_hits: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cas_misses: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_copied: Option<usize>,
}

/// Entrypoint for `fastc-wrapper`: expects `args[0]` to be the wrapped `rustc`
/// path passed by Cargo and `args[1..]` to be the rustc arguments.
pub fn run_wrapper(args: &[String]) -> i32 {
    if args.is_empty() {
        eprintln!("[fastc-wrapper] usage: fastc-wrapper <rustc> [args...]");
        return 2;
    }

    let cargo_rustc = &args[0];
    let rustc_args = &args[1..];

    // If Cargo wrapped something other than `rustc` (e.g. `clippy-driver`, `rustdoc`),
    // pass straight through untouched.
    let rustc_basename = Path::new(cargo_rustc)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if rustc_basename != "rustc" && rustc_basename != "rustc.exe" {
        return exec_passthrough(cargo_rustc, rustc_args);
    }

    // Resolve direct sysroot rustc (skipping rustup shim when provided by `fastc`).
    let real_rustc = env::var("FASTC_REAL_RUSTC")
        .ok()
        .filter(|p| !p.is_empty() && Path::new(p).is_file())
        .unwrap_or_else(|| cargo_rustc.clone());

    let parsed = parse_rustc_args(rustc_args);
    let cenv = ClassifierEnv::from_env();
    let action = classify_invocation(&parsed, &cenv);

    match action {
        Action::Passthrough(_reason) => exec_passthrough(&real_rustc, rustc_args),
        Action::ModeB {
            is_bin,
            force_cgu256,
        } => run_mode_b(&real_rustc, rustc_args, &parsed, &cenv, is_bin, force_cgu256),
        Action::ModeA => run_mode_a(&real_rustc, rustc_args, &parsed, &cenv),
    }
}

fn exec_passthrough(rustc: &str, args: &[String]) -> i32 {
    match Command::new(rustc).args(args).status() {
        Ok(st) => st.code().unwrap_or(1),
        Err(e) => {
            eprintln!("[fastc-wrapper] failed to spawn {rustc:?}: {e}");
            127
        }
    }
}

fn default_cache_dir() -> PathBuf {
    if let Some(d) = env::var_os("FASTC_CACHE_DIR").filter(|s| !s.is_empty()) {
        return PathBuf::from(d);
    }
    if let Some(home) = env::var_os("HOME") {
        PathBuf::from(home).join(".cache").join("fastc")
    } else {
        env::temp_dir().join("fastc-cache")
    }
}

fn resolve_fastc_linker() -> Option<PathBuf> {
    if let Some(p) = env::var_os("FASTC_LINKER").filter(|s| !s.is_empty()) {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join(if cfg!(windows) {
                "fastc-linker.exe"
            } else {
                "fastc-linker"
            });
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn resolve_telemetry_path(parsed: &ParsedRustcArgs, cenv: &ClassifierEnv) -> Option<PathBuf> {
    if let Some(p) = env::var_os("FASTC_TELEMETRY_PATH").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(p));
    }
    if let Some(td) = env::var_os("CARGO_TARGET_DIR").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(td).join("fastc-telemetry.jsonl"));
    }
    if let Some(ref out_dir) = parsed.out_dir {
        // Typical Cargo `--out-dir`: `<target>/<profile>/deps` or `<target>/<triple>/<profile>/deps`.
        let mut cur = out_dir.as_path();
        if cur.file_name().and_then(|s| s.to_str()) == Some("deps") {
            if let Some(p) = cur.parent() {
                cur = p;
            }
        }
        if let Some(name) = cur.file_name().and_then(|s| s.to_str()) {
            if name == "release" || name == "debug" {
                if let Some(p) = cur.parent() {
                    return Some(p.join("fastc-telemetry.jsonl"));
                }
            }
        }
        return Some(cur.join("fastc-telemetry.jsonl"));
    }
    if let Some(ref ws) = cenv.workspace_root {
        return Some(ws.join("target").join("fastc-telemetry.jsonl"));
    }
    None
}

fn derive_incr_dir(parsed: &ParsedRustcArgs, cache_dir: &Path) -> PathBuf {
    let crate_id = match (&parsed.crate_name, &parsed.extra_filename) {
        (Some(name), Some(extra)) => format!("{name}{extra}"),
        (Some(name), None) => {
            let ct = parsed
                .crate_types
                .first()
                .map(|s| s.as_str())
                .unwrap_or("bin");
            format!("{name}-{ct}")
        }
        (None, _) => "crate".to_string(),
    };

    if let Some(ref out_dir) = parsed.out_dir {
        let base = if out_dir.file_name().and_then(|s| s.to_str()) == Some("deps") {
            out_dir.parent().unwrap_or(out_dir)
        } else {
            out_dir.as_path()
        };
        return base.join("fastc-incr").join(crate_id);
    }

    if let Some(ref out_file) = parsed.output_file {
        if let Some(parent) = out_file.parent() {
            return parent.join("fastc-incr").join(crate_id);
        }
    }

    cache_dir.join("fastc-incr").join(crate_id)
}

fn resolve_rlib_path(parsed: &ParsedRustcArgs, buffered_link_artifacts: &[PathBuf]) -> Option<PathBuf> {
    for p in buffered_link_artifacts {
        if p.extension().and_then(|e| e.to_str()) == Some("rlib") {
            return Some(p.clone());
        }
    }
    if let Some(ref out_file) = parsed.output_file {
        if out_file.extension().and_then(|e| e.to_str()) == Some("rlib") {
            return Some(out_file.clone());
        }
    }
    if let (Some(ref out_dir), Some(ref crate_name)) = (&parsed.out_dir, &parsed.crate_name) {
        let extra = parsed.extra_filename.as_deref().unwrap_or("");
        let candidate = out_dir.join(format!("lib{crate_name}{extra}.rlib"));
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Strips `-C` flags matching any predicate while preserving all other arguments.
pub fn rewrite_args_strip_codegen(
    args: &[String],
    strip_embed_bitcode: bool,
    strip_lto: bool,
    strip_cgu: bool,
    strip_linker: bool,
) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len() + 8);
    let mut i = 0;

    let should_strip = |val: &str| -> bool {
        if strip_embed_bitcode && (val == "embed-bitcode" || val.starts_with("embed-bitcode=")) {
            return true;
        }
        if strip_lto
            && (val == "lto"
                || val.starts_with("lto=")
                || val == "linker-plugin-lto"
                || val.starts_with("linker-plugin-lto="))
        {
            return true;
        }
        if strip_cgu && val.starts_with("codegen-units=") {
            return true;
        }
        if strip_linker && val.starts_with("linker=") {
            return true;
        }
        false
    };

    while i < args.len() {
        let arg = &args[i];
        if arg == "-C" {
            if i + 1 < args.len() {
                if should_strip(&args[i + 1]) {
                    i += 2;
                    continue;
                }
                out.push(arg.clone());
                out.push(args[i + 1].clone());
                i += 2;
                continue;
            }
        } else if let Some(val) = arg.strip_prefix("-C") {
            if !val.is_empty() && should_strip(val) {
                i += 1;
                continue;
            }
        }
        out.push(arg.clone());
        i += 1;
    }

    out
}

fn run_mode_b(
    real_rustc: &str,
    orig_args: &[String],
    parsed: &ParsedRustcArgs,
    cenv: &ClassifierEnv,
    is_bin: bool,
    force_cgu256: bool,
) -> i32 {
    let info: RustcInfo = resolve_rustc_info(real_rustc);
    let rust_lld = match info.rust_lld {
        Some(ref p) if p.is_file() => p.clone(),
        _ => return exec_passthrough(real_rustc, orig_args),
    };

    let cache_dir = default_cache_dir();
    let prelink_opt = match env::var("FASTC_PRELINK_OPT").as_deref() {
        Ok("O2") | Ok("o2") => "O2",
        _ => "O1",
    };

    // Cached 20ms pass-string probe once per `rustc_commit`.
    if !check_prelink_pass_probe(real_rustc, &info.commit_hash, prelink_opt, &cache_dir) {
        if cenv.verbose {
            eprintln!(
                "[fastc-wrapper] pass-string probe failed for {} ({prelink_opt}); falling back to stock rustc",
                info.commit_hash
            );
        }
        return exec_passthrough(real_rustc, orig_args);
    }

    let fastc_linker = if is_bin {
        match resolve_fastc_linker() {
            Some(p) => Some(p),
            None => return exec_passthrough(real_rustc, orig_args),
        }
    } else {
        None
    };

    let mut rewritten = rewrite_args_strip_codegen(orig_args, true, true, force_cgu256, is_bin);

    // Inject `-C incremental=...` if Cargo didn't already set one.
    if !parsed.has_incremental {
        let incr_dir = derive_incr_dir(parsed, &cache_dir);
        let _ = fs::create_dir_all(&incr_dir);
        rewritten.push("-C".to_string());
        rewritten.push(format!("incremental={}", incr_dir.display()));
    }

    rewritten.push("-C".to_string());
    rewritten.push("no-prepopulate-passes".to_string());

    let force_fail = env::var("FASTC_FORCE_FAIL").ok();
    let pass_str = if force_fail.as_deref() == Some("mode-b") {
        "fastc-intentional-invalid-pass".to_string()
    } else {
        format!("thinlto-pre-link<{prelink_opt}>")
    };
    rewritten.push("-C".to_string());
    rewritten.push(format!("passes={pass_str}"));

    rewritten.push("-C".to_string());
    rewritten.push("linker-plugin-lto".to_string());

    if force_cgu256 {
        rewritten.push("-C".to_string());
        rewritten.push("codegen-units=256".to_string());
    }

    let telemetry_path = resolve_telemetry_path(parsed, cenv);
    let target = parsed
        .target
        .as_deref()
        .unwrap_or(&info.host_triple)
        .to_string();
    let opt_level = parsed.opt_level.as_deref().unwrap_or("3");
    let crate_name = parsed.crate_name.as_deref().unwrap_or("unknown");

    let mut cmd = Command::new(real_rustc);
    cmd.args(&rewritten).stderr(Stdio::piped());

    if let Some(ref linker_path) = fastc_linker {
        cmd.arg("-C")
            .arg(format!("linker={}", linker_path.display()));
        if let Some(ref user_linker) = parsed.user_linker {
            cmd.env("FASTC_REAL_LINKER", user_linker);
        } else {
            cmd.env_remove("FASTC_REAL_LINKER");
        }
        cmd.env("FASTC_OPT_LEVEL", opt_level)
            .env("FASTC_RUSTC_COMMIT", &info.commit_hash)
            .env("FASTC_LLVM_VERSION", &info.llvm_version)
            .env("FASTC_TARGET", &target)
            .env("FASTC_RUST_LLD", &rust_lld)
            .env("FASTC_CACHE_DIR", &cache_dir)
            .env("FASTC_CRATE_NAME", crate_name);
        if let Some(ref tp) = telemetry_path {
            cmd.env("FASTC_TELEMETRY_PATH", tp);
        }
    }

    let start = Instant::now();
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            if cenv.verbose {
                eprintln!("[fastc-wrapper] Mode B spawn failed ({e}); falling back to stock rustc");
            }
            return exec_passthrough(real_rustc, orig_args);
        }
    };

    // Stream artifact JSON immediately (preserves Cargo pipelining), buffer warnings/errors
    // so if Mode B fails and falls back to stock rustc, diagnostics aren't duplicated.
    let mut buffered_diag: Vec<String> = Vec::new();
    let mut stderr_handle = io::stderr();
    if let Some(pipe) = child.stderr.take() {
        let reader = BufReader::new(pipe);
        for line in reader.lines().map_while(Result::ok) {
            if is_artifact_json_line(&line).is_some() {
                let _ = writeln!(stderr_handle, "{line}");
                let _ = stderr_handle.flush();
            } else {
                buffered_diag.push(line);
            }
        }
    }

    let status = match child.wait() {
        Ok(st) => st,
        Err(e) => {
            if cenv.verbose {
                eprintln!("[fastc-wrapper] Mode B wait failed ({e}); falling back to stock rustc");
            }
            return exec_passthrough(real_rustc, orig_args);
        }
    };

    if status.success() {
        for line in buffered_diag {
            let _ = writeln!(stderr_handle, "{line}");
        }
        let _ = stderr_handle.flush();
        record_wrapper_telemetry(
            telemetry_path.as_deref(),
            cenv,
            &WrapperTelemetry {
                crate_name,
                mode: if is_bin { "mode-b-bin" } else { "mode-b-lib" },
                wall_ms: start.elapsed().as_millis() as u64,
                thinlto_before: 0,
                thinlto_after: 0,
                thinlto_new: 0,
                cas_hits: None,
                cas_misses: None,
                native_copied: None,
            },
        );
        return 0;
    }

    // Do not double-compile on normal Rust frontend/syntax/type/borrowck errors.
    if is_user_compile_error(&buffered_diag) {
        for line in buffered_diag {
            let _ = writeln!(stderr_handle, "{line}");
        }
        let _ = stderr_handle.flush();
        return status.code().unwrap_or(1);
    }

    // Hard fail-open fallback to unmodified stock rustc.
    if cenv.verbose {
        eprintln!(
            "[fastc-wrapper] Mode B failed for crate `{crate_name}` (exit {:?}); falling back to stock rustc",
            status.code()
        );
    }
    exec_passthrough(real_rustc, orig_args)
}

fn run_mode_a(
    real_rustc: &str,
    orig_args: &[String],
    parsed: &ParsedRustcArgs,
    cenv: &ClassifierEnv,
) -> i32 {
    let info = resolve_rustc_info(real_rustc);
    let rust_lld = match info.rust_lld {
        Some(ref p) if p.is_file() => p.clone(),
        _ => return exec_passthrough(real_rustc, orig_args),
    };

    let cache_dir = default_cache_dir();
    let cas = match CasStore::new(cache_dir.join("cas")) {
        Ok(c) => c,
        Err(e) => {
            if cenv.verbose {
                eprintln!("[fastc-wrapper] Mode A CAS init failed ({e}); falling back to stock rustc");
            }
            return exec_passthrough(real_rustc, orig_args);
        }
    };

    let mut rewritten = rewrite_args_strip_codegen(orig_args, true, true, false, false);
    rewritten.push("-C".to_string());
    rewritten.push("no-prepopulate-passes".to_string());
    rewritten.push("-C".to_string());
    rewritten.push("linker-plugin-lto".to_string());

    let start = Instant::now();
    let mut child = match Command::new(real_rustc)
        .args(&rewritten)
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            if cenv.verbose {
                eprintln!("[fastc-wrapper] Mode A spawn failed ({e}); falling back to stock rustc");
            }
            return exec_passthrough(real_rustc, orig_args);
        }
    };

    // Pipelining race guard (#71 Seam 3a):
    // - Stream `{"emit":"metadata"}` and `{"emit":"dep-info"}` JSON lines IMMEDIATELY.
    // - HOLD/BUFFER `{"emit":"link"}` JSON lines until AFTER `rust-lld -r` + `ar rcDs`
    //   + atomic `rename()` complete!
    let mut buffered_link_lines: Vec<String> = Vec::new();
    let mut buffered_link_artifacts: Vec<PathBuf> = Vec::new();
    let mut buffered_diag: Vec<String> = Vec::new();
    let mut stderr_handle = io::stderr();

    if let Some(pipe) = child.stderr.take() {
        let reader = BufReader::new(pipe);
        for line in reader.lines().map_while(Result::ok) {
            match is_artifact_json_line(&line) {
                Some((emit_kind, artifact_path)) => {
                    if emit_kind == "link" {
                        if let Some(p) = artifact_path {
                            buffered_link_artifacts.push(p);
                        }
                        buffered_link_lines.push(line);
                    } else {
                        // Stream `metadata`, `dep-info`, etc. immediately for Cargo pipelining.
                        let _ = writeln!(stderr_handle, "{line}");
                        let _ = stderr_handle.flush();
                    }
                }
                None => {
                    buffered_diag.push(line);
                }
            }
        }
    }

    let status = match child.wait() {
        Ok(st) => st,
        Err(e) => {
            if cenv.verbose {
                eprintln!("[fastc-wrapper] Mode A wait failed ({e}); falling back to stock rustc");
            }
            return exec_passthrough(real_rustc, orig_args);
        }
    };

    let crate_name = parsed.crate_name.as_deref().unwrap_or("unknown");

    if !status.success() {
        if is_user_compile_error(&buffered_diag) {
            for line in buffered_diag {
                let _ = writeln!(stderr_handle, "{line}");
            }
            let _ = stderr_handle.flush();
            return status.code().unwrap_or(1);
        }
        if cenv.verbose {
            eprintln!(
                "[fastc-wrapper] Mode A rustc failed for `{crate_name}` (exit {:?}); falling back to stock rustc",
                status.code()
            );
        }
        return exec_passthrough(real_rustc, orig_args);
    }

    // Intentional test failure hook for verifying Mode A fail-open fallback.
    if env::var("FASTC_FORCE_FAIL").ok().as_deref() == Some("mode-a") {
        if cenv.verbose {
            eprintln!("[fastc-wrapper] Mode A forced failure for `{crate_name}`; falling back to stock rustc");
        }
        return exec_passthrough(real_rustc, orig_args);
    }

    let Some(rlib_path) = resolve_rlib_path(parsed, &buffered_link_artifacts) else {
        if cenv.verbose {
            eprintln!(
                "[fastc-wrapper] Mode A could not locate .rlib output for `{crate_name}`; falling back to stock rustc"
            );
        }
        return exec_passthrough(real_rustc, orig_args);
    };

    let target = parsed
        .target
        .as_deref()
        .unwrap_or(&info.host_triple)
        .to_string();
    let opt_level = parsed.opt_level.as_deref().unwrap_or("3");
    let mode_a_cfg = ModeAConfig {
        rust_lld: &rust_lld,
        opt_level,
        target: &target,
        rustc_commit: &info.commit_hash,
        extra_lld_flags: &[],
    };

    match repack_rlib_mode_a(&rlib_path, &cas, &mode_a_cfg) {
        Ok(stats) => {
            // Flush warnings/diagnostics and ONLY NOW emit buffered `{"emit":"link"}` lines!
            for line in buffered_diag {
                let _ = writeln!(stderr_handle, "{line}");
            }
            for line in buffered_link_lines {
                let _ = writeln!(stderr_handle, "{line}");
            }
            let _ = stderr_handle.flush();

            let telemetry_path = resolve_telemetry_path(parsed, cenv);
            record_wrapper_telemetry(
                telemetry_path.as_deref(),
                cenv,
                &WrapperTelemetry {
                    crate_name,
                    mode: "mode-a",
                    wall_ms: start.elapsed().as_millis() as u64,
                    thinlto_before: 0,
                    thinlto_after: 0,
                    thinlto_new: 0,
                    cas_hits: Some(stats.cas_hits),
                    cas_misses: Some(stats.cas_misses),
                    native_copied: Some(stats.native_copied),
                },
            );
            0
        }
        Err(e) => {
            if cenv.verbose {
                eprintln!(
                    "[fastc-wrapper] Mode A repack failed for `{crate_name}` ({e}); falling back to stock rustc"
                );
            }
            exec_passthrough(real_rustc, orig_args)
        }
    }
}

/// Detects whether `rustc`'s diagnostic output represents a normal user-code
/// frontend/type/borrowck error (in which case retrying stock `rustc` would only
/// double error latency) rather than an LLVM pass, ThinLTO, or linker failure.
pub fn is_user_compile_error(buffered_diag: &[String]) -> bool {
    let mut saw_user_error = false;

    for line in buffered_diag {
        let lower = line.to_ascii_lowercase();
        if lower.contains("unknown pass name")
            || lower.contains("failed to run llvm passes")
            || lower.contains("linking with ")
            || lower.contains("fastc-linker")
            || lower.contains("rust-lld")
            || lower.contains("thinlto")
            || lower.contains("llvm error")
            || lower.contains("internal compiler error")
            || lower.contains("linker-plugin-lto")
        {
            return false;
        }

        if line.starts_with('{') {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(line) {
                if val.get("level").and_then(|v| v.as_str()) == Some("error") {
                    let has_spans = val
                        .get("spans")
                        .and_then(|v| v.as_array())
                        .map(|a| !a.is_empty())
                        .unwrap_or(false);
                    let has_code = val.get("code").map(|v| v.is_object()).unwrap_or(false);
                    if has_spans || has_code {
                        saw_user_error = true;
                    }
                }
            }
        } else if line.starts_with("error[E") || line.starts_with("error: expected ") {
            saw_user_error = true;
        }
    }

    saw_user_error
}

/// Checks if a `rustc` JSON stderr line is an artifact notification:
/// `{"$message_type":"artifact","artifact":"/path/...","emit":"metadata"|"link"|"dep-info"}`.
/// Returns `Some((emit_kind, artifact_path))`.
pub fn is_artifact_json_line(line: &str) -> Option<(String, Option<PathBuf>)> {
    if !line.starts_with('{') || !line.contains("\"artifact\"") {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(line).ok()?;
    let msg_type = val.get("$message_type")?.as_str()?;
    if msg_type != "artifact" {
        return None;
    }
    let emit = val.get("emit")?.as_str()?.to_string();
    let artifact = val
        .get("artifact")
        .and_then(|v| v.as_str())
        .map(PathBuf::from);
    Some((emit, artifact))
}

fn record_wrapper_telemetry(
    path: Option<&Path>,
    cenv: &ClassifierEnv,
    record: &WrapperTelemetry<'_>,
) {
    if !cenv.telemetry_enabled {
        return;
    }
    let Some(path) = path else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut line) = serde_json::to_string(record) {
        line.push('\n');
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = f.write_all(line.as_bytes());
        }
    }
}
