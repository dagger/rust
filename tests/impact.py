#!/usr/bin/env python3
"""What each kind of change costs: which steps run again, and no others.

A cache that returns wrong results is caught by soundness.py. A cache that
quietly stops caching is caught here. The workspace has a known shape:

    a  <-  b  <-  app        c (on its own)

For each way of touching it, the build's trace is read and the steps that
ran are compared with what that change should reach: the dependency layer,
the plan layer, and one compile per crate. A step that runs without need
fails the test as surely as one that should have run and did not.
"""
import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile

IMAGE = "rust:1.100.1-bookworm@sha256:49b7b30d7c9511319995d1d5f6ad7a1859588064d6d8cb67dac487c548d71d86"

parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
parser.add_argument("--cli", type=Path, required=True)
parser.add_argument("--engine", required=True, help="engine address, e.g. tcp://127.0.0.1:1234")
parser.add_argument("--output", type=Path, required=True)
args = parser.parse_args()
args.cli = args.cli.resolve()
args.output.mkdir(parents=True, exist_ok=False)
module = Path(__file__).resolve().parents[1]
env = {k: v for k, v in os.environ.items() if k not in {
    "SSH_AUTH_SOCK", "DAGGER_SESSION_PORT", "DAGGER_SESSION_TOKEN",
    "DAGGER_CLOUD_TOKEN", "DAGGER_CLOUD_URL", "DAGGER_ENGINE", "DAGGER_CLOUD_ENGINE",
    "TRACEPARENT", "TRACESTATE", "BAGGAGE",
} and not k.startswith("OTEL_")}
env.update(DAGGER_ENGINE=args.engine, DAGGER_NO_NAG="1", XDG_CONFIG_HOME=str(args.output / "config"))
EVERY = {"a", "b", "c", "app"}
# Every run's sources and edits are its own: on an engine that has run this
# test before, identical ones would be cache hits, and nothing would run.
RUN = os.urandom(6).hex()
calls = [0]


def trace(project, check, packages=()):
    """Run one check and return the steps that ran, read from its trace."""
    calls[0] += 1
    log = args.output / f"{calls[0]:03}-{check}.log"
    with log.open("w") as out:
        selectors = [f"--rust-crate={name}" for name in packages]
        code = subprocess.run([str(args.cli), "check", "--rust", f"--check={check}", *selectors, "--progress=plain", "-vvv"],
                              cwd=project, env=env, stdout=out, stderr=subprocess.STDOUT, timeout=1800).returncode
    if code != 0:
        print("\n".join(log.read_text(errors="replace").splitlines()[-40:]), flush=True)
    assert code == 0, f"check {check} failed; see {log}"
    # A step's call is printed on one line or, in a narrow terminal, with one
    # argument per line: gather each span's lines before reading it.
    text, status = {}, {}
    for line in log.read_text(errors="replace").splitlines():
        # Without a terminal the CLI may still colour its output.
        line = re.sub(r"\x1b\[[0-9;]*[A-Za-z]", "", line)
        match = re.match(r"^\s*(?:┃\s*)?(\d+)\s*: (.*)", line)
        if not match or "level=" in line:
            continue
        span, rest = match.groups()
        text[span] = text.get(span, "") + " " + rest
        finished = re.search(r"\b(DONE|CACHED|ERROR)\b", rest)
        if finished:
            status[span] = finished.group(1)
    step = {}
    for span, joined in text.items():
        plain = re.sub(r'[\[\]",┆]', " ", joined)
        named = re.search(r"/w/(plan|unit|run)\.sh\s+(\S+)?", plain)
        # The dependency layer is Cargo itself, run over the stubs.
        if not named and "withExec" in joined and re.search(r"\bcargo\s+(build|check|test|clippy)\b", plain) and "/w/" not in plain:
            step[span] = ("deps", None, None)
        if "withExec" in joined and re.search(r"\bcargo\s+fmt\b", plain):
            step[span] = ("fmt", None, None)
        if named and "withExec" in joined:
            script, first = named.groups()
            found = re.search(r"/rec/(\S+?)\.sh", plain)
            unit = found.group(1) if found else None
            step[span] = (script, first, unit)
    # A trace without a single step of the module's would make every
    # expectation of "nothing ran" pass for the wrong reason.
    if not step:
        lines = log.read_text(errors="replace").splitlines()
        print(f"{len(lines)} lines, {len(text)} spans", flush=True)
        print("\n".join(line[:200] for line in lines if "xec" in line or "/w/" in line)[:6000], flush=True)
        raise AssertionError(f"check {check}: no step of the module in the trace; see {log}")
    ran = {"layers": set(), "compiled": set(), "tested": set(), "targets": set()}
    ran["preparations"] = sum("Compiler.prepareTests(" in call and status.get(span) == "DONE"
                              for span, call in text.items())
    for span, (script, first, unit) in step.items():
        if status.get(span) != "DONE":
            continue
        name = re.sub(r"-[0-9a-f]{16}$", "", (unit or "").rsplit("/", 1)[-1])
        if script in ("deps", "plan", "fmt"):
            ran["layers"].add(script)
        elif script == "unit":
            ran["compiled"].add(name)
        elif script == "run":
            ran["tested"].add(first)
            ran["targets"].add((first, name))
    return ran


with tempfile.TemporaryDirectory(prefix="dagger-rust-impact-") as tmp:
    project = Path(tmp)

    def write(name, text):
        path = project / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def git(*command):
        subprocess.run(["git", "-C", str(project), "-c", "user.name=impact", "-c", "user.email=impact@example.com",
                        "-c", "commit.gpgsign=false", *command], check=True, stdout=subprocess.DEVNULL)

    def append(name, text):
        with (project / name).open("a") as target:
            target.write(text)

    subprocess.run(["git", "init", "--quiet", str(project)], check=True)
    write(".gitignore", "target\n")
    write("README.md", f"impact fixture {RUN}\n")
    write("Cargo.toml", '[workspace]\nmembers = ["a", "b", "c", "app"]\nresolver = "2"\n')
    for name, needs in (("a", []), ("b", ["a"]), ("c", []), ("app", ["b"])):
        build = 'build = "tooling/generate.rs"\n' if name == "b" else ""
        write(f"{name}/Cargo.toml", f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2021"\n{build}'
              f'[package.metadata.run]\nid = "{RUN}"\n[dependencies]\n'
              + "".join(f'{dep} = {{ path = "../{dep}" }}\n' for dep in needs))
        write(f"{name}/README.md", f"{name} {RUN}\n")
    # A third-party crate whose build script runs the compiler itself to probe
    # what it supports (num-traits, through autocfg). Such commands are not
    # Cargo's and must not be taken for units.
    append("c/Cargo.toml", 'num-traits = "0.2"\n')
    write("a/src/lib.rs", f"// run {RUN}\npub fn value() -> u32 {{\n    1\n}}\n\n#[test]\nfn one() {{\n    assert_eq!(value(), 1);\n}}\n")
    write("b/tooling/input.rs", 'pub const WATCH: &str = "tooling";\n')
    write("b/tooling/generate.rs", f'// run {RUN}\nmod input;\nfn main() {{\n'
          '    println!("cargo:rerun-if-changed={}", input::WATCH);\n}\n')
    write("b/src/lib.rs", f"// run {RUN}\npub fn value() -> u32 {{\n    a::value() + 1\n}}\n")
    write("c/src/lib.rs", f"// run {RUN}\npub fn value() -> u32 {{\n    10\n}}\n")
    write("c/tests/c_it.rs", f"// run {RUN}\n#[test]\nfn ten() {{\n    assert_eq!(c::value(), 10);\n}}\n")
    write("app/src/main.rs", f'// run {RUN}\nfn main() {{\n    println!("{{}}", b::value());\n}}\n')
    write("dagger.toml", "\n".join(["[modules.rust]", f"source = {json.dumps(str(module))}",
                                    "[modules.rust.settings]", f"image = {json.dumps(IMAGE)}"]) + "\n")
    subprocess.run([str(args.cli), "generate", "--rust", "-y"], cwd=project, env=env, check=True,
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=1800)
    git("add", "-A", ":!dagger.toml")
    git("commit", "--quiet", "-m", "base")

    # Each change, and what it must reach: the layers, and the crates compiled.
    BUILD = [
        ("nothing", lambda: None, set(), set()),
        ("code in a crate nothing depends on (c)", lambda: append("c/src/lib.rs", "\npub fn more() {}\n"), set(), {"c"}),
        ("code in a crate others depend on (a)", lambda: append("a/src/lib.rs", "\npub fn more() {}\n"), set(), {"a", "b", "app"}),
        ("a comment (b)", lambda: append("b/src/lib.rs", "// a note\n"), set(), {"b", "app"}),
        ("the top-level README.md", lambda: append("README.md", "more\n"), {"plan"}, set()),
        ("a crate's README.md (b)", lambda: append("b/README.md", "more\n"), {"plan"}, {"b", "app"}),
        ("a build script (b)", lambda: append("b/tooling/generate.rs", "// a note\n"), {"plan"}, {"b", "app"}),
        ("a manifest (c)", lambda: append("c/Cargo.toml", f'\n[package.metadata.impact]\nvalue = "{RUN}"\n'), {"deps", "plan"}, EVERY),
        ("a new Rust file (c)", lambda: write("c/src/extra.rs", "pub fn extra() {}\n"), {"deps", "plan"}, EVERY),
        ("dagger.toml", lambda: append("dagger.toml", "\n# a note\n"), set(), set()),
        ("a file under target/", lambda: write("target/note.txt", "x\n"), set(), set()),
    ]
    trace(project, "build")
    rows = []
    for what, change, layers, compiled in BUILD:
        change()
        ran = trace(project, "build")
        again = trace(project, "build")
        git("checkout", "--quiet", ".")
        git("clean", "--quiet", "-fd", "--exclude=dagger.toml", "--exclude=target")
        subprocess.run(["git", "-C", str(project), "checkout", "--quiet", "--", "."], check=True)
        assert ran["layers"] == layers and ran["compiled"] == compiled, \
            (what, "ran", ran, "expected", {"layers": layers, "compiled": compiled})
        assert not again["layers"] and not again["compiled"], (what, "the same build ran steps again", again)
        rows.append((what, layers, compiled))
        print(f"PASS build  {what:42} layers {sorted(layers) or '-'}  crates {sorted(compiled) or '-'}", flush=True)
        (project / "dagger.toml").write_text("\n".join(["[modules.rust]", f"source = {json.dumps(str(module))}",
                                                         "[modules.rust.settings]", f"image = {json.dumps(IMAGE)}"]) + "\n")

    # Each package is a collection entry. Its unit, integration and doctest
    # targets must have distinct execution steps.
    TESTS = [
        ("nothing", lambda: None, set()),
        ("a test file (c)", lambda: append("c/tests/c_it.rs", "\n#[test]\nfn more() {}\n"), {"c"}),
        ("code in a crate others depend on (a)", lambda: append("a/src/lib.rs", "\npub fn more() {}\n"), {"a", "b", "app"}),
    ]
    first = trace(project, "test")
    assert first["preparations"] == 1, ("expected one preparation for the workspace", first)
    assert {target for package, target in first["targets"] if package == "c"} == {"c", "c_it", "c-doctest"}, first
    for what, change, tested in TESTS:
        change()
        ran = trace(project, "test")
        git("checkout", "--quiet", ".")
        assert ran["tested"] == tested, (what, "tests ran", sorted(ran["tested"]), "expected", sorted(tested))
        print(f"PASS tests  {what:42} ran {sorted(tested) or '-'}", flush=True)

    # Warm a single package and an overlapping pair. A new test in c must
    # run for either selection containing c. Switching back to a previously
    # tested selection on the same tree must reuse its results.
    for packages in [("c",), ("b", "c"), ("b",)]:
        trace(project, "test", packages)
    append("c/tests/c_it.rs", "\n#[test]\nfn selected_edit() { assert_eq!(c::value(), 10); }\n")
    selections = [("b",), ("b", "c"), ("c",), ("c", "b"), ("b",)]
    for packages in selections:
        ran = trace(project, "test", packages)
        assert not (ran["tested"] - {"c"}), (packages, ran)
        if packages == ("b", "c"):
            assert ("c", "c_it") in ran["targets"], (packages, ran)
        if packages in [("c", "b"), ("b",)]:
            assert not ran["compiled"] and not ran["tested"], (packages, ran)
    git("checkout", "--quiet", "--", "c/tests/c_it.rs")
    print("PASS tests  switch between single packages and an overlapping pair after an edit", flush=True)

    # An upgrade that changes only module documentation must keep the
    # toolchain, compiled crates and test results from the previous revision.
    config = project / "dagger.toml"
    original_config = config.read_text()
    with tempfile.TemporaryDirectory(prefix="dagger-rust-module-") as copy:
        local_module = Path(copy)
        for file in ("dagger-module.toml", "main.dang"):
            shutil.copy2(module / file, local_module / file)
        for folder in ("compiler", "scripts"):
            shutil.copytree(module / folder, local_module / folder)
        config.write_text(original_config.replace(json.dumps(str(module)), json.dumps(copy)))
        trace(project, "test")
        with (local_module / "main.dang").open("a") as entry:
            entry.write("\n# A documentation-only revision.\n")
        ran = trace(project, "test")
        assert not (ran["layers"] or ran["compiled"] or ran["tested"]), ran
    config.write_text(original_config)
    print("PASS tests  a documentation-only module revision reuses the build and tests", flush=True)

    # check and Clippy have their own plans. Formatting runs on the whole
    # workspace, so even a visible non-Rust edit changes its source input.
    edits = [
        ("unchanged", None, set(), set()),
        ("ignored output", "target/check-probe.txt", set(), set()),
        ("workspace README", "README.md", {"plan"}, set()),
        ("unrelated file", "release-notes.txt", {"plan"}, set()),
        ("leaf crate", "c/src/lib.rs", set(), {"c"}),
        ("shared crate", "a/src/lib.rs", set(), {"a", "b", "app"}),
    ]
    checks = ("check", "clippy", "fmt")
    for kind in checks:
        trace(project, kind)
        for what, path, layers, compiled in edits:
            file = project / path if path else None
            original = file.read_bytes() if file and file.exists() else None
            if file:
                file.parent.mkdir(parents=True, exist_ok=True)
                file.write_bytes((original or b"") + b"\n// impact probe\n")
            ran = trace(project, kind)
            if kind == "fmt":
                expected = {"fmt"} if file and not path.startswith("target/") else set()
                assert ran["layers"] == expected, (kind, what, ran, expected)
            else:
                assert ran["layers"] == layers and ran["compiled"] == compiled, (kind, what, ran, layers, compiled)
            if file:
                if original is None:
                    file.unlink()
                else:
                    file.write_bytes(original)
            print(f"PASS {kind:6} {what}", flush=True)

print("All cache impact checks passed", flush=True)
