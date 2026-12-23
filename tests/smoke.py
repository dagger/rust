#!/usr/bin/env python3
"""Exercise an installed Cargo module using a matching Dagger CLI and engine."""
import ctypes
import json
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import zlib

from harness import DEFAULT_IMAGE, MODULE_ROOT, TestWorkspace, common_parser, strip_ansi

LIBRARY = '''include!(concat!(env!("OUT_DIR"), "/value.rs"));

/// A file of the root package, read from outside this package.
pub const NOTE: &str = include_str!("../../NOTE.txt");

/// The same file, reached through a symlink in this package.
pub const LINKED: &str = include_str!("../LINKED.txt");

/// Returns the value the build script generated.
///
/// ```
/// assert_eq!(smoke_lib::value(), 40);
/// ```
pub fn value() -> u32 {
    let mut buffer = itoa::Buffer::new();
    buffer.format(BUILT).parse().unwrap()
}
'''

# The cfg_if! macro, as a workspace package that patches the registry's.
CFG_IF = '''#![no_std]

#[macro_export]
macro_rules! cfg_if {
    ($(
        if #[cfg($meta:meta)] { $($tokens:tt)* }
    ) else * else {
        $($tokens2:tt)*
    }) => {
        $crate::cfg_if! {
            @__items
            () ;
            $( ( ($meta) ($($tokens)*) ), )*
            ( () ($($tokens2)*) ),
        }
    };
    (
        if #[cfg($i_met:meta)] { $($i_tokens:tt)* }
        $(
            else if #[cfg($e_met:meta)] { $($e_tokens:tt)* }
        )*
    ) => {
        $crate::cfg_if! {
            @__items
            () ;
            ( ($i_met) ($($i_tokens)*) ),
            $( ( ($e_met) ($($e_tokens)*) ), )*
            ( () () ),
        }
    };
    (@__items ($($not:meta,)*) ; ) => {};
    (@__items ($($not:meta,)*) ; ( ($($m:meta),*) ($($tokens:tt)*) ), $($rest:tt)*) => {
        #[cfg(all($($m,)* not(any($($not),*))))] $crate::cfg_if! { @__identity $($tokens)* }
        $crate::cfg_if! { @__items ($($not,)* $($m,)*) ; $($rest)* }
    };
    (@__identity $($tokens:tt)*) => {
        $($tokens)*
    };
}
'''

APP = '''fn main() {
    println!("{}", smoke_lib::value() + smoke_macro::two!());
}

#[test]
fn value() {
    assert_eq!(smoke_lib::value(), 40);
}
'''


def main():
    parser = common_parser(__doc__)
    parser.add_argument("--keep-project", action="store_true", help="leave the test project in the output directory")
    args = parser.parse_args()
    args.output = args.output.resolve()
    args.output.mkdir(parents=True, exist_ok=False)
    results = []

    # The build path holds no mutable state: every result is on the DAG.
    for path in sorted(MODULE_ROOT.glob("*.dang")):
        assert "cacheVolume" not in path.read_text()

    with tempfile.TemporaryDirectory(prefix="dagger-rust-smoke-") as tmp:
        project = args.output / "project" if args.keep_project else Path(tmp)
        if args.keep_project:
            project.mkdir()
        ws = TestWorkspace(project, args.cli, args.engine, args.output, identity="smoke", timeout=900)
        write, configure = ws.write, ws.configure
        ws.init_git()

        ws.write_files({
            ".gitignore": "target\n",
            "Cargo.toml": '[workspace]\nmembers = ["lib", "macro", "app"]\nresolver = "2"\n',
            "lib/Cargo.toml": '[package]\nname = "smoke-lib"\nversion = "0.1.0"\nedition = "2021"\n[dependencies]\nitoa = "1"\n',
            "lib/build.rs": (
                'fn main() {\n    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());\n'
                '    std::fs::write(out.join("value.rs"), "pub const BUILT: u32 = 40;\\n").unwrap();\n}\n'
            ),
            "lib/src/lib.rs": LIBRARY,
            "NOTE.txt": "note\n",
            "lib/tests/note.rs": (
                '#[test]\nfn reads_the_note() {\n    assert_eq!(smoke_lib::NOTE.trim(), "note");\n'
                '    assert_eq!(smoke_lib::LINKED.trim(), "note");\n}\n'
            ),
            "lib/tests/workspace.rs": (
                '#[test]\nfn reads_another_package_when_it_runs() {\n'
                '    let package = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));\n'
                '    let manifest = std::fs::read_to_string(package.join("../app/Cargo.toml")).unwrap();\n'
                '    assert!(manifest.contains("smoke-app"));\n}\n'
            ),
            "macro/Cargo.toml": '[package]\nname = "smoke-macro"\nversion = "0.1.0"\nedition = "2021"\n[lib]\nproc-macro = true\n',
            "macro/src/lib.rs": 'use proc_macro::TokenStream;\n#[proc_macro]\npub fn two(_: TokenStream) -> TokenStream {\n    "2".parse().unwrap()\n}\n',
            "macro/README.md": "A macro.\n",
            "macro/tests/readme.rs": '#[test]\nfn names_the_readme_beside_the_manifest() {\n    assert_eq!(env!("CARGO_PKG_README"), "README.md");\n}\n',
            "app/Cargo.toml": (
                '[package]\nname = "smoke-app"\nversion = "0.1.0"\nedition = "2021"\n[dependencies]\n'
                'smoke-lib = { path = "../lib" }\nsmoke-macro = { path = "../macro" }\n'
            ),
            "app/src/main.rs": APP,
            "app/tests/cli.rs": (
                'use std::process::Command;\n\n#[test]\nfn prints_the_answer() {\n'
                '    let output = Command::new(env!("CARGO_BIN_EXE_smoke-app")).output().unwrap();\n'
                '    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "42");\n}\n'
            ),
        })
        (project / "lib/LINKED.txt").symlink_to("../NOTE.txt")

        def run(label, command, success=True):
            code, log_path = ws.dagger(label, *command, expect=None)
            results.append({"case": label, "command": command, "exit_code": code, "expected_success": success})
            (args.output / "results.json").write_text(json.dumps(results, indent=2) + "\n")
            if (code == 0) != success:
                print("\n".join(log_path.read_text(errors="replace").splitlines()[-60:]), flush=True)
                raise AssertionError(f"{label}: exit code {code}; full log: {log_path}")
            print(f"PASS {label}", flush=True)
            return log_path

        def check(label, name, success=True):
            cmd = (["api", "call", "rust", "build"] if name == "build"
                   else ["check", f"rust/{name}"] if "/" in name
                   else ["check", "--rust", f"--check={name}"])
            run(label, cmd, success)

        def built(label, function, expected, binary="debug/smoke-app"):
            output = args.output / label
            run(label, ["api", "call", "rust", function, "export", "--path", str(output)])
            actual = subprocess.check_output([str(output / binary)], text=True).strip()
            assert actual == str(expected), (label, actual, expected)
            return output

        def broken(label, name, path, source, repaired):
            write(path, source)
            check(label + "-fails", name, False)
            write(path, repaired)
            check(label + "-repaired", name)

        def shown(label, text):
            log = (args.output / (label + ".log")).read_text(errors="replace")
            assert text in log, (label, "does not show", text)

        run("matching-cli-version", ["version"])
        run("install-module", ["module", "install", "--name", "rust", str(MODULE_ROOT)])
        assert "[modules.rust]" in ws.read("dagger.toml")

        configure("locked = true")
        check("locked-requires-lockfile", "build", False)
        configure()
        run("generate-lockfile", ["generate", "--rust", "-y"])
        assert (project / "Cargo.lock").is_file()
        assert not (project / "target").exists()
        configure("locked = true")

        run("all-checks", ["check", "--rust"])
        listed = run("list-checks", ["check", "-l", "--all", "--rust"]).read_text(errors="replace")
        assert "rust/check" in listed or "check" in listed, listed
        assert "rust/build" not in listed and not any(
            cols[0] == "build" or (len(cols) > 1 and cols[1] == "build")
            for cols in (line.split() for line in listed.splitlines()) if cols
        ), listed
        built("artifacts", "artifacts", 42)
        built("development-without-commit", "dev-artifacts", 42)

        broken("invalid-source", "check", "lib/src/lib.rs",
               LIBRARY + '\ncompile_error!("invalid source tripwire");\n', LIBRARY)
        shown("invalid-source-fails", "invalid source tripwire")
        shown("invalid-source-fails", "lib/src/lib.rs")
        broken("unit-test", "test", "app/src/main.rs", APP.replace("value(), 40", "value(), 41"), APP)
        broken("doctest", "test", "lib/src/lib.rs", LIBRARY.replace("value(), 40);\n/// ```", "value(), 41);\n/// ```"), LIBRARY)
        broken("integration-test", "test", "app/src/main.rs", APP.replace("two!());", "two!() + 1);"), APP)
        shown("integration-test-fails", "assertion")
        shown("integration-test-fails", "app/tests/cli.rs")
        broken("outside-file", "test", "NOTE.txt", "changed\n", "note\n")
        lint = APP + '\n#[deny(clippy::needless_return)]\npub fn lint() -> u32 {\n    return 1;\n}\n'
        write("app/src/main.rs", lint)
        check("lint-passes-check", "check")
        broken("clippy", "clippy", "app/src/main.rs", lint, APP)
        broken("format", "fmt/stale", "app/src/main.rs", APP.replace("fn main() {\n", "fn main()   {\n"), APP)
        write("app/src/main.rs", APP.replace("fn main() {\n", "fn main()   {\n"))
        check("format-dirty-before-generate", "fmt/stale", False)
        run("format-generate", ["generate", "--rust", "--generator=fmt", "-y"])
        assert "fn main() {\n" in ws.read("app/src/main.rs")
        check("format-clean-after-generate", "fmt/stale")

        # Per-crate test isolation: failures in one crate must leave healthy crates intact.
        run("one-crate-tests", ["check", "--rust", "--rust-crate=smoke-lib"])
        write("app/src/main.rs", APP.replace("value(), 40", "value(), 41"))
        run("other-crate-failing-test", ["check", "--rust", "--rust-crate=smoke-lib"])
        run("failing-crate-tests", ["check", "--rust", "--rust-crate=smoke-app"], False)
        write("app/src/main.rs", APP + '\ncompile_error!("only the app is broken");\n')
        run("shared-test-build-failure", ["check", "--rust", "--check=test", "--progress=plain", "-vvv"], False)
        shown("shared-test-build-failure", "only the app is broken")
        trace = strip_ansi((args.output / "shared-test-build-failure.log").read_text())
        assert re.search(r"dag://\?\S*rust-crate=smoke-lib\b\S* (?:DONE|CACHED) \[", trace), \
            "healthy package lost its result:\n" + "\n".join(trace.splitlines()[-50:])
        run("other-crate-compile-error", ["check", "--rust", "--rust-crate=smoke-lib"])
        run("two-healthy-crates", ["check", "--rust", "--rust-crate=smoke-lib", "--rust-crate=smoke-macro"])
        run("broken-crate-tests", ["check", "--rust", "--rust-crate=smoke-app"], False)
        write("app/src/main.rs", APP)
        run("crate-tests-repaired", ["check", "--rust", "--rust-crate=smoke-app"])

        # Dependency feature activated only when requesting package is selected.
        lib_manifest, app_manifest = ws.read("lib/Cargo.toml"), ws.read("app/Cargo.toml")
        ws.write_files({
            "lib/Cargo.toml": lib_manifest + '\n[features]\nfrom-app = []\n',
            "app/Cargo.toml": app_manifest.replace('path = "../lib"', 'path = "../lib", features = ["from-app"]'),
            "lib/src/lib.rs": LIBRARY + '\n#[cfg(all(test, feature = "from-app"))]\ncompile_error!("feature selected by app");\n',
        })
        for names in [("lib", "app", "macro"), ("lib",), ("app",), ("lib", "app"),
                      ("macro",), ("macro", "app"), ("lib", "macro")]:
            label = "package-feature-" + "-".join(names)
            fails = "lib" in names and "app" in names
            run(label, ["check", "--rust", *[f"--rust-crate=smoke-{n}" for n in names]], not fails)
            if fails:
                shown(label, "feature selected by app")
        write("lib/src/lib.rs", LIBRARY)
        run("package-feature-repaired", ["check", "--rust", "--check=test"])
        ws.write_files({"lib/Cargo.toml": lib_manifest, "app/Cargo.toml": app_manifest})

        # Strict non-unified mode preserves per-selection CARGO_PRIMARY_PACKAGE visibility.
        configure("locked = true", "unifyFeatures = false")
        ws.write_files({
            "lib/src/lib.rs": LIBRARY + '\npub const PRIMARY: bool = option_env!("CARGO_PRIMARY_PACKAGE").is_some();\n',
            "app/src/main.rs": APP + '\n#[test]\nfn library_is_a_dependency() {\n    assert!(!smoke_lib::PRIMARY, "library compiled as a primary package");\n}\n',
        })
        app_tests = ["check", "--rust", "--rust-crate=smoke-app"]
        run("primary-as-dependency", app_tests)
        run("primary-in-workspace", ["check", "--rust", "--check=test"], False)
        shown("primary-in-workspace", "library compiled as a primary package")
        run("primary-as-dependency-again", app_tests)
        configure("locked = true")
        ws.write_files({"lib/src/lib.rs": LIBRARY, "app/src/main.rs": APP})

        # Commit baseline (including dagger.toml so git checkout restores locked = true).
        ws.commit("base", exclude_dagger=False)
        built("development-at-head", "dev-artifacts", 42)
        run("all-checks-at-head", ["check", "--rust"])
        write("lib/src/lib.rs", LIBRARY.replace("format(BUILT)", "format(BUILT + 2)"))
        built("development-library-edit", "dev-artifacts", 44)
        check("library-edit-fails-tests", "test", False)
        write("lib/src/lib.rs", LIBRARY)
        built("development-revert", "dev-artifacts", 42)
        write("app/src/main.rs", APP.replace("two!());", "two!() + 3);"))
        built("development-binary-edit", "dev-artifacts", 45)
        built("artifacts-binary-edit", "artifacts", 45)
        write("app/src/main.rs", APP)

        # Add a crate and a dependency after the commit.
        ws.write_files({
            "Cargo.toml": '[workspace]\nmembers = ["lib", "macro", "app", "extra"]\nresolver = "2"\n',
            "extra/Cargo.toml": '[package]\nname = "smoke-extra"\nversion = "0.1.0"\nedition = "2021"\n',
            "extra/src/lib.rs": "pub fn bonus() -> u32 {\n    8\n}\n",
            "app/Cargo.toml": ws.read("app/Cargo.toml") + 'smoke-extra = { path = "../extra" }\n',
            "app/src/main.rs": APP.replace("two!());", "two!() + smoke_extra::bonus());"),
        })
        configure()
        run("generate-lockfile-for-new-crate", ["generate", "--rust", "-y"])
        configure("locked = true")
        built("development-new-crate", "dev-artifacts", 50)
        check("new-crate-fails-integration-test", "test", False)
        ws.reset("extra")
        built("development-after-reset", "dev-artifacts", 42)

        # Tracked files matching .gitignore remain inputs; untracked ignored files stay excluded.
        ws.write_files({
            ".gitignore": "target\n*.snap\n",
            "lib/tests/data/expected.snap": "note\n",
            "lib/tests/snapshot.rs": (
                '#[test]\nfn reads_a_tracked_file_that_an_ignore_rule_names() {\n'
                '    let data = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");\n'
                '    assert_eq!(std::fs::read_to_string(data.join("expected.snap")).unwrap().trim(), "note");\n'
                '    assert!(!data.join("local.snap").exists(), "an ignored file that Git does not track was loaded");\n}\n'
            ),
        })
        ws.git("add", "--force", ".gitignore", "lib/tests")
        write("lib/tests/data/local.snap", "scratch\n")
        check("tracked-ignored-file", "test")
        # Regression: trackedIgnored must honor `base` instead of pulling `image`.
        run("tracked-ignored-custom-base", [
            "api", "call", "rust", "--image", "invalid.local/never-pulled:0", "--base", DEFAULT_IMAGE, "test",
        ])
        write("lib/tests/data/expected.snap", "changed\n")
        check("tracked-ignored-edit-fails", "test", False)
        ws.git("reset", "--quiet", "--hard")
        ws.git("clean", "--quiet", "-fd", "lib/tests/data")

        # Root package reading member files via single-line, multiline, and concat!(env!(...)) include_str!.
        long = "a-name-too-long-for-the-line-of-its-macro-which-rustfmt-moves-to-the-next.txt"
        ws.write_files({
            "Cargo.toml": ws.read("Cargo.toml") + '[package]\nname = "smoke-root"\nversion = "0.1.0"\nedition = "2021"\n',
            "lib/data/one.txt": "one\n",
            f"macro/data/{long}": "two\n",
            "app/data/three.txt": "three\n",
            "src/lib.rs": (
                f'pub const ONE: &str = include_str!("../lib/data/one.txt");\n'
                f'pub const TWO: &str = include_str!(\n    "../macro/data/{long}"\n);\n'
                f'pub const THREE: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/app/data/three.txt"));\n\n'
                '#[test]\nfn reads_the_members() {\n    assert_eq!([ONE.trim(), TWO.trim(), THREE.trim()], ["one", "two", "three"]);\n}\n'
            ),
        })
        configure()
        run("generate-lockfile-for-root-package", ["generate", "--rust", "-y"])
        configure("locked = true")
        check("root-package-reads-members", "test")
        check("root-package-builds", "build")
        for path, text in (("lib/data/one.txt", "one"), (f"macro/data/{long}", "two"), ("app/data/three.txt", "three")):
            broken("root-package-reads-" + text, "test", path, "edited\n", text + "\n")
        ws.reset("src", "lib/data", "macro/data", "app/data")
        built("development-after-root-reset", "dev-artifacts", 42)

        # Registry crate depending back on a workspace [patch.crates-io] package.
        library_manifest = ws.read("lib/Cargo.toml")
        ws.write_files({
            "Cargo.toml": '[workspace]\nmembers = ["lib", "macro", "app", "cfg-if"]\nresolver = "2"\n[patch.crates-io]\ncfg-if = { path = "cfg-if" }\n',
            "cfg-if/Cargo.toml": '[package]\nname = "cfg-if"\nversion = "1.0.0"\nedition = "2018"\n',
            "cfg-if/src/lib.rs": CFG_IF,
            "lib/Cargo.toml": library_manifest + 'crc32fast = "1"\n',
            "lib/src/lib.rs": LIBRARY.replace("buffer.format(BUILT)", 'buffer.format(BUILT + (crc32fast::hash(b"dagger") % 7))'),
        })
        configure()
        run("generate-lockfile-for-patched-crate", ["generate", "--rust", "-y"])
        configure("locked = true")
        expected = 42 + zlib.crc32(b"dagger") % 7
        built("development-registry-depends-back", "dev-artifacts", expected)
        built("artifacts-registry-depends-back", "artifacts", expected)
        check("registry-depends-back-build", "build")
        ws.reset("cfg-if")
        built("development-after-second-reset", "dev-artifacts", 42)

        # Features, profiles, and explicit target selection.
        ws.write_files({
            "lib/Cargo.toml": library_manifest + '[features]\ndefault = ["base"]\nbase = []\nextra = []\n',
            "lib/src/lib.rs": LIBRARY.replace(
                "buffer.format(BUILT)",
                'buffer.format(BUILT + if cfg!(feature = "extra") { 100 } else { 0 } + if cfg!(feature = "base") { 0 } else { 1000 })',
            ),
            "app/Cargo.toml": ws.read("app/Cargo.toml").replace(
                'smoke-lib = { path = "../lib" }', 'smoke-lib = { path = "../lib", default-features = false }',
            ),
        })
        built("default-features", "artifacts", 42)
        configure("locked = true", 'features = ["smoke-lib/extra"]')
        built("named-feature", "artifacts", 142)
        built("named-feature-development", "dev-artifacts", 142)
        configure("locked = true", "allFeatures = true")
        built("all-features", "artifacts", 142)
        configure("locked = true", "noDefaultFeatures = true")
        built("no-default-features", "artifacts", 1042)
        configure("locked = true", 'cargoProfile = "release"')
        built("release-profile", "artifacts", 42, "release/smoke-app")
        check("release-profile-tests", "test")
        configure("locked = true", 'target = "x86_64-unknown-linux-gnu"')
        built("explicit-target", "artifacts", 42, "x86_64-unknown-linux-gnu/debug/smoke-app")
        built("explicit-target-development", "dev-artifacts", 42, "x86_64-unknown-linux-gnu/debug/smoke-app")
        check("explicit-target-tests", "test")
        configure("locked = true")
        ws.reset()

        # Target kinds (harness=false test/bench, example, cdylib/staticlib) and git dependency.
        plain = 'fn main() {\n    assert_eq!(smoke_lib::value(), 40);\n    println!("plain test ran");\n}\n'
        example = 'fn main() {\n    println!("{}", smoke_lib::value());\n}\n'
        ws.write_files({
            "Cargo.toml": '[workspace]\nmembers = ["lib", "macro", "app", "ffi", "gituser"]\nresolver = "2"\n',
            "lib/Cargo.toml": library_manifest + '[[test]]\nname = "plain"\nharness = false\n[[bench]]\nname = "speed"\nharness = false\n',
            "lib/tests/plain.rs": plain,
            "lib/benches/speed.rs": 'fn main() {\n    let _ = smoke_lib::value();\n}\n',
            "app/examples/hello.rs": example,
            "ffi/Cargo.toml": '[package]\nname = "smoke-ffi"\nversion = "0.1.0"\nedition = "2021"\n[lib]\ncrate-type = ["cdylib", "staticlib", "rlib"]\n',
            "ffi/src/lib.rs": '#[no_mangle]\npub extern "C" fn smoke_ffi_answer() -> u32 {\n    42\n}\n',
            "gituser/Cargo.toml": (
                '[package]\nname = "smoke-gituser"\nversion = "0.1.0"\nedition = "2021"\n[dependencies]\n'
                'itoa = { git = "https://github.com/dtolnay/itoa", rev = "c4bdcb1e7d903a56312ca501109d13621170904d" }\n'
            ),
            "gituser/src/lib.rs": 'pub fn seven() -> String {\n    itoa::Buffer::new().format(7u32).to_string()\n}\n\n#[test]\nfn formats() {\n    assert_eq!(seven(), "7");\n}\n',
        })
        configure()
        run("generate-lockfile-for-target-kinds", ["generate", "--rust", "-y"])
        configure("locked = true")
        run("target-kinds-all-checks", ["check", "--rust"])
        libraries = built("target-kinds-artifacts", "artifacts", 42)
        assert ctypes.CDLL(str(libraries / "debug/libsmoke_ffi.so")).smoke_ffi_answer() == 42
        assert (libraries / "debug/libsmoke_ffi.a").stat().st_size > 0
        broken("harness-less-test", "test", "lib/tests/plain.rs", plain.replace("value(), 40", "value(), 41"), plain)
        write("app/examples/hello.rs", example.replace("smoke_lib::value()", "smoke_lib::missing()"))
        check("broken-example-fails-tests", "test", False)
        check("broken-example-passes-build", "build")
        write("app/examples/hello.rs", example)
        check("example-repaired", "test")
        ws.reset("ffi", "gituser", "app/examples", "lib/benches", "lib/tests/plain.rs")
        built("development-after-third-reset", "dev-artifacts", 42)

        # Build script reading a real source file.
        ws.write_files({
            "lib/src/build_input.rs": "pub const INPUT: u32 = 40;\n",
            "lib/build.rs": (
                'fn main() {\n    println!("cargo:rerun-if-changed=src/build_input.rs");\n'
                '    let input = std::fs::read_to_string("src/build_input.rs").unwrap();\n'
                '    let value = if input.contains("40") { "40" } else { "0" };\n'
                '    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());\n'
                '    std::fs::write(out.join("value.rs"), format!("pub const BUILT: u32 = {value};")).unwrap();\n}\n'
            ),
        })
        built("build-script-reads-source", "artifacts", 42)
        write("lib/src/build_input.rs", "pub const INPUT: u32 = 0;\n")
        built("build-script-source-edited", "artifacts", 2)
        ws.reset()
        ws.unlink("lib/src/build_input.rs")

        # Build script depending on a workspace crate.
        ws.write_files({
            "Cargo.toml": '[workspace]\nmembers = ["lib", "macro", "app", "buildhelp"]\nresolver = "2"\n',
            "buildhelp/Cargo.toml": '[package]\nname = "smoke-buildhelp"\nversion = "0.1.0"\nedition = "2021"\n',
            "buildhelp/src/lib.rs": "pub fn answer() -> u32 {\n    40\n}\n",
            "lib/Cargo.toml": library_manifest + '[build-dependencies]\nsmoke-buildhelp = { path = "../buildhelp" }\n',
            "lib/build.rs": (
                'fn main() {\n    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());\n'
                '    let value = format!("pub const BUILT: u32 = {};\\n", smoke_buildhelp::answer());\n'
                '    std::fs::write(out.join("value.rs"), value).unwrap();\n}\n'
            ),
        })
        configure()
        run("generate-lockfile-for-build-dependency", ["generate", "--rust", "-y"])
        configure("locked = true")
        built("build-script-needs-workspace-crate", "artifacts", 42)
        check("build-script-needs-workspace-crate-tests", "test")
        ws.reset("buildhelp")
        built("development-after-fourth-reset", "dev-artifacts", 42)

        # Test runtime environment: CARGO_TARGET_TMPDIR, hard-linking current_exe, and Cargo runner.
        write("app/tests/temporary.rs", '#[test]\nfn cargo_creates_the_target_tmpdir() {\n    let temp = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"));\n    std::fs::write(temp.join("fixture"), "present").unwrap();\n}\n')
        check("test-target-temporary-directory", "test")
        ws.unlink("app/tests/temporary.rs")

        write("app/tests/itself.rs", '#[test]\nfn links_itself_beside_itself() {\n    let exe = std::env::current_exe().unwrap();\n    let link = exe.with_extension("linked");\n    std::fs::hard_link(&exe, &link).unwrap();\n    std::fs::remove_file(link).unwrap();\n}\n')
        check("test-links-itself", "test")
        ws.unlink("app/tests/itself.rs")

        # Regression: internal CARGO_TARGET_DIR=/t must not leak into test binaries, while
        # explicit packageEnv overrides are honored, and PID 1 init reaps grandchild zombies.
        write("app/tests/env_and_reap.rs", '''use std::process::Command;
use std::time::{Duration, Instant};

extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

#[test]
fn cargo_target_dir_matches_expectation() {
    match std::env::var("EXPECT_CTD").ok().as_deref() {
        Some(expected) => assert_eq!(std::env::var("CARGO_TARGET_DIR").as_deref(), Ok(expected)),
        None => assert!(std::env::var("CARGO_TARGET_DIR").is_err(), "internal CARGO_TARGET_DIR leaked"),
    }
}

#[test]
fn reparented_grandchild_zombie_is_reaped() {
    let out = Command::new("sh")
        .args(["-c", "setsid sh -c 'sleep 300 >/dev/null 2>&1 & echo $!; kill -9 $$'"])
        .output()
        .unwrap();
    let gpid: i32 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
    unsafe { kill(gpid, 9); }
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if unsafe { kill(gpid, 0) } != 0 {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("reparented grandchild {gpid} stayed unreaped (zombie) under PID 1");
}
''')
        configure("locked = true", 'testFilter = "cargo_target_dir_matches_expectation"')
        run("test-cargo-target-dir-unset", ["check", "--rust", "--rust-crate=smoke-app"])
        configure("locked = true", 'packageEnv = ["smoke-app:CARGO_TARGET_DIR=/custom/t", "smoke-app:EXPECT_CTD=/custom/t"]', 'testFilter = "cargo_target_dir_matches_expectation"')
        run("test-cargo-target-dir-package-env", ["check", "--rust", "--rust-crate=smoke-app"])
        configure("locked = true", 'testFilter = "reparented_grandchild_zombie_is_reaped"')
        run("test-grandchild-zombie-reaped", ["check", "--rust", "--rust-crate=smoke-app"])
        configure("locked = true")
        ws.unlink("app/tests/env_and_reap.rs")

        ws.write_files({
            ".cargo/config.toml": '[target."cfg(all())"]\nrunner = ["env", "CUSTOM_RUNNER=works"]\n',
            "app/src/main.rs": APP + '\n#[test]\nfn uses_cargo_runner() {\n    assert_eq!(std::env::var("CUSTOM_RUNNER").as_deref(), Ok("works"));\n}\n',
        })
        check("custom-cargo-runner", "test")
        ws.unlink(".cargo/config.toml")
        ws.reset()

        # Cargo < 1.91 fallback and explicit perCrate = false mode.
        write("rust-toolchain.toml", '[toolchain]\nchannel = "1.90.0"\n')
        check("old-cargo-tests", "test")
        built("old-cargo-artifacts", "artifacts", 42)
        ws.unlink("rust-toolchain.toml")

        configure("locked = true", "perCrate = false")
        check("whole-workspace-tests", "test")
        fallback = built("whole-workspace-artifacts", "artifacts", 42)
        assert not list(fallback.rglob(".cargo*lock")), "Cargo lock bookkeeping escaped into the artifacts"
        write("app/src/main.rs", APP.replace("value(), 40", "value(), 41"))
        check("whole-workspace-failing-test", "test", False)
        write("app/src/main.rs", APP)

        # Warnings pass by default and fail under denyWarnings (including cached crates & Clippy).
        configure("locked = true")
        write("lib/src/lib.rs", LIBRARY + "\nfn unused_helper() {}\n")
        check("warning-passes", "check")
        configure("locked = true", "denyWarnings = true")
        check("warning-denied", "check", False)
        shown("warning-denied", "unused_helper")
        check("warning-denied-build", "build", False)
        ws.commit("a warning")
        write("app/src/main.rs", APP + "\n// a note\n")
        check("warning-denied-from-cache", "check", False)
        shown("warning-denied-from-cache", "unused_helper")
        configure("locked = true", "perCrate = false", "denyWarnings = true")
        check("warning-denied-whole-workspace", "check", False)
        shown("warning-denied-whole-workspace", "unused_helper")
        configure("locked = true", "denyWarnings = true")
        write("lib/src/lib.rs", LIBRARY + "\npub fn same(x: u32) -> u32 {\n    return x;\n}\n")
        check("clippy-warning-passes-check", "check")
        check("clippy-warning-denied", "clippy", False)
        shown("clippy-warning-denied", "needless_return")
        write("lib/src/lib.rs", LIBRARY)
        check("warnings-repaired", "clippy")

        write("lib/src/lib.rs", LIBRARY + "\npub fn named(zork: u32) -> u32 {\n    zork + 1\n}\n")
        check("clippy-unconfigured", "clippy")
        write("clippy.toml", 'disallowed-names = ["zork"]\n')
        check("clippy-configuration-denied", "clippy", False)
        shown("clippy-configuration-denied", "zork")
        ws.unlink("clippy.toml")
        write("lib/src/lib.rs", LIBRARY)
        check("clippy-configuration-removed", "clippy")

        # Workspace manifest inheritance and proc-macro `cargo locate-project --workspace`.
        ws.write_files({
            "Cargo.toml": ws.read("Cargo.toml") + '[workspace.package]\nedition = "2021"\n[workspace.metadata.smoke]\nread = true\n',
            "app/Cargo.toml": ws.read("app/Cargo.toml").replace('edition = "2021"', "edition.workspace = true"),
            "macro/src/lib.rs": '''use proc_macro::TokenStream;
use std::process::Command;

#[proc_macro]
pub fn two(_: TokenStream) -> TokenStream {
    let manifest = std::path::Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("Cargo.toml");
    let located = Command::new(std::env::var("CARGO").unwrap())
        .args(["locate-project", "--workspace", "--message-format=plain"])
        .arg(format!("--manifest-path={}", manifest.display()))
        .output()
        .unwrap();
    let root = String::from_utf8(located.stdout).unwrap();
    let text = std::fs::read_to_string(root.trim()).expect("the workspace's manifest");
    assert!(text.contains("[workspace.metadata.smoke]"), "not the workspace's manifest: {root}");
    "2".parse().unwrap()
}
''',
        })
        check("workspace-manifest-read", "build")

        # Per-test-case runner: env isolation, custom harness=false, filter, retries, timeout.
        configure("locked = true")
        ws.write_files({
            "lib/Cargo.toml": ws.read("lib/Cargo.toml") + '\n[[test]]\nname = "custom_harness"\nharness = false\n',
            "lib/tests/custom_harness.rs": 'fn main() {\n    for arg in std::env::args().skip(1) {\n        assert_ne!(arg, "--list", "harness = false binary must not be probed with --list");\n    }\n}\n',
            "lib/src/lib.rs": LIBRARY + '''
#[cfg(test)]
mod runner_tests {
    #[test]
    fn mutates_env() {
        std::env::set_var("DAGGER_NEXTEST_POISON", "1");
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
    #[test]
    fn observes_clean_env() {
        std::thread::sleep(std::time::Duration::from_millis(15));
        assert!(std::env::var("DAGGER_NEXTEST_POISON").is_err(), "env leaked across tests");
    }
    #[test]
    fn flaky_once() {
        let p = "/tmp/dagger-smoke-flaky";
        let n: usize = std::fs::read_to_string(p).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0) + 1;
        std::fs::write(p, n.to_string()).unwrap();
        assert!(n >= 2, "flaky first attempt");
    }
    #[test]
    fn hangs_for_timeout() {
        loop {
            std::thread::sleep(std::time::Duration::from_secs(60));
        }
    }
}
''',
        })
        configure("locked = true", 'testFilter = "env"')
        run("runner-isolation-and-custom-harness", ["check", "--rust", "--rust-crate=smoke-lib"])
        configure("locked = true", 'testFilter = "flaky_once"')
        run("runner-flaky-fails-without-retries", ["check", "--rust", "--rust-crate=smoke-lib"], False)
        shown("runner-flaky-fails-without-retries", "flaky first attempt")
        configure("locked = true", 'testFilter = "flaky_once"', "testRetries = 1")
        run("runner-flaky-passes-with-retry", ["check", "--rust", "--rust-crate=smoke-lib"])
        configure("locked = true", 'testFilter = "hangs_for_timeout"', "testTimeoutSeconds = 1")
        run("runner-timeout-kills-hung-test", ["check", "--rust", "--rust-crate=smoke-lib"], False)
        shown("runner-timeout-kills-hung-test", "timed out after 1s")

        # Fast ELF linker (mold) and explicit extraInputs.
        configure("locked = true", 'linker = "bogus"')
        check("linker-invalid-rejected", "build", False)
        shown("linker-invalid-rejected", "unsupported linker")
        configure("locked = true", 'linker = "mold"')
        mold_out = built("linker-mold-artifacts", "artifacts", 42)
        assert b"mold " in (mold_out / "debug/smoke-app").read_bytes(), "expected mold linker signature in exported binary"
        print("PASS linker-mold-verified-elf", flush=True)

        ws.write_files({
            "shared-fixture.txt": "extra-input-ok\n",
            "assets/greeting.txt": "hello-assets\n",
            "UNRELATED_ROOT.txt": "do-not-mount\n",
            "app/tests/reads_extra.rs": '''#[test]
fn reads_declared_extra_input() {
    assert_eq!(std::fs::read_to_string("../shared-fixture.txt").unwrap().trim(), "extra-input-ok");
    assert_eq!(std::fs::read_to_string("../assets/greeting.txt").unwrap().trim(), "hello-assets");
    assert!(!std::path::Path::new("../UNRELATED_ROOT.txt").exists(), "unrelated root file should stay unmounted");
    assert!(!std::path::Path::new("../lib/src/lib.rs").exists(), "undeclared sibling package should stay unmounted");
}
''',
        })
        configure("locked = true", 'extraInputs = ["smoke-app:../shared-fixture.txt", "smoke-app:../assets"]', 'testFilter = "reads_declared_extra_input"')
        run("extra-inputs-narrow-test", ["check", "--rust", "--rust-crate=smoke-app"])

        orig_build_rs_extra = ws.read("lib/build.rs")
        write("lib/build.rs", '''fn main() {
    println!("cargo:rerun-if-changed=../shared-fixture.txt");
    let text = std::fs::read_to_string("../shared-fixture.txt").expect("shared-fixture.txt");
    let value = if text.trim() == "extra-input-ok" { 40 } else { 0 };
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("value.rs"), format!("pub const BUILT: u32 = {value};\\n")).unwrap();
}
''')
        configure("locked = true", 'extraInputs = ["smoke-lib:../shared-fixture.txt"]')
        built("extra-inputs-narrow-plan-build-script", "artifacts", 42)
        write("lib/build.rs", orig_build_rs_extra)

        # Nested workspace member directories excluded from parent packageSources.
        orig_root_toml, orig_lock = ws.read("Cargo.toml"), ws.read("Cargo.lock")
        ws.write_files({
            "Cargo.toml": orig_root_toml.replace('members = ["lib", "macro", "app"]', 'members = ["lib", "macro", "app", "app/sub"]'),
            "app/sub/Cargo.toml": '[package]\nname = "smoke-sub"\nversion = "0.1.0"\nedition = "2021"\n',
            "app/sub/src/lib.rs": "pub fn sub_val() -> u32 { 7 }\n#[test]\nfn sub_ok() { assert_eq!(sub_val(), 7); }\n",
            "app/tests/nested_excluded.rs": '#[test]\nfn excludes_nested_workspace_member() {\n    assert!(!std::path::Path::new("sub/src/lib.rs").exists(), "nested member should be excluded");\n}\n',
        })
        configure('testFilter = "excludes_nested_workspace_member"')
        run("nested-member-excluded-from-parent", ["check", "--rust", "--rust-crate=smoke-app"])
        configure()
        run("nested-member-tests-pass", ["check", "--rust", "--rust-crate=smoke-sub"])
        ws.write_files({"Cargo.toml": orig_root_toml, "Cargo.lock": orig_lock})
        ws.unlink("app/tests/nested_excluded.rs")
        shutil.rmtree(project / "app/sub")

        # rust-embed static #[folder = "..."] slicing and settledUnits recovery.
        orig_macro_rs = ws.read("macro/src/lib.rs")
        ws.write_files({
            "dynamic-assets/token.txt": "dyn-ok\n",
            "macro/src/lib.rs": orig_macro_rs + '''
#[proc_macro_derive(EmbedFolder, attributes(folder))]
pub fn embed_folder(input: TokenStream) -> TokenStream {
    let text = input.to_string();
    let needle = "folder = \\"";
    let start = text.find(needle).expect("folder attr") + needle.len();
    let end = text[start..].find('"').expect("closing quote");
    let dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join(&text[start..start + end]);
    if !dir.exists() { panic!("#[derive(RustEmbed)] folder '{}' does not exist", dir.display()); }
    let _ = std::fs::read_to_string(dir.join("greeting.txt")).expect("greeting.txt");
    assert!(!dir.parent().unwrap().join("UNRELATED_ROOT.txt").exists(), "#[folder] should slice only target root subpath");
    "".parse().unwrap()
}

#[proc_macro]
pub fn check_dynamic_folder(_: TokenStream) -> TokenStream {
    let dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("../dynamic-assets");
    if !dir.exists() { panic!("#[derive(RustEmbed)] folder '{}' does not exist", dir.display()); }
    let _ = std::fs::read_to_string(dir.join("token.txt")).expect("token.txt");
    "true".parse().unwrap()
}
''',
            "app/src/main.rs": '#[derive(smoke_macro::EmbedFolder)]\n#[folder = "../assets"]\nstruct AppAssets;\n\nfn main() {\n    let _ = AppAssets;\n    println!("embed-static-ok");\n}\n',
        })
        configure("locked = true")
        built("rust-embed-static-folder", "artifacts", "embed-static-ok")
        write("app/src/main.rs", 'fn main() {\n    assert!(smoke_macro::check_dynamic_folder!());\n    println!("embed-settled-ok");\n}\n')
        built("rust-embed-settled-recovery", "artifacts", "embed-settled-ok")
        write("macro/src/lib.rs", orig_macro_rs)

        # Per-package scoped env overrides plan-time [env] and applies to external crates.
        ws.write_files({
            ".cargo/config.toml": '[env]\nSMOKE_TAG = "stale-plan-time"\n',
            "app/src/main.rs": 'fn main() {\n    println!("{}", option_env!("SMOKE_TAG").unwrap_or("unset"));\n}\n',
        })
        configure("locked = true")
        built("package-env-plan-time-default", "artifacts", "stale-plan-time")
        configure("locked = true", 'packageEnv = ["smoke-app:SMOKE_TAG=scoped-ok", "itoa:SMOKE_EXT_TAG=ext-ok"]')
        built("package-env-scoped-artifacts", "artifacts", "scoped-ok")
        ws.unlink(".cargo/config.toml")

        # Scoped per-package apt (`packageApt`) validation, isolation, and fallback.
        configure("locked = true", 'packageApt = ["missing-colon"]')
        check("package-apt-invalid-rejected", "build", False)
        shown("package-apt-invalid-rejected", "invalid packageApt entry")
        configure("locked = true", 'packageApt = ["smoke-app:--allow-unauthenticated"]')
        check("package-apt-option-flag-rejected", "build", False)
        shown("package-apt-option-flag-rejected", "invalid packageApt entry")

        ws.write_files({
            "app/tests/scoped_tools.rs": '#[test]\nfn has_scoped_apt() {\n    assert!(std::process::Command::new("jq").arg("--version").status().expect("jq").success());\n}\n',
            "lib/tests/no_scoped_apt.rs": '#[test]\nfn lacks_app_scoped_apt() {\n    assert!(std::process::Command::new("jq").arg("--version").status().is_err(), "smoke-lib must not inherit smoke-app packageApt");\n}\n',
        })
        configure("locked = true", 'packageApt = ["smoke-app:jq"]', 'testFilter = "scoped_apt"')
        run("package-apt-scoped-app", ["check", "--rust", "--rust-crate=smoke-app"])
        run("package-apt-isolated-lib", ["check", "--rust", "--rust-crate=smoke-lib"])
        configure("locked = true", "perCrate = false", 'packageApt = ["smoke-app:jq"]', 'testFilter = "has_scoped_apt"')
        run("package-apt-fallback-one-command", ["check", "--rust", "--rust-crate=smoke-app"])
        ws.unlink("app/tests/scoped_tools.rs")
        ws.unlink("lib/tests/no_scoped_apt.rs")

        # Programmatic `withPackageTool` mounts read-only at `/tools/<name>`,
        # prepends `/tools/<name>/<bin>` to PATH, and sets `<envVar>` on `run`.
        tool_dir = args.output / "smoke-tool"
        tool_bin = tool_dir / "bin/smoke-helper"
        tool_bin.parent.mkdir(parents=True, exist_ok=True)
        tool_bin.write_text("#!/bin/sh\necho helper-ok\n")
        tool_bin.chmod(0o755)
        write("app/src/main.rs", (
            'fn main() {\n'
            '    let out = std::process::Command::new("smoke-helper").output().expect("smoke-helper on PATH");\n'
            '    assert!(out.status.success());\n'
            '    println!("{}:{}", String::from_utf8(out.stdout).unwrap().trim(), std::env::var("SMOKE_HELPER_DIR").unwrap_or_default());\n}\n'
        ))
        configure("locked = true")
        run("with-package-tool-run", [
            "api", "call", "rust", "with-package-tool",
            "--packages", "smoke-app", "--name", "smoke-helper", "--tool", str(tool_dir),
            "--bin", "bin", "--env-var", "SMOKE_HELPER_DIR", "run", "--name", "smoke-app",
        ])
        shown("with-package-tool-run", "helper-ok:/tools/smoke-helper/bin")

        # binary, run, doc, bench, and audit entrypoints.
        write("app/src/main.rs", 'fn main() {\n    let args: Vec<String> = std::env::args().skip(1).collect();\n    println!("{}:{}", smoke_lib::value(), args.join(","));\n}\n')
        configure("locked = true")
        bin_export = args.output / "single-bin-smoke-app"
        run("binary-export", ["api", "call", "rust", "binary", "--name", "smoke-app", "export", "--path", str(bin_export)])
        assert subprocess.check_output([str(bin_export), "hi", "there"], text=True).strip() == "40:hi,there"
        print("PASS binary-single-file", flush=True)
        run("run-binary-with-args", ["api", "call", "rust", "run", "--name", "smoke-app", "--args", "alpha,beta"])
        shown("run-binary-with-args", "40:alpha,beta")

        run("doc-passes", ["api", "call", "rust", "doc"])
        write("lib/src/lib.rs", LIBRARY + "\n/// Broken [`NoSuchType`] link.\npub fn documented() {}\n")
        configure("locked = true", "denyWarnings = true")
        run("doc-deny-warnings-fails", ["api", "call", "rust", "doc"], False)
        write("lib/src/lib.rs", LIBRARY)
        configure("locked = true")

        ws.write_files({
            "app/Cargo.toml": ws.read("app/Cargo.toml") + '\n[[bench]]\nname = "smoke_bench"\nharness = false\n',
            "app/benches/smoke_bench.rs": 'fn main() { println!("bench-ok"); }\n',
        })
        run("bench-no-run", ["api", "call", "rust", "bench", "--no-run"])
        run("bench-run", ["api", "call", "rust", "bench"])

        run("audit-deterministic-passes", ["api", "call", "rust", "audit"])
        shown("audit-deterministic-passes", "deterministic:")
        orig_build_rs = ws.read("lib/build.rs")
        write("lib/build.rs", '''use std::time::{SystemTime, UNIX_EPOCH};
fn main() {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    std::fs::write(out.join("value.rs"), format!("const BUILT: u32 = {};\\n", (now % 1000) + 40)).unwrap();
}
''')
        run("audit-nondeterministic-fails", ["api", "call", "rust", "audit"], False)
        shown("audit-nondeterministic-fails", "non-deterministic build artifacts")
        write("lib/build.rs", orig_build_rs)

        # Cross-target Wasm package selection, subdirectory cargoDir config, clippyConfDir/clippyArgs,
        # binary .wasm fallback, and ELF linker guard.
        ws.write_files({
            "Cargo.toml": ws.read("Cargo.toml").replace(
                'members = ["lib", "macro", "app"]',
                'members = ["lib", "macro", "app", "web"]',
            ),
            "app/src/main.rs": (
                '#[cfg(target_arch = "wasm32")]\ncompile_error!("native-only crate");\n'
                'fn main() { println!("{}", smoke_lib::value()); }\n'
            ),
            "web/Cargo.toml": (
                '[package]\nname = "web-app"\nversion = "0.1.0"\nedition = "2021"\n\n'
                '[[bin]]\nname = "web-app"\npath = "src/bin.rs"\n\n'
                '[dependencies]\nsmoke-lib = { path = "../lib" }\n'
            ),
            "web/.cargo/config.toml": (
                '[target.wasm32-unknown-unknown]\n'
                'rustflags = ["--cfg", "web_subdir_cfg"]\n'
            ),
            "web/src/bin.rs": (
                '#[cfg(not(web_subdir_cfg))]\ncompile_error!("missing subdir .cargo/config.toml");\n'
                'fn main() { let _ = smoke_lib::value(); }\n'
            ),
            ".config/wasm-lint/clippy.toml": (
                'disallowed-methods = [\n'
                '    { path = "std::env::var", reason = "env unavailable on wasm32" },\n'
                ']\n'
            ),
        })
        configure()
        run("generate-lockfile-for-wasm", ["generate", "--rust", "--generator=lockfile", "-y"])
        configure(
            "locked = true",
            'cargoDir = "web"',
            'target = "wasm32-unknown-unknown"',
            'packages = ["web-app"]',
            'bin = "web-app"',
            'clippyConfDir = ".config/wasm-lint"',
            'clippyArgs = ["-Dclippy::disallowed_methods"]',
        )
        run("wasm-subdir-clippy-passes", ["check", "--rust", "--check=clippy"])
        wasm_export = args.output / "web-app.wasm"
        run("wasm-binary-export", ["api", "call", "rust", "binary", "--name", "web-app", "export", "--path", str(wasm_export)])
        assert wasm_export.read_bytes()[:4] == b"\x00asm", "exported binary is not a valid Wasm module"
        print("PASS wasm-binary-export", flush=True)

        # Violation in a workspace dependency must fail clippy under clippyConfDir + clippyArgs.
        write("lib/src/lib.rs", LIBRARY + '\npub fn bad_env() -> Option<String> { std::env::var("X").ok() }\n')
        run("wasm-subdir-clippy-disallowed-fails", ["check", "--rust", "--check=clippy"], False)
        shown("wasm-subdir-clippy-disallowed-fails", "disallowed_methods")
        write("lib/src/lib.rs", LIBRARY)

        # Custom ELF linker must be rejected on wasm targets.
        configure(
            "locked = true",
            'cargoDir = "web"',
            'target = "wasm32-unknown-unknown"',
            'packages = ["web-app"]',
            'linker = "lld"',
        )
        run("wasm-elf-linker-rejected", ["check", "--rust", "--check=check"], False)
        shown("wasm-elf-linker-rejected", "not supported for target")
    print(f"All {len(results)} smoke cases passed", flush=True)


if __name__ == "__main__":
    main()
