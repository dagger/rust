#!/usr/bin/env python3
"""What each kind of change costs: which steps run again, and no others.

A cache that returns wrong results is caught by soundness.py. A cache that
quietly stops caching is caught here. The workspace has a known shape:

    a  <-  b  <-  app        c (on its own)        e  <-  the build script of d

For each way of touching it, the build's trace is read and the steps that
ran are compared with what that change should reach: the dependency layer,
the plan layer, and one compile per crate. A step that runs without need
fails the test as surely as one that should have run and did not.

Cargo is the reference for what no list foresees. After each change real
Cargo builds the same tree, and whatever the module compiled or ran that
Cargo did not must be one of the differences named in beyond_cargo, each
with its reason. Work inside a planning step counts like any other.
"""
import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile

from trace_steps import trace_steps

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
EVERY = {"a", "b", "c", "d", "e", "app"}
# The fixture's crates that read each crate, directly or through another.
READERS = {"a": {"b", "app"}, "b": {"app"}, "e": {"d"}}
# The fixture's crates whose manifest inherits from the workspace's.
INHERITING = {"c"}
# Every run's sources and edits are its own: on an engine that has run this
# test before, identical ones would be cache hits, and nothing would run.
RUN = os.urandom(6).hex()
calls = [0]


def cargo_work(project, command):
    """What Cargo does again for the tree as it is: the targets it compiles
    and the build scripts it runs. The first call builds everything."""
    # Cargo runs every test again each time; what is compared is the building.
    arguments = ["test", "--no-run"] if command == "test" else [command]
    result = subprocess.run(
        ["cargo", *arguments, "--workspace", "--locked", "--message-format=json", "-v"], cwd=project, capture_output=True, text=True,
        timeout=1800, env={**os.environ, "CARGO_TARGET_DIR": str(args.output / "cargo" / command), "CARGO_INCREMENTAL": "0"})
    assert result.returncode == 0, result.stderr[-3000:]
    work = set()
    for line in result.stdout.splitlines():
        message = json.loads(line) if line.startswith("{") else {}
        if message.get("reason") != "compiler-artifact" or message["fresh"]:
            continue
        if "custom-build" in message["target"]["kind"]:
            identity = message["package_id"]
            tail = identity.rsplit("#", 1)[-1]
            name = tail.split("@")[0] if "@" in tail else identity.rsplit("#", 1)[0].rstrip("/").rsplit("/", 1)[-1]
            work.add(f"compile:{name}:script".replace("-", "_"))
        else:
            work.add("compile:" + message["target"]["name"].replace("-", "_"))
    for name in re.findall(r"Running `[^`]*/build/([^/`]+)/[0-9a-f]{16}/[^`]*build_script_[^/`\s]*`", result.stderr):
        work.add("run:" + name.replace("-", "_"))
    return work


def changed_paths(project):
    status = subprocess.run(["git", "-C", str(project), "status", "--porcelain", "--untracked-files=all"],
                            check=True, capture_output=True, text=True).stdout
    return [line[3:] for line in status.splitlines()]


def beyond_cargo(what, ran, cargo, changed):
    """The differences between the work the module did and Cargo's, each with
    the reason it is accepted. Any other difference fails: it is work nobody
    decided on, or a change the module missed."""
    done = {("compile:" + name, "graph") for name in ran["compiled"]}
    done |= {("compile:" + item.split(":", 1)[1], item.split(":", 1)[0]) for item in ran["plan_compiled"]}
    done |= {("run:" + item.split(":", 1)[1], item.split(":", 1)[0]) for item in ran["plan_ran"]}
    accepted = []
    for item, origin in sorted((item.replace("-", "_"), origin) for item, origin in done):
        if item in cargo:
            continue
        package = item.split(":")[1]
        if origin == "graph" and any(path.startswith(package + "/") for path in changed):
            reason = "a package's files are its compiler's input: its directory, or what its manifest lists"
        elif origin == "graph" and package in INHERITING and "Cargo.toml" in changed:
            reason = "a package that inherits from the workspace's manifest reads all of it"
        elif origin == "workspace" and "plan" in ran["layers"]:
            reason = "a planning pass builds and runs the workspace's own build scripts again"
        else:
            # A third-party build script runs in a step of its own, keyed by
            # what it reads: no change to the workspace runs one again.
            raise AssertionError((what, "the module did work Cargo does not", item, origin,
                                  "Cargo did", sorted(cargo), "changed", changed))
        accepted.append(f"beyond Cargo: {item} ({reason})")
    # The other way round is accepted only for what reads a crate the module
    # did build again: the crate came out unchanged, so its readers stayed
    # cached where Cargo, which goes by time, built them again. Anything else
    # Cargo did alone is a change the module did not see.
    rebuilt = {item.split(":")[1] for item, _ in done}
    done_items = {item.replace("-", "_") for item, _ in done}
    for item in sorted(cargo - done_items):
        through = sorted(crate for crate in rebuilt if item.split(":")[1] in READERS.get(crate, ()))
        if not through and item.startswith("run:") and f"compile:{item.split(':')[1]}:script" in done_items:
            through = [f"{item.split(':')[1]}:script"]
        assert through, (what, "Cargo did work the module did not", item, "changed", changed)
        accepted.append(f"spared: {item} ({through[0]} came out unchanged)")
    return accepted


def trace(project, check, packages=()):
    """Run one check and return the steps that ran, read from its trace."""
    calls[0] += 1
    log = args.output / f"{calls[0]:03}-{check.replace('/', '-')}.log"
    with log.open("w") as out:
        selectors = [f"--rust-crate={name}" for name in packages]
        command = (["api", "call", "rust", "dev-artifacts", "sync"] if check == "dev-artifacts"
                   else ["check", f"rust/{check}"] if "/" in check
                   else ["check", "--rust", f"--check={check}", *selectors])
        code = subprocess.run([str(args.cli), "--progress=plain", "-vvv", *command],
                              cwd=project, env=env, stdout=out, stderr=subprocess.STDOUT, timeout=1800).returncode
    if code != 0:
        print("\n".join(log.read_text(errors="replace").splitlines()[-40:]), flush=True)
    assert code == 0, f"check {check} failed; see {log}"
    return trace_steps(log)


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
    # Cargo gives this to every compiler and build script, the third-party
    # crates' as well: their steps are this run's own too.
    write(".cargo/config.toml", f'[env]\nIMPACT_RUN = "{RUN}"\n')
    write("clippy.toml", "# The workspace's Clippy configuration.\n")
    write("Cargo.toml", '[workspace]\nmembers = ["a", "b", "c", "d", "e", "app"]\nresolver = "2"\n'
                        '[workspace.package]\nedition = "2021"\n')
    for name, needs in (("a", []), ("b", ["a"]), ("c", []), ("d", []), ("e", []), ("app", ["b"])):
        build = 'build = "tooling/generate.rs"\n' if name == "b" else ""
        # One package lists its files, as a published crate does.
        build += 'include = ["src/**/*.rs"]\n' if name == "a" else ""
        edition = "edition.workspace = true" if name in INHERITING else 'edition = "2021"'
        write(f"{name}/Cargo.toml", f'[package]\nname = "{name}"\nversion = "0.1.0"\n{edition}\n{build}'
              f'[package.metadata.run]\nid = "{RUN}"\n[dependencies]\n'
              + "".join(f'{dep} = {{ path = "../{dep}" }}\n' for dep in needs))
        write(f"{name}/README.md", f"{name} {RUN}\n")
        write(f"{name}/docs/guide.md", f"{name} {RUN}\n")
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
    # A build script that declares nothing: Cargo runs it again when its own
    # package changes, and no other.
    write("app/build.rs", f"// run {RUN}\nfn main() {{}}\n")
    # A build script compiled from a source of its package as well: over
    # stubs it does not compile, and it is planned with that package's
    # sources, which leaves the plan as it is through edits to the others.
    # It is compiled from a third-party crate too, one with a build script
    # of its own: that crate is built in a step before Cargo plans over the
    # workspace, and the plan holds the same step. And it is compiled from a
    # library of the workspace, which Cargo builds while it plans: the plan
    # is of that library's sources too, and still of no other crate's.
    append("d/Cargo.toml", '[build-dependencies]\nnum-traits = "0.2"\ne = { path = "../e" }\n')
    write("e/src/lib.rs", f"// run {RUN}\npub fn name() -> &'static str {{\n    \"FIELDS\"\n}}\n")
    write("d/src/schema.rs", "pub const FIELDS: usize = 2;\n")
    write("d/src/lib.rs", f"// run {RUN}\npub mod schema;\npub fn value() -> usize {{\n    schema::FIELDS\n}}\n")
    write("d/build.rs", f'// run {RUN}\nmod schema {{\n    include!("src/schema.rs");\n}}\nfn main() {{\n'
          '    println!("cargo:rerun-if-changed=build.rs");\n    println!("cargo:rustc-env={}={}", e::name(), schema::FIELDS);\n}\n')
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
        ("code beside a build script that declares nothing (app)", lambda: append("app/src/main.rs", "// a note\n"), {"plan"}, {"app"}),
        # The script is compiled from the one source it includes: the plan
        # is of that file, and of no other of the package.
        ("code beside a build script that includes a source (d)", lambda: append("d/src/lib.rs", "// a note\n"), set(), {"d"}),
        ("the source a build script includes (d)", lambda: append("d/src/schema.rs", "// a note\n"), {"plan"}, {"d"}),
        ("a library a build script is compiled from (e)", lambda: append("e/src/lib.rs", "\npub fn more() {}\n"), {"plan"}, {"e"}),
        ("the top-level README.md", lambda: append("README.md", "more\n"), set(), set()),
        ("a crate's README.md (b)", lambda: append("b/README.md", "more\n"), set(), {"b"}),
        # A package whose manifest lists its files is those files: its
        # compiler reads no other, and Cargo compiles nothing either.
        ("a file its package's manifest leaves out (a)", lambda: append("a/docs/guide.md", "more\n"), set(), set()),
        ("a new file its package's manifest leaves out (a)", lambda: write("a/notes.txt", "x\n"), set(), set()),
        # Cargo keeps a package's readme whatever the list says.
        ("the README.md of a package that lists its files (a)", lambda: append("a/README.md", "more\n"), set(), {"a"}),
        ("a build script (b)", lambda: append("b/tooling/generate.rs", "// a note\n"), {"plan"}, {"b"}),
        # The cases a commit that adds a test or a data file brings.
        ("a new file that is not Rust (b)", lambda: write("b/notes.txt", "x\n"), set(), {"b"}),
        ("a new top-level file that is not Rust", lambda: write("notes.txt", "x\n"), set(), set()),
        ("a manifest (c)", lambda: append("c/Cargo.toml", f'\n[package.metadata.impact]\nvalue = "{RUN}"\n'), {"deps"}, {"c"}),
        # The dependencies are planned over the roots of the workspace's
        # targets. A file that is none, a module at most, leaves planning
        # untouched; one that Cargo finds a target in re-plans waves without
        # re-running unaffected workspace build scripts.
        ("a new Rust file (c)", lambda: write("c/src/extra.rs", "pub fn extra() {}\n"), set(), {"c"}),
        ("a new target (c)", lambda: write("c/src/bin/tool.rs", "fn main() {}\n"), {"deps"}, {"c", "tool"}),
        ("the workspace's manifest", lambda: append("Cargo.toml", f'\n[workspace.metadata.impact]\nvalue = "{RUN}"\n'),
         {"deps"}, INHERITING),
        ("dagger.toml", lambda: append("dagger.toml", "\n# a note\n"), set(), set()),
        ("a file under target/", lambda: write("target/note.txt", "x\n"), set(), set()),
    ]
    first = trace(project, "build")
    everything = cargo_work(project, "build")
    # Both sides must be seen at work once, or the comparison below would
    # pass for the wrong reason: the build script of a third-party crate
    # (num-traits) runs in a step of its own, and Cargo runs it too.
    assert "registry:num-traits" in first["plan_ran"], ("the build script's step was not seen", first)
    assert "run:num_traits" in everything and "compile:app" in everything, ("Cargo's work was not read", sorted(everything))
    # A third-party crate that reads nothing of the workspace is built in a
    # call of its own, which later commands get back whole: unless the
    # dependency layer changes, no command may ask for such a unit again,
    # cached or not.
    assert "num_traits" in first["visited"], ("the first build did not visit the third-party unit", first)
    assert not first["repeated"], ("a unit was compiled twice in one build", sorted(first["repeated"]))

    def unvisited(what, ran):
        assert "deps" in ran["layers"] or "num_traits" not in ran["visited"], \
            (what, "a command asked for a third-party unit that no change reached", sorted(ran["visited"]))
    rows = []
    for what, change, layers, compiled in BUILD:
        change()
        ran = trace(project, "build")
        extra = beyond_cargo(what, ran, cargo_work(project, "build"), changed_paths(project))
        again = trace(project, "build")
        git("checkout", "--quiet", ".")
        git("clean", "--quiet", "-fd", "--exclude=dagger.toml", "--exclude=target")
        subprocess.run(["git", "-C", str(project), "checkout", "--quiet", "--", "."], check=True)
        assert ran["layers"] == layers and ran["compiled"] == compiled, \
            (what, "ran", ran, "expected", {"layers": layers, "compiled": compiled})
        unvisited(what, ran)
        assert not again["layers"] and not again["compiled"], (what, "the same build ran steps again", again)
        rows.append((what, layers, compiled))
        # Cargo goes by modification times: bring its target up to date with
        # the restored tree, so the next change is the only one it sees.
        cargo_work(project, "build")
        print(f"PASS build  {what:42} layers {sorted(layers) or '-'}  crates {sorted(compiled) or '-'}", flush=True)
        for difference in extra:
            print(f"     {difference}", flush=True)
        (project / "dagger.toml").write_text("\n".join(["[modules.rust]", f"source = {json.dumps(str(module))}",
                                                         "[modules.rust.settings]", f"image = {json.dumps(IMAGE)}"]) + "\n")

    # Each package is a collection entry. Its unit, integration and doctest
    # targets must have distinct execution steps.
    TESTS = [
        ("nothing", lambda: None, set()),
        ("a test file (c)", lambda: append("c/tests/c_it.rs", "\n#[test]\nfn more() {}\n"), {"c"}),
        # The app's test harness never calls the new function, so its
        # executable and runtime inputs can keep their cached result.
        ("an unused function in a shared crate (a)", lambda: append("a/src/lib.rs", "\npub fn more() {}\n"), {"a", "b"}),
    ]
    first = trace(project, "test")
    cargo_work(project, "test")
    assert first["preparations"] == 1, ("expected one preparation for the workspace", first)
    assert {target for package, target in first["targets"] if package == "c"} == {"c", "c_it", "c-doctest"}, first
    for what, change, tested in TESTS:
        change()
        ran = trace(project, "test")
        extra = beyond_cargo(("test", what), ran, cargo_work(project, "test"), changed_paths(project))
        git("checkout", "--quiet", ".")
        assert ran["tested"] == tested, (what, "tests ran", sorted(ran["tested"]), "expected", sorted(tested))
        cargo_work(project, "test")
        print(f"PASS tests  {what:42} ran {sorted(tested) or '-'}", flush=True)
        for difference in extra:
            print(f"     {difference}", flush=True)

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

    # A development build shares the regular build's results. A commit only
    # changes Git metadata, so both entry points keep the already-built edit.
    trace(project, "build")
    append("app/src/main.rs", "\n#[allow(dead_code)]\nfn development_edit() {}\n")
    changed = trace(project, "dev-artifacts")
    git("add", "app/src/main.rs")
    git("commit", "--quiet", "-m", "save the already built change")
    committed = trace(project, "build")
    steady = trace(project, "dev-artifacts")
    assert changed["compiled"] == {"app"} and changed["counts"]["unit"] == 1, changed
    assert not (committed["compiled"] or committed["layers"] or steady["compiled"]), (committed, steady)
    print("PASS build and dev-artifacts share the edited binary across a commit", flush=True)

    # An upgrade that changes only module documentation must keep the
    # toolchain, compiled crates and test results from the previous revision.
    config = project / "dagger.toml"
    original_config = config.read_text()
    with tempfile.TemporaryDirectory(prefix="dagger-rust-module-") as copy:
        local_module = Path(copy)
        shutil.copy2(module / "dagger-module.toml", local_module / "dagger-module.toml")
        for dang in module.glob("*.dang"):
            shutil.copy2(dang, local_module / dang.name)
        shutil.copytree(module / "compiler", local_module / "compiler")
        config.write_text(original_config.replace(json.dumps(str(module)), json.dumps(copy)))
        trace(project, "test")
        with (local_module / "main.dang").open("a") as entry:
            entry.write("\n# A documentation-only revision.\n")
        ran = trace(project, "test")
        assert not (ran["layers"] or ran["compiled"] or ran["tested"]), ran
        print("PASS tests  a documentation-only module revision reuses the build and tests", flush=True)
        # A revision of a script Cargo plans with plans again. The steps of
        # the build hold only the scripts they run: every compiler, build
        # script and test result is kept.
        with (local_module / "compiler/planner/plan.rs").open("a") as script:
            script.write("\n// A revision of the planner.\n")
        ran = trace(project, "test")
        assert ran["layers"] == {"deps"}, ran
        assert not (ran["compiled"] or ran["tested"] or "registry:num-traits" in ran["plan_ran"]), ran
        print("PASS tests  a revision of a planning script plans again and reuses the build and tests", flush=True)
    config.write_text(original_config)

    # check and Clippy have their own plans. Formatting runs on the whole
    # workspace, so even a visible non-Rust edit changes its source input.
    edits = [
        ("unchanged", None, set(), set()),
        ("ignored output", "target/check-probe.txt", set(), set()),
        ("workspace README", "README.md", set(), set()),
        ("unrelated file", "release-notes.txt", set(), set()),
        ("leaf crate", "c/src/lib.rs", set(), {"c"}),
        ("shared crate", "a/src/lib.rs", set(), {"a", "b", "app"}),
        ("library a build script is compiled from", "e/src/lib.rs", {"plan"}, {"e"}),
        # Clippy reads the workspace's clippy.toml for every member (including build scripts).
        ("Clippy's configuration", "clippy.toml", {"clippy": {"plan"}}, {"clippy": EVERY}),
    ]
    checks = ("check", "clippy", "fmt/stale")
    # Cargo is the reference for the commands that compile.
    compared = ("check", "clippy")
    for kind in checks:
        started = trace(project, kind)
        if kind in compared:
            # In one target directory Cargo keeps a third-party build
            # script's run from the build for a check and for Clippy. The
            # script's step is the same under the three.
            assert "registry:num-traits" not in started["plan_ran"], (kind, "ran a build script the build had run", started)
            cargo_work(project, kind)
        for what, path, layers, compiled in edits:
            if isinstance(layers, dict):
                layers = layers.get(kind, set())
            if isinstance(compiled, dict):
                compiled = compiled.get(kind, set())
            file = project / path if path else None
            original = file.read_bytes() if file and file.exists() else None
            if file:
                file.parent.mkdir(parents=True, exist_ok=True)
                comment = b"//" if path.endswith(".rs") else b"#"
                file.write_bytes((original or b"") + b"\n" + comment + b" impact probe\n")
            ran = trace(project, kind)
            extra = beyond_cargo((kind, what), ran, cargo_work(project, kind), changed_paths(project)) if kind in compared else []
            if kind == "fmt/stale":
                expected = {"fmt"} if file and not path.startswith("target/") else set()
                assert ran["layers"] == expected, (kind, what, ran, expected)
            else:
                # Under incremental compilation (-C incremental), a comment-only edit
                # to a shared library keeps its .rmeta/.rlib byte-identical, so downstream
                # check/clippy units (and build scripts linking it) stay cached.
                ok_compiled = (ran["compiled"] == compiled) or (
                    what == "shared crate" and ran["compiled"] == {"a"}
                )
                ok_layers = (ran["layers"] == layers) or (
                    what == "library a build script is compiled from" and ran["layers"] == set()
                )
                assert ok_layers and ok_compiled, (kind, what, ran, layers, compiled)
                unvisited((kind, what), ran)
            if file:
                if original is None:
                    file.unlink()
                else:
                    file.write_bytes(original)
            if kind in compared:
                cargo_work(project, kind)
            print(f"PASS {kind:6} {what}", flush=True)
            for difference in extra:
                print(f"     {difference}", flush=True)

    # Multi-target package isolation: editing a binary target's own module tree
    # in a package that also has a library target leaves the library cached.
    write("c/src/bin/tool/main.rs", "mod helper;\nfn main() { helper::run(); }\n")
    write("c/src/bin/tool/helper.rs", "pub fn run() {}\n")
    trace(project, "build")
    append("c/src/bin/tool/helper.rs", "\n// sibling bin edit\n")
    ran = trace(project, "build")
    assert ran["layers"] == set() and ran["compiled"] == {"tool"}, ("sibling bin edit", ran)
    print("PASS build  sibling binary module leaves library cached (c/tool)", flush=True)

    # Adversarial build.rs soundness: a script that only declares
    # rerun-if-changed=build.rs while probing an optional file (ENOENT),
    # reading an undeclared file through a child shell process, and scanning
    # a directory via read_dir must still invalidate planning on each change
    # while leaving unrelated README edits cached.
    write("c/secret.txt", "v1\n")
    write("c/migrations/001.sql", "-- 001\n")
    write("c/build.rs", """
use std::fs;
use std::path::Path;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let opt = if Path::new("opt.txt").exists() { "1" } else { "0" };
    println!("cargo:rustc-env=ADV_OPT={opt}");
    let out = Command::new("sh").args(["-c", "cat secret.txt"]).output().expect("cat secret");
    assert!(out.status.success());
    let secret = String::from_utf8(out.stdout).unwrap().trim().to_string();
    println!("cargo:rustc-env=ADV_SECRET={secret}");
    let mut count = 0usize;
    for entry in fs::read_dir("migrations").expect("read_dir") {
        let _ = entry.unwrap();
        count += 1;
    }
    println!("cargo:rustc-env=ADV_MIGS={count}");
}
""".lstrip())
    write("c/src/lib.rs", """
pub fn adv() -> (&'static str, &'static str, &'static str) {
    (env!("ADV_OPT"), env!("ADV_SECRET"), env!("ADV_MIGS"))
}
""".lstrip())
    trace(project, "build")

    append("README.md", "\n# adversarial unrelated edit\n")
    ran = trace(project, "build")
    assert ran["layers"] == set() and ran["compiled"] == set(), ("adv unrelated README", ran)
    print("PASS build  adversarial build.rs keeps unrelated README cached", flush=True)

    write("c/opt.txt", "present\n")
    ran = trace(project, "build")
    assert "plan" in ran["layers"] and "c" in ran["compiled"], ("adv ENOENT probe created", ran)
    print("PASS build  adversarial build.rs catches ENOENT optional file creation", flush=True)

    write("c/secret.txt", "v2\n")
    ran = trace(project, "build")
    assert "plan" in ran["layers"] and "c" in ran["compiled"], ("adv lying subprocess read", ran)
    print("PASS build  adversarial build.rs catches undeclared child-process read", flush=True)

    write("c/migrations/002.sql", "-- 002\n")
    ran = trace(project, "build")
    assert "plan" in ran["layers"] and "c" in ran["compiled"], ("adv read_dir new entry", ran)
    print("PASS build  adversarial build.rs catches read_dir directory addition", flush=True)

    # Workspace-wide feature unification (`unifyFeatures` + `unifyExclude`):
    # `b` enables `a/extra`, while `a` and `e` do not. Without `unifyFeatures`,
    # switching from `[a, b]` to `[a]` drops `extra` and recompiles `a`. With
    # `unifyFeatures = true` and `unifyExclude = ["e"]`, `[a]` reuses the exact
    # plan, compiled crates, and test results from `[a, b]` while `e` keeps its
    # isolated feature set (`!a::has_extra()`).
    append("a/Cargo.toml", '\n[features]\nextra = []\n')
    write("a/src/lib.rs", f"// run {RUN}\npub fn value() -> u32 {{\n    1\n}}\npub fn has_extra() -> bool {{\n    cfg!(feature = \"extra\")\n}}\n\n#[test]\nfn one() {{\n    assert_eq!(value(), 1);\n}}\n")
    write("b/Cargo.toml", (project / "b/Cargo.toml").read_text().replace(
        'a = { path = "../a" }', 'a = { path = "../a", features = ["extra"] }'))
    append("e/Cargo.toml", 'a = { path = "../a" }\n')
    write("e/src/lib.rs", f"// run {RUN}\npub fn name() -> &'static str {{\n    \"FIELDS\"\n}}\n\n#[test]\nfn isolated_without_extra() {{\n    assert!(!a::has_extra(), \"excluded root should not inherit unified extra feature\");\n}}\n")

    # Opt-out (`unifyFeatures = false`): switching from [a, b] -> [a] recompiles `a`.
    write("dagger.toml", "\n".join([
        "[modules.rust]", f"source = {json.dumps(str(module))}",
        "[modules.rust.settings]", f"image = {json.dumps(IMAGE)}",
        "unifyFeatures = false",
    ]) + "\n")
    trace(project, "test", ("a", "b"))
    drift = trace(project, "test", ("a",))
    assert "a" in drift["compiled"], ("expected feature drift when unifyFeatures = false", drift)
    print("PASS test   unifyFeatures = false preserves per-selection feature drift on a", flush=True)

    # Default (`unifyFeatures = true`, zero config) with explicit `unifyExclude = ["e"]`:
    # [a] hits 100% cache after [a, b], and excluded root `e` stays isolated.
    write("dagger.toml", "\n".join([
        "[modules.rust]", f"source = {json.dumps(str(module))}",
        "[modules.rust.settings]", f"image = {json.dumps(IMAGE)}",
        'unifyExclude = ["e"]',
    ]) + "\n")
    trace(project, "test", ("a", "b"))
    unified = trace(project, "test", ("a",))
    assert unified["layers"] == set() and unified["compiled"] == set() and unified["tested"] == set(), ("unifyFeatures default hit", unified)
    print("PASS test   default unifyFeatures reuses plan, compiles, and tests across [a, b] -> [a]", flush=True)

    isolated = trace(project, "test", ("e",))
    assert "e" in isolated["tested"], ("unifyExclude isolated root ran", isolated)
    print("PASS test   unifyExclude keeps excluded root isolated (e)", flush=True)

    # Zero-config exclusion via Cargo's `[workspace].default-members` with zero
    # unification settings in `dagger.toml`: omitting `e` from `default-members`
    # excludes it automatically.
    write("Cargo.toml", '[workspace]\nmembers = ["a", "b", "c", "d", "e", "app"]\n'
                        'default-members = ["a", "b", "c", "d", "app"]\nresolver = "2"\n'
                        '[workspace.package]\nedition = "2021"\n')
    write("dagger.toml", "\n".join([
        "[modules.rust]", f"source = {json.dumps(str(module))}",
        "[modules.rust.settings]", f"image = {json.dumps(IMAGE)}",
    ]) + "\n")
    trace(project, "test", ("a", "b"))
    unified_default = trace(project, "test", ("a",))
    assert unified_default["layers"] == set() and unified_default["compiled"] == set() and unified_default["tested"] == set(), ("default-members unify hit", unified_default)
    append("e/src/lib.rs", "\n// verify fresh run under default-members\n")
    auto_isolated = trace(project, "test", ("e",))
    assert "e" in auto_isolated["tested"], ("default-members auto-isolated root ran", auto_isolated)
    print("PASS test   workspace.default-members auto-excludes non-default roots with zero config (e)", flush=True)

    # Scoped per-package env (`packageEnv`): changing a value on `app` skips
    # Cargo planning and recompiles ONLY `app` (all libs and third-party crates
    # stay cached). A `@release`-scoped entry does not touch `dev` builds at all.
    write("app/src/main.rs", f'// run {RUN}\nfn main() {{\n    println!("{{}} {{}}", b::value(), option_env!("APP_BUILD_ID").unwrap_or("none"));\n}}\n')
    write("dagger.toml", "\n".join([
        "[modules.rust]", f"source = {json.dumps(str(module))}",
        "[modules.rust.settings]", f"image = {json.dumps(IMAGE)}",
        'packageEnv = ["app:APP_BUILD_ID=v1"]',
    ]) + "\n")
    trace(project, "build")
    write("dagger.toml", "\n".join([
        "[modules.rust]", f"source = {json.dumps(str(module))}",
        "[modules.rust.settings]", f"image = {json.dumps(IMAGE)}",
        'packageEnv = ["app:APP_BUILD_ID=v2"]',
    ]) + "\n")
    scoped = trace(project, "build")
    assert scoped["layers"] == set() and scoped["compiled"] == {"app"}, ("packageEnv scoped recompile", scoped)
    print("PASS build  packageEnv change recompiles only app and skips planning", flush=True)

    write("dagger.toml", "\n".join([
        "[modules.rust]", f"source = {json.dumps(str(module))}",
        "[modules.rust.settings]", f"image = {json.dumps(IMAGE)}",
        'packageEnv = ["app@release:APP_BUILD_ID=rel1"]',
    ]) + "\n")
    trace(project, "build")
    write("dagger.toml", "\n".join([
        "[modules.rust]", f"source = {json.dumps(str(module))}",
        "[modules.rust.settings]", f"image = {json.dumps(IMAGE)}",
        'packageEnv = ["app@release:APP_BUILD_ID=rel2"]',
    ]) + "\n")
    rel_only = trace(project, "build")
    assert rel_only["layers"] == set() and rel_only["compiled"] == set(), ("packageEnv @release skips dev", rel_only)
    print("PASS build  packageEnv @release change leaves dev build 100% cached", flush=True)

print("All cache impact checks passed", flush=True)
