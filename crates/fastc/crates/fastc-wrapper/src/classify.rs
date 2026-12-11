use std::env;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default)]
pub struct ParsedRustcArgs {
    pub is_query: bool,
    pub crate_name: Option<String>,
    pub crate_types: Vec<String>,
    pub emits: Vec<String>,
    pub has_test_flag: bool,
    pub opt_level: Option<String>,
    pub has_fat_lto: bool,
    pub has_embed_bitcode_no: bool,
    pub has_incremental: bool,
    pub user_linker: Option<String>,
    pub forbidden_reason: Option<&'static str>,
    pub target: Option<String>,
    pub out_dir: Option<PathBuf>,
    pub output_file: Option<PathBuf>,
    pub extra_filename: Option<String>,
    pub source_file: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ClassifierEnv {
    pub mode: String,
    pub dep_mode: Option<String>,
    pub subcommand: Option<String>,
    pub workspace_root: Option<PathBuf>,
    pub cargo_manifest_dir: Option<PathBuf>,
    pub cargo_primary_package: bool,
    pub cargo_cfg_test: bool,
    pub host_triple: String,
    pub telemetry_enabled: bool,
    pub verbose: bool,
}

impl ClassifierEnv {
    pub fn from_env() -> Self {
        let mode = env::var("FASTC_MODE")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "auto".to_string());
        let dep_mode = env::var("FASTC_DEP_MODE").ok().filter(|s| !s.is_empty());
        let subcommand = env::var("FASTC_SUBCOMMAND").ok().filter(|s| !s.is_empty());
        let workspace_root = env::var_os("FASTC_WORKSPACE_ROOT")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let cargo_manifest_dir = env::var_os("CARGO_MANIFEST_DIR")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let cargo_primary_package = env::var_os("CARGO_PRIMARY_PACKAGE").is_some();
        let cargo_cfg_test = env::var_os("CARGO_CFG_TEST").is_some();
        let host_triple = env::var("FASTC_HOST_TRIPLE")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| default_host_triple().to_string());
        let telemetry_enabled = env::var("FASTC_TELEMETRY").map(|v| v != "0").unwrap_or(true);
        let verbose = env::var("FASTC_VERBOSE").map(|v| v == "1").unwrap_or(false);

        Self {
            mode,
            dep_mode,
            subcommand,
            workspace_root,
            cargo_manifest_dir,
            cargo_primary_package,
            cargo_cfg_test,
            host_triple,
            telemetry_enabled,
            verbose,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Passthrough(&'static str),
    ModeB { is_bin: bool, force_cgu256: bool },
    ModeA,
}

fn default_host_triple() -> &'static str {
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

pub fn parse_rustc_args(args: &[String]) -> ParsedRustcArgs {
    let mut parsed = ParsedRustcArgs::default();
    let mut i = 0;

    while i < args.len() {
        let arg = &args[i];

        if arg == "-vV"
            || arg == "-V"
            || arg == "--version"
            || arg == "-h"
            || arg == "--help"
            || arg == "--explain"
            || arg == "--print"
            || arg.starts_with("--print=")
        {
            parsed.is_query = true;
            if arg == "--print" {
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }

        if arg == "--test" {
            parsed.has_test_flag = true;
            i += 1;
            continue;
        }

        if arg == "-O" {
            parsed.opt_level = Some("2".to_string());
            i += 1;
            continue;
        }

        // Exact `--cfg test` or `--cfg=test` (NOT `--check-cfg`).
        if arg == "--cfg" {
            if let Some(next) = args.get(i + 1) {
                if next == "test" {
                    parsed.has_test_flag = true;
                }
                i += 2;
                continue;
            }
        } else if let Some(val) = arg.strip_prefix("--cfg=") {
            if val == "test" {
                parsed.has_test_flag = true;
            }
            i += 1;
            continue;
        }

        // `--crate-name`
        if arg == "--crate-name" {
            if let Some(next) = args.get(i + 1) {
                parsed.crate_name = Some(next.clone());
                i += 2;
                continue;
            }
        } else if let Some(val) = arg.strip_prefix("--crate-name=") {
            parsed.crate_name = Some(val.to_string());
            i += 1;
            continue;
        }

        // `--crate-type` (may be repeated or comma-separated)
        if arg == "--crate-type" {
            if let Some(next) = args.get(i + 1) {
                for ct in next.split(',').filter(|s| !s.is_empty()) {
                    parsed.crate_types.push(ct.to_string());
                }
                i += 2;
                continue;
            }
        } else if let Some(val) = arg.strip_prefix("--crate-type=") {
            for ct in val.split(',').filter(|s| !s.is_empty()) {
                parsed.crate_types.push(ct.to_string());
            }
            i += 1;
            continue;
        }

        // `--emit`
        if arg == "--emit" {
            if let Some(next) = args.get(i + 1) {
                for em in next.split(',').filter(|s| !s.is_empty()) {
                    parsed.emits.push(em.to_string());
                }
                i += 2;
                continue;
            }
        } else if let Some(val) = arg.strip_prefix("--emit=") {
            for em in val.split(',').filter(|s| !s.is_empty()) {
                parsed.emits.push(em.to_string());
            }
            i += 1;
            continue;
        }

        // `--target`
        if arg == "--target" {
            if let Some(next) = args.get(i + 1) {
                parsed.target = Some(next.clone());
                i += 2;
                continue;
            }
        } else if let Some(val) = arg.strip_prefix("--target=") {
            parsed.target = Some(val.to_string());
            i += 1;
            continue;
        }

        // `--out-dir`
        if arg == "--out-dir" {
            if let Some(next) = args.get(i + 1) {
                parsed.out_dir = Some(PathBuf::from(next));
                i += 2;
                continue;
            }
        } else if let Some(val) = arg.strip_prefix("--out-dir=") {
            parsed.out_dir = Some(PathBuf::from(val));
            i += 1;
            continue;
        }

        // `-o`
        if arg == "-o" {
            if let Some(next) = args.get(i + 1) {
                parsed.output_file = Some(PathBuf::from(next));
                i += 2;
                continue;
            }
        } else if let Some(val) = arg.strip_prefix("-o") {
            if !val.is_empty() {
                parsed.output_file = Some(PathBuf::from(val));
                i += 1;
                continue;
            }
        }

        // `-C <opt>` or `-C<opt>`
        if arg == "-C" {
            if let Some(next) = args.get(i + 1) {
                inspect_codegen_flag(next, &mut parsed);
                i += 2;
                continue;
            }
        } else if let Some(val) = arg.strip_prefix("-C") {
            if !val.is_empty() {
                inspect_codegen_flag(val, &mut parsed);
                i += 1;
                continue;
            }
        }

        // `-Z <opt>` or `-Z<opt>`
        if arg == "-Z" {
            if let Some(next) = args.get(i + 1) {
                inspect_z_flag(next, &mut parsed);
                i += 2;
                continue;
            }
        } else if let Some(val) = arg.strip_prefix("-Z") {
            if !val.is_empty() {
                inspect_z_flag(val, &mut parsed);
                i += 1;
                continue;
            }
        }

        // Skip value of other common two-token flags so we don't misidentify them as source files.
        if matches!(
            arg.as_str(),
            "-L" | "-l"
                | "--extern"
                | "--edition"
                | "--error-format"
                | "--json"
                | "--cap-lints"
                | "--check-cfg"
                | "--remap-path-prefix"
                | "-A"
                | "-W"
                | "-D"
                | "-F"
                | "--allow"
                | "--warn"
                | "--deny"
                | "--forbid"
        ) {
            i += 2;
            continue;
        }

        if !arg.starts_with('-') && arg.ends_with(".rs") && parsed.source_file.is_none() {
            parsed.source_file = Some(arg.clone());
        }

        i += 1;
    }

    parsed
}

fn inspect_codegen_flag(val: &str, parsed: &mut ParsedRustcArgs) {
    if let Some(opt) = val.strip_prefix("opt-level=") {
        parsed.opt_level = Some(opt.to_string());
    } else if val == "lto"
        || val == "lto=fat"
        || val == "lto=true"
        || val == "lto=yes"
        || val == "lto=y"
    {
        parsed.has_fat_lto = true;
    } else if val == "embed-bitcode=no" || val == "embed-bitcode=false" || val == "embed-bitcode=n"
    {
        parsed.has_embed_bitcode_no = true;
    } else if val.starts_with("incremental=") {
        parsed.has_incremental = true;
    } else if let Some(extra) = val.strip_prefix("extra-filename=") {
        parsed.extra_filename = Some(extra.to_string());
    } else if let Some(linker) = val.strip_prefix("linker=") {
        parsed.user_linker = Some(linker.to_string());
    } else if val.starts_with("passes=") || val == "no-prepopulate-passes" {
        parsed.forbidden_reason = Some("user-passes");
    } else if val == "profile-generate"
        || val.starts_with("profile-generate=")
        || val.starts_with("profile-use=")
    {
        parsed.forbidden_reason = Some("pgo");
    } else if val == "instrument-coverage" || val.starts_with("instrument-coverage=") {
        parsed.forbidden_reason = Some("coverage");
    } else if val == "control-flow-guard" || val.starts_with("control-flow-guard=") {
        parsed.forbidden_reason = Some("cfi");
    } else if val.starts_with("relocation-model=") {
        parsed.forbidden_reason = Some("relocation-model");
    } else if val.starts_with("code-model=") {
        parsed.forbidden_reason = Some("code-model");
    } else if val.starts_with("force-frame-pointers=") || val.starts_with("frame-pointer=") {
        parsed.forbidden_reason = Some("frame-pointer");
    } else if let Some(la) = val.strip_prefix("link-arg=") {
        if la.contains("fsanitize")
            || la.contains("cs-profile")
            || la.contains("basic-block-sections")
            || la.contains("bb-sections")
        {
            parsed.forbidden_reason = Some("exotic-link-arg");
        }
    } else if let Some(la) = val.strip_prefix("llvm-args=") {
        if la.contains("cs-profile") || la.contains("pgo") || la.contains("basic-block-sections") {
            parsed.forbidden_reason = Some("exotic-llvm-args");
        }
    }
}

fn inspect_z_flag(val: &str, parsed: &mut ParsedRustcArgs) {
    if val.starts_with("sanitizer=") {
        parsed.forbidden_reason = Some("sanitizer");
    } else if val == "profile"
        || val.starts_with("profile=")
        || val == "instrument-coverage"
        || val.starts_with("instrument-coverage=")
    {
        parsed.forbidden_reason = Some("coverage");
    } else if val.starts_with("cf-protection=") || val.starts_with("cfi-") {
        parsed.forbidden_reason = Some("cfi");
    }
}

pub fn is_build_script(crate_name: Option<&str>) -> bool {
    let Some(name) = crate_name else {
        return false;
    };
    name == "build_script_build"
        || name == "build-script-build"
        || name.starts_with("build_script_")
        || name.starts_with("build-script-")
}

pub fn is_supported_mode_b_target(target: &str) -> bool {
    target.contains("linux") || target.contains("apple-darwin") || target.contains("windows")
}

pub fn is_linux_elf_target(target: &str) -> bool {
    target.contains("linux")
}

pub fn is_workspace_crate(parsed: &ParsedRustcArgs, cenv: &ClassifierEnv) -> bool {
    let looks_like_registry = |p: &Path| {
        let s = p.to_string_lossy();
        s.contains("/.cargo/registry/")
            || s.contains("/.cargo/git/")
            || s.contains("\\.cargo\\registry\\")
            || s.contains("\\.cargo\\git\\")
    };

    if let Some(ref src) = parsed.source_file {
        let p = Path::new(src);
        if looks_like_registry(p) {
            return false;
        }
    }
    if let Some(ref mdir) = cenv.cargo_manifest_dir {
        if looks_like_registry(mdir) {
            return false;
        }
        if let Some(ref ws) = cenv.workspace_root {
            if mdir.starts_with(ws) {
                return true;
            }
            if let (Ok(cm), Ok(cw)) = (mdir.canonicalize(), ws.canonicalize()) {
                return cm.starts_with(cw);
            }
            return false;
        }
    }

    if cenv.cargo_primary_package {
        return true;
    }

    if let Some(ref src) = parsed.source_file {
        // Cargo passes relative paths for workspace crates and absolute paths for external deps.
        if !Path::new(src).is_absolute() {
            return true;
        }
    }

    // Direct `rustc` invocation without Cargo env vars defaults to workspace.
    cenv.cargo_manifest_dir.is_none()
}

/// Strict fail-open classifier implementing every guardrail from the plan & `#71`.
pub fn classify_invocation(parsed: &ParsedRustcArgs, cenv: &ClassifierEnv) -> Action {
    if cenv.mode == "off" {
        return Action::Passthrough("mode-off");
    }
    if matches!(cenv.subcommand.as_deref(), Some("test") | Some("check")) {
        return Action::Passthrough("subcommand-excluded");
    }
    if parsed.is_query {
        return Action::Passthrough("query");
    }
    if is_build_script(parsed.crate_name.as_deref()) {
        return Action::Passthrough("build-script");
    }
    if parsed.has_test_flag || cenv.cargo_cfg_test {
        return Action::Passthrough("test");
    }
    if let Some(reason) = parsed.forbidden_reason {
        return Action::Passthrough(reason);
    }
    if parsed.has_fat_lto {
        return Action::Passthrough("fat-lto");
    }

    // Strict opt-level allowlist: ONLY "2" or "3" (NEVER touches "0", "1", "s", "z"!).
    match parsed.opt_level.as_deref() {
        Some("2") | Some("3") => {}
        _ => return Action::Passthrough("opt-level-excluded"),
    }

    // Emit check: if `--emit` is present, must emit `link` (excludes `--emit=metadata`-only).
    if !parsed.emits.is_empty() {
        let emits_link = parsed
            .emits
            .iter()
            .any(|e| e == "link" || e.starts_with("link="));
        if !emits_link {
            return Action::Passthrough("no-link-emit");
        }
    }

    // Crate type check: exclude proc-macro, staticlib, cdylib, dylib, and ANY multi-crate-type call!
    if parsed.crate_types.len() > 1 {
        return Action::Passthrough("multi-crate-type");
    }
    let is_bin = match parsed.crate_types.first().map(|s| s.as_str()) {
        None | Some("bin") => true,
        Some("lib") | Some("rlib") => false,
        Some(_) => return Action::Passthrough("excluded-crate-type"),
    };

    let target = parsed.target.as_deref().unwrap_or(&cenv.host_triple);
    if !is_supported_mode_b_target(target) {
        return Action::Passthrough("unsupported-target");
    }

    let is_ws = is_workspace_crate(parsed, cenv);

    match cenv.mode.as_str() {
        "native-cgu" => {
            if !is_bin && is_linux_elf_target(target) {
                Action::ModeA
            } else {
                Action::Passthrough("native-cgu-bin-or-non-linux")
            }
        }
        "thinlto" => {
            if !is_ws && !is_bin {
                match cenv.dep_mode.as_deref() {
                    Some("native-cgu") if is_linux_elf_target(target) => Action::ModeA,
                    Some("stock") => Action::Passthrough("dep-stock"),
                    _ => Action::ModeB {
                        is_bin: false,
                        force_cgu256: false,
                    },
                }
            } else {
                Action::ModeB {
                    is_bin,
                    force_cgu256: true,
                }
            }
        }
        // Default: "auto"
        _ => {
            if is_ws || is_bin {
                Action::ModeB {
                    is_bin,
                    force_cgu256: true,
                }
            } else {
                match cenv.dep_mode.as_deref() {
                    Some("stock") | None => Action::Passthrough("dep-stock"),
                    Some("thinlto") => Action::ModeB {
                        is_bin: false,
                        force_cgu256: false,
                    },
                    Some("native-cgu") => {
                        if is_linux_elf_target(target) {
                            Action::ModeA
                        } else {
                            Action::Passthrough("non-linux-dep")
                        }
                    }
                    Some(_) => Action::Passthrough("unknown-dep-mode"),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vec_s(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn base_env() -> ClassifierEnv {
        ClassifierEnv {
            mode: "auto".to_string(),
            dep_mode: None,
            subcommand: Some("build".to_string()),
            workspace_root: Some(PathBuf::from("/ws")),
            cargo_manifest_dir: Some(PathBuf::from("/ws/crates/app")),
            cargo_primary_package: true,
            cargo_cfg_test: false,
            host_triple: "x86_64-unknown-linux-gnu".to_string(),
            telemetry_enabled: false,
            verbose: false,
        }
    }

    #[test]
    fn test_opt_level_s_and_z_and_0_and_1_passthrough() {
        let env = base_env();
        for opt in ["0", "1", "s", "z"] {
            let args = vec_s(&[
                "--crate-name",
                "app",
                "--crate-type",
                "bin",
                "-C",
                &format!("opt-level={opt}"),
                "src/main.rs",
            ]);
            let parsed = parse_rustc_args(&args);
            assert_eq!(
                classify_invocation(&parsed, &env),
                Action::Passthrough("opt-level-excluded"),
                "opt-level={opt} must pass through"
            );
        }
    }

    #[test]
    fn test_all_strict_passthrough_guardrails() {
        let env = base_env();
        let cases: &[(&str, &[&str])] = &[
            ("print", &["--print=cfg", "-C", "opt-level=3"]),
            ("vV", &["-vV"]),
            (
                "build-script",
                &[
                    "--crate-name",
                    "build_script_build",
                    "--crate-type",
                    "bin",
                    "-C",
                    "opt-level=3",
                    "build.rs",
                ],
            ),
            (
                "proc-macro",
                &[
                    "--crate-name",
                    "my_derive",
                    "--crate-type",
                    "proc-macro",
                    "-C",
                    "opt-level=3",
                    "src/lib.rs",
                ],
            ),
            (
                "staticlib",
                &[
                    "--crate-name",
                    "mystatic",
                    "--crate-type",
                    "staticlib",
                    "-C",
                    "opt-level=3",
                    "src/lib.rs",
                ],
            ),
            (
                "multi-crate-type",
                &[
                    "--crate-name",
                    "dual",
                    "--crate-type",
                    "rlib",
                    "--crate-type",
                    "cdylib",
                    "-C",
                    "opt-level=3",
                    "src/lib.rs",
                ],
            ),
            (
                "metadata-only",
                &[
                    "--crate-name",
                    "app",
                    "--crate-type",
                    "lib",
                    "--emit=dep-info,metadata",
                    "-C",
                    "opt-level=3",
                    "src/lib.rs",
                ],
            ),
            (
                "test-flag",
                &[
                    "--crate-name",
                    "app",
                    "--test",
                    "-C",
                    "opt-level=3",
                    "src/lib.rs",
                ],
            ),
            (
                "sanitizer",
                &[
                    "--crate-name",
                    "app",
                    "-Z",
                    "sanitizer=address",
                    "-C",
                    "opt-level=3",
                    "src/main.rs",
                ],
            ),
            (
                "pgo-gen",
                &[
                    "--crate-name",
                    "app",
                    "-C",
                    "profile-generate=/tmp/pgo",
                    "-C",
                    "opt-level=3",
                    "src/main.rs",
                ],
            ),
            (
                "coverage",
                &[
                    "--crate-name",
                    "app",
                    "-C",
                    "instrument-coverage",
                    "-C",
                    "opt-level=3",
                    "src/main.rs",
                ],
            ),
            (
                "cfi",
                &[
                    "--crate-name",
                    "app",
                    "-C",
                    "control-flow-guard",
                    "-C",
                    "opt-level=3",
                    "src/main.rs",
                ],
            ),
            (
                "user-passes",
                &[
                    "--crate-name",
                    "app",
                    "-C",
                    "passes=some-pass",
                    "-C",
                    "opt-level=3",
                    "src/main.rs",
                ],
            ),
            (
                "relocation-model",
                &[
                    "--crate-name",
                    "app",
                    "-C",
                    "relocation-model=static",
                    "-C",
                    "opt-level=3",
                    "src/main.rs",
                ],
            ),
            (
                "code-model",
                &[
                    "--crate-name",
                    "app",
                    "-C",
                    "code-model=large",
                    "-C",
                    "opt-level=3",
                    "src/main.rs",
                ],
            ),
            (
                "frame-pointer",
                &[
                    "--crate-name",
                    "app",
                    "-C",
                    "force-frame-pointers=yes",
                    "-C",
                    "opt-level=3",
                    "src/main.rs",
                ],
            ),
            (
                "fat-lto",
                &[
                    "--crate-name",
                    "app",
                    "-C",
                    "lto=fat",
                    "-C",
                    "opt-level=3",
                    "src/main.rs",
                ],
            ),
        ];

        for (label, raw) in cases {
            let parsed = parse_rustc_args(&vec_s(raw));
            assert!(
                matches!(classify_invocation(&parsed, &env), Action::Passthrough(_)),
                "case {label} must pass through, got {:?}",
                classify_invocation(&parsed, &env)
            );
        }
    }

    #[test]
    fn test_cargo_cfg_test_passthrough() {
        let mut env = base_env();
        env.cargo_cfg_test = true;
        let args = vec_s(&[
            "--crate-name",
            "app",
            "--crate-type",
            "bin",
            "-C",
            "opt-level=3",
            "src/main.rs",
        ]);
        let parsed = parse_rustc_args(&args);
        assert_eq!(
            classify_invocation(&parsed, &env),
            Action::Passthrough("test")
        );
    }

    #[test]
    fn test_workspace_mode_b_and_dep_mode_a() {
        let ws_env = base_env();
        let bin_args = vec_s(&[
            "--crate-name",
            "app",
            "--crate-type",
            "bin",
            "--emit=dep-info,link",
            "-C",
            "opt-level=3",
            "-C",
            "embed-bitcode=no",
            "--check-cfg",
            "cfg(docsrs,test)",
            "src/main.rs",
        ]);
        assert_eq!(
            classify_invocation(&parse_rustc_args(&bin_args), &ws_env),
            Action::ModeB {
                is_bin: true,
                force_cgu256: true
            }
        );

        let mut dep_env = base_env();
        dep_env.cargo_manifest_dir =
            Some(PathBuf::from("/home/u/.cargo/registry/src/index/serde-1.0"));
        dep_env.cargo_primary_package = false;
        let dep_args = vec_s(&[
            "--crate-name",
            "serde",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata,link",
            "-C",
            "opt-level=3",
            "-C",
            "embed-bitcode=no",
            "/home/u/.cargo/registry/src/index/serde-1.0/src/lib.rs",
        ]);
        // Default FASTC_MODE=auto keeps third-party deps as stock native -O3 .rlib
        // (preserving thin-local cross-CGU inlining in hot SIMD deps like memchr/regex-automata).
        assert_eq!(
            classify_invocation(&parse_rustc_args(&dep_args), &dep_env),
            Action::Passthrough("dep-stock")
        );

        // Opting into FASTC_DEP_MODE=native-cgu enables Mode A per-CGU CAS for Linux deps.
        dep_env.dep_mode = Some("native-cgu".to_string());
        assert_eq!(
            classify_invocation(&parse_rustc_args(&dep_args), &dep_env),
            Action::ModeA
        );

        // Cargo passes `-C linker-plugin-lto` when `[profile.release] lto = "thin"`:
        // must NOT be treated as forbidden user-passes!
        let thin_lib_args = vec_s(&[
            "--crate-name",
            "mylib",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata,link",
            "-C",
            "opt-level=3",
            "-C",
            "linker-plugin-lto",
            "-C",
            "codegen-units=1",
            "mylib/src/lib.rs",
        ]);
        assert_eq!(
            classify_invocation(&parse_rustc_args(&thin_lib_args), &ws_env),
            Action::ModeB {
                is_bin: false,
                force_cgu256: true
            }
        );
    }
}
