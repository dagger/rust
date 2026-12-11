use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use serde::Serialize;

pub const DEFAULT_CACHE_POLICY: &str = "cache_size_bytes=4g:prune_interval=1h";

#[derive(Debug, Clone)]
pub struct LinkerEnv {
    pub real_linker: String,
    pub rust_lld: Option<PathBuf>,
    pub opt_level: String,
    pub rustc_commit: String,
    pub llvm_version: String,
    pub target: String,
    pub cache_dir: PathBuf,
    pub crate_name: String,
    pub telemetry_path: Option<PathBuf>,
    pub telemetry_enabled: bool,
    pub verbose: bool,
}

impl LinkerEnv {
    pub fn from_env() -> Self {
        let target = env::var("FASTC_TARGET")
            .or_else(|_| env::var("FASTC_HOST_TRIPLE"))
            .unwrap_or_else(|_| default_host_target().to_string());
        let default_linker = if target.contains("windows") {
            "lld-link".to_string()
        } else {
            "cc".to_string()
        };
        let real_linker = env::var("FASTC_REAL_LINKER")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or(default_linker);
        let rust_lld = env::var_os("FASTC_RUST_LLD")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let opt_level = env::var("FASTC_OPT_LEVEL")
            .ok()
            .filter(|s| s == "2" || s == "3")
            .unwrap_or_else(|| "3".to_string());
        let rustc_commit = env::var("FASTC_RUSTC_COMMIT").unwrap_or_else(|_| "unknown".to_string());
        let llvm_version = env::var("FASTC_LLVM_VERSION").unwrap_or_default();
        let cache_dir = env::var_os("FASTC_CACHE_DIR")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(default_cache_dir);
        let crate_name = env::var("FASTC_CRATE_NAME").unwrap_or_else(|_| "unknown".to_string());
        let telemetry_path = env::var_os("FASTC_TELEMETRY_PATH")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let telemetry_enabled = env::var("FASTC_TELEMETRY").map(|v| v != "0").unwrap_or(true);
        let verbose = env::var("FASTC_VERBOSE").map(|v| v == "1").unwrap_or(false);

        Self {
            real_linker,
            rust_lld,
            opt_level,
            rustc_commit,
            llvm_version,
            target,
            cache_dir,
            crate_name,
            telemetry_path,
            telemetry_enabled,
            verbose,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct LinkTelemetryRecord<'a> {
    #[serde(rename = "crate")]
    pub crate_name: &'a str,
    pub mode: &'a str,
    pub wall_ms: u64,
    pub thinlto_before: usize,
    pub thinlto_after: usize,
    pub thinlto_new: usize,
}

pub fn default_cache_dir() -> PathBuf {
    if let Some(home) = env::var_os("HOME") {
        PathBuf::from(home).join(".cache").join("fastc")
    } else {
        env::temp_dir().join("fastc-cache")
    }
}

fn default_host_target() -> &'static str {
    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    {
        "x86_64-unknown-linux-gnu"
    }
    #[cfg(all(target_arch = "aarch64", target_os = "linux"))]
    {
        "aarch64-unknown-linux-gnu"
    }
    #[cfg(all(target_arch = "x86_64", target_os = "macos"))]
    {
        "x86_64-apple-darwin"
    }
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    {
        "aarch64-apple-darwin"
    }
    #[cfg(all(target_arch = "x86_64", target_os = "windows"))]
    {
        "x86_64-pc-windows-msvc"
    }
    #[cfg(not(any(
        all(target_arch = "x86_64", target_os = "linux"),
        all(target_arch = "aarch64", target_os = "linux"),
        all(target_arch = "x86_64", target_os = "macos"),
        all(target_arch = "aarch64", target_os = "macos"),
        all(target_arch = "x86_64", target_os = "windows"),
    )))]
    {
        "unknown"
    }
}

/// Expands any `@response_file` tokens in linker arguments.
pub fn expand_response_files(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    for arg in args {
        if let Some(rsp_path) = arg.strip_prefix('@') {
            if let Ok(contents) = fs::read_to_string(rsp_path) {
                out.extend(parse_response_file(&contents));
                continue;
            }
        }
        out.push(arg.clone());
    }
    out
}

fn parse_response_file(contents: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    for ch in contents.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && !in_single {
            escaped = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            continue;
        }
        if ch.is_whitespace() && !in_single && !in_double {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
            continue;
        }
        current.push(ch);
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// Extracts normalized, sorted, deduplicated linker & LTO flags from raw linker
/// arguments (including expanded `@response_file`s) so that ANY codegen/LTO/PGO/
/// CSPGO/BB-sections/target flag difference isolates the ThinLTO cache namespace.
pub fn extract_namespace_flags(raw_args: &[String]) -> Vec<String> {
    let expanded = expand_response_files(raw_args);
    let mut flags = Vec::new();
    let mut i = 0;

    while i < expanded.len() {
        let arg = &expanded[i];

        // Skip output path `-o <path>` and library search paths/libs.
        if arg == "-o" || arg == "-L" || arg == "-l" || arg == "-B" {
            i += 2;
            continue;
        }
        if arg.starts_with("-o")
            || arg.starts_with("-L")
            || arg.starts_with("-l")
            || arg.starts_with("-B")
        {
            i += 1;
            continue;
        }

        // Unpack `-Wl,a,b,c` flags.
        if let Some(wl) = arg.strip_prefix("-Wl,") {
            let parts: Vec<&str> = wl.split(',').collect();
            let mut j = 0;
            while j < parts.len() {
                let p = parts[j];
                if p.is_empty()
                    || p.starts_with("--thinlto-cache-dir=")
                    || p.starts_with("--thinlto-cache-policy=")
                    || p == "-cache_path_lto"
                {
                    if p == "-cache_path_lto" && j + 1 < parts.len() {
                        j += 2;
                    } else {
                        j += 1;
                    }
                    continue;
                }
                if p == "-o"
                    || p == "--version-script"
                    || p == "--dynamic-list"
                    || p == "-Map"
                    || p == "--Map"
                {
                    j += 2;
                    continue;
                }
                if p.starts_with("--version-script=")
                    || p.starts_with("--dynamic-list=")
                    || p.starts_with("-Map=")
                    || p.starts_with("--Map=")
                {
                    j += 1;
                    continue;
                }
                if p == "-mllvm" || p == "-z" || p == "-m" || p == "-plugin-opt" || p == "--plugin-opt" {
                    if j + 1 < parts.len() {
                        flags.push(format!("wl:{p}={}", parts[j + 1]));
                        j += 2;
                        continue;
                    }
                }
                // Skip non-flag paths inside -Wl (e.g. version script paths if bare).
                if p.starts_with('-') || p.contains('=') {
                    flags.push(format!("wl:{p}"));
                }
                j += 1;
            }
            i += 1;
            continue;
        }

        // Direct linker/driver two-token flags.
        if matches!(
            arg.as_str(),
            "-mllvm" | "-z" | "-m" | "-plugin-opt" | "--plugin-opt" | "-Xlinker"
        ) {
            if i + 1 < expanded.len() {
                let next = &expanded[i + 1];
                if !next.starts_with("--thinlto-cache-dir=")
                    && !next.starts_with("--thinlto-cache-policy=")
                {
                    flags.push(format!("{arg}={next}"));
                }
                i += 2;
                continue;
            }
        }

        // Skip temp-path / map / version-script direct flags.
        if matches!(
            arg.as_str(),
            "--version-script" | "--dynamic-list" | "-Map" | "--Map"
        ) {
            i += 2;
            continue;
        }
        if arg.starts_with("--version-script=")
            || arg.starts_with("--dynamic-list=")
            || arg.starts_with("-Map=")
            || arg.starts_with("--Map=")
        {
            i += 1;
            continue;
        }

        // Skip cache flags if already present.
        if arg.starts_with("--thinlto-cache-dir=")
            || arg.starts_with("--thinlto-cache-policy=")
            || arg.starts_with("/lldltocache:")
            || arg.starts_with("/lldltocachepolicy:")
        {
            i += 1;
            continue;
        }

        // Record any remaining flag (starts with '-' or '/' on MSVC lld-link),
        // skipping bare object/archive input paths.
        if arg.starts_with('-') {
            flags.push(arg.clone());
        } else if arg.starts_with('/') && !Path::new(arg).exists() && !arg.contains('.') {
            // MSVC-style linker flag such as `/opt:lldlto=3`, `/profile`, `/debug`.
            flags.push(arg.clone());
        }

        i += 1;
    }

    flags.sort();
    flags.dedup();
    flags
}

/// Computes the namespaced BLAKE3 ThinLTO cache directory hash.
pub fn compute_thinlto_namespace(
    rustc_commit: &str,
    llvm_version: &str,
    target: &str,
    opt_level: &str,
    raw_args: &[String],
) -> String {
    let flags = extract_namespace_flags(raw_args);
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"fastc-thinlto-ns-v1\0");
    hasher.update(rustc_commit.as_bytes());
    hasher.update(b"\0");
    hasher.update(llvm_version.as_bytes());
    hasher.update(b"\0");
    hasher.update(target.as_bytes());
    hasher.update(b"\0");
    hasher.update(opt_level.as_bytes());
    hasher.update(b"\0");
    for flag in &flags {
        hasher.update(flag.as_bytes());
        hasher.update(b"\0");
    }
    let hex = hasher.finalize().to_hex();
    hex.as_str()[..32].to_string()
}

pub fn thinlto_cache_dir(env: &LinkerEnv, raw_args: &[String]) -> PathBuf {
    let ns = compute_thinlto_namespace(
        &env.rustc_commit,
        &env.llvm_version,
        &env.target,
        &env.opt_level,
        raw_args,
    );
    env.cache_dir.join("thinlto").join(ns)
}

/// Counts `llvmcache-*` entries inside a ThinLTO cache directory.
pub fn count_thinlto_entries(cache_dir: &Path) -> usize {
    let Ok(rd) = fs::read_dir(cache_dir) else {
        return 0;
    };
    rd.filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_str()
                .map(|s| s.starts_with("llvmcache-"))
                .unwrap_or(false)
        })
        .count()
}

/// Detects whether we are invoking `lld`/`lld-link` directly vs via a `cc`/`gcc`/`clang` driver.
fn is_direct_lld_driver(real_linker: &str, expanded_args: &[String]) -> bool {
    let base = Path::new(real_linker)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(real_linker);
    if base.contains("lld") || base == "ld" || base == "link.exe" {
        return true;
    }
    // Heuristic: direct GNU lld calls have `--eh-frame-hdr` without `-Wl,`.
    expanded_args
        .iter()
        .any(|a| a == "--eh-frame-hdr" || a == "-flavor")
}

/// Resolves a `-B<dir>` directory containing `ld.lld` for GCC/cc `-fuse-ld=lld`.
fn resolve_gcc_ld_dir(rust_lld: &Path, cache_dir: &Path) -> Option<PathBuf> {
    if let Some(parent) = rust_lld.parent() {
        let gcc_ld = parent.join("gcc-ld");
        if gcc_ld.join("ld.lld").is_file() {
            return Some(gcc_ld);
        }
    }
    // Fallback: create a tiny shim directory containing a symlink `ld.lld -> rust-lld`.
    #[cfg(unix)]
    {
        let key = blake3::hash(rust_lld.to_string_lossy().as_bytes()).to_hex();
        let shim_dir = cache_dir.join("ld-shim").join(&key.as_str()[..16]);
        let link_path = shim_dir.join("ld.lld");
        if link_path.exists() {
            return Some(shim_dir);
        }
        if fs::create_dir_all(&shim_dir).is_ok() {
            let _ = std::os::unix::fs::symlink(rust_lld, &link_path);
            if link_path.exists() {
                return Some(shim_dir);
            }
        }
    }
    None
}

/// Builds the full argument vector for the underlying linker invocation.
pub fn build_linker_args(env: &LinkerEnv, raw_args: &[String], cache_dir: &Path) -> Vec<String> {
    let mut final_args: Vec<String> = Vec::with_capacity(raw_args.len() + 6);

    // Strip any pre-existing thinlto cache flags so ours take precedence cleanly.
    let expanded_args = expand_response_files(raw_args);
    let direct_lld = is_direct_lld_driver(&env.real_linker, &expanded_args);
    let mut has_fuse_ld_lld = false;
    let mut has_non_lld_in_rsp = false;
    let mut has_gcc_ld_b = false;
    let gcc_ld_dir = env
        .rust_lld
        .as_deref()
        .and_then(|lld| resolve_gcc_ld_dir(lld, &env.cache_dir));

    for arg in &expanded_args {
        if let Some(ld) = arg.strip_prefix("-fuse-ld=") {
            if ld == "lld" || ld.contains("rust-lld") {
                has_fuse_ld_lld = true;
            } else {
                has_non_lld_in_rsp = true;
            }
        }
        if arg.starts_with("-B") && arg.contains("gcc-ld") {
            has_gcc_ld_b = true;
        }
    }

    for arg in raw_args {
        if arg.starts_with("-Wl,--thinlto-cache-dir=")
            || arg.starts_with("-Wl,--thinlto-cache-policy=")
            || arg.starts_with("--thinlto-cache-dir=")
            || arg.starts_with("--thinlto-cache-policy=")
            || arg.starts_with("/lldltocache:")
            || arg.starts_with("/lldltocachepolicy:")
        {
            continue;
        }
        if let Some(ld) = arg.strip_prefix("-fuse-ld=") {
            if ld != "lld" && !ld.contains("rust-lld") && gcc_ld_dir.is_some() {
                // Mode B ThinLTO requires bundled rust-lld; drop non-lld -fuse-ld= (e.g. mold/bfd).
                continue;
            }
        }
        final_args.push(arg.clone());
    }

    let need_inject_lld = (!has_fuse_ld_lld || has_non_lld_in_rsp) && gcc_ld_dir.is_some();

    let cache_str = cache_dir.to_string_lossy();
    let opt = if env.opt_level == "2" { "2" } else { "3" };

    if env.target.contains("windows") {
        final_args.push(format!("/lldltocache:{cache_str}"));
        final_args.push(format!("/lldltocachepolicy:{DEFAULT_CACHE_POLICY}"));
        final_args.push(format!("/opt:lldlto={opt}"));
    } else if env.target.contains("apple-darwin") {
        if direct_lld {
            final_args.push("-cache_path_lto".to_string());
            final_args.push(cache_str.into_owned());
            final_args.push(format!("--lto-O{opt}"));
        } else {
            if need_inject_lld {
                if let Some(ref dir) = gcc_ld_dir {
                    if !has_gcc_ld_b {
                        final_args.push(format!("-B{}", dir.display()));
                    }
                    final_args.push("-fuse-ld=lld".to_string());
                }
            }
            final_args.push(format!("-Wl,-cache_path_lto,{cache_str}"));
            final_args.push(format!("-Wl,--lto-O{opt}"));
        }
    } else {
        // Linux / ELF
        if direct_lld {
            final_args.push(format!("--thinlto-cache-dir={cache_str}"));
            final_args.push(format!("--thinlto-cache-policy={DEFAULT_CACHE_POLICY}"));
            final_args.push(format!("--lto-O{opt}"));
        } else {
            if need_inject_lld {
                if let Some(ref dir) = gcc_ld_dir {
                    if !has_gcc_ld_b {
                        final_args.push(format!("-B{}", dir.display()));
                    }
                    final_args.push("-fuse-ld=lld".to_string());
                }
            }
            final_args.push(format!("-Wl,--thinlto-cache-dir={cache_str}"));
            final_args.push(format!("-Wl,--thinlto-cache-policy={DEFAULT_CACHE_POLICY}"));
            final_args.push(format!("-Wl,--lto-O{opt}"));
        }
    }

    final_args
}

pub fn append_telemetry(path: &Path, record: &LinkTelemetryRecord<'_>) {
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

pub fn run_linker(raw_args: &[String]) -> i32 {
    let env = LinkerEnv::from_env();
    let cache_dir = thinlto_cache_dir(&env, raw_args);
    if let Err(e) = fs::create_dir_all(&cache_dir) {
        if env.verbose {
            eprintln!(
                "[fastc-linker] failed to create thinlto cache dir {}: {e}",
                cache_dir.display()
            );
        }
    }

    let before = count_thinlto_entries(&cache_dir);
    let final_args = build_linker_args(&env, raw_args, &cache_dir);

    if env.verbose {
        eprintln!(
            "[fastc-linker] exec={} cache={} opt=O{}",
            env.real_linker,
            cache_dir.display(),
            env.opt_level
        );
    }

    let start = Instant::now();
    let status = Command::new(&env.real_linker).args(&final_args).status();
    let wall_ms = start.elapsed().as_millis() as u64;

    let exit_code = match status {
        Ok(st) => st.code().unwrap_or(1),
        Err(e) => {
            eprintln!(
                "[fastc-linker] failed to spawn real linker {:?}: {e}",
                env.real_linker
            );
            127
        }
    };

    let after = count_thinlto_entries(&cache_dir);
    let new_entries = after.saturating_sub(before);

    if env.telemetry_enabled {
        if let Some(ref tel_path) = env.telemetry_path {
            append_telemetry(
                tel_path,
                &LinkTelemetryRecord {
                    crate_name: &env.crate_name,
                    mode: "thinlto-link",
                    wall_ms,
                    thinlto_before: before,
                    thinlto_after: after,
                    thinlto_new: new_entries,
                },
            );
        }
    }

    exit_code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cspgo_and_bb_sections_namespace_isolation() {
        let base_args: Vec<String> = vec![
            "-m64".into(),
            "-Wl,--as-needed".into(),
            "-Wl,-plugin-opt=O3,-plugin-opt=mcpu=x86-64".into(),
            "-Wl,--gc-sections".into(),
            "foo.o".into(),
            "-o".into(),
            "/tmp/out1".into(),
        ];
        // Same flags in different order + different output path must produce SAME namespace!
        let reordered_args: Vec<String> = vec![
            "-Wl,--gc-sections".into(),
            "-m64".into(),
            "-Wl,-plugin-opt=mcpu=x86-64,-plugin-opt=O3".into(),
            "-Wl,--as-needed".into(),
            "bar.o".into(),
            "-o".into(),
            "/tmp/out2".into(),
        ];

        let ns_base = compute_thinlto_namespace(
            "abc123",
            "22.1.8",
            "x86_64-unknown-linux-gnu",
            "3",
            &base_args,
        );
        let ns_reordered = compute_thinlto_namespace(
            "abc123",
            "22.1.8",
            "x86_64-unknown-linux-gnu",
            "3",
            &reordered_args,
        );
        assert_eq!(ns_base, ns_reordered);

        // CSPGO generate must isolate into a completely distinct namespace!
        let mut cspgo_gen = base_args.clone();
        cspgo_gen.push("-Wl,-plugin-opt=cs-profile-generate=/tmp/pgo".into());
        let ns_cspgo_gen = compute_thinlto_namespace(
            "abc123",
            "22.1.8",
            "x86_64-unknown-linux-gnu",
            "3",
            &cspgo_gen,
        );
        assert_ne!(ns_base, ns_cspgo_gen);

        // CSPGO use must isolate from both baseline and cspgo-gen!
        let mut cspgo_use = base_args.clone();
        cspgo_use.push("-Wl,-plugin-opt=cs-profile-use=/tmp/merged.profdata".into());
        let ns_cspgo_use = compute_thinlto_namespace(
            "abc123",
            "22.1.8",
            "x86_64-unknown-linux-gnu",
            "3",
            &cspgo_use,
        );
        assert_ne!(ns_base, ns_cspgo_use);
        assert_ne!(ns_cspgo_gen, ns_cspgo_use);

        // Basic-block sections (Propeller/BOLT) must isolate into its own namespace!
        let mut bb_sections = base_args.clone();
        bb_sections.push("-Wl,-plugin-opt=-basic-block-sections=all".into());
        let ns_bb = compute_thinlto_namespace(
            "abc123",
            "22.1.8",
            "x86_64-unknown-linux-gnu",
            "3",
            &bb_sections,
        );
        assert_ne!(ns_base, ns_bb);
        assert_ne!(ns_cspgo_gen, ns_bb);

        // opt-level=2 vs opt-level=3 must isolate!
        let ns_o2 = compute_thinlto_namespace(
            "abc123",
            "22.1.8",
            "x86_64-unknown-linux-gnu",
            "2",
            &base_args,
        );
        assert_ne!(ns_base, ns_o2);

        // Response file containing `-Wl,-mllvm,-basic-block-sections=labels` must isolate!
        let tmp = tempfile::tempdir().unwrap();
        let rsp = tmp.path().join("linker-arguments");
        fs::write(&rsp, "-Wl,-mllvm,-basic-block-sections=labels\n").unwrap();
        let mut rsp_args = base_args.clone();
        rsp_args.push(format!("@{}", rsp.display()));
        let ns_rsp = compute_thinlto_namespace(
            "abc123",
            "22.1.8",
            "x86_64-unknown-linux-gnu",
            "3",
            &rsp_args,
        );
        assert_ne!(ns_base, ns_rsp);

        // Equals-form temp paths (`--version-script=/tmp/...`, `--dynamic-list=/tmp/...`, `-Map=...`)
        // must NOT bust the ThinLTO cache namespace!
        let mut vs_a = base_args.clone();
        vs_a.push("-Wl,--version-script=/tmp/rustcAAA111/list,--dynamic-list=/tmp/rustcAAA111/dl".into());
        let mut vs_b = base_args.clone();
        vs_b.push("-Wl,--version-script=/tmp/rustcBBB222/list,--dynamic-list=/tmp/rustcBBB222/dl".into());
        assert_eq!(
            compute_thinlto_namespace("abc123", "22.1.8", "x86_64-unknown-linux-gnu", "3", &vs_a),
            ns_base
        );
        assert_eq!(
            compute_thinlto_namespace("abc123", "22.1.8", "x86_64-unknown-linux-gnu", "3", &vs_b),
            ns_base
        );
    }
}
