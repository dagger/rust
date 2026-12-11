use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use fastc_cas::unique_temp_path;

#[derive(Debug, Clone)]
pub struct RustcInfo {
    pub commit_hash: String,
    pub llvm_version: String,
    pub host_triple: String,
    pub rust_lld: Option<PathBuf>,
}

/// Resolves rustc metadata from `FASTC_*` env vars set by `fastc` CLI, or lazily
/// queries `<real_rustc> -vV` and `--print sysroot` if invoked directly as `RUSTC_WRAPPER`.
pub fn resolve_rustc_info(real_rustc: &str) -> RustcInfo {
    let env_commit = env::var("FASTC_RUSTC_COMMIT").ok().filter(|s| !s.is_empty());
    let env_llvm = env::var("FASTC_LLVM_VERSION").ok().filter(|s| !s.is_empty());
    let env_host = env::var("FASTC_HOST_TRIPLE").ok().filter(|s| !s.is_empty());
    let env_lld = env::var_os("FASTC_RUST_LLD")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);

    if let (Some(commit), Some(host), Some(lld)) = (env_commit.clone(), env_host.clone(), env_lld.clone()) {
        return RustcInfo {
            commit_hash: commit,
            llvm_version: env_llvm.unwrap_or_default(),
            host_triple: host,
            rust_lld: Some(lld),
        };
    }

    let mut commit_hash = env_commit.unwrap_or_else(|| "unknown".to_string());
    let mut llvm_version = env_llvm.unwrap_or_default();
    let mut host_triple = env_host.unwrap_or_default();

    if let Ok(out) = Command::new(real_rustc).arg("-vV").output() {
        if out.status.success() {
            let txt = String::from_utf8_lossy(&out.stdout);
            for line in txt.lines() {
                if let Some(v) = line.strip_prefix("commit-hash:") {
                    commit_hash = v.trim().to_string();
                } else if let Some(v) = line.strip_prefix("LLVM version:") {
                    llvm_version = v.trim().to_string();
                } else if let Some(v) = line.strip_prefix("host:") {
                    host_triple = v.trim().to_string();
                }
            }
        }
    }

    let rust_lld = env_lld.or_else(|| {
        let out = Command::new(real_rustc)
            .args(["--print", "sysroot"])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let sysroot = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
        let lld_name = if cfg!(windows) {
            "rust-lld.exe"
        } else {
            "rust-lld"
        };
        let candidate = sysroot
            .join("lib")
            .join("rustlib")
            .join(&host_triple)
            .join("bin")
            .join(lld_name);
        if candidate.is_file() {
            Some(candidate)
        } else {
            None
        }
    });

    RustcInfo {
        commit_hash,
        llvm_version,
        host_triple,
        rust_lld,
    }
}

/// Runs a cached 20ms pass-string probe once per `(rustc_commit, prelink_opt)`
/// verifying that `-C no-prepopulate-passes -C passes=thinlto-pre-link<O1|O2>`
/// is accepted by this rustc/LLVM toolchain.
pub fn check_prelink_pass_probe(
    real_rustc: &str,
    rustc_commit: &str,
    prelink_opt: &str,
    cache_dir: &Path,
) -> bool {
    let probes_dir = cache_dir.join("probes");
    let safe_commit: String = rustc_commit
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let cache_file = probes_dir.join(format!("{safe_commit}-{prelink_opt}.status"));

    if let Ok(content) = fs::read_to_string(&cache_file) {
        let trimmed = content.trim();
        if trimmed == "ok" {
            return true;
        }
        if trimmed == "fail" {
            return false;
        }
    }

    let _ = fs::create_dir_all(&probes_dir);
    let tmp_rlib = unique_temp_path(&probes_dir, "probe-rlib");

    let ok = (|| -> bool {
        let mut child = match Command::new(real_rustc)
            .args([
                "--crate-name",
                "_fastc_probe",
                "--crate-type",
                "rlib",
                "-C",
                "opt-level=2",
                "-C",
                "no-prepopulate-passes",
                "-C",
                &format!("passes=thinlto-pre-link<{prelink_opt}>"),
                "-C",
                "linker-plugin-lto",
                "-",
                "-o",
            ])
            .arg(&tmp_rlib)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(c) => c,
            Err(_) => return false,
        };

        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(b"pub fn _fastc_probe() -> u32 { 1 }\n");
        }
        child.wait().map(|st| st.success()).unwrap_or(false)
    })();

    let _ = fs::remove_file(&tmp_rlib);

    // Atomically persist probe result so subsequent invocations skip the 20ms check.
    let tmp_status = unique_temp_path(&probes_dir, "probe-status");
    if fs::write(&tmp_status, if ok { "ok\n" } else { "fail\n" }).is_ok() {
        if fs::rename(&tmp_status, &cache_file).is_err() {
            let _ = fs::remove_file(&tmp_status);
        }
    }

    ok
}
