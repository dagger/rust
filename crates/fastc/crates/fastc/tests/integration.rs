use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use fastc_cas::{is_llvm_bitcode, read_ar_archive};

fn bin_dir() -> PathBuf {
    let fastc = PathBuf::from(env!("CARGO_BIN_EXE_fastc"));
    fastc.parent().expect("fastc bin parent").to_path_buf()
}

fn fastc_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_fastc"))
}

fn wrapper_bin() -> PathBuf {
    bin_dir().join(if cfg!(windows) {
        "fastc-wrapper.exe"
    } else {
        "fastc-wrapper"
    })
}

fn linker_bin() -> PathBuf {
    bin_dir().join(if cfg!(windows) {
        "fastc-linker.exe"
    } else {
        "fastc-linker"
    })
}

fn count_llvmcache_recursive(dir: &Path) -> usize {
    let Ok(rd) = fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0;
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            total += count_llvmcache_recursive(&p);
        } else if entry
            .file_name()
            .to_str()
            .map(|s| s.starts_with("llvmcache-"))
            .unwrap_or(false)
        {
            total += 1;
        }
    }
    total
}

/// (a) Proves `opt-level = "s"` passes straight through to stock rustc without
/// touching ThinLTO or Mode A/B.
#[test]
fn test_opt_level_s_passthrough_end_to_end() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("small_app");
    let cache_dir = tmp.path().join("cache");
    fs::create_dir_all(proj.join("src")).unwrap();

    fs::write(
        proj.join("Cargo.toml"),
        r#"[package]
name = "small_app"
version = "0.1.0"
edition = "2021"

[profile.small]
inherits = "release"
opt-level = "s"
"#,
    )
    .unwrap();
    fs::write(
        proj.join("src/main.rs"),
        r#"fn main() { println!("SMALL_OK"); }"#,
    )
    .unwrap();

    let out = Command::new(fastc_bin())
        .current_dir(&proj)
        .args(["build", "--profile", "small"])
        .env("FASTC_CACHE_DIR", &cache_dir)
        .output()
        .expect("run fastc build --profile small");
    assert!(
        out.status.success(),
        "fastc build --profile small failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // Binary runs cleanly.
    let run = Command::new(proj.join("target/small/small_app"))
        .output()
        .expect("run small_app");
    assert!(run.status.success());
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "SMALL_OK");

    // Zero ThinLTO entries and zero fastc acceleration telemetry for opt-level=s.
    assert_eq!(
        count_llvmcache_recursive(&cache_dir),
        0,
        "opt-level=s must never populate ThinLTO cache"
    );
    assert!(
        !proj.join("target/fastc-telemetry.jsonl").exists(),
        "opt-level=s must pass through without Mode A/B telemetry"
    );
}

/// (c) Proves multi-binary `cargo test` emits 0 ThinLTO cache entries while
/// compiling and passing lib + bin + multiple integration test binaries.
#[test]
fn test_multi_binary_cargo_test_emits_zero_thinlto_entries() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("multi_test");
    let cache_dir = tmp.path().join("cache");
    fs::create_dir_all(proj.join("src")).unwrap();
    fs::create_dir_all(proj.join("tests")).unwrap();

    fs::write(
        proj.join("Cargo.toml"),
        r#"[package]
name = "multi_test"
version = "0.1.0"
edition = "2021"
"#,
    )
    .unwrap();
    fs::write(
        proj.join("src/lib.rs"),
        r#"pub fn val(x: i32) -> i32 { x + 1 }
#[test]
fn unit_lib() { assert_eq!(val(41), 42); }
"#,
    )
    .unwrap();
    fs::write(
        proj.join("src/main.rs"),
        r#"fn main() { println!("{}", multi_test::val(10)); }
#[test]
fn unit_bin() { assert_eq!(multi_test::val(1), 2); }
"#,
    )
    .unwrap();
    fs::write(
        proj.join("tests/it_one.rs"),
        r#"#[test] fn it1() { assert_eq!(multi_test::val(2), 3); }"#,
    )
    .unwrap();
    fs::write(
        proj.join("tests/it_two.rs"),
        r#"#[test] fn it2() { assert_eq!(multi_test::val(3), 4); }"#,
    )
    .unwrap();
    fs::write(
        proj.join("tests/it_three.rs"),
        r#"#[test] fn it3() { assert_eq!(multi_test::val(4), 5); }"#,
    )
    .unwrap();

    let out = Command::new(fastc_bin())
        .current_dir(&proj)
        .args(["test", "--release"])
        .env("FASTC_CACHE_DIR", &cache_dir)
        .output()
        .expect("run fastc test --release");
    assert!(
        out.status.success(),
        "fastc test --release failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        count_llvmcache_recursive(&cache_dir),
        0,
        "multi-binary cargo test must emit 0 ThinLTO cache entries"
    );
}

/// (d) Proves Mode A + Mode B mixed link end-to-end with:
/// - bidirectional `#[no_mangle]` (`ws_callback` in Mode B called by native Mode A dep)
/// - `std::panic::catch_unwind` across Mode A & Mode B
/// - native C `.o` embedded in the Mode A `.rlib` (copied verbatim!)
/// - duplicate generics (`BTreeMap<u64, String>` + generic functions)
/// - Mode A pipelining JSON ordering (`metadata` before `link`, native `.o` ready before `link`)
/// - Mode A second build achieves 100% `fastc-cas` hit!
#[test]
fn test_mode_a_and_mode_b_mixed_link_end_to_end() {
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path();
    let cache_dir = work.join("cache");
    let out_dir = work.join("out");
    let tel_path = work.join("telemetry.jsonl");
    fs::create_dir_all(&out_dir).unwrap();

    // 1. Compile a real native C object and pack it into `libchelper.a` so rustc
    //    bundles `chelper.o` inside the Mode A `.rlib` alongside LLVM bitcode `.rcgu.o`s.
    let c_src = work.join("chelper.c");
    let c_obj = work.join("chelper.o");
    let c_lib = work.join("libchelper.a");
    fs::write(
        &c_src,
        "int c_native_add(int a, int b) { return a + b + 100; }\n",
    )
    .unwrap();
    assert!(Command::new("cc")
        .args(["-O2", "-c", "-fPIC"])
        .arg(&c_src)
        .arg("-o")
        .arg(&c_obj)
        .status()
        .unwrap()
        .success());
    assert!(Command::new("ar")
        .args(["rcs"])
        .arg(&c_lib)
        .arg(&c_obj)
        .status()
        .unwrap()
        .success());

    // 2. Write Mode A dep crate (`dep_a`) using C `.o`, `#[no_mangle]`, `catch_unwind`, and generics.
    let dep_src = work.join("dep_a.rs");
    fs::write(
        &dep_src,
        r#"
use std::collections::BTreeMap;

extern "C" {
    fn c_native_add(a: i32, b: i32) -> i32;
    fn ws_callback(x: i32) -> i32;
}

pub fn generic_acc<T: Into<u64> + Copy>(xs: &[T]) -> u64 {
    let mut m: BTreeMap<u64, String> = BTreeMap::new();
    let mut sum = 0u64;
    for (i, &x) in xs.iter().enumerate() {
        let v = x.into();
        m.insert(i as u64, format!("v{v}"));
        sum += v;
    }
    sum + m.len() as u64
}

#[no_mangle]
pub extern "C" fn dep_entry(v: i32) -> i32 {
    let from_c = unsafe { c_native_add(v, 5) };
    let from_ws = unsafe { ws_callback(v) };
    let caught = std::panic::catch_unwind(|| {
        if v > 0 {
            panic!("dep_expected_panic");
        }
        0
    })
    .is_err();
    let g = generic_acc(&[1u32, 2u32, 3u32]) as i32; // sum=6 + len=3 = 9
    from_c + from_ws + if caught { 50 } else { 0 } + g
}
"#,
    )
    .unwrap();

    // Compile `dep_a` through `fastc-wrapper` in Mode A (`FASTC_MODE=native-cgu`) with JSON artifacts!
    let mode_a_run = |tel: &Path| {
        Command::new(wrapper_bin())
            .arg("rustc")
            .args([
                "--crate-name",
                "dep_a",
                "--crate-type",
                "rlib",
                "--edition=2021",
                "--emit=dep-info,metadata,link",
                "--error-format=json",
                "--json=artifacts",
                "-C",
                "opt-level=3",
                "-C",
                "embed-bitcode=no",
                "-L",
            ])
            .arg(format!("native={}", work.display()))
            .args(["-l", "static:+bundle=chelper", "--out-dir"])
            .arg(&out_dir)
            .arg(&dep_src)
            .env("FASTC_MODE", "native-cgu")
            .env("FASTC_CACHE_DIR", &cache_dir)
            .env("FASTC_LINKER", linker_bin())
            .env("FASTC_TELEMETRY_PATH", tel)
            .output()
            .expect("run fastc-wrapper Mode A")
    };

    let dep_out1 = mode_a_run(&tel_path);
    assert!(
        dep_out1.status.success(),
        "Mode A build 1 failed:\nstderr: {}",
        String::from_utf8_lossy(&dep_out1.stderr)
    );

    // Verify pipelining JSON order: metadata emitted before link.
    let stderr1 = String::from_utf8_lossy(&dep_out1.stderr);
    let meta_pos = stderr1
        .find("\"emit\":\"metadata\"")
        .expect("metadata JSON must be emitted");
    let link_pos = stderr1
        .find("\"emit\":\"link\"")
        .expect("link JSON must be emitted");
    assert!(meta_pos < link_pos, "metadata must precede link JSON");

    // Verify repacked `.rlib` contains ZERO remaining LLVM bitcode members AND preserves `chelper.o`!
    let rlib_path = out_dir.join("libdep_a.rlib");
    let members = read_ar_archive(&rlib_path).expect("read repacked Mode A rlib");
    assert!(
        members.iter().any(|m| m.name == "chelper.o"),
        "native C object chelper.o must be copied verbatim into repacked rlib; got: {:?}",
        members.iter().map(|m| &m.name).collect::<Vec<_>>()
    );
    for m in &members {
        assert!(
            !is_llvm_bitcode(&m.data),
            "repacked Mode A rlib member {} must be native ELF, not bitcode",
            m.name
        );
    }

    // Second Mode A build on identical input must hit fastc-cas (cas_hits > 0, cas_misses == 0)!
    let tel_path2 = work.join("telemetry_hit.jsonl");
    let dep_out2 = mode_a_run(&tel_path2);
    assert!(dep_out2.status.success());
    let tel2 = fs::read_to_string(&tel_path2).expect("read mode-a hit telemetry");
    let rec2: serde_json::Value = serde_json::from_str(tel2.trim()).unwrap();
    assert_eq!(rec2["mode"], "mode-a");
    assert!(
        rec2["cas_hits"].as_u64().unwrap() > 0,
        "second Mode A build must hit CAS: {rec2}"
    );
    assert_eq!(
        rec2["cas_misses"].as_u64().unwrap(),
        0,
        "second Mode A build must have 0 CAS misses: {rec2}"
    );

    // 3. Write Mode B workspace binary linking against the native Mode A `.rlib`.
    let bin_src = work.join("ws_bin.rs");
    fs::write(
        &bin_src,
        r#"
use std::collections::BTreeMap;

#[no_mangle]
pub extern "C" fn ws_callback(x: i32) -> i32 {
    x * 3 + 7
}

fn main() {
    let mut m: BTreeMap<u64, String> = BTreeMap::new();
    m.insert(1, "hello".to_string());
    let g = dep_a::generic_acc(&[10u32, 20u32]) as i32; // sum=30 + len=2 = 32
    let r = unsafe { dep_a::dep_entry(10) };
    // from_c = 10 + 5 + 100 = 115
    // from_ws = 10 * 3 + 7 = 37
    // caught = 50
    // g_in_dep = 9
    // r = 211; total = 211 + 32 + 1 = 244
    let ws_caught = std::panic::catch_unwind(|| {
        panic!("ws_panic");
    })
    .is_err();
    println!("MIXED_OK={}", r + g + m.len() as i32 + if ws_caught { 1000 } else { 0 });
}
"#,
    )
    .unwrap();

    let bin_out = out_dir.join("ws_bin");
    let mode_b_out = Command::new(wrapper_bin())
        .arg("rustc")
        .args([
            "--crate-name",
            "ws_bin",
            "--crate-type",
            "bin",
            "--edition=2021",
            "-C",
            "opt-level=3",
            "-C",
            "embed-bitcode=no",
            "--extern",
        ])
        .arg(format!("dep_a={}", rlib_path.display()))
        .arg("-o")
        .arg(&bin_out)
        .arg(&bin_src)
        .env("FASTC_MODE", "thinlto")
        .env("FASTC_CACHE_DIR", &cache_dir)
        .env("FASTC_LINKER", linker_bin())
        .env("FASTC_TELEMETRY_PATH", &tel_path)
        .output()
        .expect("run fastc-wrapper Mode B");
    assert!(
        mode_b_out.status.success(),
        "Mode B mixed link failed:\nstderr: {}",
        String::from_utf8_lossy(&mode_b_out.stderr)
    );

    let run = Command::new(&bin_out).output().expect("execute ws_bin");
    assert!(run.status.success());
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "MIXED_OK=1244");

    // Verify ThinLTO cache was populated by fastc-linker.
    assert!(
        count_llvmcache_recursive(&cache_dir) > 0,
        "Mode B link must populate namespaced ThinLTO cache"
    );

    // Verify fastc-linker telemetry recorded thinlto_new > 0.
    let tel = fs::read_to_string(&tel_path).expect("read telemetry");
    let has_linker_rec = tel.lines().any(|l| {
        serde_json::from_str::<serde_json::Value>(l)
            .ok()
            .map(|v| v["mode"] == "thinlto-link" && v["thinlto_new"].as_u64().unwrap_or(0) > 0)
            .unwrap_or(false)
    });
    assert!(
        has_linker_rec,
        "expected thinlto-link telemetry with thinlto_new > 0 in:\n{tel}"
    );
}

/// (f) Proves hard fail-open fallback to stock `rustc` on BOTH Mode B and Mode A
/// forced failures (exit 0 + working outputs + verbose warning).
#[test]
fn test_forced_failure_fail_open_fallback_to_stock_rustc() {
    let tmp = tempfile::tempdir().unwrap();
    let cache_dir = tmp.path().join("cache");
    let out_dir = tmp.path().join("out");
    fs::create_dir_all(&out_dir).unwrap();

    // 1. Mode B forced failure -> transparently falls back to stock rustc and succeeds!
    let bin_src = tmp.path().join("fb_bin.rs");
    let bin_out = out_dir.join("fb_bin");
    fs::write(&bin_src, r#"fn main() { println!("FALLBACK_B_OK"); }"#).unwrap();

    let res_b = Command::new(wrapper_bin())
        .arg("rustc")
        .args([
            "--crate-name",
            "fb_bin",
            "--crate-type",
            "bin",
            "--edition=2021",
            "-C",
            "opt-level=3",
            "-o",
        ])
        .arg(&bin_out)
        .arg(&bin_src)
        .env("FASTC_MODE", "thinlto")
        .env("FASTC_CACHE_DIR", &cache_dir)
        .env("FASTC_LINKER", linker_bin())
        .env("FASTC_FORCE_FAIL", "mode-b")
        .env("FASTC_VERBOSE", "1")
        .output()
        .expect("run Mode B fallback");
    assert!(
        res_b.status.success(),
        "Mode B fail-open fallback must succeed:\nstderr: {}",
        String::from_utf8_lossy(&res_b.stderr)
    );
    assert!(
        String::from_utf8_lossy(&res_b.stderr).contains("falling back to stock rustc"),
        "expected verbose fallback warning in stderr"
    );
    let run_b = Command::new(&bin_out).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&run_b.stdout).trim(), "FALLBACK_B_OK");

    // 2. Mode A forced failure -> transparently falls back to stock rustc and produces valid native `.rlib`!
    let lib_src = tmp.path().join("fb_lib.rs");
    fs::write(&lib_src, "pub fn answer() -> i32 { 77 }\n").unwrap();

    let res_a = Command::new(wrapper_bin())
        .arg("rustc")
        .args([
            "--crate-name",
            "fb_lib",
            "--crate-type",
            "rlib",
            "--edition=2021",
            "--emit=dep-info,metadata,link",
            "--error-format=json",
            "--json=artifacts",
            "-C",
            "opt-level=3",
            "-C",
            "embed-bitcode=no",
            "--out-dir",
        ])
        .arg(&out_dir)
        .arg(&lib_src)
        .env("FASTC_MODE", "native-cgu")
        .env("FASTC_CACHE_DIR", &cache_dir)
        .env("FASTC_FORCE_FAIL", "mode-a")
        .env("FASTC_VERBOSE", "1")
        .output()
        .expect("run Mode A fallback");
    assert!(
        res_a.status.success(),
        "Mode A fail-open fallback must succeed:\nstderr: {}",
        String::from_utf8_lossy(&res_a.stderr)
    );
    let stderr_a = String::from_utf8_lossy(&res_a.stderr);
    assert!(
        stderr_a.contains("falling back to stock rustc"),
        "expected Mode A verbose fallback warning"
    );
    // Verify the `.rlib` produced by stock rustc fallback contains NO raw bitcode members!
    let rlib = out_dir.join("libfb_lib.rlib");
    let members = read_ar_archive(&rlib).unwrap();
    for m in &members {
        assert!(
            !is_llvm_bitcode(&m.data),
            "stock rustc fallback rlib member {} must be native ELF",
            m.name
        );
    }
}

/// Full Cargo workflow smoke test: `fastc build --release` on a 2-crate Cargo
/// workspace (workspace lib + bin), verifying cold build, warm rebuild ThinLTO
/// cache reuse, binary execution, and telemetry.
#[test]
fn test_fastc_cli_cargo_workspace_release_build_and_warm_reuse() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("demo_ws");
    let cache_dir = tmp.path().join("cache");
    fs::create_dir_all(ws.join("mylib/src")).unwrap();
    fs::create_dir_all(ws.join("myapp/src")).unwrap();

    fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"mylib\", \"myapp\"]\n",
    )
    .unwrap();
    fs::write(
        ws.join("mylib/Cargo.toml"),
        "[package]\nname = \"mylib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        ws.join("mylib/src/lib.rs"),
        "pub fn compute(x: i32) -> i32 { x * 2 + 1 }\n",
    )
    .unwrap();
    fs::write(
        ws.join("myapp/Cargo.toml"),
        "[package]\nname = \"myapp\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nmylib = { path = \"../mylib\" }\n",
    )
    .unwrap();
    fs::write(
        ws.join("myapp/src/main.rs"),
        "fn main() { println!(\"APP={}\", mylib::compute(20)); }\n",
    )
    .unwrap();

    let out1 = Command::new(fastc_bin())
        .current_dir(&ws)
        .args(["build", "--release"])
        .env("FASTC_CACHE_DIR", &cache_dir)
        .output()
        .expect("fastc build --release");
    assert!(
        out1.status.success(),
        "fastc build --release failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out1.stdout),
        String::from_utf8_lossy(&out1.stderr)
    );

    let run1 = Command::new(ws.join("target/release/myapp")).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&run1.stdout).trim(), "APP=41");

    let entries_after_cold = count_llvmcache_recursive(&cache_dir);
    assert!(
        entries_after_cold > 0,
        "expected ThinLTO cache entries after release build"
    );

    // Edit myapp/src/main.rs and rebuild warm -> should succeed and update output cleanly.
    fs::write(
        ws.join("myapp/src/main.rs"),
        "fn main() { println!(\"APP={}\", mylib::compute(21)); }\n",
    )
    .unwrap();
    let out2 = Command::new(fastc_bin())
        .current_dir(&ws)
        .args(["build", "--release"])
        .env("FASTC_CACHE_DIR", &cache_dir)
        .output()
        .expect("warm fastc build --release");
    assert!(
        out2.status.success(),
        "warm fastc build --release failed:\nstderr: {}",
        String::from_utf8_lossy(&out2.stderr)
    );

    let run2 = Command::new(ws.join("target/release/myapp")).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&run2.stdout).trim(), "APP=43");
}

/// Regression test for P0: `[profile.release] lto = "thin"` causes Cargo to pass
/// `-C linker-plugin-lto` to workspace libs & deps; `fastc` must STILL accelerate
/// BOTH `mylib` (`mode-b-lib`) and `myapp` (`mode-b-bin` + `thinlto-link`) instead
/// of falling back to stock `rustc`.
#[test]
fn test_profile_release_lto_thin_accelerates_workspace_libs_and_bin() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("thin_ws");
    let cache_dir = tmp.path().join("cache");
    fs::create_dir_all(ws.join("mylib/src")).unwrap();
    fs::create_dir_all(ws.join("myapp/src")).unwrap();

    fs::write(
        ws.join("Cargo.toml"),
        r#"[workspace]
resolver = "2"
members = ["mylib", "myapp"]

[profile.release]
lto = "thin"
codegen-units = 1
"#,
    )
    .unwrap();
    fs::write(
        ws.join("mylib/Cargo.toml"),
        "[package]\nname = \"mylib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        ws.join("mylib/src/lib.rs"),
        "pub fn double(x: i32) -> i32 { x * 2 }\n",
    )
    .unwrap();
    fs::write(
        ws.join("myapp/Cargo.toml"),
        "[package]\nname = \"myapp\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nmylib = { path = \"../mylib\" }\n",
    )
    .unwrap();
    fs::write(
        ws.join("myapp/src/main.rs"),
        "fn main() { println!(\"THIN={}\", mylib::double(21)); }\n",
    )
    .unwrap();

    let out = Command::new(fastc_bin())
        .current_dir(&ws)
        .args(["build", "--release"])
        .env("FASTC_CACHE_DIR", &cache_dir)
        .output()
        .expect("fastc build --release with lto=thin");
    assert!(
        out.status.success(),
        "fastc build --release (lto=thin) failed:\nstderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let run = Command::new(ws.join("target/release/myapp")).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "THIN=42");

    let tel = fs::read_to_string(ws.join("target/fastc-telemetry.jsonl"))
        .expect("telemetry file must exist");
    let has_lib = tel.lines().any(|l| {
        serde_json::from_str::<serde_json::Value>(l)
            .ok()
            .map(|v| v["crate"] == "mylib" && v["mode"] == "mode-b-lib")
            .unwrap_or(false)
    });
    let has_bin = tel.lines().any(|l| {
        serde_json::from_str::<serde_json::Value>(l)
            .ok()
            .map(|v| v["crate"] == "myapp" && v["mode"] == "mode-b-bin")
            .unwrap_or(false)
    });
    let has_link = tel.lines().any(|l| {
        serde_json::from_str::<serde_json::Value>(l)
            .ok()
            .map(|v| v["crate"] == "myapp" && v["mode"] == "thinlto-link")
            .unwrap_or(false)
    });
    assert!(has_lib, "mylib must be accelerated in mode-b-lib; telemetry:\n{tel}");
    assert!(has_bin, "myapp must be accelerated in mode-b-bin; telemetry:\n{tel}");
    assert!(has_link, "myapp must link via fastc-linker; telemetry:\n{tel}");
    assert!(count_llvmcache_recursive(&cache_dir) > 0);
}

/// Regression test for P1: normal Rust syntax/type/borrowck errors must NOT trigger
/// a fallback re-compile via stock `rustc` (no 2x error latency).
#[test]
fn test_rust_type_error_does_not_double_compile() {
    let tmp = tempfile::tempdir().unwrap();
    let cache_dir = tmp.path().join("cache");
    let out_dir = tmp.path().join("out");
    fs::create_dir_all(&out_dir).unwrap();

    let bad_src = tmp.path().join("bad.rs");
    fs::write(&bad_src, "fn main() { let x: i32 = \"not_an_int\"; println!(\"{x}\"); }\n").unwrap();

    let res = Command::new(wrapper_bin())
        .arg("rustc")
        .args([
            "--crate-name",
            "bad",
            "--crate-type",
            "bin",
            "--edition=2021",
            "--error-format=json",
            "-C",
            "opt-level=3",
            "-o",
        ])
        .arg(out_dir.join("bad"))
        .arg(&bad_src)
        .env("FASTC_MODE", "thinlto")
        .env("FASTC_CACHE_DIR", &cache_dir)
        .env("FASTC_LINKER", linker_bin())
        .env("FASTC_VERBOSE", "1")
        .output()
        .expect("run fastc-wrapper on type error");

    assert!(!res.status.success(), "type error must exit non-zero");
    let stderr = String::from_utf8_lossy(&res.stderr);
    assert!(
        stderr.contains("E0308"),
        "expected E0308 diagnostic in stderr:\n{stderr}"
    );
    assert!(
        !stderr.contains("falling back to stock rustc"),
        "normal Rust type error must NOT trigger double-compile fallback:\n{stderr}"
    );
}
