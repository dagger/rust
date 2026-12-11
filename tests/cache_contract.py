#!/usr/bin/env python3
"""Compare installed checks and their work against a clean Cargo target."""
import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
from uuid import uuid4

from cargo_plan import native_env, native_inputs, plan_inputs
from trace_steps import trace_steps

IMAGE = "rust:1.100.1-bookworm@sha256:49b7b30d7c9511319995d1d5f6ad7a1859588064d6d8cb67dac487c548d71d86"


class ContractError(AssertionError):
    """A comparison with Cargo failed, rather than the tool itself."""


class Contract:
    def __init__(self, args, root, module):
        self.args = args
        self.project = root / "project"
        self.project.mkdir(parents=True)
        self.logs = root / "logs"
        self.logs.mkdir()
        self.env = {key: value for key, value in os.environ.items()
                    if not key.startswith(("DAGGER_", "OTEL_", "_EXPERIMENTAL_DAGGER"))
                    and key not in {"TRACEPARENT", "TRACESTATE", "BAGGAGE", "SSH_AUTH_SOCK"}}
        self.env.update(DAGGER_ENGINE=args.engine, DAGGER_NO_NAG="1",
                        XDG_CONFIG_HOME=str(root / "config"), CARGO_TERM_COLOR="never")
        self.run("git-init", ["git", "init", "--quiet"])
        self.workspace()
        if args.toolchain:
            self.write("rust-toolchain.toml", f"[toolchain]\nchannel = {json.dumps(args.toolchain)}\n")
        _, version = self.run("cargo-version", ["cargo", "--version"])
        print(version.read_text().strip(), flush=True)
        self.run("lock", ["cargo", "generate-lockfile", "--offline"])
        self.run("add", ["git", "add", "-A"])
        self.run("commit", ["git", "-c", "user.name=Contract", "-c", "user.email=contract@example.com",
                            "-c", "commit.gpgsign=false", "commit", "--quiet", "-m", "Fixture"])
        self.run("dagger-init", [str(args.cli), "init"])
        self.run("dagger-install", [str(args.cli), "module", "install", "--name", "rust", str(module)])
        config = self.project / "dagger.toml"
        with config.open("a") as out:
            out.write(f"\n[modules.rust.settings]\nimage = {json.dumps(IMAGE)}\nlocked = true\n")
        _, changes = self.run("install-changes", ["git", "status", "--porcelain"])
        actual = {line[3:] for line in changes.read_text().splitlines()}
        if "dagger.toml" not in actual or actual - {"dagger.toml", "dagger.lock"}:
            raise ContractError(f"Installing the module changed unexpected files: {sorted(actual)}")

    def run(self, label, cmd, *, allow_failure=False, extra_env=None):
        log = self.logs / f"{label}.log"
        with log.open("w") as out:
            result = subprocess.run(cmd, cwd=self.project, env=self.env | (extra_env or {}),
                                    stdout=out, stderr=subprocess.STDOUT, timeout=180)
        if not allow_failure and result.returncode != 0:
            raise RuntimeError(f"{label} exited {result.returncode}\n{log.read_text()[-5000:]}")
        return result.returncode, log

    def write(self, path, content):
        file = self.project / path
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_text(content)

    def workspace(self):
        self.write("Cargo.toml", '''[workspace]
members = ["a", "b", "c"]
resolver = "2"

[package]
name = "app"
version = "0.0.0"
edition = "2021"

[dependencies]
b = { path = "b", features = ["app-feature"] }
''')
        self.write(".gitignore", "/target\n")
        self.write("README.md", "A workspace.\n")
        version = f"// Fixture instance {uuid4()}\n"
        for name, needs in [("a", ""), ("b", 'a = { path = "../a" }'), ("c", "")]:
            target = f'[lib]\npath = "src/{name}.rs"\n'
            features = '\n[features]\napp-feature = []\n' if name == "b" else ""
            self.write(f"{name}/Cargo.toml",
                       f'[package]\nname = "{name}"\nversion = "0.0.0"\nedition = "2021"\n{target}\n'
                       f'[dependencies]\n{needs}\n{features}')
        self.write("a/src/a.rs", version + "pub fn base() -> u32 { 42 }\n")
        self.write("b/src/b.rs", version + """
pub const PRIMARY: bool = option_env!("CARGO_PRIMARY_PACKAGE").is_some();
pub fn answer() -> u32 { a::base() }
#[test]
fn feature_from_selected_app() {
    if include_str!("../expect-feature.txt").trim() == "off" {
        assert!(!cfg!(feature = "app-feature"), "cache contract: feature from selected app");
    }
}
""")
        self.write("b/expect-feature.txt", "allowed\n")
        self.write("c/src/c.rs", version + """
/// Returns ten.
///
/// ```
/// assert_eq!(c::ten(), 10);
/// ```
pub fn ten() -> u32 { 10 }
#[test]
fn unit() { assert_eq!(ten(), 10); }
""")
        self.write("c/tests/c_it.rs", "#[test]\nfn integration() { assert_eq!(c::ten(), 10); }\n")
        self.write("src/main.rs", version + """
fn main() { println!("{}", b::answer()); }
#[test]
fn primary_package() {
    if include_str!("../expect-dependency.txt").trim() == "dependency" {
        assert!(!b::PRIMARY, "cache contract: primary package");
    }
}
""")
        self.write("expect-dependency.txt", "either\n")
        self.write("tests/launch.rs", """
#[test]
fn launches_cargo_binary() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_app")).output().unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"42\n");
}
""")

    def compare(self, label, packages=(), failure=None, fallback=False, compare_plan=False, prepare_binary=False):
        workspace = ["--workspace"] if not packages else [arg for name in packages for arg in ("-p", name)]
        records = self.logs / f"{label}-commands"
        env = {"CARGO_TARGET_DIR": str(self.logs / f"{label}-target")}
        if compare_plan:
            env.update(native_env(records))
        if prepare_binary:
            self.run(label + "-cargo-build", ["cargo", "build", "--locked", "--offline", *workspace], extra_env=env)
        native_code, cargo = self.run(label + "-cargo", ["cargo", "test", "--locked", "--offline",
                                                         "--no-fail-fast", *workspace],
                                      allow_failure=True, extra_env=env)
        selectors = [f"--rust-crate={name}" for name in packages]
        engine_code, dagger = self.run(label + "-dagger",
                                       [str(self.args.cli), "--progress=plain", "-vvv", "check", "--rust",
                                        "--check=test", *selectors], allow_failure=True)
        native_text = cargo.read_text(errors="replace")
        dagger_text = dagger.read_text(errors="replace")
        if fallback and ("/w/unit run" in dagger_text or "/w/run.sh" in dagger_text or "cargo test --no-fail-fast" not in dagger_text):
            raise ContractError(f"{label}: expected one Cargo test command; see {dagger}")
        if failure:
            if native_code != 101 or not assertion_failed(native_text, failure):
                raise RuntimeError(f"{label}: fresh Cargo did not report {failure!r}\n{native_text[-5000:]}")
            if engine_code != 1 or not assertion_failed(dagger_text, failure):
                raise ContractError(f"{label}: Dagger missed the Cargo assertion {failure!r}; see {dagger}")
            print(f"PASS {label}: the same assertion failed", flush=True)
            return
        if native_code:
            raise RuntimeError(f"{label}: fresh Cargo exited {native_code}\n{native_text[-5000:]}")
        if engine_code:
            raise ContractError(f"{label}: Dagger exited {engine_code} where Cargo passed\n{dagger_text[-5000:]}")
        expected = cargo_targets(native_text)
        if not expected:
            raise RuntimeError(f"{label}: clean Cargo reported no test targets; see {cargo}")
        observed = None if fallback else trace_steps(dagger)
        actual = cargo_targets(dagger_text) if fallback else observed["planned_tests"]
        if actual != expected:
            raise ContractError(f"{label}: test coverage differs; missing {sorted(expected - actual)}, "
                                f"unexpected {sorted(actual - expected)}; see {dagger}")
        if compare_plan:
            export = self.export_plan(label, packages)
            native_graph, dagger_graph = native_inputs(records), plan_inputs(export)
            if native_graph != dagger_graph:
                difference = {key: (native_graph.get(key), dagger_graph.get(key))
                              for key in native_graph.keys() | dagger_graph.keys()
                              if native_graph.get(key) != dagger_graph.get(key)}
                raise ContractError(f"{label}: differences between Cargo and Dagger plans {difference}")
        detail = "whole Cargo command" if fallback else f"completed operations {dict(observed['counts'])}"
        print(f"PASS {label}: {len(expected)} targets, {detail}", flush=True)
        return observed

    def export_plan(self, label, packages=()):
        export = self.logs / f"{label}-dagger-plan"
        flags = [f"--packages={','.join(packages)}"] if packages else []
        self.run(label + "-export", [str(self.args.cli), "api", "call", "rust", "contract-plan", *flags,
                                     "export", f"--path={export}"])
        return export


def assertion_failed(text, message):
    return "panicked at" in text and message in text


def cargo_targets(output):
    # File names are unique in this small fixture. Cargo owns the list of
    # actual binaries and doctest invocations. Bare Cargo success is not
    # evidence that a test ran.
    package = {"main": "app", "launch": "app", "c_it": "c"}
    targets = set()
    for line in output.splitlines():
        line = re.sub(r"\x1b\[[0-9;]*[A-Za-z]", "", line)
        if " | " in line:
            line = line.split(" | ", 1)[1]
        doc = re.match(r"^\s*Doc-tests (\w+)$", line)
        target = re.match(r"^\s*Running (?:unittests )?(\S+\.rs) \(", line)
        if doc:
            targets.add((doc[1], f"{doc[1]}-doctest"))
        elif target:
            name = Path(target[1]).stem
            owner = package.get(name, name)
            targets.add((owner, owner if name == "main" else name))
    return targets


def copy_module(source, destination):
    destination.mkdir()
    shutil.copyfile(source / "dagger-module.toml", destination / "dagger-module.toml")
    for dang in source.glob("*.dang"):
        shutil.copyfile(dang, destination / dang.name)
    shutil.copytree(source / "compiler", destination / "compiler")


def broken_module(source, destination, path, old, new):
    copy_module(source, destination)
    edit = destination / path
    content = edit.read_text()
    assert content.count(old) == 1, f"The deliberate fault no longer matches {edit}"
    edit.write_text(content.replace(old, new))


def compare_switch(contract, compare_plan=False):
    contract.compare("warm-workspace", compare_plan=compare_plan)
    narrowed = contract.compare("first-selection-c", ("c",), compare_plan=compare_plan)
    # The first narrow plan sees the same compiler and runtime inputs for c.
    if narrowed["compiled"] or narrowed["tested"]:
        raise ContractError(f"The first package selection ran extra work: {narrowed['counts']}")


def compare_embedded_helper(contract):
    app = contract.project / "src/main.rs"
    launch = contract.project / "tests/launch.rs"
    original_app = app.read_text()
    original_launch = launch.read_text()
    try:
        launch.write_text('''
#[test]
fn embeds_the_current_helper() {
    let embedded = include_bytes!(env!("CARGO_BIN_EXE_app"));
    let current = std::fs::read(env!("CARGO_BIN_EXE_app")).unwrap();
    assert!(embedded.as_slice() == current.as_slice(), "cache contract: stale embedded binary");
}
''')
        # Cargo guarantees a binary for the test run. Build it first for the
        # native comparison so the compiler that embeds it can read it too.
        contract.compare("embedded-helper", ("app",), prepare_binary=True)
        edited_app = original_app.replace('println!("{}", b::answer());', 'println!("changed {}", b::answer());')
        assert edited_app != original_app, "The fixture's binary edit must change its source"
        app.write_text(edited_app)
        edited = contract.compare("embedded-helper-after-edit", ("app",), prepare_binary=True)
        if "launch" not in edited["compiled"] or ("app", "launch") not in edited["targets"]:
            raise ContractError("Changing an embedded helper must recompile and rerun its test")
    finally:
        app.write_text(original_app)
        launch.write_text(original_launch)


def compare_native_build(contract):
    # The app enables b's feature. Selecting b alone leaves it disabled.
    # Cargo's build script compiles a C archive and tells rustc how to link it.
    # A workspace member also gets linted by Clippy. A dependency outside
    # the member set lets us check Cargo's different reuse decision there.
    root = contract.project / "Cargo.toml"
    root.write_text(root.read_text().replace("[workspace]\n", '[workspace]\nexclude = ["native-helper"]\n'))
    with (contract.project / "b/Cargo.toml").open("a") as manifest:
        manifest.write('\n[dependencies.native-helper]\npath = "../native-helper"\n')
    contract.write("native-helper/Cargo.toml", '[package]\nname = "native-helper"\nversion = "0.1.0"\nedition = "2021"\n')
    contract.write("native-helper/src/lib.rs", "")
    marker = '''eprintln!("fixture build-script run {} {}", env!("CARGO_PKG_NAME"),
        std::fs::read_to_string("/proc/sys/kernel/random/uuid").unwrap().trim());'''
    contract.write("native-helper/build.rs", 'fn main() { println!("cargo::rerun-if-changed=build.rs");\n' + marker + '\n}')
    contract.run("native-lock", ["cargo", "generate-lockfile", "--offline"])
    contract.write("b/build.rs", """use std::{env, path::PathBuf, process::Command};

fn main() {
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    """ + marker + """
    let offset = if env::var_os("CARGO_FEATURE_APP_FEATURE").is_some() { 7 } else { 0 };
    let object = out.join("value.o");
    assert!(Command::new("cc").arg(format!("-DOFFSET={offset}"))
        .args(["-c", "value.c", "-o"]).arg(&object).status().unwrap().success());
    assert!(Command::new("ar").arg("crs").arg(out.join("libvalue.a")).arg(object)
        .status().unwrap().success());
    println!("cargo:rerun-if-changed=value.h");
    println!("cargo:rerun-if-changed=value.c");
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=value");
    println!("cargo:rerun-if-env-changed=FIXTURE_LINK_OFFSET");
    let link_offset = env::var("FIXTURE_LINK_OFFSET").unwrap_or_else(|_| "0".into());
    println!("cargo:rustc-env=LINK_OFFSET={link_offset}");
}
""")
    contract.write("b/value.c", '#include "value.h"\nint native_value(void) { return VALUE + OFFSET; }\n')
    header = "#define VALUE 35\n"
    contract.write("b/value.h", header)
    with (contract.project / "b/src/b.rs").open("a") as rust:
        rust.write("""
extern "C" { fn native_value() -> std::ffi::c_int; }
pub fn linked_value() -> i32 {
    let value = unsafe { native_value() };
    value + env!("LINK_OFFSET").parse::<i32>().unwrap()
}
#[test]
fn linked_archive_matches_features() {
    let expected = if cfg!(feature = "app-feature") { 42 } else { 35 };
    assert_eq!(linked_value(), expected, "cache contract: native archive");
}
""")
    app = contract.project / "src/main.rs"
    app.write_text(app.read_text().replace("b::answer()", "b::linked_value()"))
    cli = str(contract.args.cli)

    def markers(files):
        seen = {}
        for file in files:
            for line in file.read_text().splitlines():
                if line.startswith("fixture build-script run "):
                    package, token = line.split()[-2:]
                    if package in seen:
                        raise ContractError(f"Ambiguous build-script executions for {package}")
                    seen[package] = token
        if seen.keys() != {"b", "native-helper"}:
            raise ContractError(f"Missing build-script execution logs: {seen}")
        return seen

    def script_runs(label, kind):
        # Cargo keeps stderr from the actual script execution, including on
        # a cache hit. A new UUID identifies a rerun even for identical output.
        path = contract.logs / (label + "-stderr")
        contract.run(label + "-script", [cli, "api", "call", "rust", "contract-script-logs",
                                         "--kind", kind, "export", f"--path={path}"])
        return markers(path.rglob("stderr"))

    def cargo_runs(kind):
        args = ["test", "--no-run"] if kind == "test" else [kind]
        _, log = contract.run("native-reuse-" + kind, ["cargo", *args, "--workspace", "--locked",
                              "--offline", "--message-format=json"], extra_env={
                                  "CARGO_TARGET_DIR": str(contract.logs / "shared-native-target")})
        messages = (json.loads(line) for line in log.read_text().splitlines() if line.startswith("{"))
        return markers(Path(m["out_dir"]).parent / "run/stderr" for m in messages
                       if m["reason"] == "build-script-executed")

    def compare_app(label, expected):
        target = contract.logs / (label + "-target")
        _, native = contract.run(label + "-cargo", ["cargo", "run", "--quiet", "--offline", "--locked", "-p", "app"],
                                 extra_env={"CARGO_TARGET_DIR": str(target)})
        executable = contract.logs / (label + "-app")
        contract.run(label + "-build", [cli, "api", "call", "rust", "artifacts", "file",
                                       "--path=debug/app", "export", f"--path={executable}"])
        _, exported = contract.run(label + "-dagger", [str(executable)])
        values = native.read_text().strip(), exported.read_text().strip()
        if values != (str(expected), str(expected)):
            raise ContractError(f"{label}: expected {expected}, Cargo printed {values[0]!r}, Dagger {values[1]!r}")
        print(f"PASS {label}: both executables printed {expected}", flush=True)
        archive, = target.rglob("libvalue.a")
        return archive.read_bytes()

    original = compare_app("native-build", 42)
    built = script_runs("native-build", "build")
    native_built = cargo_runs("build")
    contract.compare("native-workspace-tests")
    contract.run("native-clippy-component", ["rustup", "component", "add", "clippy"])
    for kind in ("test", "check", "clippy"):
        if kind != "test":
            contract.run("native-" + kind, [cli, "check", "--rust", "--check=" + kind])
        actual = script_runs("native-" + kind, kind)
        native = cargo_runs(kind)
        reused = {p for p in actual if actual[p] == built[p]}
        expected = {p for p in native if native[p] == native_built[p]}
        if reused != expected:
            raise ContractError(f"{kind}: Cargo reused build scripts {expected}, Dagger reused {reused}")
        print(f"PASS {kind}: both reused build scripts {sorted(reused)}", flush=True)
    contract.compare("native-feature-off", ("b",))
    contract.compare("native-feature-on", ("b", "app"))

    contract.write("b/value.h", "#define VALUE 36\n")
    contract.compare("native-header-changed", ("b",), failure="cache contract: native archive")
    if compare_app("native-edited-build", 43) == original:
        raise ContractError("The header edit did not change the native control archive")
    if script_runs("native-edited-build", "build")["b"] == built["b"]:
        raise ContractError("The native build script was reused after its header changed")
    contract.write("b/value.h", header)
    contract.compare("native-header-repaired", ("b",))

    # The C compiler gets the original inputs. Only a Cargo directive changes.
    contract.write(".cargo/config.toml", '[env]\nFIXTURE_LINK_OFFSET = "2"\n')
    if compare_app("native-script-directive", 44) != original:
        raise ContractError("The directive-only edit changed the native control archive")
    (contract.project / ".cargo/config.toml").unlink()

    # The workspace wrapper also changes the environment of plain rustc
    # dependencies. A dependency can observe that change without using Clippy.
    message = "cache contract: dependency saw CLIPPY_ARGS"
    contract.write("native-helper/src/lib.rs",
                   f'const _: () = assert!(option_env!("CLIPPY_ARGS").is_none(), "{message}");\n')
    env = {"CARGO_TARGET_DIR": str(contract.logs / "env-target")}
    contract.run("env-check-cargo", ["cargo", "check", "--locked", "--offline", "--workspace"], extra_env=env)
    contract.run("env-check-dagger", [cli, "check", "--rust", "--check=check"])
    depfiles = Path(env["CARGO_TARGET_DIR"]).rglob("native_helper*.d")
    if not any("# env-dep:CLIPPY_ARGS" in p.read_text() for p in depfiles):
        raise ContractError("rustc did not report the dependency's compile-time environment input")
    for label, command, expected, environment in (
            ("cargo", ["cargo", "clippy", "--locked", "--offline", "--workspace"], 101, env),
            ("fresh-cargo", ["cargo", "clippy", "--locked", "--offline", "--workspace"], 101,
             {"CARGO_TARGET_DIR": str(contract.logs / "env-fresh-target")}),
            ("dagger", [cli, "--progress=plain", "-vvv", "check", "--rust", "--check=clippy"], 1, {})):
        code, log = contract.run("env-clippy-" + label, command, allow_failure=True, extra_env=environment)
        if code != expected or message not in log.read_text():
            raise ContractError(f"{label} missed the compile-time environment change; see {log}")
    contract.write("native-helper/src/lib.rs", "")
    print("PASS check to Clippy: a dependency that reads CLIPPY_ARGS sees the change", flush=True)


def verify_fault(args, root, name, module, expected):
    try:
        contract = Contract(args, root, module)
        if name == "missing-primary":
            contract.write("expect-dependency.txt", "dependency\n")
            contract.compare("workspace-primary", failure="cache contract: primary package")
        elif name == "scope-in-key":
            compare_switch(contract)
        elif name == "helper-only-at-runtime":
            compare_embedded_helper(contract)
        else:
            contract.compare("c-doctest", ("c",))
    except ContractError as error:
        if expected not in str(error):
            raise
        print(f"PASS deliberate {name}: {error}", flush=True)
        return
    raise AssertionError(f"The contract accepted the deliberately broken module {name}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cli", required=True, type=Path)
    parser.add_argument("--engine", required=True)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--mutations", action="store_true")
    parser.add_argument("--toolchain", help="rustup toolchain to exercise in both tools")
    parser.add_argument("--expect", choices=("replay", "cargo", "auto"), default="replay")
    args = parser.parse_args()
    args.cli = args.cli.resolve()
    module = Path(__file__).resolve().parents[1]
    args.output = args.output.resolve()
    args.output.mkdir(parents=True)
    inspected = args.output / "inspected-module"
    copy_module(module, inspected)
    main_file = inspected / "main.dang"
    definition = "type Rust {"
    debug = '''
  pub contractPlan(ws: Workspace!, packages: [String!]! = []): Directory! {
    planned(projectSource(ws), "test", packages).built.directory("/rec/actions")
  }
  pub contractScriptLogs(ws: Workspace!, kind: String!): Directory! {
    planned(projectSource(ws), kind).built.directory("/t").filter(include: ["**/run/stderr"])
  }
'''
    main_file.write_text(main_file.read_text().replace(definition, definition + debug, 1))
    contract = Contract(args, args.output, inspected)
    if args.toolchain or args.expect != "replay":
        plan = contract.export_plan("check-layout")
        supported = json.loads((plan / "plan.json").read_text())["supported"]
        mode = "replay" if supported else "cargo"
        print(f"Cargo execution path: {mode}", flush=True)
        if args.expect not in (mode, "auto"):
            raise ContractError(f"Expected {args.expect} and got {mode}")
        if not supported:
            contract.compare("workspace", fallback=True)
            contract.write("expect-dependency.txt", "dependency\n")
            contract.compare("app-dependency", ("app",), fallback=True)
            contract.compare("workspace-primary", failure="cache contract: primary package", fallback=True)
            contract.write("expect-dependency.txt", "either\n")
            contract.write("b/expect-feature.txt", "off\n")
            contract.compare("b-alone", ("b",), fallback=True)
            contract.compare("b-with-app", ("b", "app"), failure="cache contract: feature from selected app", fallback=True)
            return
    compare_switch(contract, compare_plan=True)

    # Cargo gives a package's compilers the name of its readme, which a plan
    # holds; what the readme says is no input of one.
    contract.write("README.md", "This workspace has no build scripts.\n")
    readme = contract.compare("c-after-readme-edit", ("c",))
    if readme["layers"] or readme["compiled"] or readme["tested"]:
        raise ContractError(f"A README invalidated unrelated planning or work: {readme}")

    contract.write("expect-dependency.txt", "dependency\n")
    contract.compare("workspace-primary", failure="cache contract: primary package")
    contract.compare("app-dependency", ("app",), compare_plan=True)
    source = contract.project / "c/src/c.rs"
    source.write_text(source.read_text() + "// Edit an unselected member.\n")
    unrelated = contract.compare("app-after-unrelated-edit", ("app",))
    if unrelated["compiled"] or unrelated["tested"]:
        raise ContractError(f"An edit to unselected c invalidated app: {unrelated}")
    contract.write("expect-dependency.txt", "either\n")
    compare_embedded_helper(contract)
    compare_native_build(contract)
    contract.write("b/expect-feature.txt", "off\n")
    contract.compare("b-alone", ("b",))
    contract.compare("b-with-app", ("b", "app"), failure="cache contract: feature from selected app")
    with (contract.project / "dagger.toml").open("a") as config:
        config.write("perCrate = false\n")
    contract.compare("fallback-b-alone", ("b",), fallback=True)
    contract.compare("fallback-b-with-app", ("b", "app"), failure="cache contract: feature from selected app", fallback=True)

    if args.mutations:
        with tempfile.TemporaryDirectory(prefix="rust-contract-mutations-") as scratch:
            root = Path(scratch)
            no_env = root / "no-primary"
            broken_module(module, no_env, "compiler/planner/record.rs", '"CARGO_MAKEFLAGS", "MAKEFLAGS",',
                          '"CARGO_PRIMARY_PACKAGE", "CARGO_MAKEFLAGS", "MAKEFLAGS",')
            verify_fault(args, args.output / "missing-primary", "missing-primary", no_env,
                         "Dagger missed the Cargo assertion")
            no_doc = root / "no-doctest"
            broken_module(module, no_doc, "compiler.dang",
                          '(u.kind == "test" or u.kind == "doctest")', 'u.kind == "test"')
            verify_fault(args, args.output / "missing-doctest", "missing-doctest", no_doc,
                         "test coverage differs; missing [('c', 'c-doctest')]")
            wide = root / "scope-in-key"
            base = "return bases[i] }"
            broken_module(module, wide, "compiler/replay/schedule.go", base,
                          'return bases[i].WithMountedFile("/view/selection", planner.File("/rec/actions/plan.json")) }')
            verify_fault(args, args.output / "scope-in-key", "scope-in-key", wide,
                         "The first package selection ran extra work")
            runtime_helper = root / "helper-only-at-runtime"
            broken_module(module, runtime_helper, "compiler/replay/schema.go",
                          "append(append([]artifact{}, u.Inputs...), u.Helpers...)", "u.Inputs")
            verify_fault(args, args.output / "helper-only-at-runtime", "helper-only-at-runtime", runtime_helper,
                         "couldn't read")


if __name__ == "__main__":
    main()
