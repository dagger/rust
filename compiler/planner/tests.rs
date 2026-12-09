//! Comprehensive unit tests for the pure-Rust planner (zero external crates).

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::json::{self, ActionSpec, Value};
use crate::package_files;
use crate::plan::{self, CommandRecord, PlanEnv};
use crate::plan_inputs::Paths;
use crate::registry;
use crate::script_cache;
use crate::sha256;
use crate::tar;
use crate::toml::{self, TomlValue};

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
fn test_narrow_needed_adversarial_cases() {
    let tmp = TempDir::new("narrow");
    let src = tmp.path().join("src");
    let view = tmp.path().join("view");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&view).unwrap();
    let named = tmp.path().join("named");
    let trace = tmp.path().join("script-reads");
    let paths = Paths {
        source: &src,
        view: &view,
    };

    // 1. Traced file outside view is requested.
    write_file(&src.join("data/cfg.json"), "{}");
    write_file(&named, "!a/build.rs\n");
    write_file(&trace, &format!("PATH\t{}\n", src.join("data/cfg.json").display()));
    assert_eq!(
        paths.narrow_needed(&[], Some(&trace), &named, false),
        Some(vec!["!data/cfg.json".to_string()])
    );

    // 2. ENOENT optional probe emits both file and dir patterns.
    write_file(&trace, &format!("PATH\t{}\n", src.join("a/opt.txt").display()));
    assert_eq!(
        paths.narrow_needed(&[], Some(&trace), &named, false),
        Some(vec!["!a/opt.txt/**".to_string(), "!a/opt.txt".to_string()])
    );

    // 3. Once in named_file, ENOENT probe stabilizes to [].
    write_file(&named, "!a/build.rs\n!a/opt.txt/**\n!a/opt.txt\n");
    assert_eq!(
        paths.narrow_needed(&[], Some(&trace), &named, false),
        Some(vec![])
    );

    // 4. DIR entry (getdents64) emits !dir/**.
    fs::create_dir_all(src.join("a/fixtures")).unwrap();
    write_file(&named, "!a/build.rs\n");
    write_file(&trace, &format!("DIR\t{}\n", src.join("a/fixtures").display()));
    assert_eq!(
        paths.narrow_needed(&[], Some(&trace), &named, false),
        Some(vec!["!a/fixtures/**".to_string()])
    );

    // 5. Symlink inside workspace pulls both link and target.
    write_file(&src.join("shared/real.txt"), "hi");
    symlink("../shared/real.txt", src.join("a/link.txt")).unwrap();
    write_file(&trace, &format!("PATH\t{}\n", src.join("a/link.txt").display()));
    assert_eq!(
        paths.narrow_needed(&[], Some(&trace), &named, false),
        Some(vec!["!a/link.txt".to_string(), "!shared/real.txt".to_string()])
    );

    // 6. UNSUPPORTED line forces full fallback (None).
    write_file(&trace, "UNSUPPORTED\n");
    assert_eq!(paths.narrow_needed(&[], Some(&trace), &named, false), None);

    // 7. DIR at workspace root forces full fallback (None).
    write_file(&trace, &format!("DIR\t{}\n", src.display()));
    assert_eq!(paths.narrow_needed(&[], Some(&trace), &named, false), None);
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
fn test_wave_and_script_cache_end_to_end() {
    let tmp = TempDir::new("wave");
    let target = tmp.path().join("t");
    let source = tmp.path().join("src");
    let records = tmp.path().join("rec");
    let boot = tmp.path().join("boot");
    let answers = tmp.path().join("answers");
    let built = tmp.path().join("built");
    let cargo_home = tmp.path().join("cargo");
    let reg_pkg = cargo_home.join("registry/src/index.crates.io-abc/helper-1.0.0");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&records).unwrap();
    fs::create_dir_all(&boot).unwrap();
    fs::create_dir_all(&answers).unwrap();
    fs::create_dir_all(&built).unwrap();
    write_file(&reg_pkg.join("src/lib.rs"), "");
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
            ("OUT_DIR", &run_out.to_string_lossy()),
        ],
    );
    let run_path = records.join("scripts/app-run.json");
    write_file(&run_path, &format!("{}\n", run_spec.to_canonical_json()));
    write_file(&records.join("scripts/app-run.json.key"), "deadbeef\n");
    write_file(&records.join("cargo.jsonl"), "");

    let env_cfg = PlanEnv {
        target: target.clone(),
        source: source.clone(),
        view: tmp.path().join("view"),
        cargo_home,
        boot: boot.clone(),
        answers,
        built,
    };

    plan::run_wave(&records, &env_cfg).unwrap();
    let wave_val = json::parse(&fs::read_to_string(records.join("wave.json")).unwrap()).unwrap();
    assert_eq!(wave_val.get("supported").and_then(Value::as_bool), Some(true));
    let serve = wave_val.get("serve").and_then(Value::as_array).unwrap();
    assert_eq!(serve.len(), 1);
    assert_eq!(
        serve[0].get("out").and_then(Value::as_str),
        Some(helper_out.to_string_lossy().as_ref())
    );
    // Verify launcher var was stripped from external unit command.
    let units = wave_val.get("units").and_then(Value::as_array).unwrap();
    assert_eq!(units.len(), 1);
    let cmd_str = units[0].get("command").and_then(Value::as_str).unwrap();
    assert!(!cmd_str.contains("CLIPPY_ARGS"));

    // Verify script_cache unit helper.
    assert_eq!(
        script_cache::unit(&helper_out.to_string_lossy(), &target),
        Some(PathBuf::from("debug/build/helper-1"))
    );
    assert_eq!(script_cache::unit("/other/out", &target), None);
}
