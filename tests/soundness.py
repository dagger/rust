#!/usr/bin/env python3
"""Verify cached builds match clean builds across random edits, commits, and reversions.

Default: a generated workspace whose program prints a number computed from
constants, modules, data files, a build script input, and a root file.
--project DIR: a real Cargo workspace; every per-crate artifact must match
whole-workspace Cargo (perCrate = false) byte for byte.
"""
import hashlib
import json
from pathlib import Path
import random
import shutil
import subprocess
import tempfile

from harness import MODULE_ROOT, TestWorkspace, common_parser, copy_module

parser = common_parser(__doc__, raw_description=True)
parser.add_argument("--project", type=Path, help="a Cargo workspace to edit instead of the generated one")
parser.add_argument("--steps", type=int, default=30)
parser.add_argument("--seed", type=int, default=1)
args = parser.parse_args()
if args.steps < 0:
    parser.error("--steps cannot be negative")
args.output = args.output.resolve()
args.output.mkdir(parents=True, exist_ok=False)
rng = random.Random(args.seed)


def make_workspace(project):
    return TestWorkspace(project, args.cli, args.engine, args.output, identity="soundness", timeout=3600)


def dagger(ws, *command, expect=True, failure=None):
    log = ws.output / f"{ws.calls + 1:04}.log"
    _, log = ws.dagger(" ".join(command), *command, expect=expect, log_path=log)
    if failure:
        output = log.read_text()
        assert "panicked at" in output and failure in output, (failure, log)


def export(ws, function, label):
    target = ws.output / f"{ws.calls + 1:04}-{label}"
    dagger(ws, "api", "call", "rust", function, "export", "--path", str(target))
    return target


def generated(ws):
    """Build a workspace whose program output this script computes independently."""
    count = 6
    needs = {i: sorted(rng.sample(range(i), rng.randint(0, min(i, 2)))) for i in range(count)}
    state = {
        "base": {i: i + 1 for i in range(count)},
        "bonus": {i: 10 * (i + 1) for i in range(count)},
        "data": {i: 100 * (i + 1) for i in range(count)},
        "extra": {}, "seed": 7, "shared": 3, "notes": 0,
    }

    def value(i):
        own = state["base"][i] + state["bonus"][i] + state["data"][i] + state["extra"].get(i, 0)
        own += (state["seed"] if i == 0 else 0) + (state["shared"] if i == 1 else 0)
        return own + sum(value(d) for d in needs[i])

    def expected():
        return sum(value(i) for i in range(count))

    def render(i):
        uses = "".join(f" + c{d}::value()" for d in needs[i])
        extra = "mod more;\n" if i in state["extra"] else ""
        more = " + more::MORE" if i in state["extra"] else ""
        built = '\ninclude!(concat!(env!("OUT_DIR"), "/seed.rs"));\n' if i == 0 else ""
        seed = " + SEED" if i == 0 else ""
        shared = ' + include_str!("../../SHARED.txt").trim().parse::<u64>().unwrap()' if i == 1 else ""
        ws.write_files({
            f"c{i}/src/lib.rs": (
                f"mod bonus;\n{extra}{built}\npub const BASE: u64 = {state['base'][i]};\n\n"
                f"pub fn value() -> u64 {{\n    BASE + bonus::BONUS + include_str!(\"../data.txt\").trim().parse::<u64>().unwrap()"
                f"{more}{seed}{shared}{uses}\n}}\n"
            ),
            f"c{i}/src/bonus.rs": f"pub const BONUS: u64 = {state['bonus'][i]};\n",
            f"c{i}/data.txt": f"{state['data'][i]}\n",
        })
        if i in state["extra"]:
            ws.write(f"c{i}/src/more.rs", f"pub const MORE: u64 = {state['extra'][i]};\n")
        elif (ws.root / f"c{i}/src/more.rs").exists():
            ws.unlink(f"c{i}/src/more.rs")

    def sync():
        for i in range(count):
            render(i)
        ws.write_files({
            "c0/seed.txt": f"{state['seed']}\n",
            "SHARED.txt": f"{state['shared']}\n",
            "README.md": f"notes {state['notes']}\n",
            "app/tests/expected.txt": f"{expected()}\n",
        })

    # c1 lists data.txt in include; c2 omits it — both must still see edits to data.txt.
    lists = {1: 'include = ["src/**/*.rs", "data.txt"]\n', 2: 'include = ["src/**/*.rs"]\n'}
    ws.write_files({
        ".gitignore": "target\n",
        "Cargo.toml": "[workspace]\nmembers = [" + ", ".join(f'"c{i}"' for i in range(count)) + ', "app"]\nresolver = "2"\n',
        "c0/build.rs": (
            'fn main() {\n    println!("cargo:rerun-if-changed=seed.txt");\n'
            '    let seed = std::fs::read_to_string("seed.txt").unwrap();\n'
            '    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());\n'
            '    std::fs::write(out.join("seed.rs"), format!("pub const SEED: u64 = {};\\n", seed.trim())).unwrap();\n}\n'
        ),
        "app/Cargo.toml": '[package]\nname = "app"\nversion = "0.1.0"\nedition = "2021"\n[dependencies]\n'
                          + "".join(f'c{i} = {{ path = "../c{i}" }}\n' for i in range(count)),
        "app/src/lib.rs": "pub fn total() -> u64 {\n    " + " + ".join(f"c{i}::value()" for i in range(count)) + "\n}\n",
        "app/src/main.rs": 'fn main() {\n    println!("{}", app::total());\n}\n',
        "app/tests/total.rs": (
            '#[test]\nfn total() {\n'
            '    assert_eq!(app::total(), include_str!("expected.txt").trim().parse::<u64>().unwrap(), '
            '"cached total differs from expected");\n}\n'
        ),
    })
    for i in range(count):
        build = 'build = "build.rs"\n' if i == 0 else ""
        ws.write(f"c{i}/Cargo.toml",
                 f'[package]\nname = "c{i}"\nversion = "0.1.0"\nedition = "2021"\n{build}{lists.get(i, "")}[dependencies]\n'
                 + "".join(f'c{d} = {{ path = "../c{d}" }}\n' for d in needs[i]))
    sync()
    return state, count, sync, expected


def run_generated():
    with tempfile.TemporaryDirectory(prefix="dagger-rust-soundness-") as tmp:
        ws = make_workspace(Path(tmp))
        ws.init_git()
        state, count, sync, expected = generated(ws)
        ws.configure()
        dagger(ws, "generate", "--rust", "-y")
        ws.configure("locked = true")
        ws.commit("base")
        committed = json.dumps(state)

        def verify(step, what):
            out = export(ws, "artifacts", "artifacts")
            printed = subprocess.check_output([str(out / "debug/app")], text=True).strip()
            assert printed == str(expected()), (step, what, printed, expected())
            print(f"PASS {step:3} {what:28} prints {expected()}", flush=True)

        verify(0, "first build")
        all_tests = ("check", "--rust", "--check=test")
        app_tests = ("check", "--rust", "--rust-crate=app")
        dagger(ws, *all_tests)
        # Warming the workspace and switching scope must never hide a failing fixture edit.
        for good in (False, True, False, True):
            ws.write("app/tests/expected.txt", f"{expected() + (0 if good else 1)}\n")
            failure = None if good else "cached total differs from expected"
            dagger(ws, *app_tests, expect=good, failure=failure)
            dagger(ws, *all_tests, expect=good, failure=failure)
            ws.configure("locked = true", "perCrate = false")
            dagger(ws, *app_tests, expect=good, failure=failure)
            ws.configure("locked = true")
        print("PASS cached workspace and package verdicts agree with Cargo through fail, repair and revert", flush=True)
        for step in range(1, args.steps + 1):
            crate = rng.randrange(count)
            operation = rng.choice(["base", "bonus", "data", "seed", "shared", "comment", "add module", "remove module",
                                    "readme", "manifest", "commit", "revert", "tests", "wrong tests"])
            number = rng.randrange(1, 1000)
            if operation in ("base", "bonus", "data"):
                state[operation][crate] = number
            elif operation in ("seed", "shared"):
                state[operation] = number
            elif operation == "add module":
                state["extra"][crate] = number
            elif operation == "remove module":
                state["extra"].pop(crate, None)
            elif operation == "readme":
                state["notes"] = number
            sync()
            if operation == "comment":
                ws.append(f"c{crate}/src/bonus.rs", f"// note {number}\n")
            elif operation == "manifest":
                ws.append(f"c{crate}/Cargo.toml", f"\n[package.metadata.soundness-{number}]\nvalue = {number}\n")
            elif operation == "commit":
                ws.commit(f"step {step}", allow_empty=True)
                committed = json.dumps(state)
            elif operation == "revert":
                ws.reset("--exclude=dagger.toml")
                restored = json.loads(committed)
                state.clear()
                state.update({k: ({int(i): v for i, v in val.items()} if isinstance(val, dict) else val)
                              for k, val in restored.items()})
            elif operation == "tests":
                dagger(ws, *all_tests)
            elif operation == "wrong tests":
                ws.write("app/tests/expected.txt", f"{expected() + 1}\n")
                dagger(ws, *all_tests, expect=False, failure="cached total differs from expected")
                sync()
                dagger(ws, *all_tests)
            verify(step, f"{operation} c{crate}")
    print(f"All {args.steps} steps sound", flush=True)


def digests(directory):
    return {str(path.relative_to(directory)): hashlib.sha256(path.read_bytes()).hexdigest()
            for path in sorted(directory.rglob("*")) if path.is_file()}


def run_project():
    inspected = args.output / "inspected-module"
    copy_module(MODULE_ROOT, inspected, inject_main='''
  pub contractArtifacts(ws: Workspace!): Directory! {
    assert("This workspace needs ordinary Cargo for builds") { compile(projectSource(ws), "build") != null }
    artifacts(ws)
  }
''')
    project = args.output / "project"
    shutil.copytree(args.project, project, symlinks=True,
                    ignore=shutil.ignore_patterns(".git", "target", "dagger.toml", "dagger.lock"))
    ws = make_workspace(project)
    ws.init_git()
    ws.commit("base", exclude_dagger=False)
    locked = ["locked = true"] if (project / "Cargo.lock").exists() else []
    sources = [
        p for p in sorted(project.rglob("*.rs"))
        if "src" in p.relative_to(project).parts and "tests" not in p.relative_to(project).parts
        and p.name != "build.rs" and not p.is_symlink()
    ]
    others = [p for p in sorted(project.rglob("*.md")) if not p.is_symlink()]

    def compare(step, what):
        ws.configure(*locked, source=inspected)
        cached = digests(export(ws, "contract-artifacts", "per-crate"))
        ws.configure(*locked, "perCrate = false")
        plain = digests(export(ws, "artifacts", "one-command"))
        assert cached, (step, what, "no artifacts")
        different = sorted(name for name in cached.keys() | plain.keys() if cached.get(name) != plain.get(name))
        assert not different, (step, what, "differs from one Cargo command", different)
        print(f"PASS {step:3} {what:40} {len(cached)} artifacts identical", flush=True)

    compare(0, "first build")
    for step in range(1, args.steps + 1):
        operation = rng.choice(["rust", "rust", "rust", "other", "commit", "revert"])
        if operation == "rust" and sources:
            path = rng.choice(sources)
            ws.append(path.relative_to(project), f"\n#[allow(dead_code)]\nfn soundness_probe_{step}() {{}}\n")
            what = f"edit {path.relative_to(project)}"
        elif operation == "other" and others:
            path = rng.choice(others)
            ws.append(path.relative_to(project), f"\nsoundness {step}\n")
            what = f"edit {path.relative_to(project)}"
        elif operation == "commit":
            ws.commit(f"step {step}", allow_empty=True)
            what = "commit"
        else:
            ws.reset()
            what = "revert to HEAD"
        compare(step, what[:40])
    print(f"All {args.steps} steps identical to one Cargo command", flush=True)


if args.project:
    run_project()
else:
    run_generated()
