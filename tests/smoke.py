#!/usr/bin/env python3
"""Exercise an installed Cargo module using a matching Dagger CLI and engine."""
import argparse
import ctypes
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import zlib

IMAGE = "rust:1.100.1-bookworm@sha256:49b7b30d7c9511319995d1d5f6ad7a1859588064d6d8cb67dac487c548d71d86"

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
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cli", type=Path, required=True)
    parser.add_argument("--engine", required=True, help="engine address, e.g. tcp://127.0.0.1:1234")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--keep-project", action="store_true", help="leave the test project in the output directory")
    args = parser.parse_args()
    args.cli = args.cli.resolve()
    args.output.mkdir(parents=True, exist_ok=False)
    module = Path(__file__).resolve().parents[1]
    env = {k: v for k, v in os.environ.items() if k not in {
        "SSH_AUTH_SOCK", "DAGGER_SESSION_PORT", "DAGGER_SESSION_TOKEN",
        "DAGGER_CLOUD_TOKEN", "DAGGER_CLOUD_URL", "DAGGER_ENGINE", "DAGGER_CLOUD_ENGINE",
    } and not k.startswith("OTEL_EXPORTER_")}
    env.update(DAGGER_ENGINE=args.engine,
               DAGGER_NO_NAG="1", XDG_CONFIG_HOME=str(args.output / "config"))
    results = []

    # The build path holds no mutable state: every result is on the DAG.
    for path in sorted(module.glob("*.dang")):
        assert "cacheVolume" not in path.read_text()

    with tempfile.TemporaryDirectory(prefix="dagger-rust-smoke-") as tmp:
        project = Path(tmp)
        if args.keep_project:
            project = args.output / "project"
            project.mkdir()
        subprocess.run(["git", "init", "--quiet", str(project)], check=True)

        def write(name, value):
            path = project / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(value)

        def git(*command):
            subprocess.run(["git", "-C", str(project), "-c", "user.name=smoke", "-c", "user.email=smoke@example.com",
                            "-c", "commit.gpgsign=false", *command], check=True, stdout=subprocess.DEVNULL)

        write(".gitignore", "target\n")
        write("Cargo.toml", '[workspace]\nmembers = ["lib", "macro", "app"]\nresolver = "2"\n')
        write("lib/Cargo.toml", '[package]\nname = "smoke-lib"\nversion = "0.1.0"\nedition = "2021"\n'
                                '[dependencies]\nitoa = "1"\n')
        write("lib/build.rs", '''fn main() {
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("value.rs"), "pub const BUILT: u32 = 40;\\n").unwrap();
}
''')
        write("lib/src/lib.rs", LIBRARY)
        # The library reads a root file directly and through a symlink: inputs
        # outside its own package.
        write("NOTE.txt", "note\n")
        (project / "lib/LINKED.txt").symlink_to("../NOTE.txt")
        write("lib/tests/note.rs", '''#[test]
fn reads_the_note() {
    assert_eq!(smoke_lib::NOTE.trim(), "note");
    assert_eq!(smoke_lib::LINKED.trim(), "note");
}
''')
        # A test may read any file of the workspace when it runs, and
        # nothing declares it: this one reads another package's manifest.
        write("lib/tests/workspace.rs", '''#[test]
fn reads_another_package_when_it_runs() {
    let package = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let manifest = std::fs::read_to_string(package.join("../app/Cargo.toml")).unwrap();
    assert!(manifest.contains("smoke-app"));
}
''')
        write("macro/Cargo.toml", '[package]\nname = "smoke-macro"\nversion = "0.1.0"\nedition = "2021"\n[lib]\nproc-macro = true\n')
        write("macro/src/lib.rs", '''use proc_macro::TokenStream;
#[proc_macro]
pub fn two(_: TokenStream) -> TokenStream {
    "2".parse().unwrap()
}
''')
        # Cargo names the readme it finds beside a manifest to the package's
        # compilers. This package has no build script and reads none: its
        # commands are the ones Cargo plans over the stubs.
        write("macro/README.md", "A macro.\n")
        write("macro/tests/readme.rs", '''#[test]
fn names_the_readme_beside_the_manifest() {
    assert_eq!(env!("CARGO_PKG_README"), "README.md");
}
''')
        write("app/Cargo.toml", '[package]\nname = "smoke-app"\nversion = "0.1.0"\nedition = "2021"\n[dependencies]\n'
                                'smoke-lib = { path = "../lib" }\nsmoke-macro = { path = "../macro" }\n')
        write("app/src/main.rs", APP)
        # An integration test that starts the package's binary.
        write("app/tests/cli.rs", '''use std::process::Command;

#[test]
fn prints_the_answer() {
    let output = Command::new(env!("CARGO_BIN_EXE_smoke-app"))
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "42");
}
''')

        def configure(*settings):
            write("dagger.toml", "\n".join([
                "[modules.rust]", f"source = {json.dumps(str(module))}",
                "[modules.rust.settings]", f"image = {json.dumps(IMAGE)}", *settings]) + "\n")

        def run(label, command, success=True):
            log_path = args.output / (label + ".log")
            with log_path.open("w") as log:
                proc = subprocess.run([str(args.cli), *command], cwd=project,
                                      env=env, stdout=log, stderr=subprocess.STDOUT, timeout=900)
            results.append({"case": label, "command": command, "exit_code": proc.returncode,
                            "expected_success": success})
            (args.output / "results.json").write_text(json.dumps(results, indent=2) + "\n")
            if (proc.returncode == 0) != success:
                print("\n".join(log_path.read_text().splitlines()[-60:]), flush=True)
                raise AssertionError(f"{label}: exit code {proc.returncode}; full log: {log_path}")
            print(f"PASS {label}", flush=True)

        def check(label, name, success=True):
            if "/" in name:
                run(label, ["check", f"rust/{name}"], success)
            else:
                run(label, ["check", "--rust", f"--check={name}"], success)

        def built(label, function, expected, binary="debug/smoke-app"):
            output = args.output / label
            run(label, ["api", "call", "rust", function, "export", "--path", str(output)])
            actual = subprocess.check_output([str(output / binary)], text=True).strip()
            assert actual == str(expected), (label, actual, expected)
            return output

        def broken(label, name, path, source, repaired):
            """A change that must fail one check, and its repair that must pass."""
            write(path, source)
            check(label + "-fails", name, False)
            write(path, repaired)
            check(label + "-repaired", name)

        def shown(label, text):
            log = (args.output / (label + ".log")).read_text(errors="replace")
            assert text in log, (label, "does not show", text)

        run("matching-cli-version", ["version"])
        run("install-module", ["module", "install", "--name", "rust", str(module)])
        assert "[modules.rust]" in (project / "dagger.toml").read_text()

        # The lockfile is the only file the module writes to a project.
        configure("locked = true")
        check("locked-requires-lockfile", "build", False)
        configure()
        run("generate-lockfile", ["generate", "--rust", "-y"])
        assert (project / "Cargo.lock").is_file()
        assert not (project / "target").exists()
        configure("locked = true")

        # Before the first commit there is no base tree: every crate is
        # compiled from the working tree.
        run("all-checks", ["check", "--rust"])
        built("artifacts", "artifacts", 42)
        built("development-without-commit", "dev-artifacts", 42)

        broken("invalid-source", "check", "lib/src/lib.rs",
               LIBRARY + '\ncompile_error!("invalid source tripwire");\n', LIBRARY)
        shown("invalid-source-fails", "invalid source tripwire")
        shown("invalid-source-fails", "lib/src/lib.rs")
        broken("unit-test", "test", "app/src/main.rs", APP.replace("value(), 40", "value(), 41"), APP)
        broken("doctest", "test", "lib/src/lib.rs", LIBRARY.replace("value(), 40);\n/// ```", "value(), 41);\n/// ```"), LIBRARY)
        # The binary now prints 43, which only the integration test notices.
        broken("integration-test", "test", "app/src/main.rs", APP.replace("two!());", "two!() + 1);"), APP)
        shown("integration-test-fails", "assertion")
        shown("integration-test-fails", "app/tests/cli.rs")
        # The root file is an input of the library's crate: changing it must
        # rebuild the library and fail its test.
        write("NOTE.txt", "changed\n")
        check("outside-file-fails", "test", False)
        write("NOTE.txt", "note\n")
        check("outside-file-repaired", "test")
        lint = APP + '\n#[deny(clippy::needless_return)]\npub fn lint() -> u32 {\n    return 1;\n}\n'
        write("app/src/main.rs", lint)
        check("lint-passes-check", "check")
        broken("clippy", "clippy", "app/src/main.rs", lint, APP)
        broken("format", "fmt/stale", "app/src/main.rs", APP.replace("fn main() {\n", "fn main()   {\n"), APP)
        # `dagger generate --rust --generator=fmt -y` formats Rust sources in-place.
        write("app/src/main.rs", APP.replace("fn main() {\n", "fn main()   {\n"))
        check("format-dirty-before-generate", "fmt/stale", False)
        run("format-generate", ["generate", "--rust", "--generator=fmt", "-y"])
        assert "fn main() {\n" in (project / "app/src/main.rs").read_text()
        check("format-clean-after-generate", "fmt/stale")

        # Each package's tests are a check of their own. A failing test, or a
        # compile error, in one package leaves another package's check alone.
        run("one-crate-tests", ["check", "--rust", "--rust-crate=smoke-lib"])
        write("app/src/main.rs", APP.replace("value(), 40", "value(), 41"))
        run("other-crate-failing-test", ["check", "--rust", "--rust-crate=smoke-lib"])
        run("failing-crate-tests", ["check", "--rust", "--rust-crate=smoke-app"], False)
        write("app/src/main.rs", APP + '\ncompile_error!("only the app is broken");\n')
        run("shared-test-build-failure", ["check", "--rust", "--check=test", "--progress=plain", "-vvv"], False)
        shown("shared-test-build-failure", "only the app is broken")
        trace = (args.output / "shared-test-build-failure.log").read_text()
        trace = re.sub(r"\x1b\[[0-9;]*[A-Za-z]", "", trace)
        assert re.search(r"dag://\?\S*rust-crate=smoke-lib\b\S* (?:DONE|CACHED) \[", trace), \
            "healthy package lost its result:\n" + "\n".join(trace.splitlines()[-50:])
        run("other-crate-compile-error", ["check", "--rust", "--rust-crate=smoke-lib"])
        run("two-healthy-crates", ["check", "--rust", "--rust-crate=smoke-lib", "--rust-crate=smoke-macro"])
        run("broken-crate-tests", ["check", "--rust", "--rust-crate=smoke-app"], False)
        write("app/src/main.rs", APP)
        run("crate-tests-repaired", ["check", "--rust", "--rust-crate=smoke-app"])

        # Cargo enables a dependency feature only when its requesting package
        # is selected. Planning every member would activate this feature even
        # for a standalone smoke-lib test.
        lib_manifest = (project / "lib/Cargo.toml").read_text()
        app_manifest = (project / "app/Cargo.toml").read_text()
        write("lib/Cargo.toml", lib_manifest + '\n[features]\nfrom-app = []\n')
        write("app/Cargo.toml", app_manifest.replace('path = "../lib"', 'path = "../lib", features = ["from-app"]'))
        write("lib/src/lib.rs", LIBRARY + '\n#[cfg(all(test, feature = "from-app"))]\ncompile_error!("feature selected by app");\n')
        # Exercise every nonempty selection of this three-package workspace
        # on one cache. The error needs both the app's feature and the
        # library's own test target. Either package alone must pass.
        for names in [("lib", "app", "macro"), ("lib",), ("app",), ("lib", "app"),
                      ("macro",), ("macro", "app"), ("lib", "macro")]:
            label = "package-feature-" + "-".join(names)
            fails = "lib" in names and "app" in names
            run(label, ["check", "--rust", *[f"--rust-crate=smoke-{n}" for n in names]], not fails)
            if fails:
                shown(label, "feature selected by app")
        write("lib/src/lib.rs", LIBRARY)
        run("package-feature-repaired", ["check", "--rust", "--check=test"])
        write("lib/Cargo.toml", lib_manifest)
        write("app/Cargo.toml", app_manifest)

        # Cargo makes package selection observable to a library through
        # env!(), even when both selections pass the same flags to rustc.
        # Strict non-unified mode (`unifyFeatures = false`) preserves exact
        # per-selection `CARGO_PRIMARY_PACKAGE` visibility.
        configure("locked = true", "unifyFeatures = false")
        write("lib/src/lib.rs", LIBRARY + '\npub const PRIMARY: bool = option_env!("CARGO_PRIMARY_PACKAGE").is_some();\n')
        write("app/src/main.rs", APP + '\n#[test]\nfn library_is_a_dependency() {\n'
              '    assert!(!smoke_lib::PRIMARY, "library compiled as a primary package");\n}\n')
        app_tests = ["check", "--rust", "--rust-crate=smoke-app"]
        run("primary-as-dependency", app_tests)
        run("primary-in-workspace", ["check", "--rust", "--check=test"], False)
        shown("primary-in-workspace", "library compiled as a primary package")
        run("primary-as-dependency-again", app_tests)
        configure("locked = true")
        write("lib/src/lib.rs", LIBRARY)
        write("app/src/main.rs", APP)

        # Both artifact entry points build the working tree.
        git("add", "-A")
        git("commit", "--quiet", "-m", "base")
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

        # Add a crate and a dependency to the plan after the commit.
        write("Cargo.toml", '[workspace]\nmembers = ["lib", "macro", "app", "extra"]\nresolver = "2"\n')
        write("extra/Cargo.toml", '[package]\nname = "smoke-extra"\nversion = "0.1.0"\nedition = "2021"\n')
        write("extra/src/lib.rs", "pub fn bonus() -> u32 {\n    8\n}\n")
        write("app/Cargo.toml", (project / "app/Cargo.toml").read_text() + 'smoke-extra = { path = "../extra" }\n')
        write("app/src/main.rs", APP.replace("two!());", "two!() + smoke_extra::bonus());"))
        configure()
        run("generate-lockfile-for-new-crate", ["generate", "--rust", "-y"])
        configure("locked = true")
        built("development-new-crate", "dev-artifacts", 50)
        check("new-crate-fails-integration-test", "test", False)
        git("checkout", "--quiet", ".")
        git("clean", "--quiet", "-fd", "extra")
        built("development-after-reset", "dev-artifacts", 42)

        # Git ignores only what it does not track. A snapshot committed
        # under a rule written for something else is the project's own
        # file, and the test that reads it must find it, edits included;
        # a file the rule does keep out of Git stays out of the build.
        write(".gitignore", "target\n*.snap\n")
        write("lib/tests/data/expected.snap", "note\n")
        write("lib/tests/snapshot.rs", '''#[test]
fn reads_a_tracked_file_that_an_ignore_rule_names() {
    let data = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
    assert_eq!(std::fs::read_to_string(data.join("expected.snap")).unwrap().trim(), "note");
    assert!(!data.join("local.snap").exists(), "an ignored file that Git does not track was loaded");
}
''')
        git("add", "--force", ".gitignore", "lib/tests")
        write("lib/tests/data/local.snap", "scratch\n")
        check("tracked-ignored-file", "test")
        # Regression: trackedIgnored must honor `base` instead of pulling `image`.
        run("tracked-ignored-custom-base", [
            "api", "call", "rust",
            "--image", "invalid.local/never-pulled:0",
            "--base", "rust:1.100.1-bookworm@sha256:49b7b30d7c9511319995d1d5f6ad7a1859588064d6d8cb67dac487c548d71d86",
            "test",
        ])
        write("lib/tests/data/expected.snap", "changed\n")
        check("tracked-ignored-edit-fails", "test", False)
        git("reset", "--quiet", "--hard")
        git("clean", "--quiet", "-fd", "lib/tests/data")

        # A workspace whose root is a package too. Its directory holds the
        # members', and it is given without them: what it reads of theirs
        # is found in its sources, on the macro's line or on the next where
        # rustfmt puts a long path, or by the compiler when the text does
        # not spell the path.
        long = "a-name-too-long-for-the-line-of-its-macro-which-rustfmt-moves-to-the-next.txt"
        write("Cargo.toml", (project / "Cargo.toml").read_text()
              + '[package]\nname = "smoke-root"\nversion = "0.1.0"\nedition = "2021"\n')
        write("lib/data/one.txt", "one\n")
        write(f"macro/data/{long}", "two\n")
        write("app/data/three.txt", "three\n")
        write("src/lib.rs", f'''pub const ONE: &str = include_str!("../lib/data/one.txt");
pub const TWO: &str = include_str!(
    "../macro/data/{long}"
);
pub const THREE: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/app/data/three.txt"));

#[test]
fn reads_the_members() {{
    assert_eq!([ONE.trim(), TWO.trim(), THREE.trim()], ["one", "two", "three"]);
}}
''')
        configure()
        run("generate-lockfile-for-root-package", ["generate", "--rust", "-y"])
        configure("locked = true")
        check("root-package-reads-members", "test")
        check("root-package-builds", "build")
        for path, text in (("lib/data/one.txt", "one"), (f"macro/data/{long}", "two"), ("app/data/three.txt", "three")):
            broken("root-package-reads-" + text, "test", path, "edited\n", text + "\n")
        git("checkout", "--quiet", ".")
        git("clean", "--quiet", "-fd", "src", "lib/data", "macro/data", "app/data")
        built("development-after-root-reset", "dev-artifacts", 42)

        # A registry crate that depends back on the workspace: crc32fast needs
        # cfg-if, which [patch] replaces with a workspace package. That package
        # must be real while Cargo plans, or crc32fast cannot be compiled.
        manifest = (project / "Cargo.toml").read_text()
        library_manifest = (project / "lib/Cargo.toml").read_text()
        write("Cargo.toml", '[workspace]\nmembers = ["lib", "macro", "app", "cfg-if"]\nresolver = "2"\n'
                            '[patch.crates-io]\ncfg-if = { path = "cfg-if" }\n')
        write("cfg-if/Cargo.toml", '[package]\nname = "cfg-if"\nversion = "1.0.0"\nedition = "2018"\n')
        write("cfg-if/src/lib.rs", CFG_IF)
        write("lib/Cargo.toml", library_manifest + 'crc32fast = "1"\n')
        write("lib/src/lib.rs", LIBRARY.replace("buffer.format(BUILT)", "buffer.format(BUILT + (crc32fast::hash(b\"dagger\") % 7))"))
        configure()
        run("generate-lockfile-for-patched-crate", ["generate", "--rust", "-y"])
        configure("locked = true")
        expected = 42 + zlib.crc32(b"dagger") % 7
        built("development-registry-depends-back", "dev-artifacts", expected)
        built("artifacts-registry-depends-back", "artifacts", expected)
        check("registry-depends-back-build", "build")
        git("checkout", "--quiet", ".")
        git("clean", "--quiet", "-fd", "cfg-if")
        built("development-after-second-reset", "dev-artifacts", 42)

        # Settings that select what Cargo builds: features of the workspace's
        # own crates, a profile, and an explicit target.
        featured = LIBRARY.replace(
            "buffer.format(BUILT)",
            'buffer.format(BUILT + if cfg!(feature = "extra") { 100 } else { 0 } + if cfg!(feature = "base") { 0 } else { 1000 })')
        write("lib/Cargo.toml", library_manifest + '[features]\ndefault = ["base"]\nbase = []\nextra = []\n')
        write("lib/src/lib.rs", featured)
        # The app must not turn the library's default features back on.
        write("app/Cargo.toml", (project / "app/Cargo.toml").read_text().replace(
            'smoke-lib = { path = "../lib" }', 'smoke-lib = { path = "../lib", default-features = false }'))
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
        git("checkout", "--quiet", ".")

        # Kinds of target and of dependency: a test and a bench without the
        # test harness, an example, a C library, and a git dependency.
        write("Cargo.toml", '[workspace]\nmembers = ["lib", "macro", "app", "ffi", "gituser"]\nresolver = "2"\n')
        write("lib/Cargo.toml", library_manifest + '[[test]]\nname = "plain"\nharness = false\n'
                                                   '[[bench]]\nname = "speed"\nharness = false\n')
        plain = 'fn main() {\n    assert_eq!(smoke_lib::value(), 40);\n    println!("plain test ran");\n}\n'
        write("lib/tests/plain.rs", plain)
        write("lib/benches/speed.rs", 'fn main() {\n    let _ = smoke_lib::value();\n}\n')
        example = 'fn main() {\n    println!("{}", smoke_lib::value());\n}\n'
        write("app/examples/hello.rs", example)
        write("ffi/Cargo.toml", '[package]\nname = "smoke-ffi"\nversion = "0.1.0"\nedition = "2021"\n'
                                '[lib]\ncrate-type = ["cdylib", "staticlib", "rlib"]\n')
        write("ffi/src/lib.rs", '#[no_mangle]\npub extern "C" fn smoke_ffi_answer() -> u32 {\n    42\n}\n')
        write("gituser/Cargo.toml", '[package]\nname = "smoke-gituser"\nversion = "0.1.0"\nedition = "2021"\n[dependencies]\n'
                                    'itoa = { git = "https://github.com/dtolnay/itoa", rev = "c4bdcb1e7d903a56312ca501109d13621170904d" }\n')
        write("gituser/src/lib.rs", 'pub fn seven() -> String {\n    itoa::Buffer::new().format(7u32).to_string()\n}\n\n'
                                    '#[test]\nfn formats() {\n    assert_eq!(seven(), "7");\n}\n')
        configure()
        run("generate-lockfile-for-target-kinds", ["generate", "--rust", "-y"])
        configure("locked = true")
        run("target-kinds-all-checks", ["check", "--rust"])
        libraries = built("target-kinds-artifacts", "artifacts", 42)
        assert ctypes.CDLL(str(libraries / "debug/libsmoke_ffi.so")).smoke_ffi_answer() == 42
        assert (libraries / "debug/libsmoke_ffi.a").stat().st_size > 0
        broken("harness-less-test", "test", "lib/tests/plain.rs", plain.replace("value(), 40", "value(), 41"), plain)
        # Cargo builds examples when it tests, so a broken one fails the tests
        # and leaves the build alone.
        write("app/examples/hello.rs", example.replace("smoke_lib::value()", "smoke_lib::missing()"))
        check("broken-example-fails-tests", "test", False)
        check("broken-example-passes-build", "build")
        write("app/examples/hello.rs", example)
        check("example-repaired", "test")
        git("checkout", "--quiet", ".")
        git("clean", "--quiet", "-fd", "ffi", "gituser", "app/examples", "lib/benches", "lib/tests/plain.rs")
        built("development-after-third-reset", "dev-artifacts", 42)

        # A build script can successfully read a stub and emit a wrong value.
        # Cargo's declared source input requires planning over the real tree.
        write("lib/src/build_input.rs", "pub const INPUT: u32 = 40;\n")
        write("lib/build.rs", '''fn main() {
    println!("cargo:rerun-if-changed=src/build_input.rs");
    let input = std::fs::read_to_string("src/build_input.rs").unwrap();
    let value = if input.contains("40") { "40" } else { "0" };
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("value.rs"), format!("pub const BUILT: u32 = {value};")).unwrap();
}
''')
        built("build-script-reads-source", "artifacts", 42)
        write("lib/src/build_input.rs", "pub const INPUT: u32 = 0;\n")
        built("build-script-source-edited", "artifacts", 2)
        git("checkout", "--quiet", ".")
        (project / "lib/src/build_input.rs").unlink()

        # A build script that depends on a workspace crate needs that
        # prerequisite's real Rust sources during planning.
        write("Cargo.toml", '[workspace]\nmembers = ["lib", "macro", "app", "buildhelp"]\nresolver = "2"\n')
        write("buildhelp/Cargo.toml", '[package]\nname = "smoke-buildhelp"\nversion = "0.1.0"\nedition = "2021"\n')
        write("buildhelp/src/lib.rs", "pub fn answer() -> u32 {\n    40\n}\n")
        write("lib/Cargo.toml", library_manifest + '[build-dependencies]\nsmoke-buildhelp = { path = "../buildhelp" }\n')
        write("lib/build.rs", '''fn main() {
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let value = format!("pub const BUILT: u32 = {};\\n", smoke_buildhelp::answer());
    std::fs::write(out.join("value.rs"), value).unwrap();
}
''')
        configure()
        run("generate-lockfile-for-build-dependency", ["generate", "--rust", "-y"])
        configure("locked = true")
        built("build-script-needs-workspace-crate", "artifacts", 42)
        check("build-script-needs-workspace-crate-tests", "test")
        git("checkout", "--quiet", ".")
        git("clean", "--quiet", "-fd", "buildhelp")
        built("development-after-fourth-reset", "dev-artifacts", 42)

        write("app/tests/temporary.rs", '''#[test]
fn cargo_creates_the_target_tmpdir() {
    let temp = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"));
    std::fs::write(temp.join("fixture"), "present").unwrap();
}
''')
        check("test-target-temporary-directory", "test")
        (project / "app/tests/temporary.rs").unlink()

        # A test binary is a file in its directory, as under Cargo: a test
        # can link itself beside itself (mise's tests do).
        write("app/tests/itself.rs", '''#[test]
fn links_itself_beside_itself() {
    let exe = std::env::current_exe().unwrap();
    let link = exe.with_extension("linked");
    std::fs::hard_link(&exe, &link).unwrap();
    std::fs::remove_file(link).unwrap();
}
''')
        check("test-links-itself", "test")
        (project / "app/tests/itself.rs").unlink()

        write(".cargo/config.toml", '[target."cfg(all())"]\nrunner = ["env", "CUSTOM_RUNNER=works"]\n')
        write("app/src/main.rs", APP + '''
#[test]
fn uses_cargo_runner() {
    assert_eq!(std::env::var("CUSTOM_RUNNER").as_deref(), Ok("works"));
}
''')
        check("custom-cargo-runner", "test")
        (project / ".cargo/config.toml").unlink()
        git("checkout", "--quiet", ".")

        # Cargo < 1.91 has no per-unit output directories; the module runs one
        # Cargo command per action instead.
        write("rust-toolchain.toml", '[toolchain]\nchannel = "1.90.0"\n')
        check("old-cargo-tests", "test")
        built("old-cargo-artifacts", "artifacts", 42)
        (project / "rust-toolchain.toml").unlink()

        # The same single-command mode, chosen by setting.
        configure("locked = true", "perCrate = false")
        check("whole-workspace-tests", "test")
        fallback = built("whole-workspace-artifacts", "artifacts", 42)
        assert not list(fallback.rglob(".cargo*lock")), "Cargo lock bookkeeping escaped into the artifacts"
        write("app/src/main.rs", APP.replace("value(), 40", "value(), 41"))
        check("whole-workspace-failing-test", "test", False)
        write("app/src/main.rs", APP)

        # Warnings pass by default and fail with denyWarnings, with the
        # warning in the output. Changing the setting recompiles nothing.
        configure("locked = true")
        write("lib/src/lib.rs", LIBRARY + "\nfn unused_helper() {}\n")
        check("warning-passes", "check")
        configure("locked = true", "denyWarnings = true")
        check("warning-denied", "check", False)
        shown("warning-denied", "unused_helper")
        check("warning-denied-build", "build", False)
        # A warning in a crate that is not compiled again is still reported:
        # once committed, the library is unchanged and only the app is built.
        git("add", "-A", ":!dagger.toml")
        git("commit", "--quiet", "-m", "a warning")
        write("app/src/main.rs", APP + "\n// a note\n")
        check("warning-denied-from-cache", "check", False)
        shown("warning-denied-from-cache", "unused_helper")
        configure("locked = true", "perCrate = false", "denyWarnings = true")
        check("warning-denied-whole-workspace", "check", False)
        shown("warning-denied-whole-workspace", "unused_helper")
        # What only Clippy warns about fails Clippy alone.
        configure("locked = true", "denyWarnings = true")
        write("lib/src/lib.rs", LIBRARY + "\npub fn same(x: u32) -> u32 {\n    return x;\n}\n")
        check("clippy-warning-passes-check", "check")
        check("clippy-warning-denied", "clippy", False)
        shown("clippy-warning-denied", "needless_return")
        write("lib/src/lib.rs", LIBRARY)
        check("warnings-repaired", "clippy")
        # Clippy reads its configuration from the nearest directory above a
        # package: the workspace's clippy.toml governs every member.
        write("lib/src/lib.rs", LIBRARY + "\npub fn named(zork: u32) -> u32 {\n    zork + 1\n}\n")
        check("clippy-unconfigured", "clippy")
        write("clippy.toml", 'disallowed-names = ["zork"]\n')
        check("clippy-configuration-denied", "clippy", False)
        shown("clippy-configuration-denied", "zork")
        (project / "clippy.toml").unlink()
        write("lib/src/lib.rs", LIBRARY)
        check("clippy-configuration-removed", "clippy")
        # A package that inherits from the workspace's manifest reads it. A
        # derive macro looks a dependency's name up there: proc-macro-crate
        # asks Cargo for the workspace's manifest, as this macro does.
        write("Cargo.toml", (project / "Cargo.toml").read_text()
              + '[workspace.package]\nedition = "2021"\n[workspace.metadata.smoke]\nread = true\n')
        write("app/Cargo.toml", (project / "app/Cargo.toml").read_text().replace('edition = "2021"', "edition.workspace = true"))
        write("macro/src/lib.rs", '''use proc_macro::TokenStream;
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
''')
        check("workspace-manifest-read", "build")
        # Nextest-style per-test-case runner: process isolation, custom
        # `harness = false` fallback without probing `--list`, substring filter,
        # per-test flake retries, and per-test process-group timeout.
        configure("locked = true")
        write("lib/Cargo.toml", (project / "lib/Cargo.toml").read_text()
              + '\n[[test]]\nname = "custom_harness"\nharness = false\n')
        write("lib/tests/custom_harness.rs", '''fn main() {
    for arg in std::env::args().skip(1) {
        assert_ne!(arg, "--list", "harness = false binary must not be probed with --list");
    }
}
''')
        write("lib/src/lib.rs", LIBRARY + '''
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
''')
        # Filtered run executes only env-isolation tests + custom harness.
        configure("locked = true", 'testFilter = "env"')
        run("runner-isolation-and-custom-harness", ["check", "--rust", "--rust-crate=smoke-lib"])
        # Flaky test fails without retries and passes with testRetries = 1.
        configure("locked = true", 'testFilter = "flaky_once"')
        run("runner-flaky-fails-without-retries", ["check", "--rust", "--rust-crate=smoke-lib"], False)
        shown("runner-flaky-fails-without-retries", "flaky first attempt")
        configure("locked = true", 'testFilter = "flaky_once"', "testRetries = 1")
        run("runner-flaky-passes-with-retry", ["check", "--rust", "--rust-crate=smoke-lib"])
        # Timeout kills the hung test's process group cleanly.
        configure("locked = true", 'testFilter = "hangs_for_timeout"', "testTimeoutSeconds = 1")
        run("runner-timeout-kills-hung-test", ["check", "--rust", "--rust-crate=smoke-lib"], False)
        shown("runner-timeout-kills-hung-test", "timed out after 1s")

        # Fast ELF linker (`mold`) and explicit `extraInputs`.
        configure("locked = true", 'linker = "bogus"')
        check("linker-invalid-rejected", "build", False)
        shown("linker-invalid-rejected", "unsupported linker")
        configure("locked = true", 'linker = "mold"')
        mold_out = built("linker-mold-artifacts", "artifacts", 42)
        mold_bin = (mold_out / "debug/smoke-app").read_bytes()
        assert b"mold " in mold_bin, "expected mold linker signature in exported binary"
        print("PASS linker-mold-verified-elf", flush=True)

        # `extraInputs` mounts ONLY the declared root subpath(s) upfront on pass 1
        # without mounting unrelated root files or triggering the full-workspace fallback.
        write("shared-fixture.txt", "extra-input-ok\n")
        write("assets/greeting.txt", "hello-assets\n")
        write("UNRELATED_ROOT.txt", "do-not-mount\n")
        write("app/tests/reads_extra.rs", '''#[test]
fn reads_declared_extra_input() {
    let text = std::fs::read_to_string("../shared-fixture.txt").expect("shared-fixture.txt");
    assert_eq!(text.trim(), "extra-input-ok");
    let asset = std::fs::read_to_string("../assets/greeting.txt").expect("assets/greeting.txt");
    assert_eq!(asset.trim(), "hello-assets");
    assert!(
        !std::path::Path::new("../UNRELATED_ROOT.txt").exists(),
        "unrelated root file should stay unmounted when extraInputs slices a root subpath"
    );
    assert!(
        !std::path::Path::new("../lib/src/lib.rs").exists(),
        "undeclared sibling package should stay unmounted (must not fall back to full /src)"
    );
}
''')
        configure("locked = true", 'extraInputs = ["smoke-app:../shared-fixture.txt", "smoke-app:../assets"]', 'testFilter = "reads_declared_extra_input"')
        run("extra-inputs-narrow-test", ["check", "--rust", "--rust-crate=smoke-app"])

        # `extraInputs` also includes the declared path in narrow planning (`extraPlanGlobs`
        # must emit `"!"`-prefixed includes so `planFiles` mounts it on pass 1).
        orig_build_rs_extra = (project / "lib/build.rs").read_text()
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

        # Nested workspace member directories are excluded from their parent
        # package's mounted sources (e.g. `app/sub` excluded when compiling/testing `app`).
        orig_root_toml = (project / "Cargo.toml").read_text()
        orig_lock = (project / "Cargo.lock").read_text()
        write("Cargo.toml", orig_root_toml.replace('members = ["lib", "macro", "app"]', 'members = ["lib", "macro", "app", "app/sub"]'))
        write("app/sub/Cargo.toml", '[package]\nname = "smoke-sub"\nversion = "0.1.0"\nedition = "2021"\n')
        write("app/sub/src/lib.rs", "pub fn sub_val() -> u32 { 7 }\n#[test]\nfn sub_ok() { assert_eq!(sub_val(), 7); }\n")
        write("app/tests/nested_excluded.rs", '''#[test]
fn excludes_nested_workspace_member() {
    assert!(
        !std::path::Path::new("sub/src/lib.rs").exists(),
        "nested workspace member app/sub should be excluded from app packageSources"
    );
}
''')
        configure('testFilter = "excludes_nested_workspace_member"')
        run("nested-member-excluded-from-parent", ["check", "--rust", "--rust-crate=smoke-app"])
        configure()
        run("nested-member-tests-pass", ["check", "--rust", "--rust-crate=smoke-sub"])
        write("Cargo.toml", orig_root_toml)
        write("Cargo.lock", orig_lock)
        (project / "app/tests/nested_excluded.rs").unlink()
        subprocess.run(["rm", "-rf", str(project / "app/sub")], check=True)

        # `rust-embed` support: both static `#[folder = "..."]` detection in
        # `declaredExtras` (narrow root subpath mount, pass 1) AND `settledUnits`
        # recovery on `folder '...' does not exist` when not statically declared.
        orig_macro_rs = (project / "macro/src/lib.rs").read_text()
        write("dynamic-assets/token.txt", "dyn-ok\n")
        write("macro/src/lib.rs", orig_macro_rs + '''
#[proc_macro_derive(EmbedFolder, attributes(folder))]
pub fn embed_folder(input: TokenStream) -> TokenStream {
    let text = input.to_string();
    let needle = "folder = \\"";
    let start = text.find(needle).expect("folder attr") + needle.len();
    let end = text[start..].find('"').expect("closing quote");
    let rel = &text[start..start + end];
    let dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join(rel);
    if !dir.exists() {
        panic!("#[derive(RustEmbed)] folder '{}' does not exist", dir.display());
    }
    let _ = std::fs::read_to_string(dir.join("greeting.txt")).expect("greeting.txt");
    assert!(
        !dir.parent().unwrap().join("UNRELATED_ROOT.txt").exists(),
        "#[folder = ...] should slice only the target root subpath, not whole root"
    );
    "".parse().unwrap()
}

#[proc_macro]
pub fn check_dynamic_folder(_: TokenStream) -> TokenStream {
    let dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("../dynamic-assets");
    if !dir.exists() {
        panic!("#[derive(RustEmbed)] folder '{}' does not exist", dir.display());
    }
    let _ = std::fs::read_to_string(dir.join("token.txt")).expect("token.txt");
    "true".parse().unwrap()
}
''')
        write("app/src/main.rs", '''#[derive(smoke_macro::EmbedFolder)]
#[folder = "../assets"]
struct AppAssets;

fn main() {
    let _ = AppAssets;
    println!("embed-static-ok");
}
''')
        configure("locked = true")
        built("rust-embed-static-folder", "artifacts", "embed-static-ok")
        write("app/src/main.rs", '''fn main() {
    assert!(smoke_macro::check_dynamic_folder!());
    println!("embed-settled-ok");
}
''')
        built("rust-embed-settled-recovery", "artifacts", "embed-settled-ok")
        write("macro/src/lib.rs", orig_macro_rs)

        # Per-package scoped env (`packageEnv`) reaches `option_env!()`, overrides
        # stale plan-time `spec.env` values (e.g. from `.cargo/config.toml` `[env]`),
        # and applies to external crates without breaking detached compilation.
        write(".cargo/config.toml", '[env]\nSMOKE_TAG = "stale-plan-time"\n')
        write("app/src/main.rs", '''fn main() {
    println!("{}", option_env!("SMOKE_TAG").unwrap_or("unset"));
}
''')
        configure("locked = true")
        built("package-env-plan-time-default", "artifacts", "stale-plan-time")
        configure("locked = true", 'packageEnv = ["smoke-app:SMOKE_TAG=scoped-ok", "itoa:SMOKE_EXT_TAG=ext-ok"]')
        built("package-env-scoped-artifacts", "artifacts", "scoped-ok")
        (project / ".cargo/config.toml").unlink()

        # `binary` exports one executable and `run` executes it with args.
        write("app/src/main.rs", '''fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    println!("{}:{}", smoke_lib::value(), args.join(","));
}
''')
        configure("locked = true")
        bin_export = args.output / "single-bin-smoke-app"
        run("binary-export", ["api", "call", "rust", "binary", "--name", "smoke-app", "export", "--path", str(bin_export)])
        assert subprocess.check_output([str(bin_export), "hi", "there"], text=True).strip() == "40:hi,there"
        print("PASS binary-single-file", flush=True)
        run("run-binary-with-args", ["api", "call", "rust", "run", "--name", "smoke-app", "--args", "alpha,beta"])
        shown("run-binary-with-args", "40:alpha,beta")

        # `doc` builds workspace docs and respects `denyWarnings`.
        run("doc-passes", ["api", "call", "rust", "doc"])
        write("lib/src/lib.rs", LIBRARY + "\n/// Broken [`NoSuchType`] link.\npub fn documented() {}\n")
        configure("locked = true", "denyWarnings = true")
        run("doc-deny-warnings-fails", ["api", "call", "rust", "doc"], False)
        write("lib/src/lib.rs", LIBRARY)
        configure("locked = true")

        # `bench` compiles and runs workspace `[[bench]]` targets.
        write("app/Cargo.toml", (project / "app/Cargo.toml").read_text()
              + '\n[[bench]]\nname = "smoke_bench"\nharness = false\n')
        write("app/benches/smoke_bench.rs", 'fn main() { println!("bench-ok"); }\n')
        run("bench-no-run", ["api", "call", "rust", "bench", "--no-run"])
        run("bench-run", ["api", "call", "rust", "bench"])

        # `audit` passes on deterministic builds and fails on timestamp non-determinism.
        run("audit-deterministic-passes", ["api", "call", "rust", "audit"])
        shown("audit-deterministic-passes", "deterministic:")
        orig_build_rs = (project / "lib/build.rs").read_text()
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
    print(f"All {len(results)} smoke cases passed", flush=True)


if __name__ == "__main__":
    main()
