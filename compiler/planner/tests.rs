//! Comprehensive unit tests for the pure-Rust planner (zero external crates).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::graph;
use crate::json::{self, ActionSpec, Value};
use crate::package_files;
use crate::plan::{self, CommandRecord, PlanEnv};
use crate::plan_inputs::Paths;
use crate::record;
use crate::registry;
use crate::sha256::{self, Sha256};
use crate::tar;
use crate::toml::{self, TomlValue};
use crate::trace::{self, TraceState};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "dagger-rust-planner-test-{prefix}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_file(path: &Path, content: &str) {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn make_action_spec(kind: &str, cwd: &str, program: &str, args: &[&str], env: &[(&str, &str)]) -> ActionSpec {
    let mut argv = vec![program.to_string()];
    argv.extend(args.iter().map(|s| s.to_string()));
    let mut env_map = BTreeMap::new();
    for (k, v) in env {
        env_map.insert((*k).to_string(), (*v).to_string());
    }
    ActionSpec {
        kind: kind.to_string(),
        cwd: cwd.to_string(),
        env: env_map,
        argv,
    }
}

#[test]
fn test_sha256_known_vectors() {
    assert_eq!(
        sha256::hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256::hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    // Block-padding boundary vectors: 55 (1 tail block), 56 & 63 (2 tail blocks),
    // 64 & 128 (exact multiples of block size).
    for (len, expected) in [
        (55, "9f4390f8d30c2dd92ec9f095b65e2b9ae9b0a925a5258e241c9f1e910f734318"),
        (56, "b35439a4ac6f0948b6d6f9e3c6af0f5f590ce20f1bde7090ef7970686ec6738a"),
        (63, "7d3e74a05d7db15bce4ad9ec0658ea98e3f06eeecf16b4c6fff2da457ddc2f34"),
        (64, "ffe054fe7ae0cb6dc65c3af9b61d5209f439851db43d0ba5997337df154668eb"),
        (128, "6836cf13bac400e9105071cd6af47084dfacad4e5e302c94bfed24e013afb73e"),
    ] {
        assert_eq!(sha256::hex(&vec![b'a'; len]), expected, "sha256 len={len}");
    }
}

#[test]
fn test_json_roundtrip_and_escapes() {
    let spec = make_action_spec(
        "rustc",
        "/src",
        "rustc",
        &["--crate-name", "a", "quote\"and\\slash\nline"],
        &[("CARGO_BIN_EXE_my-app", "/t/my-app"), ("A", "1")],
    );
    let text = spec.to_canonical_json();
    let parsed = ActionSpec::from_json_str(&text).unwrap();
    assert_eq!(spec, parsed);
    assert_eq!(text, parsed.to_canonical_json());
}

#[test]
fn test_toml_cargo_manifest_and_lock() {
    let manifest = r#"
[package]
name = "demo"
version = "0.1.0"
include = [
    "src/**", # comments inside multiline arrays
    "build.rs",
]
readme.workspace = true

[dependencies]
serde = { version = "1.0", features = ["derive"] }

[target.'cfg(unix)'.dependencies]
libc = "0.2"
"#;
    let parsed = toml::parse(manifest).unwrap();
    let pkg = parsed.get("package").and_then(TomlValue::as_table).unwrap();
    assert_eq!(pkg.get("name").and_then(TomlValue::as_str), Some("demo"));
    let inc = pkg.get("include").and_then(TomlValue::as_array).unwrap();
    assert_eq!(inc.len(), 2);
    assert_eq!(inc[0].as_str(), Some("src/**"));
    assert_eq!(
        pkg.get("readme")
            .and_then(|v| v.get("workspace"))
            .and_then(TomlValue::as_bool),
        Some(true)
    );

    let lock = r#"
version = 4

[[package]]
name = "num-traits"
version = "0.2.19"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "071dfc062690e90b734c0b2273ce72ad0ffa95f0c74596bc250dcfd960262841"
"#;
    let tmp = TempDir::new("lock");
    write_file(&tmp.path().join("Cargo.lock"), lock);
    let crates = registry::locked_crates_in(tmp.path(), &tmp.path().join("cargo-home"));
    assert_eq!(crates.len(), 1);
    assert_eq!(crates[0].name, "num-traits");
    assert_eq!(crates[0].version, "0.2.19");
}

#[test]
fn test_package_files_listed_and_keeps() {
    let tmp = TempDir::new("pkgfiles");
    write_file(
        &tmp.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"a\"]\n[workspace.package]\nreadme = \"README.md\"\nlicense-file = \"LICENSE\"\n",
    );
    write_file(
        &tmp.path().join("a/Cargo.toml"),
        "[package]\nname = \"a\"\ninclude = [\"src/**\", \"build.rs\", \"docs/\"]\nreadme.workspace = true\n",
    );
    let pats = package_files::listed(&tmp.path().join("a/Cargo.toml"));
    assert!(pats.contains(&"Cargo.toml".to_string()));
    assert!(pats.contains(&"src/**".to_string()));
    assert!(pats.contains(&"**/build.rs".to_string()));
    assert!(pats.contains(&"**/docs".to_string()));
    assert!(package_files::keeps(&pats, "src/lib.rs"));
    assert!(package_files::keeps(&pats, "build.rs"));
    assert!(package_files::keeps(&pats, "sub/build.rs"));
    assert!(!package_files::keeps(&pats, "mybuild.rs"));
    assert!(package_files::keeps(&pats, "docs/guide.md"));
    assert!(!package_files::keeps(&pats, "tests/it.rs"));

    // Negated include rule disables narrowing.
    write_file(
        &tmp.path().join("b/Cargo.toml"),
        "[package]\nname = \"b\"\ninclude = [\"src/**\", \"!src/secret.rs\"]\n",
    );
    assert!(package_files::listed(&tmp.path().join("b/Cargo.toml")).is_empty());
}

#[test]
fn test_command_links_semantics() {
    let mk = |kind: &str, args: &[&str]| {
        let spec = make_action_spec(kind, "/src", "rustc", args, &[]);
        let raw = spec.to_canonical_json();
        CommandRecord::from_parts(PathBuf::from("command.json"), spec, raw)
    };
    assert!(!mk("rustc", &["--emit=metadata"]).links());
    assert!(!mk("rustc", &["--emit=dep-info,metadata,link", "--crate-type", "lib"]).links());
    assert!(!mk("rustc", &["--emit=dep-info,metadata,link", "--crate-type", "rlib"]).links());
    assert!(mk("rustc", &["--emit=dep-info,link", "--crate-type", "bin"]).links());
    assert!(mk("rustc", &["--emit=dep-info,link", "--crate-type", "proc-macro"]).links());
    assert!(mk("rustc", &["--emit=dep-info,link"]).links());
    assert!(mk("rustc", &["--emit=dep-info,metadata,link", "--crate-type", "lib", "--test"]).links());
    assert!(mk("rustdoc", &[]).links());
}

#[test]
fn test_select_dependency_files_companion_rmeta_for_linking_units() {
    let mk = |kind: &str, args: &[&str]| {
        let spec = make_action_spec(kind, "/src", "rustc", args, &[]);
        let raw = spec.to_canonical_json();
        CommandRecord::from_parts(PathBuf::from("command.json"), spec, raw)
    };
    let set = |items: &[&str]| -> BTreeSet<String> { items.iter().map(|s| (*s).to_string()).collect() };

    let bin = mk("rustc", &["--emit=dep-info,link", "--crate-type", "bin"]);
    let proc_macro = mk("rustc", &["--emit=dep-info,link", "--crate-type", "proc-macro"]);
    let test_bin = mk("rustc", &["--emit=dep-info,metadata,link", "--crate-type", "lib", "--test"]);
    let doctest = mk("rustdoc", &[]);
    let lib = mk("rustc", &["--emit=dep-info,metadata,link", "--crate-type", "lib"]);
    let check = mk("rustc", &["--emit=dep-info,metadata", "--crate-type", "bin"]);

    let split_avail = set(&["libfoo-123.rlib", "libfoo-123.rmeta"]);
    let rlib_only = set(&["libbar-456.rlib"]);
    let mixed_avail = set(&["libfoo-123.rlib", "libfoo-123.rmeta", "libpm-789.so", "libnat-012.a"]);

    // Linking units reading `-L dependency=` receive both `.rlib` and companion `.rmeta`.
    for linker in [&bin, &proc_macro, &test_bin, &doctest] {
        assert_eq!(
            plan::select_dependency_files(linker, &graph::PathRole::Search, "/t/foo/out", &split_avail),
            set(&["libfoo-123.rlib", "libfoo-123.rmeta"])
        );
        assert_eq!(
            plan::select_dependency_files(linker, &graph::PathRole::Search, "/t/bar/out", &rlib_only),
            set(&["libbar-456.rlib"])
        );
        assert_eq!(
            plan::select_dependency_files(linker, &graph::PathRole::Search, "/t/mix/out", &mixed_avail),
            set(&["libfoo-123.rlib", "libfoo-123.rmeta", "libpm-789.so", "libnat-012.a"])
        );
    }

    // Direct `--extern ...=.rlib` also receives companion `.rmeta` when present.
    assert_eq!(
        plan::select_dependency_files(&bin, &graph::PathRole::File, "/t/foo/out/libfoo-123.rlib", &split_avail),
        set(&["libfoo-123.rlib", "libfoo-123.rmeta"])
    );
    assert_eq!(
        plan::select_dependency_files(&bin, &graph::PathRole::File, "/t/bar/out/libbar-456.rlib", &rlib_only),
        set(&["libbar-456.rlib"])
    );
    assert_eq!(
        plan::select_dependency_files(&bin, &graph::PathRole::File, "/t/mix/out/libpm-789.so", &mixed_avail),
        set(&["libpm-789.so"])
    );
    // Missing `--extern` file stays outside `available` so caller still fails closed.
    assert_eq!(
        plan::select_dependency_files(&bin, &graph::PathRole::File, "/t/foo/out/libmissing.rlib", &split_avail),
        set(&["libmissing.rlib"])
    );

    // Non-linking units (lib / check / clippy) preserve `.rmeta`-only pipelining.
    for non_linker in [&lib, &check] {
        assert_eq!(
            plan::select_dependency_files(non_linker, &graph::PathRole::Search, "/t/foo/out", &split_avail),
            set(&["libfoo-123.rmeta"])
        );
        assert_eq!(
            plan::select_dependency_files(non_linker, &graph::PathRole::Search, "/t/bar/out", &rlib_only),
            set(&["libbar-456.rlib"])
        );
        assert_eq!(
            plan::select_dependency_files(non_linker, &graph::PathRole::File, "/t/foo/out/libfoo-123.rmeta", &split_avail),
            set(&["libfoo-123.rmeta"])
        );
    }
}

#[test]
fn test_final_plan_and_detached_reads_include_companion_rmeta_for_linking_units() {
    let tmp = TempDir::new("split-rmeta-plan");
    let target = tmp.path().join("t");
    let source = tmp.path().join("src");
    let records = tmp.path().join("rec");
    let boot = tmp.path().join("boot");
    let answers = tmp.path().join("answers");
    let cargo_home = tmp.path().join("cargo");
    let trans_pkg = cargo_home.join("registry/src/index.crates.io-abc/trans-1.0.0");
    let direct_pkg = cargo_home.join("registry/src/index.crates.io-abc/direct-1.0.0");
    fs::create_dir_all(&records).unwrap();
    fs::create_dir_all(&answers).unwrap();
    write_file(&boot.join("launcher-readers"), "");
    write_file(&trans_pkg.join("src/lib.rs"), "pub fn v() -> u32 { 1 }\n");
    write_file(&direct_pkg.join("src/lib.rs"), "pub fn d() -> u32 { trans::v() }\n");
    write_file(&source.join("app/src/lib.rs"), "pub fn l() -> u32 { direct::d() }\n");
    write_file(&source.join("app/src/main.rs"), "fn main() { let _ = direct::d(); }\n");
    write_file(
        &source.join("Cargo.lock"),
        r#"
[[package]]
name = "trans"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "1111111111111111111111111111111111111111111111111111111111111111"

[[package]]
name = "direct"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "2222222222222222222222222222222222222222222222222222222222222222"
"#,
    );

    let trans_out = target.join("debug/build/trans-1/out");
    let direct_out = target.join("debug/build/direct-1/out");
    let lib_out = target.join("debug/build/app-lib-1/out");
    let bin_out = target.join("debug/build/app-bin-1/out");
    write_file(&trans_out.join("libtrans-111.rlib"), "rlib");
    write_file(&trans_out.join("libtrans-111.rmeta"), "rmeta");
    write_file(&direct_out.join("libdirect-222.rlib"), "rlib");
    write_file(&direct_out.join("libdirect-222.rmeta"), "rmeta");
    write_file(&lib_out.join("libapp-333.rlib"), "rlib");
    write_file(&lib_out.join("libapp-333.rmeta"), "rmeta");
    write_file(&bin_out.join("app-444"), "bin");

    let trans_spec = make_action_spec(
        "rustc",
        &source.to_string_lossy(),
        "rustc",
        &[
            "--crate-name",
            "trans",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata,link",
            "--out-dir",
            &trans_out.to_string_lossy(),
            &trans_pkg.join("src/lib.rs").to_string_lossy(),
        ],
        &[
            ("CARGO_MANIFEST_DIR", &trans_pkg.to_string_lossy()),
            ("CARGO_PKG_NAME", "trans"),
        ],
    );
    let direct_spec = make_action_spec(
        "rustc",
        &source.to_string_lossy(),
        "rustc",
        &[
            "--crate-name",
            "direct",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata,link",
            "--out-dir",
            &direct_out.to_string_lossy(),
            "--extern",
            &format!("trans={}/libtrans-111.rmeta", trans_out.display()),
            "-L",
            &format!("dependency={}", trans_out.display()),
            &direct_pkg.join("src/lib.rs").to_string_lossy(),
        ],
        &[
            ("CARGO_MANIFEST_DIR", &direct_pkg.to_string_lossy()),
            ("CARGO_PKG_NAME", "direct"),
        ],
    );
    let lib_spec = make_action_spec(
        "rustc",
        &source.to_string_lossy(),
        "rustc",
        &[
            "--crate-name",
            "app_lib",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata,link",
            "--out-dir",
            &lib_out.to_string_lossy(),
            "--extern",
            &format!("direct={}/libdirect-222.rmeta", direct_out.display()),
            "-L",
            &format!("dependency={}", trans_out.display()),
            "app/src/lib.rs",
        ],
        &[
            ("CARGO_MANIFEST_DIR", &source.join("app").to_string_lossy()),
            ("CARGO_PKG_NAME", "app"),
        ],
    );
    let bin_spec = make_action_spec(
        "rustc",
        &source.to_string_lossy(),
        "rustc",
        &[
            "--crate-name",
            "app_bin",
            "--crate-type",
            "bin",
            "--emit=dep-info,link",
            "--out-dir",
            &bin_out.to_string_lossy(),
            "--extern",
            &format!("direct={}/libdirect-222.rlib", direct_out.display()),
            "-L",
            &format!("dependency={}", trans_out.display()),
            "app/src/main.rs",
        ],
        &[
            ("CARGO_MANIFEST_DIR", &source.join("app").to_string_lossy()),
            ("CARGO_PKG_NAME", "app"),
        ],
    );

    write_file(&records.join("trans-1.json"), &format!("{}\n", trans_spec.to_canonical_json()));
    write_file(&records.join("direct-1.json"), &format!("{}\n", direct_spec.to_canonical_json()));
    write_file(&records.join("app-lib-1.json"), &format!("{}\n", lib_spec.to_canonical_json()));
    write_file(&records.join("app-bin-1.json"), &format!("{}\n", bin_spec.to_canonical_json()));
    write_file(&records.join("cargo.jsonl"), "");

    let env_cfg = PlanEnv {
        target,
        source: source.clone(),
        cwd: source,
        cargo_home,
        sysroot: None,
        boot,
        answers,
        git_archives: tmp.path().join("git-archives"),
    };
    let cmds = plan::load_commands(&records).unwrap();
    plan::final_plan(&records, &cmds, &[], &env_cfg).unwrap();

    let plan_val = json::parse(&fs::read_to_string(records.join("plan.json")).unwrap()).unwrap();
    let units = plan_val.get("units").and_then(Value::as_array).unwrap();
    let input_names = |unit_name: &str| -> BTreeSet<String> {
        let u = units
            .iter()
            .find(|u| u.get("name").and_then(Value::as_str) == Some(unit_name))
            .unwrap();
        u.get("inputs")
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .map(|inp| inp.get("name").and_then(Value::as_str).unwrap().to_string())
            .collect()
    };

    // Non-linking units receive `.rmeta` only.
    assert_eq!(
        input_names("app_lib"),
        BTreeSet::from(["libdirect-222.rmeta".to_string(), "libtrans-111.rmeta".to_string()])
    );
    // Linking binary receives both `.rlib` and companion `.rmeta` for direct & transitive deps.
    assert_eq!(
        input_names("app_bin"),
        BTreeSet::from([
            "libdirect-222.rlib".to_string(),
            "libdirect-222.rmeta".to_string(),
            "libtrans-111.rlib".to_string(),
            "libtrans-111.rmeta".to_string(),
        ])
    );

    // Detached dependency reads publish both `.rlib` and companion `.rmeta` for workspace linking.
    let det_val = json::parse(&fs::read_to_string(records.join("detached.json")).unwrap()).unwrap();
    let det_reads: BTreeSet<String> = det_val
        .get("reads")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .map(|r| r.get("name").and_then(Value::as_str).unwrap().to_string())
        .collect();
    assert_eq!(
        det_reads,
        BTreeSet::from([
            "libdirect-222.rlib".to_string(),
            "libdirect-222.rmeta".to_string(),
            "libtrans-111.rlib".to_string(),
            "libtrans-111.rmeta".to_string(),
        ])
    );
}

#[test]
fn test_script_needed_adversarial_cases() {
    let tmp = TempDir::new("narrow");
    let src = tmp.path().join("src");
    fs::create_dir_all(&src).unwrap();
    let pkg_a = src.join("a");
    fs::create_dir_all(&pkg_a).unwrap();
    let named = tmp.path().join("named");
    let trace = tmp.path().join("script-reads");
    let paths = Paths { source: &src };
    let rerun_build = b"cargo:rerun-if-changed=build.rs\n";

    // 1. Traced file outside named view is requested.
    write_file(&src.join("data/cfg.json"), "{}");
    write_file(&pkg_a.join("build.rs"), "fn main() {}");
    write_file(&named, "!a/Cargo.toml\n!a/build.rs\n");
    write_file(&trace, &format!("PATH\t{}\n", src.join("data/cfg.json").display()));
    assert_eq!(
        paths.script_needed(&pkg_a, rerun_build, &trace, &named, false),
        Some(vec!["!data/cfg.json".to_string()])
    );

    // 2. ENOENT optional probe emits both file and dir patterns.
    write_file(&trace, &format!("PATH\t{}\n", src.join("a/opt.txt").display()));
    assert_eq!(
        paths.script_needed(&pkg_a, rerun_build, &trace, &named, false),
        Some(vec!["!a/opt.txt/**".to_string(), "!a/opt.txt".to_string()])
    );

    // 3. Once in named_file, ENOENT probe stabilizes to [].
    write_file(&named, "!a/Cargo.toml\n!a/build.rs\n!a/opt.txt/**\n!a/opt.txt\n");
    assert_eq!(
        paths.script_needed(&pkg_a, rerun_build, &trace, &named, false),
        Some(vec![])
    );

    // 4. DIR entry (getdents64) emits !dir/**.
    fs::create_dir_all(src.join("a/fixtures")).unwrap();
    write_file(&named, "!a/Cargo.toml\n!a/build.rs\n");
    write_file(&trace, &format!("DIR\t{}\n", src.join("a/fixtures").display()));
    assert_eq!(
        paths.script_needed(&pkg_a, rerun_build, &trace, &named, false),
        Some(vec!["!a/fixtures/**".to_string()])
    );

    // 5. Symlink inside workspace pulls both link and target.
    write_file(&src.join("shared/real.txt"), "hi");
    symlink("../shared/real.txt", src.join("a/link.txt")).unwrap();
    write_file(&trace, &format!("PATH\t{}\n", src.join("a/link.txt").display()));
    assert_eq!(
        paths.script_needed(&pkg_a, rerun_build, &trace, &named, false),
        Some(vec!["!a/link.txt".to_string(), "!shared/real.txt".to_string()])
    );

    // 6. Undeclared rerun-if-changed widens to package dir.
    write_file(&trace, "");
    assert_eq!(
        paths.script_needed(&pkg_a, b"", &trace, &named, false),
        Some(vec!["!a/**".to_string()])
    );

    // 7. UNSUPPORTED line forces full fallback (None).
    write_file(&trace, "UNSUPPORTED\n");
    assert_eq!(paths.script_needed(&pkg_a, rerun_build, &trace, &named, false), None);

    // 8. DIR at workspace root forces full fallback (None).
    write_file(&trace, &format!("DIR\t{}\n", src.display()));
    assert_eq!(paths.script_needed(&pkg_a, rerun_build, &trace, &named, false), None);
}

#[test]
fn test_tar_archive_deterministic() {
    let tmp = TempDir::new("tar");
    let dir = tmp.path().join("tree");
    write_file(&dir.join("b.txt"), "hello");
    write_file(&dir.join("sub/a.txt"), "world");
    let out1 = tmp.path().join("1.tar");
    let out2 = tmp.path().join("2.tar");
    let paths = vec![dir.to_string_lossy().into_owned()];
    tar::write_archive(&out1, &paths).unwrap();
    tar::write_archive(&out2, &paths).unwrap();
    assert_eq!(fs::read(&out1).unwrap(), fs::read(&out2).unwrap());
}

#[test]
fn test_unified_wave_selects_workspace_build_script() {
    let tmp = TempDir::new("wave");
    let target = tmp.path().join("t");
    let source = tmp.path().join("src");
    let records = tmp.path().join("rec");
    let boot = tmp.path().join("boot");
    let answers = tmp.path().join("answers");
    let cargo_home = tmp.path().join("cargo");
    let reg_pkg = cargo_home.join("registry/src/index.crates.io-abc/helper-1.0.0");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&records).unwrap();
    fs::create_dir_all(&boot).unwrap();
    fs::create_dir_all(&answers).unwrap();
    write_file(&reg_pkg.join("src/lib.rs"), "");
    write_file(&source.join("app/build.rs"), "fn main() {}\n");
    write_file(&boot.join("launcher-readers"), "");

    let helper_out = target.join("debug/build/helper-1/out");
    let script_out = target.join("debug/build/app-1/out");
    let run_out = target.join("debug/build/app-run/out");
    fs::create_dir_all(&helper_out).unwrap();
    fs::create_dir_all(&script_out).unwrap();
    fs::create_dir_all(&run_out).unwrap();
    write_file(&helper_out.join("libhelper.rlib"), "");
    write_file(&script_out.join("build_script_build"), "");

    let helper_spec = make_action_spec(
        "rustc",
        &source.to_string_lossy(),
        "rustc",
        &[
            "--crate-name",
            "helper",
            "--emit=dep-info,metadata,link",
            "--crate-type",
            "lib",
            "--out-dir",
            &helper_out.to_string_lossy(),
        ],
        &[
            ("CARGO_MANIFEST_DIR", &reg_pkg.to_string_lossy()),
            ("CARGO_PKG_NAME", "helper"),
            ("CLIPPY_ARGS", "ignored"),
        ],
    );
    write_file(
        &records.join("helper-1.json"),
        &format!("{}\n", helper_spec.to_canonical_json()),
    );

    let script_spec = make_action_spec(
        "rustc",
        &source.to_string_lossy(),
        "rustc",
        &[
            "--crate-name",
            "build_script_build",
            "--emit=dep-info,link",
            "--crate-type",
            "bin",
            "--out-dir",
            &script_out.to_string_lossy(),
            "--extern",
            &format!("helper={}/libhelper.rlib", helper_out.display()),
            "app/build.rs",
        ],
        &[
            ("CARGO_MANIFEST_DIR", &source.join("app").to_string_lossy()),
            ("CARGO_PKG_NAME", "app"),
        ],
    );
    write_file(
        &records.join("app-1.json"),
        &format!("{}\n", script_spec.to_canonical_json()),
    );

    let run_spec = make_action_spec(
        "script",
        &source.join("app").to_string_lossy(),
        &script_out.join("build_script_build").to_string_lossy(),
        &[],
        &[
            ("CARGO_MANIFEST_DIR", &source.join("app").to_string_lossy()),
            ("CARGO_PKG_NAME", "app"),
            ("OUT_DIR", &run_out.to_string_lossy()),
        ],
    );
    let run_path = records.join("scripts/app-run.json");
    write_file(&run_path, &format!("{}\n", run_spec.to_canonical_json()));
    write_file(&records.join("scripts/app-run.json.key"), "deadbeef\n");
    write_file(&records.join("cargo.jsonl"), "");

    // Package has both a lib and a bin depending on that lib, sharing app's OUT_DIR;
    // the bin -> lib edge must not make app's build.rs appear to wait on itself.
    let lib_out = target.join("debug/build/app/lib111/out");
    let bin_out = target.join("debug/build/app/bin222/out");
    write_file(&lib_out.join("libapp.rlib"), "rlib");
    write_file(&bin_out.join("tool"), "bin");
    let lib_spec = make_action_spec(
        "rustc",
        &source.to_string_lossy(),
        "rustc",
        &[
            "--crate-name",
            "app",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata,link",
            "--out-dir",
            &lib_out.to_string_lossy(),
            "app/src/lib.rs",
        ],
        &[
            ("CARGO_MANIFEST_DIR", &source.join("app").to_string_lossy()),
            ("CARGO_PKG_NAME", "app"),
            ("OUT_DIR", &run_out.to_string_lossy()),
        ],
    );
    write_file(
        &records.join("app-lib.json"),
        &format!("{}\n", lib_spec.to_canonical_json()),
    );
    let bin_spec = make_action_spec(
        "rustc",
        &source.to_string_lossy(),
        "rustc",
        &[
            "--crate-name",
            "tool",
            "--crate-type",
            "bin",
            "--emit=dep-info,link",
            "--out-dir",
            &bin_out.to_string_lossy(),
            "--extern",
            &format!("app={}/libapp.rlib", lib_out.display()),
            "app/src/bin/tool.rs",
        ],
        &[
            ("CARGO_MANIFEST_DIR", &source.join("app").to_string_lossy()),
            ("CARGO_PKG_NAME", "app"),
            ("OUT_DIR", &run_out.to_string_lossy()),
        ],
    );
    write_file(
        &records.join("tool-bin.json"),
        &format!("{}\n", bin_spec.to_canonical_json()),
    );

    let env_cfg = PlanEnv {
        target: target.clone(),
        source: source.clone(),
        cwd: source.clone(),
        cargo_home,
        sysroot: None,
        boot: boot.clone(),
        answers,
        git_archives: tmp.path().join("git-archives"),
    };

    // External-only wave stops at the workspace boundary and publishes external build-deps.
    plan::run_wave(&records, true, &env_cfg).unwrap();
    let ext_val = json::parse(&fs::read_to_string(records.join("wave.json")).unwrap()).unwrap();
    assert_eq!(ext_val.get("supported").and_then(Value::as_bool), Some(true));
    assert_eq!(ext_val.get("more").and_then(Value::as_bool), Some(true));
    assert_eq!(ext_val.get("scripts").and_then(Value::as_array).unwrap().len(), 0);
    let ext_units = ext_val.get("units").and_then(Value::as_array).unwrap();
    assert_eq!(ext_units.len(), 1);
    assert_eq!(ext_units[0].get("name").and_then(Value::as_str), Some("helper"));
    let ext_reads = ext_val.get("reads").and_then(Value::as_array).unwrap();
    assert_eq!(ext_reads.len(), 1);
    assert_eq!(ext_reads[0].get("name").and_then(Value::as_str), Some("libhelper.rlib"));

    // Unified workspace wave selects the workspace build script directly.
    plan::run_wave(&records, false, &env_cfg).unwrap();
    let wave_val = json::parse(&fs::read_to_string(records.join("wave.json")).unwrap()).unwrap();
    assert_eq!(wave_val.get("supported").and_then(Value::as_bool), Some(true));
    // Workspace build script is selected directly in the wave alongside its external build-dep.
    let scripts = wave_val.get("scripts").and_then(Value::as_array).unwrap();
    assert_eq!(scripts.len(), 1);
    assert_eq!(scripts[0].get("external").and_then(Value::as_bool), Some(false));
    assert_eq!(scripts[0].get("package").and_then(Value::as_str), Some("app"));
    assert_eq!(scripts[0].get("root").and_then(Value::as_str), Some("build.rs"));
    assert_eq!(scripts[0].get("prebuilt").and_then(Value::as_array).unwrap().len(), 0);
    let units = wave_val.get("units").and_then(Value::as_array).unwrap();
    assert_eq!(units.len(), 2);
    // Verify launcher var was stripped from external unit command.
    let helper_u = units
        .iter()
        .find(|u| u.get("name").and_then(Value::as_str) == Some("helper"))
        .unwrap();
    let cmd_str = helper_u.get("command").and_then(Value::as_str).unwrap();
    assert!(!cmd_str.contains("CLIPPY_ARGS"));
}

#[test]
fn test_registry_net_config_and_source_rejection() {
    let lock = r#"
version = 4

[[package]]
name = "num-traits"
version = "0.2.19"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "071dfc062690e90b734c0b2273ce72ad0ffa95f0c74596bc250dcfd960262841"

[[package]]
name = "example-git-crate"
version = "0.9.3"
source = "git+https://github.com/example-org/example-git-crate?rev=a1b2c3d4e5f60718293a4b5c6d7e8f9012345678#a1b2c3d4e5f60718293a4b5c6d7e8f9012345678"
"#;

    // Benign [net] keys (git-fetch-with-cli, retry, offline) alongside normal Cargo config must be accepted.
    let tmp = TempDir::new("reg-net-ok");
    write_file(&tmp.path().join("Cargo.lock"), lock);
    write_file(
        &tmp.path().join(".cargo/config.toml"),
        r#"
[build]
rustflags = ["-C", "symbol-mangling-version=v0"]

[target.'cfg(target_os = "macos")']
rustflags = ["-C", "link-arg=-Wl"]

[env]
RUST_MIN_STACK = "17825792"

[net]
git-fetch-with-cli = true
retry = 3
offline = false
"#,
    );
    let crates = registry::locked_crates_in(tmp.path(), &tmp.path().join("cargo-home"));
    assert_eq!(crates.len(), 1);
    assert_eq!(crates[0].name, "num-traits");

    // Unknown [net] key must be rejected.
    let tmp_bad_net = TempDir::new("reg-net-bad");
    write_file(&tmp_bad_net.path().join("Cargo.lock"), lock);
    write_file(
        &tmp_bad_net.path().join(".cargo/config.toml"),
        "[net]\ngit-fetch-with-cli = true\nunknown-flag = true\n",
    );
    assert!(registry::locked_crates_in(tmp_bad_net.path(), &tmp_bad_net.path().join("cargo")).is_empty());

    // Source replacement, custom registries, http, and include must still be rejected.
    for (label, cfg) in [
        ("source", "[source.crates-io]\nreplace-with = \"vendored\"\n"),
        ("registries", "[registries.internal]\nindex = \"sparse+https://example.com/\"\n"),
        ("registry", "[registry]\ndefault = \"internal\"\n"),
        ("http", "[http]\nproxy = \"http://proxy.local:8080\"\n"),
        ("include", "include = [\"extra.toml\"]\n"),
    ] {
        let dir = TempDir::new(&format!("reg-rej-{label}"));
        write_file(&dir.path().join("Cargo.lock"), lock);
        write_file(&dir.path().join(".cargo/config.toml"), cfg);
        assert!(
            registry::locked_crates_in(dir.path(), &dir.path().join("cargo")).is_empty(),
            "expected {label} config to be rejected"
        );
    }

    // Env var check: benign CARGO_NET_* allowed, unknown CARGO_NET_* and registry/source/http rejected.
    assert!(!registry::env_disallows_crates_io([
        "CARGO_NET_GIT_FETCH_WITH_CLI",
        "CARGO_NET_OFFLINE",
        "CARGO_NET_RETRY",
        "RUST_MIN_STACK",
    ]));
    for bad in [
        "CARGO_NET_UNKNOWN",
        "CARGO_SOURCE_CRATES_IO_REPLACE_WITH",
        "CARGO_REGISTRIES_CORP_INDEX",
        "CARGO_HTTP_PROXY",
    ] {
        assert!(
            registry::env_disallows_crates_io([bad]),
            "expected env var {bad} to be rejected"
        );
    }
}

#[test]
fn test_trace_execve_parity_and_safe_append() {
    // 1. Single-threaded execve: enter -> PTRACE_EVENT_EXEC -> exit -> next syscall enter.
    let mut state = TraceState::default();
    state.insert_initial(100);
    assert!(state.on_syscall_stop(100)); // execve enter
    state.on_exec_event(100, Some(100));
    assert!(!state.on_syscall_stop(100)); // execve exit
    assert!(state.on_syscall_stop(100)); // first syscall after execve is an enter

    // 2. Multi-threaded execve where leader (tgid=200) is in userspace (in_syscall=false)
    //    and non-leader thread (tid=201) calls execve.
    let mut mt = TraceState::default();
    mt.insert_initial(200);
    mt.insert_initial(201);
    assert!(mt.on_syscall_stop(201)); // tid 201 enters execve
    // Linux reassigns tid 201 -> tgid 200 and emits PTRACE_EVENT_EXEC with old_tid=201.
    mt.on_exec_event(200, Some(201));
    assert!(!mt.contains(201), "former non-leader TID must be cleaned up");
    assert!(!mt.on_syscall_stop(200), "next stop on tgid must be execve exit-stop");
    assert!(mt.on_syscall_stop(200), "first post-exec syscall on tgid must be enter-stop");

    // 3. Multi-threaded execve where leader (tgid=300) was blocked in a syscall (in_syscall=true).
    let mut mt2 = TraceState::default();
    mt2.insert_initial(300);
    mt2.insert_initial(301);
    assert!(mt2.on_syscall_stop(300)); // leader blocked in futex (in_syscall[300] = true)
    assert!(mt2.on_syscall_stop(301)); // non-leader enters execve
    mt2.on_exec_event(300, Some(301));
    assert!(!mt2.contains(301));
    assert!(!mt2.on_syscall_stop(300)); // execve exit-stop
    assert!(mt2.on_syscall_stop(300)); // post-exec enter-stop

    // 4. Concurrent append_lines never interleaves partial lines.
    let tmp = TempDir::new("trace-append");
    let out = tmp.path().join("script-reads");
    let threads = 12;
    let per_thread = 40;
    let mut handles = Vec::new();
    for t in 0..threads {
        let p = out.clone();
        handles.push(std::thread::spawn(move || {
            let lines: Vec<String> = (0..per_thread)
                .map(|i| format!("PATH\t/src/crate-{t:02}/subdir/file-{i:03}.rs"))
                .collect();
            trace::append_lines(&p, &lines);
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let body = fs::read_to_string(&out).unwrap();
    let lines: Vec<&str> = body.lines().collect();
    assert_eq!(lines.len(), threads * per_thread);
    for line in &lines {
        assert!(
            line.starts_with("PATH\t/src/crate-") && line.ends_with(".rs") && line.matches("PATH\t").count() == 1,
            "corrupted/interleaved trace line: {line:?}"
        );
    }
}

#[test]
fn test_tar_multibyte_utf8_long_name_and_symlink() {
    let tmp = TempDir::new("tar-utf8");
    // Place a 4-byte UTF-8 character across byte offset 100 of the archive name.
    let prefix = tmp.path().to_string_lossy();
    let base_len = prefix.trim_start_matches('/').len() + 1;
    let pad_len = 98usize.saturating_sub(base_len);
    let long_file_name = format!("{}🦀_tail.txt", "a".repeat(pad_len));
    let long_file = tmp.path().join(&long_file_name);
    write_file(&long_file, "utf8-payload");
    let long_arc = long_file.to_string_lossy();
    let long_arc_trimmed = long_arc.trim_start_matches('/');
    assert!(long_arc_trimmed.len() > 100);
    if base_len <= 98 {
        assert!(!long_arc_trimmed.is_char_boundary(100));
    }

    // Symlink whose target also places a multibyte UTF-8 character across byte offset 100.
    let long_target = format!("{}/🦀_target", "d".repeat(98));
    assert!(!long_target.is_char_boundary(100));
    let link_path = tmp.path().join("sym");
    symlink(&long_target, &link_path).unwrap();

    let archive_path = tmp.path().join("out.tar");
    tar::write_archive(
        &archive_path,
        &[
            long_file.to_string_lossy().into_owned(),
            link_path.to_string_lossy().into_owned(),
        ],
    )
    .unwrap();

    let raw = fs::read(&archive_path).unwrap();
    assert_eq!(raw.len() % 512, 0);
    // Verify GNU LongLink ('L' and 'K') headers carry the full UTF-8 name and link target.
    assert!(record::contains(&raw, long_arc.trim_start_matches('/').as_bytes()));
    assert!(record::contains(&raw, long_target.as_bytes()));
}

#[test]
fn test_toml_multiline_basic_string_utf8() {
    let big_utf8 = "héllo-🦀-日本語\n".repeat(4096);
    let doc = format!(
        "greeting = \"\"\"\nline \"one\" and \"\"two\"\" \\\n   continued \\n {big_utf8}\"\"\"\n"
    );
    let parsed = toml::parse(&doc).unwrap();
    let got = parsed.get("greeting").and_then(TomlValue::as_str).unwrap();
    assert_eq!(got, format!("line \"one\" and \"\"two\"\" continued \n {big_utf8}"));
}

#[test]
fn test_record_contains_empty_needle() {
    assert!(record::contains(b"", b""));
    assert!(record::contains(b"hello", b""));
    assert!(record::contains(b"hello world", b"world"));
    assert!(!record::contains(b"hello", b"world"));
    assert!(!record::contains(b"hi", b"longer"));
}

#[test]
fn test_command_hash_canonical_format() {
    let spec = make_action_spec(
        "rustc",
        "/src",
        "rustc",
        &["--crate-name", "demo", "-C", "opt-level=2"],
        &[("Z_KEY", "last"), ("A_KEY", "first")],
    );
    let expected_payload =
        b"dir\0/src/crates/demo\0out\0/t/debug/deps/out\0argv\0rustc\0--crate-name\0demo\0-C\0opt-level=2\0env\0A_KEY=first\0Z_KEY=last";
    let expected = sha256::hex(expected_payload);
    let actual = plan::command_hash("/src/crates/demo", "/t/debug/deps/out", &spec);
    assert_eq!(actual, expected);
    assert_eq!(actual.len(), 64);

    // Changing dir, out, argv, or env must change the hash.
    assert_ne!(
        actual,
        plan::command_hash("/src/crates/other", "/t/debug/deps/out", &spec)
    );
    assert_ne!(
        actual,
        plan::command_hash("/src/crates/demo", "/t/release/deps/out", &spec)
    );

    // Empty env still terminates cleanly with "\0env\0".
    let empty_env_spec = make_action_spec("rustc", "/src", "rustc", &["--version"], &[]);
    assert_eq!(
        plan::command_hash("/src", "", &empty_env_spec),
        sha256::hex(b"dir\0/src\0out\0\0argv\0rustc\0--version\0env\0")
    );

    // Streaming Sha256 matches one-shot across chunk boundaries.
    let data: Vec<u8> = (0..257u16).map(|i| (i & 0xff) as u8).collect();
    let mut h = Sha256::new();
    for chunk in data.chunks(17) {
        h.update(chunk);
    }
    assert_eq!(h.finish_hex(), sha256::hex(&data));
}

#[test]
fn test_extract_opt_level_all_levels_and_last_wins() {
    let argv = |args: &[&str]| -> Vec<String> {
        let mut v = vec!["rustc".to_string()];
        v.extend(args.iter().map(|s| (*s).to_string()));
        v
    };

    assert_eq!(plan::extract_opt_level(&argv(&["--crate-name", "a"])), "");
    for level in ["0", "1", "2", "3", "s", "z"] {
        assert_eq!(
            plan::extract_opt_level(&argv(&["-C", &format!("opt-level={level}")])),
            level
        );
        assert_eq!(
            plan::extract_opt_level(&argv(&[&format!("-Copt-level={level}")])),
            level
        );
        assert_eq!(
            plan::extract_opt_level(&argv(&[&format!("--codegen=opt-level={level}")])),
            level
        );
    }

    // Last flag wins regardless of spelling.
    assert_eq!(
        plan::extract_opt_level(&argv(&[
            "-C",
            "opt-level=3",
            "-Copt-level=0",
            "-C",
            "debuginfo=2",
        ])),
        "0"
    );
    assert_eq!(
        plan::extract_opt_level(&argv(&["-Copt-level=2", "-C", "opt-level=z"])),
        "z"
    );
}

#[test]
fn test_extract_lto_modes_and_overrides() {
    let argv = |args: &[&str]| -> Vec<String> {
        let mut v = vec!["rustc".to_string()];
        v.extend(args.iter().map(|s| (*s).to_string()));
        v
    };

    assert!(!plan::extract_lto(&argv(&["--crate-name", "a"])));
    assert!(plan::extract_lto(&argv(&["-Clto"])));
    assert!(plan::extract_lto(&argv(&["-C", "lto"])));
    for on in ["fat", "thin", "yes", "true", "y"] {
        assert!(
            plan::extract_lto(&argv(&[&format!("-Clto={on}")])),
            "expected -Clto={on} => true"
        );
        assert!(
            plan::extract_lto(&argv(&["-C", &format!("lto={on}")])),
            "expected -C lto={on} => true"
        );
    }
    for off in ["off", "no", "false", "n"] {
        assert!(
            !plan::extract_lto(&argv(&["-Clto=thin", "-C", &format!("lto={off}")])),
            "expected override lto={off} => false"
        );
        assert!(
            !plan::extract_lto(&argv(&["-Clto", &format!("-Clto={off}")])),
            "expected override -Clto={off} => false"
        );
    }
    // Re-enabling after an off flag wins.
    assert!(plan::extract_lto(&argv(&["-Clto=off", "-C", "lto=thin"])));
}

#[test]
fn test_final_plan_emits_command_hash_opt_level_and_lto() {
    let tmp = TempDir::new("plan-fields");
    let target = tmp.path().join("t");
    let source = tmp.path().join("src");
    let records = tmp.path().join("rec");
    let boot = tmp.path().join("boot");
    let cargo_home = tmp.path().join("cargo");
    let pkg_dir = source.join("app");
    let out_dir = target.join("release/build/app-1/out");
    fs::create_dir_all(&pkg_dir).unwrap();
    fs::create_dir_all(&records).unwrap();
    fs::create_dir_all(&boot).unwrap();
    fs::create_dir_all(&out_dir).unwrap();
    write_file(&boot.join("launcher-readers"), "");
    write_file(&pkg_dir.join("src/lib.rs"), "pub fn f() {}\n");
    write_file(&out_dir.join("libapp.rlib"), "");

    let spec = make_action_spec(
        "rustc",
        &source.to_string_lossy(),
        "rustc",
        &[
            "--crate-name",
            "app",
            "--emit=dep-info,metadata,link",
            "--crate-type",
            "lib",
            "-C",
            "opt-level=3",
            "-Clto=thin",
            "--out-dir",
            &out_dir.to_string_lossy(),
            "app/src/lib.rs",
        ],
        &[
            ("CARGO_MANIFEST_DIR", &pkg_dir.to_string_lossy()),
            ("CARGO_PKG_NAME", "app"),
        ],
    );
    write_file(
        &records.join("app-1.json"),
        &format!("{}\n", spec.to_canonical_json()),
    );
    write_file(&records.join("cargo.jsonl"), "");

    let env_cfg = PlanEnv {
        target,
        source: source.clone(),
        cwd: source,
        cargo_home,
        sysroot: None,
        boot,
        answers: tmp.path().join("answers"),
        git_archives: tmp.path().join("git-archives"),
    };
    let cmds = plan::load_commands(&records).unwrap();
    plan::final_plan(&records, &cmds, &[], &env_cfg).unwrap();

    let plan_val = json::parse(&fs::read_to_string(records.join("plan.json")).unwrap()).unwrap();
    let unit = &plan_val.get("units").and_then(Value::as_array).unwrap()[0];
    assert_eq!(unit.get("optLevel").and_then(Value::as_str), Some("3"));
    assert_eq!(unit.get("lto").and_then(Value::as_bool), Some(true));
    assert_eq!(
        unit.get("commandHash").and_then(Value::as_str),
        Some(
            plan::command_hash(&pkg_dir.to_string_lossy(), &out_dir.to_string_lossy(), &spec)
                .as_str()
        )
    );
}

#[test]
fn test_graph_topo_sort_order_and_cycle_detection() {
    let mut deps = BTreeMap::new();
    deps.insert("c".to_string(), BTreeSet::from(["b".to_string()]));
    deps.insert("b".to_string(), BTreeSet::from(["a".to_string()]));
    deps.insert("a".to_string(), BTreeSet::new());
    assert_eq!(graph::topo_sort(&deps).unwrap(), vec!["a", "b", "c"]);

    let mut cyc = BTreeMap::new();
    cyc.insert("a".to_string(), BTreeSet::from(["b".to_string()]));
    cyc.insert("b".to_string(), BTreeSet::from(["a".to_string()]));
    assert!(graph::topo_sort(&cyc).is_err());
}

#[test]
fn test_locked_git_crate_parsing_and_detachment() {
    let rev = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";
    let lock = format!(
        r#"
version = 4

[[package]]
name = "num-traits"
version = "0.2.19"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "071dfc062690e90b734c0b2273ce72ad0ffa95f0c74596bc250dcfd960262841"

[[package]]
name = "git-core"
version = "0.1.0"
source = "git+https://github.com/example-org/mono.git?branch=main#{rev}"

[[package]]
name = "git-extra"
version = "0.1.0"
source = "git+https://github.com/example-org/mono.git?branch=main#{rev}"

[[package]]
name = "bad-rev"
version = "0.1.0"
source = "git+https://github.com/example-org/bad.git#not-a-sha"
"#
    );

    let tmp = TempDir::new("git-detach");
    let target = tmp.path().join("t");
    let source = tmp.path().join("src");
    let records = tmp.path().join("rec");
    let boot = tmp.path().join("boot");
    let cargo_home = tmp.path().join("cargo");
    let git_archives = tmp.path().join("git-archives");

    write_file(&source.join("Cargo.lock"), &lock);
    let parsed = registry::locked_sources_in(&source, &cargo_home);
    assert_eq!(parsed.crates.len(), 1);
    assert_eq!(parsed.crates[0].name, "num-traits");
    assert_eq!(parsed.git_crates.len(), 2);
    assert_eq!(parsed.git_crates[0].name, "git-core");
    assert_eq!(parsed.git_crates[0].rev, rev);
    assert_eq!(parsed.git_crates[1].name, "git-extra");

    // Multi-crate git checkout under $CARGO_HOME/git/checkouts/<repo>-<hash>/<short_rev>.
    let checkout = cargo_home.join("git/checkouts/mono-0123456789abcdef/a1b2c3d");
    write_file(&checkout.join("crates/core/Cargo.toml"), "[package]\nname = \"git-core\"\n");
    write_file(&checkout.join("crates/core/src/lib.rs"), "pub fn core() -> u32 { 1 }\n");
    write_file(&checkout.join("crates/extra/src/lib.rs"), "pub fn extra() -> u32 { 2 }\n");
    // .git metadata must be excluded so archives stay deterministic across fetches.
    write_file(&checkout.join(".git/index"), "volatile-index-bytes-v1");
    write_file(&checkout.join(".git/HEAD"), "ref: refs/heads/main\n");

    // Unlocked checkout in git/checkouts must be ignored.
    let unlocked = cargo_home.join("git/checkouts/other-abcdef0123456789/deadbee");
    write_file(&unlocked.join("src/lib.rs"), "");

    let env_cfg = PlanEnv {
        target: target.clone(),
        source: source.clone(),
        cwd: source.clone(),
        cargo_home: cargo_home.clone(),
        sysroot: None,
        boot: boot.clone(),
        answers: tmp.path().join("answers"),
        git_archives: git_archives.clone(),
    };
    plan::archive_git_checkouts(&env_cfg).unwrap();
    let idx1 = fs::read_to_string(boot.join("git-archives")).unwrap();
    assert_eq!(idx1.lines().count(), 1);
    let (archived_path, archive_name) = idx1.trim().split_once('\t').unwrap();
    assert_eq!(archived_path, checkout.to_string_lossy());
    assert!(archive_name.starts_with("git-") && archive_name.ends_with(".tar"));
    let tar_bytes = fs::read(git_archives.join(archive_name)).unwrap();
    assert!(!record::contains(&tar_bytes, b"volatile-index-bytes"));

    // Mutating .git/index must produce the exact same archive digest.
    write_file(&checkout.join(".git/index"), "volatile-index-bytes-v2-different");
    plan::archive_git_checkouts(&env_cfg).unwrap();
    let idx2 = fs::read_to_string(boot.join("git-archives")).unwrap();
    assert_eq!(idx1, idx2);

    // Wire a third-party crates.io crate depending on `git-core`, and a workspace app
    // depending on both: both `git-core` and `num-traits` must detach into detached.json.
    let reg_pkg = cargo_home.join("registry/src/index.crates.io-abc/num-traits-0.2.19");
    write_file(&reg_pkg.join("src/lib.rs"), "pub fn n() -> u32 { git_core::core() }\n");
    write_file(&source.join("app/src/lib.rs"), "pub fn app() -> u32 { num_traits::n() }\n");
    write_file(&boot.join("launcher-readers"), "");

    let git_out = target.join("debug/build/git-core-1/out");
    let reg_out = target.join("debug/build/num-traits-1/out");
    let app_out = target.join("debug/build/app-1/out");
    write_file(&git_out.join("libgit_core.rlib"), "rlib");
    write_file(&git_out.join("libgit_core.rmeta"), "rmeta");
    write_file(&reg_out.join("libnum_traits.rlib"), "rlib");
    write_file(&reg_out.join("libnum_traits.rmeta"), "rmeta");
    write_file(&app_out.join("libapp.rlib"), "rlib");

    let git_spec = make_action_spec(
        "rustc",
        &source.to_string_lossy(),
        "rustc",
        &[
            "--crate-name",
            "git_core",
            "--emit=dep-info,metadata,link",
            "--crate-type",
            "lib",
            "--out-dir",
            &git_out.to_string_lossy(),
            &checkout.join("crates/core/src/lib.rs").to_string_lossy(),
        ],
        &[
            ("CARGO_MANIFEST_DIR", &checkout.join("crates/core").to_string_lossy()),
            ("CARGO_PKG_NAME", "git-core"),
        ],
    );
    let reg_spec = make_action_spec(
        "rustc",
        &source.to_string_lossy(),
        "rustc",
        &[
            "--crate-name",
            "num_traits",
            "--emit=dep-info,metadata,link",
            "--crate-type",
            "lib",
            "--out-dir",
            &reg_out.to_string_lossy(),
            "--extern",
            &format!("git_core={}/libgit_core.rmeta", git_out.display()),
            &reg_pkg.join("src/lib.rs").to_string_lossy(),
        ],
        &[
            ("CARGO_MANIFEST_DIR", &reg_pkg.to_string_lossy()),
            ("CARGO_PKG_NAME", "num-traits"),
        ],
    );
    let app_spec = make_action_spec(
        "rustc",
        &source.to_string_lossy(),
        "rustc",
        &[
            "--crate-name",
            "app",
            "--emit=dep-info,metadata,link",
            "--crate-type",
            "lib",
            "--out-dir",
            &app_out.to_string_lossy(),
            "--extern",
            &format!("num_traits={}/libnum_traits.rmeta", reg_out.display()),
            "app/src/lib.rs",
        ],
        &[
            ("CARGO_MANIFEST_DIR", &source.join("app").to_string_lossy()),
            ("CARGO_PKG_NAME", "app"),
        ],
    );
    write_file(&records.join("git-core-1.json"), &format!("{}\n", git_spec.to_canonical_json()));
    write_file(&records.join("num-traits-1.json"), &format!("{}\n", reg_spec.to_canonical_json()));
    write_file(&records.join("app-1.json"), &format!("{}\n", app_spec.to_canonical_json()));
    write_file(&records.join("cargo.jsonl"), "");

    let cmds = plan::load_commands(&records).unwrap();
    plan::final_plan(&records, &cmds, &[], &env_cfg).unwrap();

    let plan_val = json::parse(&fs::read_to_string(records.join("plan.json")).unwrap()).unwrap();
    let units = plan_val.get("units").and_then(Value::as_array).unwrap();
    let git_unit = units
        .iter()
        .find(|u| u.get("package").and_then(Value::as_str) == Some("git-core"))
        .unwrap();
    assert_eq!(git_unit.get("view").and_then(Value::as_str), Some(""));
    assert_eq!(git_unit.get("detached").and_then(Value::as_bool), Some(true));
    assert_eq!(
        git_unit.get("prebuilt").and_then(Value::as_array).unwrap().len(),
        1
    );

    let det_val = json::parse(&fs::read_to_string(records.join("detached.json")).unwrap()).unwrap();
    let det_units = det_val.get("units").and_then(Value::as_array).unwrap();
    let det_pkgs: BTreeSet<&str> = det_units
        .iter()
        .filter_map(|u| u.get("package").and_then(Value::as_str))
        .collect();
    assert_eq!(det_pkgs, BTreeSet::from(["git-core", "num-traits"]));
    let det_pre = det_val.get("prebuilt").and_then(Value::as_array).unwrap();
    assert_eq!(det_pre.len(), 1);
    assert_eq!(det_pre[0].get("archive").and_then(Value::as_str), Some(archive_name));
    assert_eq!(
        det_pre[0].get("path").and_then(Value::as_str),
        Some(checkout.to_string_lossy().as_ref())
    );
}

#[test]
fn test_script_reads_includes_external_build_dependency_sources() {
    let tmp = TempDir::new("build-dep-sources");
    let target = tmp.path().join("t");
    let source = tmp.path().join("src");
    let records = tmp.path().join("rec");
    let boot = tmp.path().join("boot");
    let answers = tmp.path().join("answers");
    let cargo_home = tmp.path().join("cargo");
    let reg = cargo_home.join("registry/src/index.crates.io-abc");
    let foo_sys_pkg = reg.join("foo-sys-1.0.0");
    let c_src_pkg = reg.join("c-src-1.0.0");
    let c_headers_pkg = reg.join("c-headers-0.2.0");
    let gen_dep_pkg = reg.join("gen-dep-1.0.0");
    let git_pkg = cargo_home.join("git/checkouts/extra-src-abc/0123456");

    fs::create_dir_all(&records).unwrap();
    fs::create_dir_all(&boot).unwrap();
    fs::create_dir_all(&answers).unwrap();
    write_file(&boot.join("launcher-readers"), "");
    write_file(&foo_sys_pkg.join("build.rs"), "fn main() {}\n");
    write_file(&c_src_pkg.join("src/lib.rs"), "");
    write_file(&c_src_pkg.join("native/c_src.c"), "int x = 1;\n");
    write_file(&c_headers_pkg.join("src/lib.rs"), "");
    write_file(&c_headers_pkg.join("include/h.h"), "#define H 1\n");
    write_file(&gen_dep_pkg.join("src/lib.rs"), "");
    write_file(&git_pkg.join("src/lib.rs"), "");
    write_file(&git_pkg.join("extra.c"), "int y = 2;\n");

    let lock = r#"
version = 4

[[package]]
name = "foo-sys"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "1111111111111111111111111111111111111111111111111111111111111111"

[[package]]
name = "c-src"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "2222222222222222222222222222222222222222222222222222222222222222"

[[package]]
name = "c-headers"
version = "0.2.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "3333333333333333333333333333333333333333333333333333333333333333"

[[package]]
name = "gen-dep"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "4444444444444444444444444444444444444444444444444444444444444444"
"#;
    write_file(&source.join("Cargo.lock"), lock);

    let c_headers_out = target.join("debug/build/c-headers-1/out");
    let c_src_out = target.join("debug/build/c-src-1/out");
    let gen_dep_script_out = target.join("debug/build/gen-dep-script/out");
    let gen_dep_run_out = target.join("debug/build/gen-dep-run/out");
    let gen_dep_out = target.join("debug/build/gen-dep-1/out");
    let git_out = target.join("debug/build/extra-src-1/out");
    let foo_script_out = target.join("debug/build/foo-sys-script/out");
    let foo_run_out = target.join("debug/build/foo-sys-run/out");

    for (dir, file) in [
        (&c_headers_out, "libc_headers.rlib"),
        (&c_src_out, "libc_src.rlib"),
        (&gen_dep_script_out, "build_script_build"),
        (&gen_dep_out, "libgen_dep.rlib"),
        (&git_out, "libextra_src.rlib"),
        (&foo_script_out, "build_script_build"),
    ] {
        write_file(&dir.join(file), "");
    }
    fs::create_dir_all(&gen_dep_run_out).unwrap();
    fs::create_dir_all(&foo_run_out).unwrap();

    let write_cmd = |name: &str, spec: ActionSpec| {
        write_file(
            &records.join(name),
            &format!("{}\n", spec.to_canonical_json()),
        );
    };

    write_cmd(
        "c-headers.json",
        make_action_spec(
            "rustc",
            &source.to_string_lossy(),
            "rustc",
            &[
                "--crate-name",
                "c_headers",
                "--emit=dep-info,metadata,link",
                "--crate-type",
                "lib",
                "--out-dir",
                &c_headers_out.to_string_lossy(),
            ],
            &[
                ("CARGO_MANIFEST_DIR", &c_headers_pkg.to_string_lossy()),
                ("CARGO_PKG_NAME", "c-headers"),
            ],
        ),
    );
    write_cmd(
        "c-src.json",
        make_action_spec(
            "rustc",
            &source.to_string_lossy(),
            "rustc",
            &[
                "--crate-name",
                "c_src",
                "--emit=dep-info,metadata,link",
                "--crate-type",
                "lib",
                "--out-dir",
                &c_src_out.to_string_lossy(),
                "--extern",
                &format!("c_headers={}/libc_headers.rlib", c_headers_out.display()),
            ],
            &[
                ("CARGO_MANIFEST_DIR", &c_src_pkg.to_string_lossy()),
                ("CARGO_PKG_NAME", "c-src"),
            ],
        ),
    );
    write_cmd(
        "gen-dep-script.json",
        make_action_spec(
            "rustc",
            &source.to_string_lossy(),
            "rustc",
            &[
                "--crate-name",
                "build_script_build",
                "--emit=dep-info,link",
                "--crate-type",
                "bin",
                "--out-dir",
                &gen_dep_script_out.to_string_lossy(),
            ],
            &[
                ("CARGO_MANIFEST_DIR", &gen_dep_pkg.to_string_lossy()),
                ("CARGO_PKG_NAME", "gen-dep"),
            ],
        ),
    );
    let gen_run_spec = make_action_spec(
        "script",
        &gen_dep_pkg.to_string_lossy(),
        &gen_dep_script_out
            .join("build_script_build")
            .to_string_lossy(),
        &[],
        &[
            ("CARGO_MANIFEST_DIR", &gen_dep_pkg.to_string_lossy()),
            ("CARGO_PKG_NAME", "gen-dep"),
            ("OUT_DIR", &gen_dep_run_out.to_string_lossy()),
        ],
    );
    write_file(
        &records.join("scripts/gen-dep-run.json"),
        &format!("{}\n", gen_run_spec.to_canonical_json()),
    );
    write_file(&records.join("scripts/gen-dep-run.json.key"), "genkey123\n");
    // Mark gen-dep's build script as already answered so its OUT_DIR is in prebuilt.
    write_file(&answers.join("genkey123"), "");

    write_cmd(
        "gen-dep.json",
        make_action_spec(
            "rustc",
            &source.to_string_lossy(),
            "rustc",
            &[
                "--crate-name",
                "gen_dep",
                "--emit=dep-info,metadata,link",
                "--crate-type",
                "lib",
                "--out-dir",
                &gen_dep_out.to_string_lossy(),
            ],
            &[
                ("CARGO_MANIFEST_DIR", &gen_dep_pkg.to_string_lossy()),
                ("CARGO_PKG_NAME", "gen-dep"),
                ("OUT_DIR", &gen_dep_run_out.to_string_lossy()),
            ],
        ),
    );
    write_cmd(
        "extra-src.json",
        make_action_spec(
            "rustc",
            &source.to_string_lossy(),
            "rustc",
            &[
                "--crate-name",
                "extra_src",
                "--emit=dep-info,metadata,link",
                "--crate-type",
                "lib",
                "--out-dir",
                &git_out.to_string_lossy(),
            ],
            &[
                ("CARGO_MANIFEST_DIR", &git_pkg.to_string_lossy()),
                ("CARGO_PKG_NAME", "extra-src"),
            ],
        ),
    );
    write_cmd(
        "foo-sys-script.json",
        make_action_spec(
            "rustc",
            &source.to_string_lossy(),
            "rustc",
            &[
                "--crate-name",
                "build_script_build",
                "--emit=dep-info,link",
                "--crate-type",
                "bin",
                "--out-dir",
                &foo_script_out.to_string_lossy(),
                "--extern",
                &format!("c_src={}/libc_src.rlib", c_src_out.display()),
                "--extern",
                &format!("gen_dep={}/libgen_dep.rlib", gen_dep_out.display()),
                "--extern",
                &format!("extra_src={}/libextra_src.rlib", git_out.display()),
            ],
            &[
                ("CARGO_MANIFEST_DIR", &foo_sys_pkg.to_string_lossy()),
                ("CARGO_PKG_NAME", "foo-sys"),
            ],
        ),
    );
    let foo_run_spec = make_action_spec(
        "script",
        &foo_sys_pkg.to_string_lossy(),
        &foo_script_out.join("build_script_build").to_string_lossy(),
        &[],
        &[
            ("CARGO_MANIFEST_DIR", &foo_sys_pkg.to_string_lossy()),
            ("CARGO_PKG_NAME", "foo-sys"),
            ("OUT_DIR", &foo_run_out.to_string_lossy()),
        ],
    );
    write_file(
        &records.join("scripts/foo-sys-run.json"),
        &format!("{}\n", foo_run_spec.to_canonical_json()),
    );
    write_file(&records.join("scripts/foo-sys-run.json.key"), "fookey456\n");
    write_file(&records.join("cargo.jsonl"), "");

    let env_cfg = PlanEnv {
        target,
        source: source.clone(),
        cwd: source,
        cargo_home,
        sysroot: None,
        boot,
        answers,
        git_archives: tmp.path().join("git-archives"),
    };

    plan::run_wave(&records, true, &env_cfg).unwrap();
    let wave_val = json::parse(&fs::read_to_string(records.join("wave.json")).unwrap()).unwrap();
    assert_eq!(wave_val.get("supported").and_then(Value::as_bool), Some(true));

    let scripts = wave_val.get("scripts").and_then(Value::as_array).unwrap();
    assert_eq!(scripts.len(), 1);
    let script = &scripts[0];
    assert_eq!(script.get("external").and_then(Value::as_bool), Some(true));

    let sources: BTreeSet<&str> = script
        .get("sources")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let expected_sources: BTreeSet<String> = [
        foo_sys_pkg.to_string_lossy().into_owned(),
        c_src_pkg.to_string_lossy().into_owned(),
        c_headers_pkg.to_string_lossy().into_owned(),
        gen_dep_pkg.to_string_lossy().into_owned(),
    ]
    .into_iter()
    .collect();
    assert_eq!(
        sources.into_iter().map(str::to_string).collect::<BTreeSet<_>>(),
        expected_sources
    );

    let script_prebuilt: Vec<&str> = script
        .get("prebuilt")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(script_prebuilt, vec![gen_dep_run_out.to_string_lossy().as_ref()]);

    let wave_prebuilt = wave_val.get("prebuilt").and_then(Value::as_array).unwrap();
    assert!(wave_prebuilt.iter().any(|p| {
        p.get("path").and_then(Value::as_str) == Some(gen_dep_run_out.to_string_lossy().as_ref())
            && p.get("archive").and_then(Value::as_str) == Some("genkey123.tar")
    }));

    let view_path = script.get("view").and_then(Value::as_str).unwrap();
    assert!(!view_path.is_empty(), "unpinned git build-dep must be archived into script.view");
    let tar_bytes = fs::read(view_path).unwrap();
    assert!(record::contains(
        &tar_bytes,
        git_pkg.join("extra.c").to_string_lossy().trim_start_matches('/').as_bytes()
    ));

    let crates = wave_val.get("crates").and_then(Value::as_array).unwrap();
    let crate_names: BTreeSet<&str> = crates
        .iter()
        .filter_map(|c| c.get("name").and_then(Value::as_str))
        .collect();
    assert_eq!(
        crate_names,
        BTreeSet::from(["c-headers", "c-src", "foo-sys", "gen-dep"])
    );
}

#[test]
fn test_workspace_script_mounts_only_external_build_dependency_sources() {
    let tmp = TempDir::new("ws-build-dep-sources");
    let target = tmp.path().join("t");
    let source = tmp.path().join("src");
    let records = tmp.path().join("rec");
    let boot = tmp.path().join("boot");
    let answers = tmp.path().join("answers");
    let cargo_home = tmp.path().join("cargo");
    let c_src_pkg = cargo_home.join("registry/src/index.crates.io-abc/c-src-1.0.0");
    let ws_helper_pkg = source.join("ws-helper");
    let app_pkg = source.join("app");

    fs::create_dir_all(&records).unwrap();
    fs::create_dir_all(&boot).unwrap();
    fs::create_dir_all(&answers).unwrap();
    write_file(&boot.join("launcher-readers"), "");
    write_file(&c_src_pkg.join("src/lib.rs"), "");
    write_file(&ws_helper_pkg.join("src/lib.rs"), "");
    write_file(&app_pkg.join("build.rs"), "fn main() {}\n");

    let lock = r#"
version = 4

[[package]]
name = "c-src"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "2222222222222222222222222222222222222222222222222222222222222222"
"#;
    write_file(&source.join("Cargo.lock"), lock);

    let c_src_out = target.join("debug/build/c-src-1/out");
    let ws_helper_out = target.join("debug/build/ws-helper-1/out");
    let app_script_out = target.join("debug/build/app-script/out");
    let app_run_out = target.join("debug/build/app-run/out");
    write_file(&c_src_out.join("libc_src.rlib"), "");
    write_file(&ws_helper_out.join("libws_helper.rlib"), "");
    write_file(&app_script_out.join("build_script_build"), "");
    fs::create_dir_all(&app_run_out).unwrap();

    for (name, spec) in [
        (
            "c-src.json",
            make_action_spec(
                "rustc",
                &source.to_string_lossy(),
                "rustc",
                &[
                    "--crate-name",
                    "c_src",
                    "--emit=dep-info,metadata,link",
                    "--crate-type",
                    "lib",
                    "--out-dir",
                    &c_src_out.to_string_lossy(),
                ],
                &[
                    ("CARGO_MANIFEST_DIR", &c_src_pkg.to_string_lossy()),
                    ("CARGO_PKG_NAME", "c-src"),
                ],
            ),
        ),
        (
            "ws-helper.json",
            make_action_spec(
                "rustc",
                &source.to_string_lossy(),
                "rustc",
                &[
                    "--crate-name",
                    "ws_helper",
                    "--emit=dep-info,metadata,link",
                    "--crate-type",
                    "lib",
                    "--out-dir",
                    &ws_helper_out.to_string_lossy(),
                    "ws-helper/src/lib.rs",
                ],
                &[
                    ("CARGO_MANIFEST_DIR", &ws_helper_pkg.to_string_lossy()),
                    ("CARGO_PKG_NAME", "ws-helper"),
                ],
            ),
        ),
        (
            "app-script.json",
            make_action_spec(
                "rustc",
                &source.to_string_lossy(),
                "rustc",
                &[
                    "--crate-name",
                    "build_script_build",
                    "--emit=dep-info,link",
                    "--crate-type",
                    "bin",
                    "--out-dir",
                    &app_script_out.to_string_lossy(),
                    "--extern",
                    &format!("c_src={}/libc_src.rlib", c_src_out.display()),
                    "--extern",
                    &format!("ws_helper={}/libws_helper.rlib", ws_helper_out.display()),
                    "app/build.rs",
                ],
                &[
                    ("CARGO_MANIFEST_DIR", &app_pkg.to_string_lossy()),
                    ("CARGO_PKG_NAME", "app"),
                ],
            ),
        ),
    ] {
        write_file(&records.join(name), &format!("{}\n", spec.to_canonical_json()));
    }
    let app_run_spec = make_action_spec(
        "script",
        &app_pkg.to_string_lossy(),
        &app_script_out.join("build_script_build").to_string_lossy(),
        &[],
        &[
            ("CARGO_MANIFEST_DIR", &app_pkg.to_string_lossy()),
            ("CARGO_PKG_NAME", "app"),
            ("OUT_DIR", &app_run_out.to_string_lossy()),
        ],
    );
    write_file(
        &records.join("scripts/app-run.json"),
        &format!("{}\n", app_run_spec.to_canonical_json()),
    );
    write_file(&records.join("scripts/app-run.json.key"), "appkey789\n");
    write_file(&records.join("cargo.jsonl"), "");

    let env_cfg = PlanEnv {
        target,
        source: source.clone(),
        cwd: source,
        cargo_home,
        sysroot: None,
        boot,
        answers,
        git_archives: tmp.path().join("git-archives"),
    };

    plan::run_wave(&records, false, &env_cfg).unwrap();
    let wave_val = json::parse(&fs::read_to_string(records.join("wave.json")).unwrap()).unwrap();
    let scripts = wave_val.get("scripts").and_then(Value::as_array).unwrap();
    assert_eq!(scripts.len(), 1);
    let script = &scripts[0];
    assert_eq!(script.get("external").and_then(Value::as_bool), Some(false));
    let sources: Vec<&str> = script
        .get("sources")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(sources, vec![c_src_pkg.to_string_lossy().as_ref()]);
    assert_eq!(script.get("view").and_then(Value::as_str), Some(""));
    let crates = wave_val.get("crates").and_then(Value::as_array).unwrap();
    assert_eq!(crates.len(), 1);
    assert_eq!(crates[0].get("name").and_then(Value::as_str), Some("c-src"));
}

#[test]
fn test_record_filter_env_preserves_and_normalizes_rustdoc_for_scripts() {
    let vars = [
        ("RUSTDOC", "/tmp/record-rustdoc"),
        ("RUSTC", "rustc"),
        ("RUSTC_WRAPPER", "/tmp/record"),
        ("CARGO_PKG_NAME", "demo"),
        ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1"),
    ]
    .into_iter()
    .map(|(k, v)| (std::ffi::OsString::from(k), std::ffi::OsString::from(v)))
    .collect::<Vec<_>>();

    let script_env = record::filter_env(vars.clone(), "script", &[]);
    assert_eq!(script_env.get("RUSTDOC").map(String::as_str), Some("rustdoc"));
    assert_eq!(script_env.get("RUSTC").map(String::as_str), Some("rustc"));
    assert!(!script_env.contains_key("RUSTC_WRAPPER"));
    assert!(!script_env.contains_key("OTEL_EXPORTER_OTLP_ENDPOINT"));

    let toolchain_vars = [(
        std::ffi::OsString::from("RUSTDOC"),
        std::ffi::OsString::from("/usr/local/rustup/toolchains/1.100.1/bin/rustdoc"),
    )];
    let toolchain_env = record::filter_env(toolchain_vars, "script", &[]);
    assert_eq!(
        toolchain_env.get("RUSTDOC").map(String::as_str),
        Some("rustdoc")
    );

    let custom_vars = [(
        std::ffi::OsString::from("RUSTDOC"),
        std::ffi::OsString::from("/opt/custom/my-rustdoc"),
    )];
    let custom_env = record::filter_env(custom_vars, "script", &[]);
    assert_eq!(
        custom_env.get("RUSTDOC").map(String::as_str),
        Some("/opt/custom/my-rustdoc")
    );

    let rustc_env = record::filter_env(vars, "rustc", &[]);
    assert!(!rustc_env.contains_key("RUSTDOC"));
}

#[test]
fn record_uses_target_library_names_for_a_mixed_wasm_crate() {
    let dir = TempDir::new("wasm-libraries");
    let args = [
        "--crate-name",
        "example",
        "--target",
        "wasm32-unknown-unknown",
        "--crate-type",
        "cdylib",
        "--crate-type",
        "rlib",
        "-C",
        "extra-filename=-1234",
        "--emit=dep-info,metadata,link",
        "-",
    ]
    .map(std::ffi::OsString::from);
    record::emit_placeholders("rustc".as_ref(), dir.path(), "example".as_ref(), &args).unwrap();
    for name in [
        "example-1234.wasm",
        "libexample-1234.rlib",
        "libexample-1234.rmeta",
        "example-1234.d",
    ] {
        assert!(
            dir.path().join(name).is_file(),
            "missing placeholder {name}"
        );
    }
    assert!(!dir.path().join("libexample-1234.so").exists());
}

#[test]
fn record_preserves_target_suffix_when_cargo_renames_a_binary() {
    let dir = TempDir::new("wasm-bin");
    let out = dir.path().join("build/example-cli/1234/out");
    let args = [
        "--crate-name",
        "example_cli",
        "--target=wasm32-unknown-unknown",
        "--crate-type",
        "bin",
        "--emit=dep-info,link",
        "-",
    ];
    let spec = make_action_spec(
        "rustc",
        "/src",
        "rustc",
        &args,
        &[("CARGO_BIN_NAME", "example-cli")],
    );
    let cmd = CommandRecord::from_parts("command.json".into(), spec, String::new());
    let args = args.map(std::ffi::OsString::from);
    record::emit_placeholders("rustc".as_ref(), &out, "example_cli".as_ref(), &args).unwrap();
    assert!(out.join("example_cli.wasm").is_file());

    let published = dir.path().join("example-cli.wasm");
    write_file(&published, "");
    let finals = plan::collect_published_finals(
        &cmd,
        out.to_str().unwrap(),
        &BTreeSet::from(["example_cli.wasm".into()]),
        &mut BTreeMap::new(),
    );
    assert_eq!(finals.len(), 1);
    assert_eq!(finals[0].name, "example_cli.wasm");
    assert_eq!(finals[0].path, published.to_string_lossy());
}

#[test]
fn test_record_filter_env_strips_internal_cargo_target_dir_from_tests_only() {
    let vars = [
        ("CARGO_TARGET_DIR", "/t"),
        ("CARGO_PKG_NAME", "demo"),
        ("CUSTOM_VAR", "ok"),
    ]
    .into_iter()
    .map(|(k, v)| (std::ffi::OsString::from(k), std::ffi::OsString::from(v)))
    .collect::<Vec<_>>();

    // Test binaries ("run") and doctests ("rustdoc") must not inherit internal /t.
    for kind in ["run", "rustdoc"] {
        let filtered = record::filter_env(vars.clone(), kind, &[]);
        assert!(
            !filtered.contains_key("CARGO_TARGET_DIR"),
            "{kind} must strip internal CARGO_TARGET_DIR=/t"
        );
        assert_eq!(filtered.get("CUSTOM_VAR").map(String::as_str), Some("ok"));
    }

    // Explicit non-internal CARGO_TARGET_DIR (e.g. project config) is preserved.
    let custom_vars = [(
        std::ffi::OsString::from("CARGO_TARGET_DIR"),
        std::ffi::OsString::from("/custom/target"),
    )];
    for kind in ["run", "rustdoc"] {
        let filtered = record::filter_env(custom_vars.clone(), kind, &[]);
        assert_eq!(
            filtered.get("CARGO_TARGET_DIR").map(String::as_str),
            Some("/custom/target")
        );
    }

    // Compiler and build-script specs keep CARGO_TARGET_DIR as recorded.
    for kind in ["rustc", "script"] {
        let filtered = record::filter_env(vars.clone(), kind, &[]);
        assert_eq!(filtered.get("CARGO_TARGET_DIR").map(String::as_str), Some("/t"));
    }
}

#[test]
fn test_stub_into_stubs_explicit_manifest_target_paths() {
    let tmp = TempDir::new("stub-targets");
    let src = tmp.path().join("src");
    let names = tmp.path().join("stub-names");
    write_file(
        &src.join("Cargo.toml"),
        r#"
[workspace]
members = ["a", "b"]

[package]
name = "root-pkg"
version = "0.1.0"

[[bin]]
name = "rg"
path = "crates/core/main.rs"
"#,
    );
    write_file(
        &src.join("a/Cargo.toml"),
        r#"
[package]
name = "a"
version = "0.1.0"
build = "tooling/generate.rs"

[lib]
path = "src/a.rs"

[[test]]
name = "custom_it"
path = "it/runner.rs"

[[example]]
name = "ex"
path = "ex/demo.rs"

[[bench]]
name = "perf"
path = "b/perf.rs"
"#,
    );
    write_file(
        &src.join("b/Cargo.toml"),
        "[package]\nname = \"b\"\nbuild = false\n[lib]\npath = \"../../escape.rs\"\n",
    );
    write_file(&names, "a/README.md\nb/src/lib.rs\n");

    crate::stub_into(&src, &names).unwrap();

    for expected in [
        "crates/core/main.rs",
        "a/tooling/generate.rs",
        "a/src/a.rs",
        "a/it/runner.rs",
        "a/ex/demo.rs",
        "a/b/perf.rs",
        "b/src/lib.rs",
    ] {
        assert!(src.join(expected).is_file(), "expected stub at {expected}");
    }
    assert!(src.join("a/README.md").is_file());
    assert!(!tmp.path().join("escape.rs").exists(), "must not stub outside src_root");
}

#[test]
fn test_record_contains_edge_cases() {
    assert!(record::contains(b"", b""));
    assert!(record::contains(b"abc", b""));
    assert!(!record::contains(b"", b"a"));
    assert!(!record::contains(b"ab", b"abc"));
    assert!(record::contains(b"a", b"a"));
    assert!(!record::contains(b"a", b"b"));
    assert!(record::contains(b"abcdef", b"abc"));
    assert!(record::contains(b"abcdef", b"def"));
    assert!(record::contains(b"abcdef", b"cde"));
    assert!(record::contains(b"abcdef", b"abcdef"));
    assert!(!record::contains(b"abcdef", b"abcdeg"));
    assert!(record::contains(b"aaab", b"aab"));
    assert!(record::contains(b"ababac", b"abac"));
    assert!(!record::contains(b"aaaac", b"aaab"));
}

#[test]
fn test_contains_launcher_env() {
    for needle in [
        b"CLIPPY_ARGS".as_slice(),
        b"RUSTC_WORKSPACE_WRAPPER".as_slice(),
        b"RUSTUP_TOOLCHAIN_SOURCE".as_slice(),
        b"RUST_RECURSION_COUNT".as_slice(),
    ] {
        assert!(plan::contains_launcher_env(needle));
        let mut padded = b"prefix ".to_vec();
        padded.extend_from_slice(needle);
        padded.extend_from_slice(b" suffix");
        assert!(plan::contains_launcher_env(&padded));
    }
    assert!(plan::contains_launcher_env(b"RUSTRUST_RECURSION_COUNT"));
    assert!(plan::contains_launcher_env(b"RRUSTC_WORKSPACE_WRAPPER"));
    assert!(!plan::contains_launcher_env(b""));
    assert!(!plan::contains_launcher_env(b"RUSTC RUSTUP RUST_BACKTRACE CLIPPY_ARG"));
    assert!(!plan::contains_launcher_env(b"RUSTC_WORKSPACE_WRAPPE"));
}

#[test]
fn test_helper_binaries_skip_unbuilt_required_features_and_fail_closed_on_unowned() {
    let setup = |label: &str, build_gated: bool, extra_env: &[(&str, &str)]| {
        let tmp = TempDir::new(label);
        let target = tmp.path().join("t");
        let source = tmp.path().join("src");
        let records = tmp.path().join("rec");
        let boot = tmp.path().join("boot");
        let cargo_home = tmp.path().join("cargo");
        let pkg_dir = source.join("app");
        fs::create_dir_all(&pkg_dir).unwrap();
        fs::create_dir_all(&records).unwrap();
        fs::create_dir_all(&boot).unwrap();
        write_file(&boot.join("launcher-readers"), "");
        write_file(&pkg_dir.join("src/bin/always.rs"), "fn main() {}\n");
        write_file(&pkg_dir.join("src/bin/gated.rs"), "fn main() {}\n");
        write_file(&pkg_dir.join("tests/it.rs"), "#[test] fn t() {}\n");

        let always_out = target.join("debug/build/app/aaa111/out");
        let always_pub = target.join("debug/always-bin");
        write_file(&always_out.join("always_bin"), "stub");
        write_file(&always_pub, "stub");
        let always_spec = make_action_spec(
            "rustc",
            &source.to_string_lossy(),
            "rustc",
            &[
                "--crate-name",
                "always_bin",
                "--crate-type",
                "bin",
                "--emit=dep-info,link",
                "--out-dir",
                &always_out.to_string_lossy(),
                "app/src/bin/always.rs",
            ],
            &[
                ("CARGO_BIN_NAME", "always-bin"),
                ("CARGO_MANIFEST_DIR", &pkg_dir.to_string_lossy()),
                ("CARGO_PKG_NAME", "app"),
            ],
        );
        write_file(
            &records.join("always_bin-aaa111.json"),
            &format!("{}\n", always_spec.to_canonical_json()),
        );

        let gated_out = target.join("debug/build/app/bbb222/out");
        let gated_pub = target.join("debug/gated-bin");
        if build_gated {
            write_file(&gated_out.join("gated_bin"), "stub");
            write_file(&gated_pub, "stub");
            let gated_spec = make_action_spec(
                "rustc",
                &source.to_string_lossy(),
                "rustc",
                &[
                    "--crate-name",
                    "gated_bin",
                    "--crate-type",
                    "bin",
                    "--emit=dep-info,link",
                    "--out-dir",
                    &gated_out.to_string_lossy(),
                    "app/src/bin/gated.rs",
                ],
                &[
                    ("CARGO_BIN_NAME", "gated-bin"),
                    ("CARGO_MANIFEST_DIR", &pkg_dir.to_string_lossy()),
                    ("CARGO_PKG_NAME", "app"),
                ],
            );
            write_file(
                &records.join("gated_bin-bbb222.json"),
                &format!("{}\n", gated_spec.to_canonical_json()),
            );
        }

        let test_out = target.join("debug/build/app/ccc333/out");
        let test_exe = test_out.join("it-ccc333");
        write_file(&test_exe, "stub");
        let mut test_env = vec![
            ("CARGO_BIN_EXE_always-bin".to_string(), always_pub.to_string_lossy().into_owned()),
            ("CARGO_BIN_EXE_gated-bin".to_string(), gated_pub.to_string_lossy().into_owned()),
            ("CARGO_MANIFEST_DIR".to_string(), pkg_dir.to_string_lossy().into_owned()),
            ("CARGO_PKG_NAME".to_string(), "app".to_string()),
        ];
        for (k, v) in extra_env {
            test_env.push(((*k).to_string(), (*v).to_string()));
        }
        let test_env_refs: Vec<(&str, &str)> = test_env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let test_spec = make_action_spec(
            "rustc",
            &source.to_string_lossy(),
            "rustc",
            &[
                "--crate-name",
                "it",
                "--emit=dep-info,link",
                "--test",
                "--out-dir",
                &test_out.to_string_lossy(),
                "app/tests/it.rs",
            ],
            &test_env_refs,
        );
        write_file(
            &records.join("it-ccc333.json"),
            &format!("{}\n", test_spec.to_canonical_json()),
        );
        let run_spec = make_action_spec(
            "run",
            &pkg_dir.to_string_lossy(),
            &test_exe.to_string_lossy(),
            &[],
            &test_env_refs,
        );
        write_file(
            &records.join("run-it-ccc333.json"),
            &format!("{}\n", run_spec.to_canonical_json()),
        );

        let mut msgs = vec![json::parse(&format!(
            r#"{{"reason":"compiler-artifact","target":{{"kind":["test"]}},"profile":{{"test":true}},"executable":"{}","filenames":["{}"]}}"#,
            test_exe.display(),
            test_exe.display(),
        ))
        .unwrap()];
        msgs.push(
            json::parse(&format!(
                r#"{{"reason":"compiler-artifact","target":{{"kind":["bin"]}},"profile":{{"test":false}},"executable":"{}","filenames":["{}"]}}"#,
                always_pub.display(),
                always_pub.display(),
            ))
            .unwrap(),
        );
        if build_gated {
            msgs.push(
                json::parse(&format!(
                    r#"{{"reason":"compiler-artifact","target":{{"kind":["bin"]}},"profile":{{"test":false}},"executable":"{}","filenames":["{}"]}}"#,
                    gated_pub.display(),
                    gated_pub.display(),
                ))
                .unwrap(),
            );
        }

        let env_cfg = PlanEnv {
            target: target.clone(),
            source: source.clone(),
            cwd: source,
            cargo_home,
            sysroot: None,
            boot,
            answers: tmp.path().join("answers"),
            git_archives: tmp.path().join("git-archives"),
        };
        (tmp, target, records, env_cfg, msgs, always_out, always_pub, gated_out, gated_pub)
    };

    // 1. Disabled required-features [[bin]] is absent from disk and artifacts: planning succeeds
    //    and attaches only the built helper binary.
    {
        let (_tmp, _target, records, env_cfg, msgs, always_out, always_pub, _gated_out, _gated_pub) =
            setup("helper-bin-disabled", false, &[]);
        let cmds = plan::load_commands(&records).unwrap();
        plan::final_plan(&records, &cmds, &msgs, &env_cfg).unwrap();

        let plan_val = json::parse(&fs::read_to_string(records.join("plan.json")).unwrap()).unwrap();
        let units = plan_val.get("units").and_then(Value::as_array).unwrap();
        let it = units
            .iter()
            .find(|u| u.get("name").and_then(Value::as_str) == Some("it"))
            .unwrap();
        let helpers = it.get("helpers").and_then(Value::as_array).unwrap();
        assert_eq!(helpers.len(), 1);
        assert_eq!(
            helpers[0].get("path").and_then(Value::as_str),
            Some(always_pub.to_string_lossy().as_ref())
        );
        assert_eq!(
            helpers[0].get("output").and_then(Value::as_str),
            Some(always_out.to_string_lossy().as_ref())
        );
        let deps: Vec<&str> = it
            .get("deps")
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(deps, vec![always_out.to_string_lossy().as_ref()]);
    }

    // 2. Enabled required-features [[bin]] resolves and attaches alongside unconditional binaries.
    {
        let (_tmp, _target, records, env_cfg, msgs, always_out, always_pub, gated_out, gated_pub) =
            setup("helper-bin-enabled", true, &[]);
        let cmds = plan::load_commands(&records).unwrap();
        plan::final_plan(&records, &cmds, &msgs, &env_cfg).unwrap();

        let plan_val = json::parse(&fs::read_to_string(records.join("plan.json")).unwrap()).unwrap();
        let units = plan_val.get("units").and_then(Value::as_array).unwrap();
        let it = units
            .iter()
            .find(|u| u.get("name").and_then(Value::as_str) == Some("it"))
            .unwrap();
        let helper_paths: BTreeSet<&str> = it
            .get("helpers")
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .filter_map(|h| h.get("path").and_then(Value::as_str))
            .collect();
        assert_eq!(
            helper_paths,
            BTreeSet::from([
                always_pub.to_string_lossy().as_ref(),
                gated_pub.to_string_lossy().as_ref(),
            ])
        );
        let deps: BTreeSet<&str> = it
            .get("deps")
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(
            deps,
            BTreeSet::from([
                always_out.to_string_lossy().as_ref(),
                gated_out.to_string_lossy().as_ref(),
            ])
        );
    }

    // 3a. Truly unowned binary built on disk under target must still fail closed.
    {
        let (_tmp, _target, records, env_cfg, msgs, _, _, _, gated_pub) =
            setup("helper-bin-unowned-disk", false, &[]);
        write_file(&gated_pub, "built-without-unit");
        let cmds = plan::load_commands(&records).unwrap();
        let err = plan::final_plan(&records, &cmds, &msgs, &env_cfg).unwrap_err();
        assert!(
            err.contains("unowned Cargo binary") && err.contains(&gated_pub.to_string_lossy().to_string()),
            "unexpected error: {err}"
        );
    }

    // 3b. Binary reported in Cargo's compiler-artifact stream without a plan owner fails closed
    //     even if absent on disk.
    {
        let (_tmp, _target, records, env_cfg, mut msgs, _, _, _, gated_pub) =
            setup("helper-bin-unowned-artifact", false, &[]);
        msgs.push(
            json::parse(&format!(
                r#"{{"reason":"compiler-artifact","target":{{"kind":["bin"]}},"profile":{{"test":false}},"executable":"{}","filenames":["{}"]}}"#,
                gated_pub.display(),
                gated_pub.display(),
            ))
            .unwrap(),
        );
        let cmds = plan::load_commands(&records).unwrap();
        let err = plan::final_plan(&records, &cmds, &msgs, &env_cfg).unwrap_err();
        assert!(
            err.contains("unowned Cargo binary") && err.contains(&gated_pub.to_string_lossy().to_string()),
            "unexpected error: {err}"
        );
    }

    // 3c. Path outside target fails closed even when absent on disk.
    {
        let outside = "/outside/untracked-bin";
        let (_tmp, _target, records, env_cfg, msgs, _, _, _, _) = setup(
            "helper-bin-unowned-outside",
            false,
            &[("CARGO_BIN_EXE_outside", outside)],
        );
        let cmds = plan::load_commands(&records).unwrap();
        let err = plan::final_plan(&records, &cmds, &msgs, &env_cfg).unwrap_err();
        assert!(
            err.contains("unowned Cargo binary") && err.contains(outside),
            "unexpected error: {err}"
        );
    }
}

#[test]
fn test_cargo_command_args_inserts_message_format_before_double_dash() {
    let as_os = |slice: &[&str]| -> Vec<std::ffi::OsString> {
        slice.iter().map(std::ffi::OsString::from).collect()
    };

    let plain = crate::cargo_command_args(&as_os(&["build", "--workspace"]));
    assert_eq!(
        plain,
        as_os(&[
            "build",
            "--workspace",
            "--message-format=json-render-diagnostics"
        ])
    );

    let clippy = crate::cargo_command_args(&as_os(&[
        "clippy",
        "--package",
        "web-app",
        "--bin",
        "web-app",
        "--target",
        "wasm32-unknown-unknown",
        "--",
        "-Dclippy::disallowed_methods",
        "-Dclippy::disallowed_types",
    ]));
    assert_eq!(
        clippy,
        as_os(&[
            "clippy",
            "--package",
            "web-app",
            "--bin",
            "web-app",
            "--target",
            "wasm32-unknown-unknown",
            "--message-format=json-render-diagnostics",
            "--",
            "-Dclippy::disallowed_methods",
            "-Dclippy::disallowed_types",
        ])
    );
}

#[test]
fn test_nested_workdir_cargo_config_checks_and_build_std_detection() {
    let tmp = TempDir::new("nested-config");
    let source = tmp.path().join("src");
    let subdir = source.join("crates/web");
    let cargo_home = tmp.path().join("cargo");
    fs::create_dir_all(&subdir).unwrap();
    fs::create_dir_all(&cargo_home).unwrap();

    // Benign subdirectory config with target rustflags, env, and unstable build-std.
    write_file(
        &subdir.join(".cargo/config.toml"),
        r#"
[target.wasm32-unknown-unknown]
rustflags = ["-C", "target-feature=+atomics,+bulk-memory"]

[env]
CFLAGS_wasm32_unknown_unknown = "-matomics"

[unstable]
build-std = ["std", "panic_abort"]
"#,
    );

    let env_subdir = PlanEnv {
        target: tmp.path().join("t"),
        source: source.clone(),
        cwd: subdir.clone(),
        cargo_home: cargo_home.clone(),
        sysroot: None,
        boot: tmp.path().join("boot"),
        answers: tmp.path().join("answers"),
        git_archives: tmp.path().join("git-archives"),
    };
    plan::check_config(&env_subdir).unwrap();
    assert!(registry::config_uses_build_std(&source, &subdir, &cargo_home));
    assert!(!registry::config_uses_build_std(&source, &source, &cargo_home));

    // Disallowed rustc-wrapper in nested subdirectory config must be rejected when cwd is subdir.
    write_file(
        &subdir.join(".cargo/config.toml"),
        "[build]\nrustc-wrapper = \"custom-wrapper\"\n",
    );
    let err = plan::check_config(&env_subdir).unwrap_err();
    assert!(
        err.contains("Cargo config supplies a compiler"),
        "unexpected error: {err}"
    );

    // Disallowed registry override in nested subdirectory config disables crates.io preload.
    let checksum = "a".repeat(64);
    write_file(
        &source.join("Cargo.lock"),
        &format!(
            "[[package]]\nname = \"demo\"\nversion = \"0.1.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"{checksum}\"\n"
        ),
    );
    write_file(
        &subdir.join(".cargo/config.toml"),
        "[source.crates-io]\nreplace-with = \"mirror\"\n",
    );
    assert!(
        registry::locked_sources_with_sysroot(&source, &subdir, &cargo_home, None)
            .crates
            .is_empty()
    );
    assert_eq!(
        registry::locked_sources_with_sysroot(&source, &source, &cargo_home, None)
            .crates
            .len(),
        1
    );
}

#[test]
fn test_build_std_sysroot_and_sysroot_lockfile_detach_cleanly() {
    let tmp = TempDir::new("build-std-sysroot");
    let target = tmp.path().join("t");
    let source = tmp.path().join("src");
    let records = tmp.path().join("rec");
    let boot = tmp.path().join("boot");
    let answers = tmp.path().join("answers");
    let cargo_home = tmp.path().join("cargo");
    let sysroot = tmp.path().join("sysroot");
    fs::create_dir_all(&records).unwrap();
    fs::create_dir_all(&boot).unwrap();
    fs::create_dir_all(&answers).unwrap();
    write_file(&boot.join("launcher-readers"), "");

    let core_dir = sysroot.join("lib/rustlib/src/rust/library/core");
    let std_dir = sysroot.join("lib/rustlib/src/rust/library/std");
    let cfg_if_checksum = "b".repeat(64);
    let cfg_if_dir = cargo_home.join("registry/src/index.crates.io-abc/cfg-if-1.0.4");
    let app_dir = source.join("crates/web");
    write_file(&core_dir.join("src/lib.rs"), "");
    write_file(&std_dir.join("build.rs"), "fn main() {}\n");
    write_file(&std_dir.join("src/lib.rs"), "");
    write_file(&cfg_if_dir.join("src/lib.rs"), "");
    write_file(&app_dir.join("src/bin.rs"), "fn main() {}\n");

    // Workspace Cargo.lock does NOT contain cfg-if; the sysroot Cargo.lock pins it.
    write_file(&source.join("Cargo.lock"), "version = 4\n");
    write_file(
        &sysroot.join("lib/rustlib/src/rust/library/Cargo.lock"),
        &format!(
            "[[package]]\nname = \"cfg-if\"\nversion = \"1.0.4\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"{cfg_if_checksum}\"\n"
        ),
    );

    let core_out = target.join("wasm32-unknown-unknown/release/build/core/111/out");
    let cfg_if_out = target.join("wasm32-unknown-unknown/release/build/cfg-if/222/out");
    let std_script_out = target.join("release/build/std/333/out");
    let std_run_out = target.join("wasm32-unknown-unknown/release/build/std/444/out");
    let std_out = target.join("wasm32-unknown-unknown/release/build/std/555/out");
    let app_out = target.join("wasm32-unknown-unknown/release/build/web/666/out");
    let app_pub = target.join("wasm32-unknown-unknown/release/web.wasm");
    write_file(&core_out.join("libcore-111.rlib"), "");
    write_file(&core_out.join("libcore-111.rmeta"), "");
    write_file(&cfg_if_out.join("libcfg_if-222.rlib"), "");
    write_file(&cfg_if_out.join("libcfg_if-222.rmeta"), "");
    write_file(&std_script_out.join("build_script_build"), "stub");
    fs::create_dir_all(&std_run_out).unwrap();
    write_file(&std_out.join("libstd-555.rlib"), "");
    write_file(&std_out.join("libstd-555.rmeta"), "");
    write_file(&app_out.join("web.wasm"), "stub");
    write_file(&app_pub, "stub");

    let core_spec = make_action_spec(
        "rustc",
        &source.to_string_lossy(),
        "rustc",
        &[
            "--crate-name",
            "core",
            "--crate-type",
            "rlib",
            "--emit=dep-info,metadata,link",
            "--target",
            "wasm32-unknown-unknown",
            "--out-dir",
            &core_out.to_string_lossy(),
            &core_dir.join("src/lib.rs").to_string_lossy(),
        ],
        &[
            ("CARGO_MANIFEST_DIR", &core_dir.to_string_lossy()),
            ("CARGO_PKG_NAME", "core"),
        ],
    );
    write_file(
        &records.join("core-111.json"),
        &format!("{}\n", core_spec.to_canonical_json()),
    );

    let cfg_if_spec = make_action_spec(
        "rustc",
        &source.to_string_lossy(),
        "rustc",
        &[
            "--crate-name",
            "cfg_if",
            "--crate-type",
            "rlib",
            "--emit=dep-info,metadata,link",
            "--target",
            "wasm32-unknown-unknown",
            "--extern",
            &format!("core={}", core_out.join("libcore-111.rmeta").display()),
            "--out-dir",
            &cfg_if_out.to_string_lossy(),
            &cfg_if_dir.join("src/lib.rs").to_string_lossy(),
        ],
        &[
            ("CARGO_MANIFEST_DIR", &cfg_if_dir.to_string_lossy()),
            ("CARGO_PKG_NAME", "cfg-if"),
        ],
    );
    write_file(
        &records.join("cfg_if-222.json"),
        &format!("{}\n", cfg_if_spec.to_canonical_json()),
    );

    let std_script_spec = make_action_spec(
        "rustc",
        &source.to_string_lossy(),
        "rustc",
        &[
            "--crate-name",
            "build_script_build",
            "--crate-type",
            "bin",
            "--emit=dep-info,link",
            "--out-dir",
            &std_script_out.to_string_lossy(),
            &std_dir.join("build.rs").to_string_lossy(),
        ],
        &[
            ("CARGO_MANIFEST_DIR", &std_dir.to_string_lossy()),
            ("CARGO_PKG_NAME", "std"),
        ],
    );
    write_file(
        &records.join("build_script_build-333.json"),
        &format!("{}\n", std_script_spec.to_canonical_json()),
    );

    let std_run_spec = make_action_spec(
        "script",
        &std_dir.to_string_lossy(),
        &std_script_out.join("build_script_build").to_string_lossy(),
        &[],
        &[
            ("CARGO_MANIFEST_DIR", &std_dir.to_string_lossy()),
            ("CARGO_PKG_NAME", "std"),
            ("OUT_DIR", &std_run_out.to_string_lossy()),
        ],
    );
    let std_run_key = "stdkey1234";
    write_file(
        &records.join("scripts/std-444.json"),
        &format!("{}\n", std_run_spec.to_canonical_json()),
    );
    write_file(&records.join("scripts/std-444.json.key"), &format!("{std_run_key}\n"));

    let std_spec = make_action_spec(
        "rustc",
        &source.to_string_lossy(),
        "rustc",
        &[
            "--crate-name",
            "std",
            "--crate-type",
            "rlib",
            "--emit=dep-info,metadata,link",
            "--target",
            "wasm32-unknown-unknown",
            "--extern",
            &format!("core={}", core_out.join("libcore-111.rmeta").display()),
            "--extern",
            &format!("cfg_if={}", cfg_if_out.join("libcfg_if-222.rmeta").display()),
            "--out-dir",
            &std_out.to_string_lossy(),
            &std_dir.join("src/lib.rs").to_string_lossy(),
        ],
        &[
            ("CARGO_MANIFEST_DIR", &std_dir.to_string_lossy()),
            ("CARGO_PKG_NAME", "std"),
            ("OUT_DIR", &std_run_out.to_string_lossy()),
        ],
    );
    write_file(
        &records.join("std-555.json"),
        &format!("{}\n", std_spec.to_canonical_json()),
    );

    let app_spec = make_action_spec(
        "rustc",
        &source.to_string_lossy(),
        "rustc",
        &[
            "--crate-name",
            "web",
            "--crate-type",
            "bin",
            "--emit=dep-info,link",
            "--target",
            "wasm32-unknown-unknown",
            "--extern",
            &format!("std={}", std_out.join("libstd-555.rlib").display()),
            "--out-dir",
            &app_out.to_string_lossy(),
            "crates/web/src/bin.rs",
        ],
        &[
            ("CARGO_BIN_NAME", "web"),
            ("CARGO_MANIFEST_DIR", &app_dir.to_string_lossy()),
            ("CARGO_PKG_NAME", "web"),
        ],
    );
    write_file(
        &records.join("web-666.json"),
        &format!("{}\n", app_spec.to_canonical_json()),
    );

    let cargo_jsonl = format!(
        r#"{{"reason":"compiler-artifact","target":{{"kind":["custom-build"]}},"filenames":["{}"]}}"#,
        std_script_out.join("build_script_build").display()
    ) + "\n";
    write_file(&records.join("cargo.jsonl"), &cargo_jsonl);

    let env_cfg = PlanEnv {
        target: target.clone(),
        source: source.clone(),
        cwd: app_dir.clone(),
        cargo_home: cargo_home.clone(),
        sysroot: Some(sysroot.clone()),
        boot: boot.clone(),
        answers: answers.clone(),
        git_archives: tmp.path().join("git-archives"),
    };

    // Wave 1: std's build script is ready as an external sysroot script with empty view/sources.
    plan::run_wave(&records, true, &env_cfg).unwrap();
    let wave_val = json::parse(&fs::read_to_string(records.join("wave.json")).unwrap()).unwrap();
    assert_eq!(wave_val.get("supported").and_then(Value::as_bool), Some(true));
    let scripts = wave_val.get("scripts").and_then(Value::as_array).unwrap();
    assert_eq!(scripts.len(), 1);
    assert_eq!(scripts[0].get("package").and_then(Value::as_str), Some("std"));
    assert_eq!(scripts[0].get("view").and_then(Value::as_str), Some(""));
    assert!(scripts[0]
        .get("sources")
        .and_then(Value::as_array)
        .unwrap()
        .is_empty());

    // Mark std's build script answered and produce the final plan.
    write_file(&answers.join(std_run_key), "");
    plan::run_wave(&records, true, &env_cfg).unwrap();
    let plan_val = json::parse(&fs::read_to_string(records.join("plan.json")).unwrap()).unwrap();
    assert_eq!(plan_val.get("supported").and_then(Value::as_bool), Some(true));
    let units = plan_val.get("units").and_then(Value::as_array).unwrap();
    let by_name: BTreeMap<&str, &Value> = units
        .iter()
        .map(|u| (u.get("name").and_then(Value::as_str).unwrap(), u))
        .collect();
    for ext in ["core", "cfg_if", "std"] {
        assert_eq!(
            by_name[ext].get("detached").and_then(Value::as_bool),
            Some(true),
            "{ext} must detach cleanly"
        );
        assert_eq!(
            by_name[ext].get("view").and_then(Value::as_str),
            Some(""),
            "{ext} must not produce a view tar"
        );
    }
    // cfg-if resolved from the sysroot Cargo.lock into immutable crate sources.
    assert_eq!(
        by_name["cfg_if"]
            .get("sources")
            .and_then(Value::as_array)
            .unwrap()
            .len(),
        1
    );
    // Sysroot crates require no external source mount.
    assert!(by_name["core"]
        .get("sources")
        .and_then(Value::as_array)
        .unwrap()
        .is_empty());
    assert_eq!(
        by_name["web"].get("detached").and_then(Value::as_bool),
        Some(false)
    );

    // Without matching sysroot, an external path outside Cargo home still fails closed.
    let no_sysroot = PlanEnv {
        sysroot: None,
        ..env_cfg
    };
    let err = plan::run_wave(&records, true, &no_sysroot).unwrap_err();
    assert!(
        err.contains("source directory outside the workspace or Cargo home"),
        "unexpected error: {err}"
    );
}

#[test]
fn test_git_credentials_parsing_and_matching() {
    use crate::git_auth::{match_credential, parse_credentials, read_credential_request, CredentialRequest};

    let raw = r#"
# Comment line
https://x-access-token:ghs_tok1@github.com
https://oauth2:p%40ss%3A1%25@GitLab.com:443
https://bot:raw@pass:word@git.internal.example:8443/team/core
https://bot:org-wide@git.internal.example:8443/team
http://ci:local-tok@127.0.0.1:18080
http://ci:host-tok@git-srv:80
https://bad:line%0Ainjected@github.com
ssh://git:ignored@github.com
"#;
    let creds = parse_credentials(raw);
    assert_eq!(creds.len(), 6);

    // GitHub default port normalized
    let gh = match_credential(
        &creds,
        &CredentialRequest {
            protocol: "https".into(),
            host: Some("github.com:443".into()),
            path: Some("org/private.git".into()),
            username: None,
        },
    )
    .expect("match github");
    assert_eq!(gh.username, "x-access-token");
    assert_eq!(gh.password, "ghs_tok1");

    // Percent-decoded password + case-insensitive host
    let gl = match_credential(
        &creds,
        &CredentialRequest {
            protocol: "https".into(),
            host: Some("gitlab.com".into()),
            path: None,
            username: None,
        },
    )
    .expect("match gitlab");
    assert_eq!(gl.username, "oauth2");
    assert_eq!(gl.password, "p@ss:1%");

    // Path prefix specificity: /team/core wins over /team, unencoded @ and : preserved
    let specific = match_credential(
        &creds,
        &CredentialRequest {
            protocol: "https".into(),
            host: Some("git.internal.example:8443".into()),
            path: Some("team/core.git".into()),
            username: None,
        },
    )
    .expect("match specific path");
    assert_eq!(specific.password, "raw@pass:word");

    let broader = match_credential(
        &creds,
        &CredentialRequest {
            protocol: "https".into(),
            host: Some("git.internal.example:8443".into()),
            path: Some("team/other.git".into()),
            username: None,
        },
    )
    .expect("match broader path");
    assert_eq!(broader.password, "org-wide");

    // Unrelated path on scoped host must not match
    assert!(match_credential(
        &creds,
        &CredentialRequest {
            protocol: "https".into(),
            host: Some("git.internal.example:8443".into()),
            path: Some("team2/repo.git".into()),
            username: None,
        },
    )
    .is_none());

    // HTTP default port :80 normalized
    let srv = match_credential(
        &creds,
        &CredentialRequest {
            protocol: "http".into(),
            host: Some("git-srv".into()),
            path: None,
            username: None,
        },
    )
    .expect("match http default port");
    assert_eq!(srv.password, "host-tok");

    // libgit2 IP-literal fallback (host omitted) matches IP entry only, never domain entries
    let ip_match = match_credential(
        &creds,
        &CredentialRequest {
            protocol: "http".into(),
            host: None,
            path: Some("private.git".into()),
            username: None,
        },
    )
    .expect("match ip fallback");
    assert_eq!(ip_match.password, "local-tok");

    assert!(match_credential(
        &creds,
        &CredentialRequest {
            protocol: "https".into(),
            host: None,
            path: Some("org/repo.git".into()),
            username: None,
        },
    )
    .is_none());

    // Single bare token shorthand scopes strictly to https://github.com
    let bare = parse_credentials("ghs_single_token_123\n");
    assert_eq!(bare.len(), 1);
    assert_eq!(
        match_credential(
            &bare,
            &CredentialRequest {
                protocol: "https".into(),
                host: Some("github.com".into()),
                path: Some("org/repo.git".into()),
                username: None,
            },
        )
        .map(|c| (c.username.as_str(), c.password.as_str())),
        Some(("x-access-token", "ghs_single_token_123"))
    );
    assert!(match_credential(
        &bare,
        &CredentialRequest {
            protocol: "https".into(),
            host: Some("gitlab.com".into()),
            path: None,
            username: None,
        },
    )
    .is_none());
    assert!(match_credential(
        &bare,
        &CredentialRequest {
            protocol: "http".into(),
            host: Some("github.com".into()),
            path: None,
            username: None,
        },
    )
    .is_none());

    // Request reader stops at blank line
    let req = read_credential_request(
        "protocol=https\r\nhost=github.com\r\npath=org/repo.git\r\n\r\nhost=ignored.com\n"
            .as_bytes(),
    )
    .unwrap();
    assert_eq!(req.protocol, "https");
    assert_eq!(req.host.as_deref(), Some("github.com"));
    assert_eq!(req.path.as_deref(), Some("org/repo.git"));
}

#[test]
fn test_normalize_git_cache_and_bundle_are_deterministic_and_credential_free() {
    use crate::git_auth::{base64_decode, base64_encode, normalize_git_cache, write_fetched_chunks};
    use std::process::Command;

    for sample in [b"".as_slice(), b"a", b"ab", b"abc", b"abcd", b"\x00\xff\x80\x7f\x01"] {
        assert_eq!(base64_decode(&base64_encode(sample)).unwrap(), sample);
    }

    let tmp = TempDir::new("git-cache-norm");
    let work = tmp.path().join("origin-work");
    fs::create_dir_all(&work).unwrap();
    let run_git = |cwd: &Path, args: &[&str]| {
        let out = Command::new("git")
            .current_dir(cwd)
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .env("GIT_AUTHOR_DATE", "1700000000 +0000")
            .env("GIT_COMMITTER_DATE", "1700000000 +0000")
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    run_git(&work, &["init", "--quiet"]);
    write_file(
        &work.join("Cargo.toml"),
        "[package]\nname = \"priv-dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(&work.join("src/lib.rs"), "pub fn v() -> u32 { 42 }\n");
    run_git(&work, &["add", "."]);
    run_git(&work, &["commit", "--quiet", "-m", "commit-1"]);
    let rev1 = run_git(&work, &["rev-parse", "HEAD"]);
    let short1 = &rev1[..7];

    // Add a second commit to simulate remote advancing between two token rotations.
    write_file(&work.join("src/lib.rs"), "pub fn v() -> u32 { 99 }\n");
    run_git(&work, &["add", "."]);
    run_git(&work, &["commit", "--quiet", "-m", "commit-2"]);

    let build_bundle = |extra_secret: &str, include_second_commit: bool| -> Vec<u8> {
        let case = tmp.path().join("case");
        let _ = fs::remove_dir_all(&case);
        let source = case.join("src");
        let cargo_home = case.join("cargo");
        let boot = case.join("boot");
        let git_archives = case.join("git-archives");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&boot).unwrap();
        fs::create_dir_all(&git_archives).unwrap();

        write_file(
            &source.join("Cargo.lock"),
            &format!(
                "version = 4\n\n[[package]]\nname = \"priv-dep\"\nversion = \"0.1.0\"\nsource = \"git+https://example.com/priv-dep.git?branch=main#{rev1}\"\n"
            ),
        );
        write_file(&cargo_home.join(".global-cache"), extra_secret);
        write_file(&cargo_home.join(".package-cache"), extra_secret);

        let db = cargo_home.join("git/db/priv-dep-1234567890abcdef");
        fs::create_dir_all(db.parent().unwrap()).unwrap();
        run_git(&work, &["clone", "--bare", "--quiet", ".", db.to_str().unwrap()]);
        if !include_second_commit {
            // Simulate earlier fetch that only had rev1 on refs/heads/main.
            let _ = Command::new("git")
                .args(["--git-dir", db.to_str().unwrap(), "update-ref", "HEAD", &rev1])
                .status();
        }
        // Inject a fake secret into git/db/config and FETCH_HEAD to ensure it gets scrubbed.
        write_file(
            &db.join("config"),
            &format!("[core]\n\tbare = true\n[remote \"origin\"]\n\turl = https://x:{extra_secret}@example.com/priv-dep.git\n"),
        );
        write_file(&db.join("FETCH_HEAD"), extra_secret);

        let checkout = cargo_home
            .join("git/checkouts/priv-dep-1234567890abcdef")
            .join(short1);
        fs::create_dir_all(checkout.parent().unwrap()).unwrap();
        run_git(&work, &["clone", "--quiet", ".", checkout.to_str().unwrap()]);
        run_git(&checkout, &["checkout", "--quiet", &rev1]);
        write_file(&checkout.join(".cargo-ok"), "");
        write_file(
            &checkout.join(".git/config"),
            &format!("[remote \"origin\"]\n\turl = https://x:{extra_secret}@example.com/priv-dep.git\n"),
        );
        // Simulate a nested submodule with its own .git pointer file.
        write_file(&checkout.join("sub/data.txt"), "sub-data\n");
        write_file(&checkout.join("sub/.git"), "gitdir: ../.git/modules/sub\n");

        let env_cfg = PlanEnv {
            target: case.join("t"),
            source: source.clone(),
            cwd: source,
            cargo_home: cargo_home.clone(),
            sysroot: None,
            boot,
            answers: case.join("answers"),
            git_archives,
        };
        plan::archive_git_checkouts(&env_cfg).unwrap();
        normalize_git_cache(&env_cfg).unwrap();

        // Submodule working file survives; submodule .git is gone; locked commit exists in both db and checkout.
        assert!(checkout.join("sub/data.txt").is_file());
        assert!(!checkout.join("sub/.git").exists());
        assert!(!cargo_home.join(".global-cache").exists());
        for gdir in [&db, &checkout.join(".git")] {
            let st = Command::new("git")
                .args(["--git-dir", gdir.to_str().unwrap(), "cat-file", "-e", &format!("{rev1}^{{commit}}")])
                .status()
                .unwrap();
            assert!(st.success(), "missing locked commit in {}", gdir.display());
        }

        let chunks_dir = case.join("chunks");
        write_fetched_chunks(&env_cfg, &chunks_dir, &BTreeSet::new(), false).unwrap();
        let mut combined = Vec::new();
        let mut chunk_files: Vec<PathBuf> = fs::read_dir(&chunks_dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();
        chunk_files.sort();
        assert!(!chunk_files.is_empty());
        for cf in chunk_files {
            let text = fs::read_to_string(&cf).unwrap();
            let decoded = base64_decode(&text).unwrap();
            assert!(
                !record::contains(&decoded, extra_secret.as_bytes()),
                "secret leaked into fetched chunk {}",
                cf.display()
            );
            combined.extend_from_slice(&decoded);
        }
        combined
    };

    let b1 = build_bundle("SECRET_TOKEN_ALPHA_111", false);
    let b2 = build_bundle("SECRET_TOKEN_BETA_222", true);
    assert_eq!(b1, b2, "normalized fetch chunks must be byte-for-byte identical across token rotation and remote updates");
}
