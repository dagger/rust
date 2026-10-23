#!/usr/bin/env python3
"""Exercise an installed Cargo module using a matching Dagger CLI and engine."""
import argparse
import json
import os
import shutil
from pathlib import Path
import subprocess
import tempfile

IMAGE = "rust:1.99.1-bookworm@sha256:48b7f435b8fc6378ce43b44f15e3a47fd8919b2825f835c39bd4bd3da50af5b8"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cli", type=Path, required=True)
    parser.add_argument("--runner-host", required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    args.cli = args.cli.resolve()
    args.output.mkdir(parents=True, exist_ok=False)
    module = Path(__file__).resolve().parents[1]
    env = {k: v for k, v in os.environ.items() if k not in {
        "SSH_AUTH_SOCK", "DAGGER_SESSION_PORT", "DAGGER_SESSION_TOKEN",
        "DAGGER_CLOUD_TOKEN", "DAGGER_CLOUD_URL", "DAGGER_ENGINE", "DAGGER_CLOUD_ENGINE",
    } and not k.startswith("OTEL_EXPORTER_")}
    env.update(_EXPERIMENTAL_DAGGER_RUNNER_HOST=args.runner_host,
               DAGGER_NO_NAG="1", XDG_CONFIG_HOME=str(args.output / "config"))
    results = []

    with tempfile.TemporaryDirectory(prefix="dagger-rust-smoke-") as tmp:
        project = Path(tmp)
        subprocess.run(["git", "init", "--quiet", str(project)], check=True)

        def write(name, value):
            path = project / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(value)

        write("Cargo.toml", '[workspace]\nmembers = ["lib", "macro", "app"]\nresolver = "2"\n')
        write("lib/Cargo.toml", '[package]\nname = "smoke-lib"\nversion = "0.1.0"\nedition = "2021"\n')
        write("lib/build.rs", '''fn main() {
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("value.rs"), "pub const BUILT: u32 = 40;\\n").unwrap();
}
''')
        library = '''include!(concat!(env!("OUT_DIR"), "/value.rs"));
pub fn value() -> u32 {
    BUILT
}
'''
        write("lib/src/lib.rs", library)
        write("macro/Cargo.toml", '[package]\nname = "smoke-macro"\nversion = "0.1.0"\nedition = "2021"\n[lib]\nproc-macro = true\n')
        write("macro/src/lib.rs", '''use proc_macro::TokenStream;
#[proc_macro]
pub fn two(_: TokenStream) -> TokenStream {
    "2".parse().unwrap()
}
''')
        write("app/Cargo.toml", '[package]\nname = "smoke-app"\nversion = "0.1.0"\nedition = "2021"\n[dependencies]\nsmoke-lib = { path = "../lib" }\nsmoke-macro = { path = "../macro" }\n')
        write("app/src/main.rs", '''fn main() {
    println!("{}", smoke_lib::value() + smoke_macro::two!());
}

#[test]
fn value() {
    assert_eq!(smoke_lib::value(), 40);
}
''')
        configuration = f'''[modules.rust]
source = {json.dumps(str(module))}
legacy-default-path = true
[modules.rust.settings]
cacheKey = {json.dumps(project.name)}
image = {json.dumps(IMAGE)}
'''
        write("target/unrelated/keep", "preserve me\n")
        write("target/dagger/stale", "delete me\n")

        def run(label, command, success=True):
            with (args.output / (label + ".log")).open("w") as log:
                proc = subprocess.run([str(args.cli), *command], cwd=project,
                                      env=env, stdout=log, stderr=subprocess.STDOUT, timeout=600)
            results.append({"case": label, "command": command, "exit_code": proc.returncode,
                            "expected_success": success})
            (args.output / "results.json").write_text(json.dumps(results, indent=2) + "\n")
            if (proc.returncode == 0) != success:
                raise AssertionError(f"{label}: see {args.output / (label + '.log')}")
            print(f"PASS {label}", flush=True)

        def assert_binary(path, expected):
            actual = subprocess.check_output([str(path)], text=True).strip()
            assert actual == str(expected), (path, actual, expected)

        api = ["api", "call", "-m", str(module), "--image", IMAGE, "--locked",
               "--cache-key", project.name]
        run("matching-cli-version", ["version"])
        run("install-module", ["module", "install", "--name", "rust", str(module)])
        assert "[modules.rust]" in (project / "dagger.toml").read_text()
        write("dagger.toml", configuration)
        run("locked-requires-lockfile", api + ["artifacts", "--source", str(project), "sync"], False)
        run("generate-unlocked", ["generate", "--rust", "-y"])
        assert (project / "Cargo.lock").is_file()
        assert not (project / "target/dagger/stale").exists()
        assert (project / "target/unrelated/keep").read_text() == "preserve me\n"
        assert_binary(project / "target/dagger/debug/smoke-app", 42)
        run("installed-checks-and-generation", ["check", "--rust"])
        write("lib/src/lib.rs", library + '\ncompile_error!("invalid source tripwire");\n')
        run("invalid-source-fails", ["check", "--rust", "--check=check"], False)
        write("lib/src/lib.rs", library)
        run("repaired-source-passes", ["check", "--rust", "--check=check"])
        original_test = (project / "app/src/main.rs").read_text()
        write("app/src/main.rs", original_test.replace("value(), 40", "value(), 41"))
        run("failing-test-fails", ["check", "--rust", "--check=test"], False)
        write("app/src/main.rs", original_test)
        run("repaired-test-passes", ["check", "--rust", "--check=test"])
        output = args.output / "development"

        def dev_build(label, expected):
            run(label, api + ["dev-artifacts", "--source", str(project), "export", "--path", str(output)])
            assert_binary(output / "debug/smoke-app", expected)

        dev_build("development-first", 42)
        write("lib/src/lib.rs", library.replace("    BUILT\n", "    BUILT + 2\n"))
        dev_build("development-edit", 44)
        write("lib/src/lib.rs", library)
        dev_build("development-revert", 42)
        # The generator must reject a managed symlink instead of traversing it.
        shutil.rmtree(project / "target/dagger")
        (project / "target/dagger").symlink_to(project / "target/unrelated", target_is_directory=True)
        run("managed-symlink-rejected", ["generate", "--rust", "-y"], False)
        assert (project / "target/unrelated/keep").read_text() == "preserve me\n"


if __name__ == "__main__":
    main()
