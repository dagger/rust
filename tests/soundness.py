#!/usr/bin/env python3
"""A cached build must be the build a clean one would give.

The module caches every step by what it reads. If a step's key misses
something the step read, a later build silently returns a stale result.
This test looks for that, in two ways.

Default: a generated workspace whose program prints a number computed from
constants, modules, data files, a build script's input and a file outside
its package. A seeded random sequence of edits, commits and reversions is
applied to it; after each one the development and the regular builds are
run on the same warm engine and must print the number this script computes
for itself. The tests must pass when the expected number is right and fail
when it is wrong.

--project DIR: a real Cargo workspace. After each random edit, every final
artifact of the per-crate build must be byte for byte the artifact of one
plain Cargo command over the whole tree (perCrate = false).
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import random
import shutil
import subprocess
import tempfile

IMAGE = "rust:1.100.1-bookworm@sha256:49b7b30d7c9511319995d1d5f6ad7a1859588064d6d8cb67dac487c548d71d86"

parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
parser.add_argument("--cli", type=Path, required=True)
parser.add_argument("--engine", required=True, help="engine address, e.g. tcp://127.0.0.1:1234")
parser.add_argument("--output", type=Path, required=True)
parser.add_argument("--project", type=Path, help="a Cargo workspace to edit instead of the generated one")
parser.add_argument("--steps", type=int, default=30)
parser.add_argument("--seed", type=int, default=1)
args = parser.parse_args()
if args.steps < 0:
    parser.error("--steps cannot be negative")
args.cli = args.cli.resolve()
args.output = args.output.resolve()
args.output.mkdir(parents=True, exist_ok=False)
module = Path(__file__).resolve().parents[1]
rng = random.Random(args.seed)
env = {k: v for k, v in os.environ.items() if k not in {
    "SSH_AUTH_SOCK", "DAGGER_SESSION_PORT", "DAGGER_SESSION_TOKEN",
    "DAGGER_CLOUD_TOKEN", "DAGGER_CLOUD_URL", "DAGGER_ENGINE", "DAGGER_CLOUD_ENGINE",
} and not k.startswith("OTEL_EXPORTER_")}
env.update(DAGGER_ENGINE=args.engine, DAGGER_NO_NAG="1", XDG_CONFIG_HOME=str(args.output / "config"))
calls = [0]


def dagger(project, *command, expect=True, failure=None):
    calls[0] += 1
    log = args.output / f"{calls[0]:04}.log"
    with log.open("w") as out:
        code = subprocess.run([str(args.cli), *command], cwd=project, env=env, stdout=out,
                              stderr=subprocess.STDOUT, timeout=3600).returncode
    if (code == 0) != expect:
        print("\n".join(log.read_text().splitlines()[-40:]), flush=True)
        raise AssertionError(f"{' '.join(command)}: exit code {code}; full log: {log}")
    if failure:
        output = log.read_text()
        assert "panicked at" in output and failure in output, (failure, log)


def git(project, *command):
    subprocess.run(["git", "-C", str(project), "-c", "user.name=soundness", "-c", "user.email=soundness@example.com",
                    "-c", "commit.gpgsign=false", *command], check=True, stdout=subprocess.DEVNULL)


def configure(project, *settings, source=module):
    (project / "dagger.toml").write_text("\n".join([
        "[modules.rust]", f"source = {json.dumps(str(source))}",
        "[modules.rust.settings]", f"image = {json.dumps(IMAGE)}", *settings]) + "\n")


def export(project, function, label):
    target = args.output / f"{calls[0] + 1:04}-{label}"
    dagger(project, "api", "call", "rust", function, "export", "--path", str(target))
    return target


def generated(project):
    """A workspace whose program's output this script can compute."""
    count = 6
    # Each crate depends on some of the crates before it.
    needs = {i: sorted(rng.sample(range(i), rng.randint(0, min(i, 2)))) for i in range(count)}
    state = {"base": {i: i + 1 for i in range(count)}, "bonus": {i: 10 * (i + 1) for i in range(count)},
             "data": {i: 100 * (i + 1) for i in range(count)}, "extra": {}, "seed": 7, "shared": 3, "notes": 0}

    def write(name, text):
        path = project / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def value(i):
        own = state["base"][i] + state["bonus"][i] + state["data"][i] + state["extra"].get(i, 0)
        if i == 0:
            own += state["seed"]
        if i == 1:
            own += state["shared"]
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
        write(f"c{i}/src/lib.rs", f"mod bonus;\n{extra}{built}\npub const BASE: u64 = {state['base'][i]};\n\n"
              f"pub fn value() -> u64 {{\n    BASE + bonus::BONUS + include_str!(\"../data.txt\").trim().parse::<u64>().unwrap()"
              f"{more}{seed}{shared}{uses}\n}}\n")
        write(f"c{i}/src/bonus.rs", f"pub const BONUS: u64 = {state['bonus'][i]};\n")
        write(f"c{i}/data.txt", f"{state['data'][i]}\n")
        if i in state["extra"]:
            write(f"c{i}/src/more.rs", f"pub const MORE: u64 = {state['extra'][i]};\n")
        elif (project / f"c{i}/src/more.rs").exists():
            (project / f"c{i}/src/more.rs").unlink()

    def sync():
        for i in range(count):
            render(i)
        write("c0/seed.txt", f"{state['seed']}\n")
        write("SHARED.txt", f"{state['shared']}\n")
        write("README.md", f"notes {state['notes']}\n")
        write("app/tests/expected.txt", f"{expected()}\n")

    write(".gitignore", "target\n")
    write("Cargo.toml", "[workspace]\nmembers = [" + ", ".join(f'"c{i}"' for i in range(count)) + ', "app"]\nresolver = "2"\n')
    # A manifest may list the package's files. One list names the data file
    # its crate reads; the other leaves it out, as the list of a crate that
    # is not published may: both crates must still see every edit to theirs.
    lists = {1: 'include = ["src/**/*.rs", "data.txt"]\n', 2: 'include = ["src/**/*.rs"]\n'}
    for i in range(count):
        build = 'build = "build.rs"\n' if i == 0 else ""
        write(f"c{i}/Cargo.toml", f'[package]\nname = "c{i}"\nversion = "0.1.0"\nedition = "2021"\n{build}{lists.get(i, "")}[dependencies]\n'
              + "".join(f'c{d} = {{ path = "../c{d}" }}\n' for d in needs[i]))
    write("c0/build.rs", '''fn main() {
    println!("cargo:rerun-if-changed=seed.txt");
    let seed = std::fs::read_to_string("seed.txt").unwrap();
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("seed.rs"), format!("pub const SEED: u64 = {};\\n", seed.trim())).unwrap();
}
''')
    write("app/Cargo.toml", '[package]\nname = "app"\nversion = "0.1.0"\nedition = "2021"\n[dependencies]\n'
          + "".join(f'c{i} = {{ path = "../c{i}" }}\n' for i in range(count)))
    write("app/src/lib.rs", "pub fn total() -> u64 {\n    " + " + ".join(f"c{i}::value()" for i in range(count)) + "\n}\n")
    write("app/src/main.rs", 'fn main() {\n    println!("{}", app::total());\n}\n')
    write("app/tests/total.rs", '#[test]\nfn total() {\n'
          '    assert_eq!(app::total(), include_str!("expected.txt").trim().parse::<u64>().unwrap(), '
          '"cached total differs from expected");\n}\n')
    sync()
    return state, count, sync, expected, write


def run_generated():
    with tempfile.TemporaryDirectory(prefix="dagger-rust-soundness-") as tmp:
        project = Path(tmp)
        subprocess.run(["git", "init", "--quiet", str(project)], check=True)
        state, count, sync, expected, write = generated(project)
        configure(project)
        dagger(project, "generate", "--rust", "-y")
        configure(project, "locked = true")
        git(project, "add", "-A", ":!dagger.toml")
        git(project, "commit", "--quiet", "-m", "base")
        committed = json.dumps(state)

        def verify(step, what):
            out = export(project, "artifacts", "artifacts")
            printed = subprocess.check_output([str(out / "debug/app")], text=True).strip()
            assert printed == str(expected()), (step, what, printed, expected())
            print(f"PASS {step:3} {what:28} prints {expected()}", flush=True)

        verify(0, "first build")
        all_tests = ("check", "--rust", "--check=test")
        app_tests = ("check", "--rust", "--rust-crate=app")
        dagger(project, *all_tests)
        # Change just a test fixture. Warming the workspace and switching
        # scope must never hide a failing assertion, even after it is fixed
        # and the old failure is restored. Whole-project Cargo is the oracle.
        for good in (False, True, False, True):
            write("app/tests/expected.txt", f"{expected() + (0 if good else 1)}\n")
            failure = None if good else "cached total differs from expected"
            dagger(project, *app_tests, expect=good, failure=failure)
            dagger(project, *all_tests, expect=good, failure=failure)
            configure(project, "locked = true", "perCrate = false")
            dagger(project, *app_tests, expect=good, failure=failure)
            configure(project, "locked = true")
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
                with (project / f"c{crate}/src/bonus.rs").open("a") as source:
                    source.write(f"// note {number}\n")
            elif operation == "manifest":
                with (project / f"c{crate}/Cargo.toml").open("a") as manifest:
                    manifest.write(f"\n[package.metadata.soundness-{number}]\nvalue = {number}\n")
            elif operation == "commit":
                git(project, "add", "-A", ":!dagger.toml")
                git(project, "commit", "--quiet", "--allow-empty", "-m", f"step {step}")
                committed = json.dumps(state)
            elif operation == "revert":
                git(project, "checkout", "--quiet", ".")
                git(project, "clean", "--quiet", "-fd", "--exclude=dagger.toml")
                restored = json.loads(committed)
                state.clear()
                state.update({key: ({int(k): v for k, v in value.items()} if isinstance(value, dict) else value)
                              for key, value in restored.items()})
            elif operation == "tests":
                dagger(project, "check", "--rust", "--check=test")
            elif operation == "wrong tests":
                write("app/tests/expected.txt", f"{expected() + 1}\n")
                dagger(project, *all_tests, expect=False, failure="cached total differs from expected")
                sync()
                dagger(project, "check", "--rust", "--check=test")
            verify(step, f"{operation} c{crate}")
    print(f"All {args.steps} steps sound", flush=True)


def digests(directory):
    return {str(path.relative_to(directory)): hashlib.sha256(path.read_bytes()).hexdigest()
            for path in sorted(directory.rglob("*")) if path.is_file()}


def run_project():
    inspected = args.output / "inspected-module"
    inspected.mkdir()
    shutil.copyfile(module / "dagger-module.toml", inspected / "dagger-module.toml")
    for dang in module.glob("*.dang"):
        if dang.name != "main.dang":
            shutil.copyfile(dang, inspected / dang.name)
    shutil.copytree(module / "compiler", inspected / "compiler")
    debug = '''
  pub contractArtifacts(ws: Workspace!): Directory! {
    assert("This workspace needs ordinary Cargo for builds") { compile(projectSource(ws), "build") != null }
    artifacts(ws)
  }
'''
    main = (module / "main.dang").read_text()
    (inspected / "main.dang").write_text(main.replace("type Rust {", "type Rust {" + debug, 1))
    project = args.output / "project"
    shutil.copytree(args.project, project, symlinks=True,
                    ignore=shutil.ignore_patterns(".git", "target", "dagger.toml", "dagger.lock"))
    subprocess.run(["git", "init", "--quiet", str(project)], check=True)
    git(project, "add", "-A")
    git(project, "commit", "--quiet", "-m", "base")
    locked = ["locked = true"] if (project / "Cargo.lock").exists() else []
    sources = []
    for path in sorted(project.rglob("*.rs")):
        parts = path.relative_to(project).parts
        if "src" in parts and "tests" not in parts and path.name != "build.rs" and not path.is_symlink():
            sources.append(path)
    others = [path for path in sorted(project.rglob("*.md")) if not path.is_symlink()]

    def compare(step, what):
        configure(project, *locked, source=inspected)
        cached = digests(export(project, "contract-artifacts", "per-crate"))
        configure(project, *locked, "perCrate = false")
        plain = digests(export(project, "artifacts", "one-command"))
        assert cached, (step, what, "no artifacts")
        different = sorted(name for name in cached.keys() | plain.keys() if cached.get(name) != plain.get(name))
        assert not different, (step, what, "differs from one Cargo command", different)
        print(f"PASS {step:3} {what:40} {len(cached)} artifacts identical", flush=True)

    compare(0, "first build")
    for step in range(1, args.steps + 1):
        operation = rng.choice(["rust", "rust", "rust", "other", "commit", "revert"])
        if operation == "rust" and sources:
            path = rng.choice(sources)
            with path.open("a") as source:
                source.write(f"\n#[allow(dead_code)]\nfn soundness_probe_{step}() {{}}\n")
            what = f"edit {path.relative_to(project)}"
        elif operation == "other" and others:
            path = rng.choice(others)
            with path.open("a") as other:
                other.write(f"\nsoundness {step}\n")
            what = f"edit {path.relative_to(project)}"
        elif operation == "commit":
            git(project, "add", "-A", ":!dagger.toml")
            git(project, "commit", "--quiet", "--allow-empty", "-m", f"step {step}")
            what = "commit"
        else:
            git(project, "checkout", "--quiet", ".")
            what = "revert to HEAD"
        compare(step, what[:40])
    print(f"All {args.steps} steps identical to one Cargo command", flush=True)


if args.project:
    run_project()
else:
    run_generated()
