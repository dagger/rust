use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{self, Command};

#[derive(Debug)]
struct ToolchainInfo {
    real_rustc: PathBuf,
    rust_lld: Option<PathBuf>,
    commit_hash: String,
    llvm_version: String,
    host_triple: String,
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || args[0] == "-h" || args[0] == "--help" {
        print_help();
        return;
    }
    if args[0] == "-V" || args[0] == "--version" {
        println!("fastc {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    let code = run_cli(&args);
    process::exit(code);
}

fn print_help() {
    eprintln!(
        "fastc {} — Drop-in fast Cargo Rust compilation accelerator\n\
         \n\
         USAGE:\n\
         \tfastc [+toolchain] <build|test|check|...> [CARGO_ARGS...]\n\
         \n\
         ENVIRONMENT:\n\
         \tFASTC_MODE         auto (default) | thinlto | native-cgu | off\n\
         \tFASTC_DEP_MODE     stock (default) | native-cgu | thinlto\n\
         \tFASTC_PRELINK_OPT  O1 (default) | O2\n\
         \tFASTC_CACHE_DIR    Cache directory (default: ~/.cache/fastc)\n\
         \tFASTC_TELEMETRY    1 (default) | 0\n\
         \tFASTC_VERBOSE      0 (default) | 1",
        env!("CARGO_PKG_VERSION")
    );
}

fn run_cli(args: &[String]) -> i32 {
    let (toolchain_arg, subcommand) = if args[0].starts_with('+') {
        (Some(args[0].as_str()), args.get(1).map(|s| s.as_str()).unwrap_or(""))
    } else {
        (None, args[0].as_str())
    };

    let tc = match resolve_toolchain(toolchain_arg) {
        Ok(tc) => tc,
        Err(e) => {
            eprintln!("[fastc] failed to resolve rustc toolchain: {e}");
            return 1;
        }
    };

    let (wrapper_bin, linker_bin) = match resolve_helper_bins() {
        Ok(pair) => pair,
        Err(e) => {
            eprintln!("[fastc] failed to locate helper binaries: {e}");
            return 1;
        }
    };

    let workspace_root = env::var_os("FASTC_WORKSPACE_ROOT")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| detect_workspace_root(args));

    let cache_dir = env::var_os("FASTC_CACHE_DIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(default_cache_dir);

    let mode = env::var("FASTC_MODE")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "auto".to_string());

    let prelink_opt = env::var("FASTC_PRELINK_OPT")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "O1".to_string());

    let cargo_bin = env::var("CARGO")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "cargo".to_string());

    let mut cmd = Command::new(&cargo_bin);
    cmd.args(args)
        .env("RUSTC_WRAPPER", &wrapper_bin)
        .env("FASTC_REAL_RUSTC", &tc.real_rustc)
        .env("FASTC_LINKER", &linker_bin)
        .env("FASTC_CACHE_DIR", &cache_dir)
        .env("FASTC_MODE", &mode)
        .env("FASTC_PRELINK_OPT", &prelink_opt)
        .env("FASTC_RUSTC_COMMIT", &tc.commit_hash)
        .env("FASTC_LLVM_VERSION", &tc.llvm_version)
        .env("FASTC_HOST_TRIPLE", &tc.host_triple)
        .env("FASTC_SUBCOMMAND", subcommand);

    if let Some(ref lld) = tc.rust_lld {
        cmd.env("FASTC_RUST_LLD", lld);
    }
    if let Some(ref ws) = workspace_root {
        cmd.env("FASTC_WORKSPACE_ROOT", ws);
    }

    match cmd.status() {
        Ok(status) => status.code().unwrap_or(1),
        Err(e) => {
            eprintln!("[fastc] failed to spawn cargo ({cargo_bin:?}): {e}");
            127
        }
    }
}

fn default_cache_dir() -> PathBuf {
    if let Some(home) = env::var_os("HOME") {
        PathBuf::from(home).join(".cache").join("fastc")
    } else {
        env::temp_dir().join("fastc-cache")
    }
}

fn resolve_toolchain(toolchain_arg: Option<&str>) -> Result<ToolchainInfo, String> {
    let rustc_driver = env::var("RUSTC")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "rustc".to_string());

    let mut sysroot_cmd = Command::new(&rustc_driver);
    if let Some(tc) = toolchain_arg {
        sysroot_cmd.arg(tc);
    }
    let sysroot_out = sysroot_cmd
        .args(["--print", "sysroot"])
        .output()
        .map_err(|e| format!("running `{rustc_driver} --print sysroot`: {e}"))?;
    if !sysroot_out.status.success() {
        return Err(format!(
            "`{rustc_driver} --print sysroot` failed: {}",
            String::from_utf8_lossy(&sysroot_out.stderr).trim()
        ));
    }
    let sysroot = PathBuf::from(String::from_utf8_lossy(&sysroot_out.stdout).trim());

    let mut ver_cmd = Command::new(&rustc_driver);
    if let Some(tc) = toolchain_arg {
        ver_cmd.arg(tc);
    }
    let ver_out = ver_cmd
        .arg("-vV")
        .output()
        .map_err(|e| format!("running `{rustc_driver} -vV`: {e}"))?;
    if !ver_out.status.success() {
        return Err(format!(
            "`{rustc_driver} -vV` failed: {}",
            String::from_utf8_lossy(&ver_out.stderr).trim()
        ));
    }

    let mut commit_hash = "unknown".to_string();
    let mut llvm_version = String::new();
    let mut host_triple = String::new();
    for line in String::from_utf8_lossy(&ver_out.stdout).lines() {
        if let Some(v) = line.strip_prefix("commit-hash:") {
            commit_hash = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("LLVM version:") {
            llvm_version = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("host:") {
            host_triple = v.trim().to_string();
        }
    }

    let rustc_exe = if cfg!(windows) { "rustc.exe" } else { "rustc" };
    let direct_rustc = sysroot.join("bin").join(rustc_exe);
    let real_rustc = if direct_rustc.is_file() {
        direct_rustc
    } else {
        PathBuf::from(rustc_driver)
    };

    let lld_exe = if cfg!(windows) {
        "rust-lld.exe"
    } else {
        "rust-lld"
    };
    let lld_candidate = sysroot
        .join("lib")
        .join("rustlib")
        .join(&host_triple)
        .join("bin")
        .join(lld_exe);
    let rust_lld = if lld_candidate.is_file() {
        Some(lld_candidate)
    } else {
        None
    };

    Ok(ToolchainInfo {
        real_rustc,
        rust_lld,
        commit_hash,
        llvm_version,
        host_triple,
    })
}

fn resolve_helper_bins() -> Result<(PathBuf, PathBuf), String> {
    let exe = env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let dir = exe
        .parent()
        .ok_or_else(|| "fastc binary has no parent directory".to_string())?;
    let ext = if cfg!(windows) { ".exe" } else { "" };

    let wrapper = dir.join(format!("fastc-wrapper{ext}"));
    let linker = dir.join(format!("fastc-linker{ext}"));

    if !wrapper.is_file() {
        return Err(format!(
            "missing sibling binary {} (build the full fastc workspace)",
            wrapper.display()
        ));
    }
    if !linker.is_file() {
        return Err(format!(
            "missing sibling binary {} (build the full fastc workspace)",
            linker.display()
        ));
    }

    Ok((wrapper, linker))
}

fn detect_workspace_root(args: &[String]) -> Option<PathBuf> {
    let mut start_dir: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        if args[i] == "--manifest-path" {
            if let Some(p) = args.get(i + 1) {
                start_dir = Path::new(p).parent().map(Path::to_path_buf);
                break;
            }
        } else if let Some(p) = args[i].strip_prefix("--manifest-path=") {
            start_dir = Path::new(p).parent().map(Path::to_path_buf);
            break;
        }
        i += 1;
    }

    let start = match start_dir {
        Some(d) if d.is_absolute() => d,
        Some(d) => env::current_dir().ok()?.join(d),
        None => env::current_dir().ok()?,
    };
    let start = start.canonicalize().unwrap_or(start);

    let mut nearest_manifest: Option<PathBuf> = None;
    let mut outermost_workspace: Option<PathBuf> = None;

    let mut cur: Option<&Path> = Some(start.as_path());
    while let Some(dir) = cur {
        let toml = dir.join("Cargo.toml");
        if toml.is_file() {
            if nearest_manifest.is_none() {
                nearest_manifest = Some(dir.to_path_buf());
            }
            if let Ok(content) = fs::read_to_string(&toml) {
                if content.lines().any(|l| l.trim() == "[workspace]") {
                    outermost_workspace = Some(dir.to_path_buf());
                }
            }
        }
        cur = dir.parent();
    }

    outermost_workspace.or(nearest_manifest)
}
