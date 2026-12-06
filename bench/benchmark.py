#!/usr/bin/env python3
"""What a Rust developer waits for, with this module and with plain Cargo.

Five open-source projects, each at a pinned revision. Every round starts a
fresh Dagger engine and a fresh Cargo container per project, so nothing is
cached at the start. The scenarios follow a working session:

  first build      nothing cached; crate downloads included
  no change        the same command again
  edit: top crate  a one-line change in the crate nothing depends on
  edit: internal   a one-line change in a crate others depend on
  edit: README     a non-Rust file
  commit           commit the already-built edit and measure reuse
  tests            the whole test suite, then again after an edit
  feedback         one package, from an edit to its failing assertion and
                   from a second edit to the passing result
  ci               a pull request that changes one crate: the tests on a
                   runner that kept its cache. For Cargo, the usual CI cache:
                   third-party crates restored, the workspace's own crates
                   not (what rust-cache keeps). For the module, the engine's
                   cache from the previous commit.
  check, clippy    first run, again, and after an edit
  fmt              first formatting check, repeat, and after an edit

Dagger times are the whole CLI command. Cargo runs in the same Rust image and
is timed inside its container.
"""
import argparse
from datetime import date
import hashlib
from itertools import count
import json
import os
from pathlib import Path
import platform
import re
import shlex
import shutil
import statistics
import subprocess
import sys
import tarfile
import time

from command import run_logged

IMAGE = "rust:1.100.1-bookworm@sha256:49b7b30d7c9511319995d1d5f6ad7a1859588064d6d8cb67dac487c548d71d86"
ENGINE = "registry.dagger.io/engine:v1.0.0-beta.31"

# name: repository, revision, the crate nothing depends on, a crate others
# depend on (or None for a single-crate project), and the package whose tests
# are timed alone (or None not to time tests).
PROJECTS = {
    "ripgrep": ("https://github.com/BurntSushi/ripgrep", "6892bc2b7efe5909cbbeec8f757ed2c4c76b1d30",
                "crates/core/main.rs", "crates/matcher/src/lib.rs", "ripgrep"),
    "fd": ("https://github.com/sharkdp/fd", "240f5f872a41bc4d4685d033fc0bc480fbf2bd4d",
           "src/main.rs", None, "fd-find"),
    "bat": ("https://github.com/sharkdp/bat", "c22f6855ecefee7608427ac4d387de20c175a23c",
            "src/bin/bat/main.rs", "src/lib.rs", "bat"),
    "serde": ("https://github.com/serde-rs/serde", "5be4690236e16d8a16d80f76703e59091ac3be2e",
              "serde/src/lib.rs", "serde_core/src/lib.rs", "serde"),
    # One tokio test needs a non-root user, under Cargo too; tests are not timed.
    "tokio": ("https://github.com/tokio-rs/tokio", "bc38d827d2c0745120683e5e6a4e7fa2c4d32f98",
              "tokio-util/src/lib.rs", "tokio/src/lib.rs", None),
}

# Real feature changes. Both tools see each revision as an edit against its
# parent, then the benchmark commits that edit before advancing again.
HISTORIES = {
    "ripgrep": ("https://github.com/BurntSushi/ripgrep", "", [], [
        "2d4fa85141d91c411352bae3c516608684aeeacc",
        "1752fb78f1735e517f731944707a79eb064e8669",
        "6892bc2b7efe5909cbbeec8f757ed2c4c76b1d30",
    ]),
    "codex": ("https://github.com/openai/codex", "codex-rs", ["codex-guardian-v3"], [
        "40c425a380d5bf66808036a7c075934766c06dc2",
        "d374369121043fa3e15ff860fb7315b0b313c01c",
        "411e0f62356ab93ebf316431ef9e8967897c3ddb",
    ]),
    # hk and aube: the parent and child Mr. Boxington's own benchmark pins
    # for its commit scenario (benchmarks/real_world.py in jdx/mr-boxington).
    "hk": ("https://github.com/jdx/hk", "", [], [
        "27bb615768b85c9ac88e2abf8895219b44462871",
        "fc29ead1456ba7c1f62826c284126410a4014b00",
    ]),
    "aube": ("https://github.com/jdx/aube", "", [], [
        "48b859b13cf05663f622e55426ea3902162bd5b7",
        "478121b5d9475b9ef710022009d6cebf6bd573a3",
    ]),
    "nushell": ("https://github.com/nushell/nushell", "", ["nu-command"], [
        "269abfc8fa1e2f6d78d4df4bf1b1e46dc1f09cd5",
        "35d9ec179bb8dd8dbf7112fa7deab19c21d02fe8",
    ]),
}

# The Debian packages a project's build needs beyond the image. Cargo's
# container installs them before any timing; the module is given their names.
SYSTEM_PACKAGES = {"aube": ["cmake"]}

parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
parser.add_argument("--cli", type=Path, required=True)
parser.add_argument("--module", type=Path, default=Path(__file__).resolve().parents[1])
parser.add_argument("--checkouts", type=Path, required=True, help="directory to keep the project clones in")
parser.add_argument("--output", type=Path, required=True)
parser.add_argument("--rounds", type=int, default=3)
parser.add_argument("--trace-dagger", action="store_true", help="include individual Dagger steps in each timed command's log")
parser.add_argument("--wcprof", action="store_true", help="save a separate engine wall-clock profile for each Dagger command")
parser.add_argument("--script-timings", action="store_true",
                    help="collect Cargo's executed build-script units for a build-first command sequence")
parser.add_argument("--no-cargo-incremental", action="store_true",
                    help="for a command sequence, match the module's CARGO_INCREMENTAL=0 and target directory /t and keep Cargo timings")
parser.add_argument("--only", nargs="+", choices=sorted(PROJECTS))
mode = parser.add_mutually_exclusive_group()
mode.add_argument("--history", choices=sorted(HISTORIES),
                  help="replay consecutive upstream commits with the project's own Rust toolchain")
mode.add_argument("--cold-action", choices=["build", "test", "check", "clippy", "fmt"],
                  help="start this one command with empty compilation caches")
mode.add_argument("--command-sequence", nargs="+", choices=["build", "test", "check", "clippy", "fmt"],
                  help="run these commands in order on the same tree, engine and incremental Cargo target")
mode.add_argument("--build-edits", action="store_true",
                  help="run only builds, source and README edits, and the commit")
parser.add_argument("--actions", nargs="+", choices=["fmt", "test", "build", "clippy", "check"],
                    help="history checks to time, in order (default: fmt, test); test selects the feature's package")
parser.add_argument("--test-packages", nargs="+", help="select these packages together in a history test run")
parser.add_argument("--timeout", type=int, default=3600, help="maximum seconds per command; timed out samples are invalid")
mode.add_argument("--test-preparation", action="store_true",
                  help="time workspace tests from empty caches and after an edit, then one package after another edit")
mode.add_argument("--ci-tests", action="store_true",
                  help="measure only workspace tests after edits to a tested base commit")
mode.add_argument("--feedback", action="store_true",
                  help="isolate the cost of a commit, a package selection and a failed test")
parser.add_argument("--focus", choices=["selection", "assertion", "commit"],
                    help="run just this feedback scenario")
variants = parser.add_mutually_exclusive_group()
variants.add_argument("--compare-module", type=Path, help="run the same workload on a second engine with this module")
variants.add_argument("--compare-fallback", action="store_true",
                      help="also run Dagger with perCrate=false on a second engine")
parser.add_argument("--package-edits", type=int, default=1, help="number of consecutive single-package edits to time")
mode.add_argument("--globset-loop", action="store_true",
                    help="time a regression and repair in ripgrep's glob matcher, at three check scopes")
parser.add_argument("--globset-package-only", action="store_true", help="limit the globset loop to the selected package")
args = parser.parse_args()
if args.trace_dagger:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tests"))
    from trace_steps import trace_steps
if (args.actions or args.test_packages) and not args.history:
    parser.error("--actions and --test-packages require --history")
if args.test_packages and any(not re.fullmatch(r"[A-Za-z0-9_][A-Za-z0-9_-]*", p) for p in args.test_packages):
    parser.error("--test-packages takes Cargo package names")
if (args.focus or args.compare_fallback) and not args.feedback:
    parser.error("--focus and --compare-fallback require --feedback")
if args.package_edits != 1 and not args.test_preparation:
    parser.error("--package-edits requires --test-preparation")
if args.package_edits < 1:
    parser.error("--package-edits must be positive")
if args.timeout < 1:
    parser.error("--timeout must be positive")
if args.history and args.only:
    parser.error("--history selects its own project")
if args.rounds < 1:
    parser.error("--rounds must be positive")
if args.no_cargo_incremental and not args.command_sequence:
    parser.error("--no-cargo-incremental applies to --command-sequence")
if args.script_timings and (not args.command_sequence or args.command_sequence[0] != "build"
                            or "fmt" in args.command_sequence or args.compare_module):
    parser.error("--script-timings requires a build-first command sequence for one module, without fmt")
if args.globset_package_only and not args.globset_loop:
    parser.error("--globset-package-only requires --globset-loop")
if args.globset_loop:
    if args.only and args.only != ["ripgrep"]:
        parser.error("--globset-loop uses the pinned ripgrep repository")
    args.only = ["ripgrep"]
if args.feedback:
    args.only = args.only or ["ripgrep"]
    if args.focus != "commit" and any(not PROJECTS[p][-1] for p in args.only):
        parser.error("this feedback workload needs a project whose tests pass on the benchmark runner")
if (args.test_preparation or args.ci_tests) and any(not PROJECTS[p][-1] for p in (args.only or PROJECTS)):
    parser.error("this test workload needs --only with projects that support a passing test run")
args.cli = args.cli.resolve()
args.output = args.output.resolve()
args.output.mkdir(parents=True, exist_ok=False)
args.checkouts.mkdir(parents=True, exist_ok=True)

base_env = {k: v for k, v in os.environ.items() if k not in {
    "SSH_AUTH_SOCK", "DAGGER_SESSION_PORT", "DAGGER_SESSION_TOKEN", "DAGGER_CLOUD_TOKEN",
    "DAGGER_CLOUD_URL", "DAGGER_ENGINE", "DAGGER_CLOUD_ENGINE",
    "_EXPERIMENTAL_DAGGER_RUNNER_HOST", "TRACEPARENT", "TRACESTATE", "BAGGAGE",
} and not k.startswith("OTEL_EXPORTER_")}
base_env.update(DAGGER_NO_NAG="1")

# The module as an installed one: a clean repository holding only its files.
def snapshot(path, name):
    dest = args.output / name
    dest.mkdir()
    for file in ("main.dang", "dagger-module.toml"):
        shutil.copy(path / file, dest / file)
    for folder in ("scripts", "compiler"):
        if (path / folder).is_dir():
            shutil.copytree(path / folder, dest / folder, ignore=shutil.ignore_patterns("__pycache__"))
    subprocess.run(["git", "init", "--quiet", str(dest)], check=True)
    return dest


module = snapshot(args.module, "module")
if args.script_timings:
    from script_timings import compare_compilers, enable_reports, read_report
    enable_reports(module)
comparison = snapshot(args.compare_module, "comparison") if args.compare_module else None
second_engine = comparison is not None or args.compare_fallback
rows = []
lock_hashes = {}


def sh(*command, **kw):
    result = subprocess.run(command, text=True, capture_output=True, **kw)
    if result.returncode:
        print(result.stderr or result.stdout, file=sys.stderr)
        result.check_returncode()
    return result.stdout.strip()


def dump_profile(engine_name, destination):
    # The endpoint is loopback-only inside our isolated benchmark engine.
    # Reading it flushes the recorder. Downloads stay outside command timing.
    subprocess.run(["docker", "run", "--rm", "--network", "container:" + engine_name, IMAGE,
                    "curl", "--silent", "--show-error", "--fail", "http://127.0.0.1:6060/debug/wcprof/dump"],
                   stdout=destination, check=True)


def git(directory, *command):
    return sh("git", "-C", str(directory), "-c", "user.name=bench", "-c", "user.email=bench@example.com",
              "-c", "commit.gpgsign=false", *command)


def checkout(name):
    url, revision = PROJECTS[name][:2]
    clone = args.checkouts / name
    if not clone.exists():
        sh("git", "init", "--quiet", str(clone))
        git(clone, "fetch", "--quiet", "--depth", "1", url, revision)
        git(clone, "checkout", "--quiet", "FETCH_HEAD")
    assert git(clone, "rev-parse", "HEAD") == revision, name
    return clone


def history_base(source, name):
    url, subdir, _, revisions = HISTORIES[name]
    clone = args.checkouts / name
    if not (clone / ".git").exists():
        sh("git", "init", "--quiet", str(clone))
    if any(subprocess.run(["git", "-C", str(clone), "cat-file", "-e", rev + "^{commit}"],
                          capture_output=True).returncode for rev in revisions):
        git(clone, "fetch", "--quiet", "--depth", str(len(revisions)), url, revisions[-1])
    for parent, child in zip(revisions, revisions[1:]):
        if git(clone, "rev-parse", child + "^") != parent:
            raise ValueError(f"{child} is not a direct child of {parent}")
    trees = [revision + (":" + subdir if subdir else "^{tree}") for revision in revisions]
    with subprocess.Popen(["git", "-C", str(clone), "archive", trees[0]], stdout=subprocess.PIPE) as proc:
        with tarfile.open(fileobj=proc.stdout, mode="r|") as archive:
            archive.extractall(source, filter="data")
        if proc.wait():
            raise RuntimeError(f"could not export {trees[0]}")
    git(source, "add", "-A")
    git(source, "commit", "--quiet", "-m", revisions[0])
    return clone, trees


def disk_pressure():
    """The share of the last ten seconds, in percent, that some task spent waiting for a disk."""
    try:
        return float(re.search(r"avg10=([0-9.]+)", Path("/proc/pressure/io").read_text()).group(1))
    except (OSError, AttributeError):
        return 0.0


def settle(limit=1.5, patience=1800):
    """Wait for a quiet machine: a timing taken beside other work measures that work too.

    The disk is part of the machine. An engine that has just unpacked its
    images, and a round that has just deleted its engines, leave the kernel
    writing for a minute or two, and the next command waits behind it.
    """
    os.sync()
    waited = 0
    while (os.getloadavg()[0] > limit or disk_pressure() > 1) and waited < patience:
        if not waited:
            print(f"Waiting for the machine to go quiet (load {os.getloadavg()[0]:.1f}, "
                  f"disk pressure {disk_pressure():.0f}%)", flush=True)
        time.sleep(15)
        waited += 15
    return round(os.getloadavg()[0], 2)


def record(round_no, project, scenario, tool, timing, ok, **evidence):
    rows.append({"round": round_no, "project": project, "scenario": scenario, "tool": tool,
                 **timing, "ok": ok, "load_before_round": round_load, **evidence})
    (args.output / "observations.json").write_text(json.dumps(rows, indent=2) + "\n")
    seconds = timing["seconds"]
    print(f"{round_no} {project:8} {scenario:26} {tool:22} {seconds:7.2f}s{'' if ok else '  FAILED'}", flush=True)


def completed(code, log, formatting, failure, expected_code):
    if failure:
        text = log.read_text(errors="replace")
        return code == expected_code and "panicked at" in text and "assertion" in text and failure in text
    # A formatting difference is a measured result. A missing toolchain,
    # invalid invocation or engine error is not.
    return code == 0 or (formatting and code == 1 and
                         re.search(r"\bDiff in .+:\d+:", log.read_text(errors="replace")) is not None)


def globset_loop(source, set_source, measure, native):
    """Break an existing globset test through production code, then repair it.

    Distinct edits per scope give each command a fresh changed input. The
    repair has different source bytes from both the baseline and the break.
    """
    relative = "crates/globset/src/glob.rs"
    original = (source / relative).read_bytes()
    body = b"self.re.is_match(&path.path)"
    if original.count(body) != 1:
        raise ValueError(f"cannot locate the pinned GlobMatcher body in {relative}")
    for scope, flag, cargo_flags, variable in [
        ("globset", ["--rust-crate=globset"], "--package globset --locked", "path_bytes"),
        ("workspace tests", ["--check=test"], "--workspace --locked", "candidate_bytes"),
        ("all checks", [], None, "bytes"),
    ]:
        if args.globset_package_only and scope != "globset":
            continue
        tool = "dagger check " + scope
        command = ["check", "--rust", *flag]
        set_source(relative, original)
        measure(scope + ": baseline", tool, *command)
        if cargo_flags:
            native(scope + ": baseline", "cargo incremental", 1, "test", cargo_flags)
        bind = f"let {variable} = &path.path;\n        ".encode()
        matches = f"self.re.is_match({variable})".encode()
        for action, expr, failure in [
            ("regression", f"!{variable}.is_empty() && ".encode() + matches, "glob::tests::matchrec6"),
            ("repair", matches, None),
        ]:
            set_source(relative, original.replace(body, bind + expr))
            measure(f"{scope}: {action}", tool, *command, failure=failure)
            if cargo_flags:
                native(f"{scope}: {action}", "cargo incremental", 1, "test", cargo_flags, failure=failure)


projects = [args.history] if args.history else args.only or list(PROJECTS)
round_load = None
for round_no in range(args.rounds):
    for name in projects:
        tag = f"{round_no}-{name}"
        round_load = settle()
        work = args.output / tag
        source = work / "source"
        sh("git", "init", "--quiet", str(source))
        if args.history:
            clone, trees = history_base(source, name)
        else:
            top, internal, tests = PROJECTS[name][2:]
            git(source, "fetch", "--quiet", "--depth", "1", str(checkout(name).resolve()), PROJECTS[name][1])
            git(source, "checkout", "--quiet", "--detach", "FETCH_HEAD")
        locked = (source / "Cargo.lock").exists()
        system_packages = SYSTEM_PACKAGES.get(name, [])
        def use_module(path, fallback=False):
            (source / "dagger.toml").write_text(
                f"[modules.rust]\nsource = {json.dumps(str(path))}\n"
                f"[modules.rust.settings]\nimage = {json.dumps(IMAGE)}\n"
                + ("locked = true\n" if locked else "") + ("perCrate = false\n" if fallback else "")
                + (f"extraPackages = {json.dumps(system_packages)}\n" if system_packages else ""))

        use_module(module)
        flags = "--workspace" + (" --locked" if locked else "")
        engine, cargo = f"rust-suite-{os.getpid()}-{tag}", f"rust-suite-cargo-{os.getpid()}-{tag}"
        env = dict(base_env, XDG_CONFIG_HOME=str(work / "client-config"))
        engines = [engine, engine + "-comparison"] if second_engine else [engine]
        clients = [env, dict(env, XDG_CONFIG_HOME=str(work / "comparison-config"))] if second_engine else [env]
        counter = [0]
        order = count(round_no)

        def dagger_command(scenario, tool, *command, formatting=False, failure=None, client=None):
            path = work / f"{len(rows):03}.log"
            trace_flags = ["--progress=plain", "-vvv"] if args.trace_dagger else []
            if args.wcprof:
                profiled_engine = engines[clients.index(client or env)]
                dump_profile(profiled_engine, subprocess.DEVNULL)
            wall_start = time.time()
            timing = run_logged([str(args.cli), *trace_flags, *command], path, cwd=source, env=client or env,
                                timeout=args.timeout, diagnostic=failure)
            with (work / "windows.jsonl").open("a") as windows:
                print(json.dumps({"log": path.name, "scenario": scenario, "tool": tool,
                                  "start": wall_start, "end": time.time()}), file=windows)
            evidence = {}
            if args.wcprof:
                dump = path.with_suffix(".wcprof")
                with dump.open("wb") as output:
                    dump_profile(profiled_engine, output)
                evidence["wcprof"] = str(dump.relative_to(args.output))
            if args.trace_dagger:
                evidence["runs"] = dict(trace_steps(path, require_steps=False)["counts"])
            record(round_no, name, scenario, tool, timing,
                   completed(timing["exit_code"], path, formatting, failure, 1), **evidence)

        def measure(scenario, tool, *command, failure=None, formatting=False, native_run=None):
            variants = [(module, env, tool, False)]
            if second_engine:
                label = "dagger fallback" if args.compare_fallback else "baseline"
                variants.append((comparison or module, clients[1], tool.replace("dagger", label, 1), args.compare_fallback))
            if next(order) % 2:
                variants.reverse()
            if native_run is not None:
                variants.insert(round_no % (len(variants) + 1), None)
            for variant in variants:
                if variant is None:
                    native_run()
                    continue
                path, client, label, fallback = variant
                use_module(path, fallback)
                dagger_command(scenario, label, *command, failure=failure, formatting=formatting, client=client)

        def native(scenario, tool, incremental, command, selection=None, formatting=False, failure=None):
            diagnostic = ["--diagnostic", failure] if failure else []
            timing = json.loads(sh("docker", "exec", "-w", "/src", "-e", f"CARGO_INCREMENTAL={incremental}",
                                   "-e", "CARGO_TARGET_DIR=" + ("/t" if args.no_cargo_incremental else f"/t{incremental}"), cargo,
                                   "python3", "/tmp/bench-command.py", "--log", "/tmp/log", "--timeout", str(args.timeout),
                                   *diagnostic, "--", "cargo", *shlex.split(command), *shlex.split(selection or flags)))
            path = work / f"{len(rows):03}.log"
            with path.open("wb") as log:
                subprocess.run(["docker", "exec", cargo, "cat", "/tmp/log"], stdout=log, check=True)
            record(round_no, name, scenario, tool, timing,
                   completed(timing["exit_code"], path, formatting, failure, 101))

        def set_source(relative, content):
            (source / relative).write_bytes(content)
            subprocess.run(["docker", "exec", "-i", cargo, "tee", f"/src/{relative}"],
                           input=content, stdout=subprocess.DEVNULL, check=True)

        def edit(relative):
            counter[0] += 1
            set_source(relative, (source / relative).read_bytes() +
                       f"\n#[allow(dead_code)]\nfn bench_probe_{counter[0]}() {{}}\n".encode())

        def commit(message):
            git(source, "add", "-A", ":!dagger.toml")
            git(source, "commit", "--quiet", "--allow-empty", "-m", message)

        def ci_edits():
            check = ["check", "--rust", "--check=test"]
            metadata = json.loads(sh("docker", "exec", "-w", "/src", cargo, "cargo",
                                     "metadata", "--no-deps", "--format-version=1"))
            members = [arg for package in metadata["packages"] for arg in ("-p", package["name"])]
            sh("docker", "exec", cargo, "sh", "-c",
               f"cd /src && CARGO_INCREMENTAL=0 CARGO_TARGET_DIR=/t0 cargo test --no-run {flags}")
            measure("ci: tested base", "dagger check test", *check)

            for scenario, changed in [("ci: top crate changed", top), ("ci: inner crate changed", internal)]:
                if changed is None:
                    continue
                edit(changed)
                measure(scenario, "dagger check test", *check)
                sh("docker", "exec", "-w", "/src", "-e", "CARGO_TARGET_DIR=/t0", cargo, "cargo", "clean", *members)
                native(scenario, "cargo, dependencies cached", 0, "test")
                git(source, "restore", "--", changed)
                set_source(changed, (source / changed).read_bytes())

        try:
            sh("docker", "run", "--detach", "--name", cargo, IMAGE, "sleep", "infinity")
            sh("docker", "cp", str(Path(__file__).with_name("command.py").resolve()), f"{cargo}:/tmp/bench-command.py")
            sh("docker", "cp", f"{source}/.", f"{cargo}:/src")
            sh("docker", "exec", cargo, "rm", "-rf", "/src/.git", "/src/dagger.toml")
            if system_packages:
                sh("docker", "exec", cargo, "sh", "-c", "apt-get update -qq && apt-get install -y -qq --no-install-recommends "
                   + " ".join(system_packages) + " > /dev/null")
            if not locked and not args.history:
                # Resolve once so each timed tool sees the same versions.
                # Keep the resolver's registry cache outside the timed Cargo home.
                sh("docker", "exec", "-w", "/src", "-e", "CARGO_HOME=/tmp/resolution",
                   cargo, "cargo", "generate-lockfile")
                sh("docker", "cp", f"{cargo}:/src/Cargo.lock", str(source / "Cargo.lock"))
                git(source, "add", "-f", "Cargo.lock")
                git(source, "commit", "--quiet", "-m", "Pin benchmark dependencies")
                locked = True
                flags += " --locked"
                use_module(module)
            if locked:
                lock_hashes[tag] = hashlib.sha256((source / "Cargo.lock").read_bytes()).hexdigest()
            # The toolchain image is pulled outside timing.
            prime = work / "prime"
            prime.mkdir()
            sh("git", "init", "--quiet", str(prime))
            (prime / "dagger.toml").write_text("")
            (prime / "prime.graphql").write_text('{container{from(address:' + json.dumps(IMAGE) + '){sync}}}\n')
            # An engine prunes its cache when the disk it is on runs low,
            # between two commands of a run as well. These engines live for
            # one project: they keep all they build, so that what a command
            # finds cached is the module's doing and not the disk's.
            settings = work / "engine.json"
            settings.write_text(json.dumps({"gc": {"enabled": False}}) + "\n")
            for engine_name, client in zip(engines, clients):
                profiling = ["--debugaddr", "127.0.0.1:6060", "--wcprof"] if args.wcprof else []
                sh("docker", "run", "--detach", "--privileged", "--name", engine_name, "--publish", "127.0.0.1::1234",
                   "--mount", f"type=volume,src={engine_name},dst=/var/lib/dagger",
                   "--mount", f"type=bind,src={settings.resolve()},dst=/etc/dagger/engine.json,readonly",
                   ENGINE, "--addr", "tcp://0.0.0.0:1234", *profiling)
                port = json.loads(sh("docker", "inspect", engine_name))[0]["NetworkSettings"]["Ports"]["1234/tcp"][0]["HostPort"]
                client["DAGGER_ENGINE"] = f"tcp://127.0.0.1:{port}"
                for attempt in range(60):
                    if subprocess.run([str(args.cli), "api", "query", "--doc", "prime.graphql"], cwd=prime, env=client,
                                      capture_output=True).returncode == 0:
                        break
                    time.sleep(1)
                else:
                    raise RuntimeError(f"{tag}: could not prime the Rust image on the engine")
                # An engine keeps the module's compiled helper once it has built
                # it. Build it outside timing, as the toolchain image is pulled.
                used = module if client is clients[0] else (comparison or module)
                helper = used / "compiler" / "replay"
                if helper.is_dir():
                    subprocess.run([str(args.cli), "-m", str(helper), "api", "call", "ready"], cwd=prime, env=client,
                                   capture_output=True, check=True)
            # Starting the engines wrote gigabytes: the first command is not
            # timed beside them.
            settle()

            if args.cold_action or args.command_sequence:
                actions = args.command_sequence or [args.cold_action]
                components = [component for kind, component in (("fmt", "rustfmt"), ("clippy", "clippy"))
                              if kind in actions]
                if components:
                    sh("docker", "exec", "-w", "/src", cargo, "rustup", "component", "add", *components)
                previous_reports = None
                for index, kind in enumerate(actions, start=1):
                    scenario = f"{index} {kind}" if args.command_sequence else f"cold: {kind}"
                    format_check = kind == "fmt"
                    selection = "--all -- --check" if format_check else flags
                    command = ["check", "--rust", f"--check={kind}"]
                    label = f"dagger check {kind}"
                    if kind == "build":
                        command = ["api", "call", "rust", "artifacts", "sync"]
                        if args.command_sequence:
                            label = "dagger artifacts"
                    elif args.cold_action == "test" and name == "tokio":
                        command = ["check", "--rust", "--rust-crate=tokio-stream"]
                        selection = "--package tokio-stream" + (" --locked" if locked else "")
                    # Changing this flag also changes the native target directory.
                    incremental = args.cold_action != "build" and not args.no_cargo_incremental
                    def run_cargo():
                        timed = (args.script_timings or args.no_cargo_incremental) and not format_check
                        native(scenario, "cargo incremental" if incremental else "cargo", int(incremental), kind,
                               selection + (" --timings" if timed else ""), formatting=format_check)
                        if args.no_cargo_incremental and not args.script_timings and timed and rows[-1]["ok"]:
                            sh("docker", "cp", f"{cargo}:/t/cargo-timings/cargo-timing.html", str(work / f"{index}-{kind}-cargo.html"))
                    rotate_cargo = args.no_cargo_incremental and not args.script_timings
                    measure(scenario, label, *command, formatting=format_check, native_run=run_cargo if rotate_cargo else None)
                    if not rotate_cargo:
                        run_cargo()
                    if args.script_timings:
                        reports = work / f"{index}-{kind}-reports"
                        sh(str(args.cli), "api", "call", "rust", "benchmark-reports", "--kind", kind,
                           "export", "--path", str(reports), cwd=source, env=env)
                        planner = {p.stem: read_report(p) for p in sorted(reports.glob("*.html"))}
                        for stage, report in planner.items():
                            timing_file = reports / (stage + ".seconds")
                            if timing_file.exists():
                                report["python_projection_seconds"] = float(timing_file.read_text())
                        if not planner:
                            raise ValueError(f"No Cargo planning report for {scenario}")
                        native_report = reports / "cargo.html"
                        target = "/t" if args.no_cargo_incremental else f"/t{int(incremental)}"
                        sh("docker", "cp", f"{cargo}:{target}/cargo-timings/cargo-timing.html", str(native_report))
                        rows[-2]["planner_timings"] = planner
                        rows[-1]["cargo_timings"] = read_report(native_report)
                        if previous_reports is not None:
                            rows[-2]["compiler_comparison"] = compare_compilers(previous_reports, reports)
                        previous_reports = reports
                        (args.output / "observations.json").write_text(json.dumps(rows, indent=2) + "\n")
                continue

            if args.history:
                _, _, defaults, revisions = HISTORIES[name]
                actions = list(args.actions or ["fmt", "test"])
                packages = args.test_packages or defaults
                components = [component for action, component in (("fmt", "rustfmt"), ("clippy", "clippy"))
                              if action in actions]
                if components and not any((source / f).is_file() for f in ("rust-toolchain", "rust-toolchain.toml")):
                    sh("docker", "exec", cargo, "rustup", "component", "add", *components)
                for index, revision in enumerate(revisions):
                    if index:
                        patch = subprocess.check_output(["git", "-C", str(clone), "diff", "--binary",
                                                         trees[index - 1], trees[index]])
                        for command in (["git", "-C", str(source), "apply", "-"],
                                        ["docker", "exec", "-i", "-w", "/src", cargo, "git", "apply", "-"]):
                            subprocess.run(command, input=patch, check=True)
                    for kind in actions.copy():
                        scenario = f"{revision[:12]} {kind}"
                        check_flags = [f"--check={kind}"]
                        cargo_args = "--all -- --check" if kind == "fmt" else flags
                        if kind == "test" and packages:
                            check_flags = [f"--rust-crate={p}" for p in packages]
                            cargo_args = " ".join(f"--package {p}" for p in packages) + (" --locked" if locked else "")
                        start = len(rows)
                        measure(scenario, "dagger check " + kind, "check", "--rust", *check_flags, formatting=kind == "fmt")
                        native(scenario, "cargo incremental", 1, kind, cargo_args, formatting=kind == "fmt")
                        if kind != "fmt":
                            # The same commands with incremental compilation off, as CI sets it.
                            native(scenario, "cargo", 0, kind, cargo_args)
                        if index == 0 and any(not row["ok"] for row in rows[start:]):
                            actions.remove(kind)
                            print(f"Skipping later {kind} timings: the base has no valid comparison.", flush=True)
                    if index:
                        commit(revision)
                continue

            if args.globset_loop:
                globset_loop(source, set_source, measure, native)
                continue

            if args.ci_tests:
                ci_edits()
                continue

            if args.test_preparation:
                for step in range(2 + args.package_edits):
                    if step:
                        edit(top)
                    scenario = ["tests: empty cache", "tests: after top edit"][step] if step < 2 else "tests: one package"
                    flag = "--check=test" if step < 2 else f"--rust-crate={tests}"
                    cargo_args = flags if step < 2 else f"--package {tests}" + (" --locked" if locked else "")
                    measure(scenario, "dagger check test", "check", "--rust", flag)
                    native(scenario, "cargo incremental", 1, "test", cargo_args)
                continue

            regular = ["api", "call", "rust", "artifacts", "sync"]
            development = ["api", "call", "rust", "dev-artifacts", "sync"]

            if args.feedback:
                workspace_tests = ["check", "--rust", "--check=test"]
                package_tests = ["check", "--rust", f"--rust-crate={tests}"]
                package_flags = f"--package {tests}" + (" --locked" if locked else "")
                if args.focus in (None, "commit"):
                    measure("warm build", "dagger artifacts", *regular)
                    measure("warm build", "dagger dev-artifacts", *development)
                    native("warm build", "cargo incremental", 1, "build")
                    edit(top)
                    measure("before commit", "dagger dev-artifacts", *development)
                    measure("before commit", "dagger artifacts", *regular)
                    native("before commit", "cargo incremental", 1, "build")
                    commit("record the same tree")
                    measure("after commit", "dagger dev-artifacts", *development)
                    measure("after commit", "dagger artifacts", *regular)
                    native("after commit", "cargo incremental", 1, "build")
                if args.focus == "commit":
                    continue
                if args.focus in (None, "selection"):
                    measure("warm workspace tests", "dagger check test", *workspace_tests)
                    native("warm workspace tests", "cargo incremental", 1, "test")
                    # No edit or commit between the workspace run and the switch.
                    measure("switch to one package", "dagger check test", *package_tests)
                    native("switch to one package", "cargo incremental", 1, "test", package_flags)
                    measure("same package again", "dagger check test", *package_tests)
                    native("same package again", "cargo incremental", 1, "test", package_flags)
                if args.focus == "selection":
                    continue
                if args.focus == "assertion":
                    measure("warm package tests", "dagger check test", *package_tests)
                    native("warm package tests", "cargo incremental", 1, "test", package_flags)

                original = (source / top).read_bytes()
                for scenario, expected in [("failing assertion", 18), ("repaired assertion", 17)]:
                    test = (f'\n#[test]\nfn bench_feedback() {{\n'
                            f'    assert_eq!(17, {expected}, "dagger feedback probe");\n}}\n')
                    set_source(top, original + test.encode())
                    failure = "dagger feedback probe" if expected != 17 else None
                    def dagger_test():
                        measure(scenario, "dagger check test", *package_tests, failure=failure)

                    def cargo_test():
                        native(scenario, "cargo incremental", 1, "test", package_flags, failure=failure)

                    for run_test in ([dagger_test, cargo_test] if round_no % 2 == 0 else [cargo_test, dagger_test]):
                        run_test()
                continue

            measure("first build", "dagger artifacts", *regular)
            native("first build", "cargo", 0, "build")
            native("first build", "cargo incremental", 1, "build")
            measure("no change", "dagger artifacts", *regular)
            native("no change", "cargo", 0, "build")
            native("no change", "cargo incremental", 1, "build")

            edit(top)
            measure("edit: top crate", "dagger artifacts", *regular)
            native("edit: top crate", "cargo", 0, "build")
            native("edit: top crate", "cargo incremental", 1, "build")
            if internal:
                edit(internal)
                measure("edit: internal crate", "dagger artifacts", *regular)
                native("edit: internal crate", "cargo", 0, "build")
                native("edit: internal crate", "cargo incremental", 1, "build")

            set_source("README.md", (source / "README.md").read_bytes() + b"\nbench probe\n")
            measure("edit: README", "dagger artifacts", *regular)
            native("edit: README", "cargo incremental", 1, "build")

            commit("edits")
            measure("after a commit", "dagger artifacts", *regular)
            native("after a commit", "cargo incremental", 1, "build")
            if args.build_edits:
                continue

            if tests:
                check = ["check", "--rust", "--check=test"]
                measure("tests: first run", "dagger check test", *check)
                native("tests: first run", "cargo incremental", 1, "test")
                measure("tests: no change", "dagger check test", *check)
                native("tests: no change", "cargo incremental", 1, "test")
                edit(top)
                measure("tests: after top edit", "dagger check test", *check)
                native("tests: after top edit", "cargo incremental", 1, "test")
                edit(top)
                selected = ["check", "--rust", f"--rust-crate={tests}"]
                package_flags = f"--package {tests}" + (" --locked" if locked else "")
                measure("tests: one package", "dagger check test", *selected)
                native("tests: one package", "cargo incremental", 1, "test", package_flags)

                # Require the intended assertion in both logs. A compiler error,
                # failed image pull or empty package selection is an invalid sample.
                original = (source / top).read_bytes()
                for scenario, expected in [("feedback: failing test", 18), ("feedback: repaired test", 17)]:
                    assertion = (f'\n#[test]\nfn bench_feedback() {{\n'
                                 f'    assert_eq!(17, {expected}, "dagger feedback probe");\n}}\n')
                    set_source(top, original + assertion.encode())
                    failure = "dagger feedback probe" if expected != 17 else None
                    measure(scenario, "dagger check test", *selected, failure=failure)
                    native(scenario, "cargo incremental", 1, "test", package_flags, failure=failure)
                set_source(top, original)

                commit("CI base")
                ci_edits()

            # Start the other checks with all earlier changes committed, as CI does.
            commit("before the checks")
            sh("docker", "exec", cargo, "sh", "-c", "cd /src && rustup component add clippy rustfmt > /dev/null 2>&1")
            for kind in ("check", "clippy", "fmt"):
                selected = ["check", "--rust", f"--check={kind}"]
                for stage in ("first run", "no change"):
                    measure(f"{kind}: {stage}", f"dagger check {kind}", *selected, formatting=kind == "fmt")
                    native(f"{kind}: {stage}", "cargo incremental", 1, kind,
                           "--all -- --check" if kind == "fmt" else flags, formatting=kind == "fmt")
            edit(top)
            for kind in ("check", "clippy", "fmt"):
                measure(f"{kind}: after top edit", f"dagger check {kind}", "check", "--rust", f"--check={kind}",
                       formatting=kind == "fmt")
                native(f"{kind}: after top edit", "cargo incremental", 1, kind,
                       "--all -- --check" if kind == "fmt" else flags, formatting=kind == "fmt")
        finally:
            # Collect after timing so the ordinary CLI run stays measurable.
            for engine_name in engines:
                with (work / (engine_name + ".log")).open("wb") as log:
                    subprocess.run(["docker", "logs", "--timestamps", engine_name], stdout=log,
                                   stderr=subprocess.STDOUT)
            for container in [*engines, cargo]:
                subprocess.run(["docker", "rm", "--force", container], capture_output=True)
            for engine_name in engines:
                subprocess.run(["docker", "volume", "rm", engine_name], capture_output=True)
            shutil.rmtree(source, ignore_errors=True)

summary = {"date": date.today().isoformat(), "engine_image": ENGINE, "rust_image": IMAGE, "rounds": args.rounds,
           "module_files": {str(p.relative_to(module)): hashlib.sha256(p.read_bytes()).hexdigest()
                            for p in sorted(module.rglob("*")) if p.is_file() and ".git" not in p.parts},
           "cli_version": sh(str(args.cli), "version", env=base_env).splitlines()[0],
           "machine": {"os": platform.system(), "arch": platform.machine(), "logical_cpus": os.cpu_count()},
           "projects": {name: ({"repository": HISTORIES[name][0], "subdirectory": HISTORIES[name][1],
                                "test_packages": args.test_packages or HISTORIES[name][2], "revisions": HISTORIES[name][3],
                                "actions": args.actions or ["fmt", "test"]} if args.history else
                               {"repository": PROJECTS[name][0], "revision": PROJECTS[name][1]}) for name in projects},
           "dagger_timing": "Complete CLI command", "cargo_timing": "Inside the same Rust image; excludes docker exec startup",
           "lockfile_sha256": lock_hashes,
           "results": {}}
if args.trace_dagger:
    summary["dagger_timing"] += " with --progress=plain -vvv"
if args.wcprof:
    summary["dagger_timing"] += " with engine wcprof recording enabled"
if comparison:
    summary["comparison_files"] = {str(p.relative_to(comparison)): hashlib.sha256(p.read_bytes()).hexdigest()
                                   for p in sorted(comparison.rglob("*")) if p.is_file() and ".git" not in p.parts}
if args.feedback:
    summary["feedback"] = {"focus": args.focus, "compare_fallback": args.compare_fallback}
if args.command_sequence:
    summary["command_sequence"] = args.command_sequence
    summary["cargo_incremental"] = not args.no_cargo_incremental
if args.script_timings:
    summary["script_timings"] = "Cargo --timings in the real planning passes and native Cargo. Report exports are outside the timed commands."
for row in rows:
    cell = summary["results"].setdefault(row["project"], {}).setdefault(row["scenario"], {}).setdefault(
        row["tool"], {"samples": [], "failures": 0})
    if row["ok"]:
        cell["samples"].append(row["seconds"])
    cell["failures"] += 0 if row["ok"] else 1
for project in summary["results"].values():
    for scenario in project.values():
        for cell in scenario.values():
            cell["median"] = statistics.median(cell["samples"]) if cell["samples"] else None
            if cell["samples"]:
                cell["min"] = min(cell["samples"])
                cell["max"] = max(cell["samples"])
(args.output / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
print(f"Wrote {len(rows)} observations and summary to {args.output}", flush=True)
raise SystemExit(1 if any(not row["ok"] for row in rows) else 0)
