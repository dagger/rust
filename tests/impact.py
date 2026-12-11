#!/usr/bin/env python3
"""Verify exact cache invalidation scope per edit against real Cargo.

Workspace shape:
    a  <-  b  <-  app        c (on its own)        e  <-  the build script of d

After each edit, the steps executed by the module are checked against the exact
expected layers/crates and compared with real Cargo on the same tree.
"""
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile

from harness import MODULE_ROOT, TestWorkspace, common_parser, copy_module
from trace_steps import trace_steps

args = common_parser(__doc__, raw_description=True).parse_args()
args.output = args.output.resolve()
args.output.mkdir(parents=True, exist_ok=False)

EVERY = {"a", "b", "c", "d", "e", "app"}
READERS = {"a": {"b", "app"}, "b": {"app"}, "e": {"d"}}
INHERITING = {"c"}
# Unique salt per run so an engine warm from an earlier run still executes baseline work.
RUN = os.urandom(6).hex()


def cargo_work(project, command):
    """Return targets compiled and build scripts run by real Cargo on project."""
    arguments = ["test", "--no-run"] if command == "test" else [command]
    result = subprocess.run(
        ["cargo", *arguments, "--workspace", "--locked", "--message-format=json", "-v"],
        cwd=project, capture_output=True, text=True, timeout=1800,
        env={**os.environ, "CARGO_TARGET_DIR": str(args.output / "cargo" / command), "CARGO_INCREMENTAL": "0"},
    )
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


def beyond_cargo(what, ran, cargo, changed):
    """Validate every difference between module work and Cargo work."""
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
            raise AssertionError((what, "the module did work Cargo does not", item, origin,
                                  "Cargo did", sorted(cargo), "changed", changed))
        accepted.append(f"beyond Cargo: {item} ({reason})")
    rebuilt = {item.split(":")[1] for item, _ in done}
    done_items = {item.replace("-", "_") for item, _ in done}
    for item in sorted(cargo - done_items):
        through = sorted(crate for crate in rebuilt if item.split(":")[1] in READERS.get(crate, ()))
        if not through and item.startswith("run:") and f"compile:{item.split(':')[1]}:script" in done_items:
            through = [f"{item.split(':')[1]}:script"]
        assert through, (what, "Cargo did work the module did not", item, "changed", changed)
        accepted.append(f"spared: {item} ({through[0]} came out unchanged)")
    return accepted


with tempfile.TemporaryDirectory(prefix="dagger-rust-impact-") as tmp:
    project = Path(tmp)
    ws = TestWorkspace(project, args.cli, args.engine, args.output, identity="impact", timeout=1800)
    write, append = ws.write, ws.append

    def changed_paths():
        return [line[3:] for line in ws.git("status", "--porcelain", "--untracked-files=all", capture=True).splitlines()]

    def trace(check, packages=()):
        selectors = [f"--rust-crate={name}" for name in packages]
        command = (["api", "call", "rust", "dev-artifacts", "sync"] if check == "dev-artifacts"
                   else ["check", f"rust/{check}"] if "/" in check
                   else ["check", "--rust", f"--check={check}", *selectors])
        log = ws.output / f"{ws.calls + 1:03}-{check.replace('/', '-')}.log"
        _, log = ws.dagger(f"check {check}", "--progress=plain", "-vvv", *command, log_path=log)
        return trace_steps(log)

    ws.init_git()
    ws.write_files({
        ".gitignore": "target\n",
        "README.md": f"impact fixture {RUN}\n",
        ".cargo/config.toml": f'[env]\nIMPACT_RUN = "{RUN}"\n',
        "clippy.toml": "# The workspace's Clippy configuration.\n",
        "Cargo.toml": '[workspace]\nmembers = ["a", "b", "c", "d", "e", "app"]\nresolver = "2"\n[workspace.package]\nedition = "2021"\n',
        "a/src/lib.rs": f"// run {RUN}\npub fn value() -> u32 {{\n    1\n}}\n\n#[test]\nfn one() {{\n    assert_eq!(value(), 1);\n}}\n",
        "b/tooling/input.rs": 'pub const WATCH: &str = "tooling";\n',
        "b/tooling/generate.rs": f'// run {RUN}\nmod input;\nfn main() {{\n    println!("cargo:rerun-if-changed={{}}", input::WATCH);\n}}\n',
        "b/src/lib.rs": f"// run {RUN}\npub fn value() -> u32 {{\n    a::value() + 1\n}}\n",
        "c/src/lib.rs": f"// run {RUN}\npub fn value() -> u32 {{\n    10\n}}\n",
        "c/tests/c_it.rs": f"// run {RUN}\n#[test]\nfn ten() {{\n    assert_eq!(c::value(), 10);\n}}\n",
        "app/src/main.rs": f'// run {RUN}\nfn main() {{\n    println!("{{}}", b::value());\n}}\n',
        "app/build.rs": f"// run {RUN}\nfn main() {{}}\n",
        "e/src/lib.rs": f'// run {RUN}\npub fn name() -> &\'static str {{\n    "FIELDS"\n}}\n',
        "d/src/schema.rs": "pub const FIELDS: usize = 2;\n",
        "d/src/lib.rs": f"// run {RUN}\npub mod schema;\npub fn value() -> usize {{\n    schema::FIELDS\n}}\n",
        "d/build.rs": (
            f'// run {RUN}\nmod schema {{\n    include!("src/schema.rs");\n}}\nfn main() {{\n'
            '    println!("cargo:rerun-if-changed=build.rs");\n'
            '    println!("cargo:rustc-env={}={}", e::name(), schema::FIELDS);\n}\n'
        ),
    })
    for name, needs in (("a", []), ("b", ["a"]), ("c", []), ("d", []), ("e", []), ("app", ["b"])):
        build = ('build = "tooling/generate.rs"\n' if name == "b" else "") + ('include = ["src/**/*.rs"]\n' if name == "a" else "")
        edition = "edition.workspace = true" if name in INHERITING else 'edition = "2021"'
        write(f"{name}/Cargo.toml", f'[package]\nname = "{name}"\nversion = "0.1.0"\n{edition}\n{build}'
              f'[package.metadata.run]\nid = "{RUN}"\n[dependencies]\n'
              + "".join(f'{dep} = {{ path = "../{dep}" }}\n' for dep in needs))
        write(f"{name}/README.md", f"{name} {RUN}\n")
        write(f"{name}/docs/guide.md", f"{name} {RUN}\n")
    # Third-party crate using autocfg (runs rustc inside build.rs); must stay isolated from workspace edits.
    append("c/Cargo.toml", 'num-traits = "0.2"\n')
    append("d/Cargo.toml", '[build-dependencies]\nnum-traits = "0.2"\ne = { path = "../e" }\n')
    ws.configure()
    subprocess.run([str(ws.cli), "generate", "--rust", "-y"], cwd=project, env=ws.env, check=True,
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=1800)
    ws.commit("base")

    BUILD = [
        ("nothing", lambda: None, set(), set()),
        ("code in a crate nothing depends on (c)", lambda: append("c/src/lib.rs", "\npub fn more() {}\n"), set(), {"c"}),
        ("code in a crate others depend on (a)", lambda: append("a/src/lib.rs", "\npub fn more() {}\n"), set(), {"a", "b", "app"}),
        ("a comment (b)", lambda: append("b/src/lib.rs", "// a note\n"), set(), {"b", "app"}),
        ("code beside a build script that declares nothing (app)", lambda: append("app/src/main.rs", "// a note\n"), {"plan"}, {"app"}),
        ("code beside a build script that includes a source (d)", lambda: append("d/src/lib.rs", "// a note\n"), set(), {"d"}),
        ("the source a build script includes (d)", lambda: append("d/src/schema.rs", "// a note\n"), {"plan"}, {"d"}),
        ("a library a build script is compiled from (e)", lambda: append("e/src/lib.rs", "\npub fn more() {}\n"), {"plan"}, {"e"}),
        ("the top-level README.md", lambda: append("README.md", "more\n"), set(), set()),
        ("a crate's README.md (b)", lambda: append("b/README.md", "more\n"), set(), {"b"}),
        ("a file its package's manifest leaves out (a)", lambda: append("a/docs/guide.md", "more\n"), set(), set()),
        ("a new file its package's manifest leaves out (a)", lambda: write("a/notes.txt", "x\n"), set(), set()),
        ("the README.md of a package that lists its files (a)", lambda: append("a/README.md", "more\n"), set(), {"a"}),
        ("a build script (b)", lambda: append("b/tooling/generate.rs", "// a note\n"), {"plan"}, {"b"}),
        ("a new file that is not Rust (b)", lambda: write("b/notes.txt", "x\n"), set(), {"b"}),
        ("a new top-level file that is not Rust", lambda: write("notes.txt", "x\n"), set(), set()),
        ("a manifest (c)", lambda: append("c/Cargo.toml", f'\n[package.metadata.impact]\nvalue = "{RUN}"\n'), {"deps"}, {"c"}),
        ("a new Rust file (c)", lambda: write("c/src/extra.rs", "pub fn extra() {}\n"), set(), {"c"}),
        ("a new target (c)", lambda: write("c/src/bin/tool.rs", "fn main() {}\n"), {"deps"}, {"c", "tool"}),
        ("the workspace's manifest", lambda: append("Cargo.toml", f'\n[workspace.metadata.impact]\nvalue = "{RUN}"\n'),
         {"deps"}, INHERITING),
        ("dagger.toml", lambda: append("dagger.toml", "\n# a note\n"), set(), set()),
        ("a file under target/", lambda: write("target/note.txt", "x\n"), set(), set()),
    ]
    first, everything = trace("build"), cargo_work(project, "build")
    assert "registry:num-traits" in first["plan_ran"], ("the build script's step was not seen", first)
    assert "run:num_traits" in everything and "compile:app" in everything, ("Cargo's work was not read", sorted(everything))
    assert "num_traits" in first["visited"], ("the first build did not visit the third-party unit", first)
    assert not first["repeated"], ("a unit was compiled twice in one build", sorted(first["repeated"]))

    def unvisited(what, ran):
        assert "deps" in ran["layers"] or "num_traits" not in ran["visited"], \
            (what, "a command asked for a third-party unit that no change reached", sorted(ran["visited"]))

    for what, change, layers, compiled in BUILD:
        change()
        ran = trace("build")
        extra = beyond_cargo(what, ran, cargo_work(project, "build"), changed_paths())
        again = trace("build")
        ws.reset("--exclude=dagger.toml", "--exclude=target")
        assert ran["layers"] == layers and ran["compiled"] == compiled, \
            (what, "ran", ran, "expected", {"layers": layers, "compiled": compiled})
        unvisited(what, ran)
        assert not again["layers"] and not again["compiled"], (what, "the same build ran steps again", again)
        # Re-sync Cargo's mtime state with the restored tree before the next case.
        cargo_work(project, "build")
        print(f"PASS build  {what:42} layers {sorted(layers) or '-'}  crates {sorted(compiled) or '-'}", flush=True)
        for difference in extra:
            print(f"     {difference}", flush=True)
        ws.configure()

    TESTS = [
        ("nothing", lambda: None, set()),
        ("a test file (c)", lambda: append("c/tests/c_it.rs", "\n#[test]\nfn more() {}\n"), {"c"}),
        ("an unused function in a shared crate (a)", lambda: append("a/src/lib.rs", "\npub fn more() {}\n"), {"a", "b"}),
    ]
    first = trace("test")
    cargo_work(project, "test")
    assert first["preparations"] == 1, ("expected one preparation for the workspace", first)
    assert {target for package, target in first["targets"] if package == "c"} == {"c", "c_it", "c-doctest"}, first
    for what, change, tested in TESTS:
        change()
        ran = trace("test")
        extra = beyond_cargo(("test", what), ran, cargo_work(project, "test"), changed_paths())
        ws.reset()
        assert ran["tested"] == tested, (what, "tests ran", sorted(ran["tested"]), "expected", sorted(tested))
        cargo_work(project, "test")
        print(f"PASS tests  {what:42} ran {sorted(tested) or '-'}", flush=True)
        for difference in extra:
            print(f"     {difference}", flush=True)

    for packages in [("c",), ("b", "c"), ("b",)]:
        trace("test", packages)
    append("c/tests/c_it.rs", "\n#[test]\nfn selected_edit() { assert_eq!(c::value(), 10); }\n")
    for packages in [("b",), ("b", "c"), ("c",), ("c", "b"), ("b",)]:
        ran = trace("test", packages)
        assert not (ran["tested"] - {"c"}), (packages, ran)
        if packages == ("b", "c"):
            assert ("c", "c_it") in ran["targets"], (packages, ran)
        if packages in [("c", "b"), ("b",)]:
            assert not ran["compiled"] and not ran["tested"], (packages, ran)
    ws.git("checkout", "--quiet", "--", "c/tests/c_it.rs")
    print("PASS tests  switch between single packages and an overlapping pair after an edit", flush=True)

    trace("build")
    append("app/src/main.rs", "\n#[allow(dead_code)]\nfn development_edit() {}\n")
    changed = trace("dev-artifacts")
    ws.git("add", "app/src/main.rs")
    ws.git("commit", "--quiet", "-m", "save the already built change")
    committed, steady = trace("build"), trace("dev-artifacts")
    assert changed["compiled"] == {"app"} and changed["counts"]["unit"] == 1, changed
    assert not (committed["compiled"] or committed["layers"] or steady["compiled"]), (committed, steady)
    print("PASS build and dev-artifacts share the edited binary across a commit", flush=True)

    with tempfile.TemporaryDirectory(prefix="dagger-rust-module-") as copy:
        local_module = Path(copy)
        copy_module(MODULE_ROOT, local_module)
        ws.configure(source=local_module)
        trace("test")
        with (local_module / "main.dang").open("a") as entry:
            entry.write("\n# A documentation-only revision.\n")
        ran = trace("test")
        assert not (ran["layers"] or ran["compiled"] or ran["tested"]), ran
        print("PASS tests  a documentation-only module revision reuses the build and tests", flush=True)
        with (local_module / "compiler/planner/plan.rs").open("a") as script:
            script.write("\n// A revision of the planner.\n")
        ran = trace("test")
        assert ran["layers"] == {"deps"}, ran
        assert not (ran["compiled"] or ran["tested"] or "registry:num-traits" in ran["plan_ran"]), ran
        print("PASS tests  a revision of a planning script plans again and reuses the build and tests", flush=True)
    ws.configure()

    edits = [
        ("unchanged", None, set(), set()),
        ("ignored output", "target/check-probe.txt", set(), set()),
        ("workspace README", "README.md", set(), set()),
        ("unrelated file", "release-notes.txt", set(), set()),
        ("leaf crate", "c/src/lib.rs", set(), {"c"}),
        ("shared crate", "a/src/lib.rs", set(), {"a", "b", "app"}),
        ("library a build script is compiled from", "e/src/lib.rs", {"plan"}, {"e"}),
        ("Clippy's configuration", "clippy.toml", {"clippy": {"plan"}}, {"clippy": EVERY}),
    ]
    compared = ("check", "clippy")
    for kind in ("check", "clippy", "fmt/stale"):
        started = trace(kind)
        if kind in compared:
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
            ran = trace(kind)
            extra = beyond_cargo((kind, what), ran, cargo_work(project, kind), changed_paths()) if kind in compared else []
            if kind == "fmt/stale":
                expected = {"fmt"} if file and not path.startswith("target/") else set()
                assert ran["layers"] == expected, (kind, what, ran, expected)
            else:
                # Under incremental compilation, comment-only edits keep .rmeta/.rlib identical.
                ok_compiled = ran["compiled"] == compiled or (what == "shared crate" and ran["compiled"] == {"a"})
                ok_layers = ran["layers"] == layers or (what == "library a build script is compiled from" and not ran["layers"])
                assert ok_layers and ok_compiled, (kind, what, ran, layers, compiled)
                unvisited((kind, what), ran)
            if file:
                file.unlink() if original is None else file.write_bytes(original)
            if kind in compared:
                cargo_work(project, kind)
            print(f"PASS {kind:6} {what}", flush=True)
            for difference in extra:
                print(f"     {difference}", flush=True)

    # Multi-target package isolation: editing a sibling binary module leaves the library cached.
    write("c/src/bin/tool/main.rs", "mod helper;\nfn main() { helper::run(); }\n")
    write("c/src/bin/tool/helper.rs", "pub fn run() {}\n")
    trace("build")
    append("c/src/bin/tool/helper.rs", "\n// sibling bin edit\n")
    ran = trace("build")
    assert not ran["layers"] and ran["compiled"] == {"tool"}, ("sibling bin edit", ran)
    print("PASS build  sibling binary module leaves library cached (c/tool)", flush=True)

    # Adversarial build.rs: ENOENT probe, undeclared child-process read, and read_dir scan.
    ws.write_files({
        "c/secret.txt": "v1\n",
        "c/migrations/001.sql": "-- 001\n",
        "c/build.rs": (
            'use std::{fs, path::Path, process::Command};\n\nfn main() {\n'
            '    println!("cargo:rerun-if-changed=build.rs");\n'
            '    let opt = if Path::new("opt.txt").exists() { "1" } else { "0" };\n'
            '    println!("cargo:rustc-env=ADV_OPT={opt}");\n'
            '    let out = Command::new("sh").args(["-c", "cat secret.txt"]).output().expect("cat secret");\n'
            '    assert!(out.status.success());\n'
            '    println!("cargo:rustc-env=ADV_SECRET={}", String::from_utf8(out.stdout).unwrap().trim());\n'
            '    let count = fs::read_dir("migrations").expect("read_dir").count();\n'
            '    println!("cargo:rustc-env=ADV_MIGS={count}");\n}\n'
        ),
        "c/src/lib.rs": 'pub fn adv() -> (&\'static str, &\'static str, &\'static str) {\n    (env!("ADV_OPT"), env!("ADV_SECRET"), env!("ADV_MIGS"))\n}\n',
    })
    trace("build")
    append("README.md", "\n# adversarial unrelated edit\n")
    ran = trace("build")
    assert not ran["layers"] and not ran["compiled"], ("adv unrelated README", ran)
    print("PASS build  adversarial build.rs keeps unrelated README cached", flush=True)
    for label, path, body in (
        ("ENOENT optional file creation", "c/opt.txt", "present\n"),
        ("undeclared child-process read", "c/secret.txt", "v2\n"),
        ("read_dir directory addition", "c/migrations/002.sql", "-- 002\n"),
    ):
        write(path, body)
        ran = trace("build")
        assert "plan" in ran["layers"] and "c" in ran["compiled"], (label, ran)
        print(f"PASS build  adversarial build.rs catches {label}", flush=True)

    # Workspace-wide feature unification (unifyFeatures + unifyExclude + workspace.default-members).
    append("a/Cargo.toml", "\n[features]\nextra = []\n")
    write("a/src/lib.rs", f'// run {RUN}\npub fn value() -> u32 {{\n    1\n}}\npub fn has_extra() -> bool {{\n    cfg!(feature = "extra")\n}}\n\n#[test]\nfn one() {{\n    assert_eq!(value(), 1);\n}}\n')
    write("b/Cargo.toml", ws.read("b/Cargo.toml").replace('a = { path = "../a" }', 'a = { path = "../a", features = ["extra"] }'))
    append("e/Cargo.toml", 'a = { path = "../a" }\n')
    write("e/src/lib.rs", f'// run {RUN}\npub fn name() -> &\'static str {{\n    "FIELDS"\n}}\n\n#[test]\nfn isolated_without_extra() {{\n    assert!(!a::has_extra(), "excluded root should not inherit unified extra feature");\n}}\n')

    ws.configure("unifyFeatures = false")
    trace("test", ("a", "b"))
    drift = trace("test", ("a",))
    assert "a" in drift["compiled"], ("expected feature drift when unifyFeatures = false", drift)
    print("PASS test   unifyFeatures = false preserves per-selection feature drift on a", flush=True)

    ws.configure('unifyExclude = ["e"]')
    trace("test", ("a", "b"))
    unified = trace("test", ("a",))
    assert not (unified["layers"] or unified["compiled"] or unified["tested"]), ("unifyFeatures default hit", unified)
    print("PASS test   default unifyFeatures reuses plan, compiles, and tests across [a, b] -> [a]", flush=True)
    isolated = trace("test", ("e",))
    assert "e" in isolated["tested"], ("unifyExclude isolated root ran", isolated)
    print("PASS test   unifyExclude keeps excluded root isolated (e)", flush=True)

    write("Cargo.toml", '[workspace]\nmembers = ["a", "b", "c", "d", "e", "app"]\n'
                        'default-members = ["a", "b", "c", "d", "app"]\nresolver = "2"\n'
                        '[workspace.package]\nedition = "2021"\n')
    ws.configure()
    trace("test", ("a", "b"))
    unified_default = trace("test", ("a",))
    assert not (unified_default["layers"] or unified_default["compiled"] or unified_default["tested"]), ("default-members unify hit", unified_default)
    append("e/src/lib.rs", "\n// verify fresh run under default-members\n")
    auto_isolated = trace("test", ("e",))
    assert "e" in auto_isolated["tested"], ("default-members auto-isolated root ran", auto_isolated)
    print("PASS test   workspace.default-members auto-excludes non-default roots with zero config (e)", flush=True)

    # Scoped per-package env (packageEnv) skips planning and respects @profile scoping.
    write("app/src/main.rs", f'// run {RUN}\nfn main() {{\n    println!("{{}} {{}}", b::value(), option_env!("APP_BUILD_ID").unwrap_or("none"));\n}}\n')
    ws.configure('packageEnv = ["app:APP_BUILD_ID=v1"]')
    trace("build")
    ws.configure('packageEnv = ["app:APP_BUILD_ID=v2"]')
    scoped = trace("build")
    assert not scoped["layers"] and scoped["compiled"] == {"app"}, ("packageEnv scoped recompile", scoped)
    print("PASS build  packageEnv change recompiles only app and skips planning", flush=True)

    ws.configure('packageEnv = ["app@release:APP_BUILD_ID=rel1"]')
    trace("build")
    ws.configure('packageEnv = ["app@release:APP_BUILD_ID=rel2"]')
    rel_only = trace("build")
    assert not rel_only["layers"] and not rel_only["compiled"], ("packageEnv @release skips dev", rel_only)
    print("PASS build  packageEnv @release change leaves dev build 100% cached", flush=True)

print("All cache impact checks passed", flush=True)
