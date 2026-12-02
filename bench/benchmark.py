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
  commit           the edits become HEAD; development builds get a new base
  tests            the whole test suite, then again after an edit
  ci               a pull request that changes one crate: the tests on a
                   runner that kept its cache. For Cargo, the usual CI cache:
                   third-party crates restored, the workspace's own crates
                   not (what rust-cache keeps). For the module, the engine's
                   cache from the previous commit.
  check, clippy    first run, again, and after an edit
  fmt              the formatting check

Dagger times are the whole CLI command. Cargo runs in the same Rust image and
is timed inside its container.
"""
import argparse
import json
import os
from pathlib import Path
import shutil
import statistics
import subprocess
import time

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

parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
parser.add_argument("--cli", type=Path, required=True)
parser.add_argument("--module", type=Path, default=Path(__file__).resolve().parents[1])
parser.add_argument("--checkouts", type=Path, required=True, help="directory to keep the project clones in")
parser.add_argument("--output", type=Path, required=True)
parser.add_argument("--rounds", type=int, default=3)
parser.add_argument("--only", nargs="+", choices=sorted(PROJECTS))
args = parser.parse_args()
args.cli = args.cli.resolve()
args.output.mkdir(parents=True, exist_ok=False)
args.checkouts.mkdir(parents=True, exist_ok=True)

base_env = {k: v for k, v in os.environ.items() if k not in {
    "SSH_AUTH_SOCK", "DAGGER_SESSION_PORT", "DAGGER_SESSION_TOKEN", "DAGGER_CLOUD_TOKEN",
    "DAGGER_CLOUD_URL", "DAGGER_ENGINE", "DAGGER_CLOUD_ENGINE",
} and not k.startswith("OTEL_EXPORTER_")}
base_env.update(DAGGER_NO_NAG="1")

# The module as an installed one: a clean repository holding only its files.
module = args.output / "module"
module.mkdir()
for name in ("main.dang", "dagger-module.toml"):
    shutil.copy(args.module / name, module / name)
shutil.copytree(args.module / "scripts", module / "scripts")
subprocess.run(["git", "init", "--quiet", str(module)], check=True)

rows = []


def sh(*command, **kw):
    return subprocess.run(command, check=True, text=True, capture_output=True, **kw).stdout.strip()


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


def record(round_no, project, scenario, tool, seconds, ok):
    rows.append({"round": round_no, "project": project, "scenario": scenario, "tool": tool,
                 "seconds": seconds, "ok": ok})
    (args.output / "observations.json").write_text(json.dumps(rows, indent=2) + "\n")
    print(f"{round_no} {project:8} {scenario:26} {tool:22} {seconds:7.2f}s{'' if ok else '  FAILED'}", flush=True)


def probe(path, tag):
    with path.open("a") as source:
        source.write(f"\n#[allow(dead_code)]\nfn bench_probe_{tag}() {{}}\n")


for round_no in range(args.rounds):
    for name in (args.only or list(PROJECTS)):
        top, internal, tests = PROJECTS[name][2:]
        tag = f"{round_no}-{name}"
        work = args.output / tag
        source = work / "source"
        shutil.copytree(checkout(name), source, ignore=shutil.ignore_patterns(".git"))
        sh("git", "init", "--quiet", str(source))
        git(source, "add", "-A")
        git(source, "commit", "--quiet", "-m", "base")
        locked = (source / "Cargo.lock").exists()
        (source / "dagger.toml").write_text(
            f"[modules.rust]\nsource = {json.dumps(str(module))}\n"
            f"[modules.rust.settings]\nimage = {json.dumps(IMAGE)}\n" + ("locked = true\n" if locked else ""))
        flags = "--workspace" + (" --locked" if locked else "")
        engine, cargo = f"rust-suite-{os.getpid()}-{tag}", f"rust-suite-cargo-{os.getpid()}-{tag}"
        env = dict(base_env, XDG_CONFIG_HOME=str(work / "client-config"))
        counter = [0]

        # passing: the exit codes that count as a measurement. A formatting
        # check may find differences; it has still done its work.
        def dagger(scenario, tool, *command, passing=(0,)):
            started = time.monotonic()
            with (work / f"{len(rows):03}.log").open("w") as log:
                code = subprocess.run([str(args.cli), *command], cwd=source, env=env, stdout=log,
                                      stderr=subprocess.STDOUT, timeout=3600).returncode
            record(round_no, name, scenario, tool, time.monotonic() - started, code in passing)

        def native(scenario, tool, incremental, command, selection=None, passing=(0,)):
            script = (f"cd /src && start=$(date +%s%N); CARGO_INCREMENTAL={incremental} CARGO_TARGET_DIR=/t{incremental} "
                      f"cargo {command} {selection or flags} > /tmp/log 2>&1; code=$?; echo $(( $(date +%s%N) - start )) $code")
            elapsed, code = sh("docker", "exec", cargo, "sh", "-c", script).split()
            record(round_no, name, scenario, tool, int(elapsed) / 1e9, int(code) in passing)

        def edit(relative):
            counter[0] += 1
            probe(source / relative, counter[0])
            sh("docker", "exec", cargo, "sh", "-c",
               f"printf '\\n#[allow(dead_code)]\\nfn bench_probe_{counter[0]}() {{}}\\n' >> /src/{relative}")

        try:
            sh("docker", "run", "--detach", "--privileged", "--name", engine, "--publish", "127.0.0.1::1234",
               "--mount", f"type=volume,src={engine},dst=/var/lib/dagger", ENGINE, "--addr", "tcp://0.0.0.0:1234")
            port = json.loads(sh("docker", "inspect", engine))[0]["NetworkSettings"]["Ports"]["1234/tcp"][0]["HostPort"]
            env["DAGGER_ENGINE"] = f"tcp://127.0.0.1:{port}"
            sh("docker", "run", "--detach", "--name", cargo, IMAGE, "sleep", "infinity")
            sh("docker", "cp", f"{source}/.", f"{cargo}:/src")
            sh("docker", "exec", cargo, "rm", "-rf", "/src/.git", "/src/dagger.toml")
            # The toolchain image is pulled outside timing.
            prime = work / "prime"
            prime.mkdir()
            sh("git", "init", "--quiet", str(prime))
            (prime / "dagger.toml").write_text("")
            (prime / "prime.graphql").write_text('{container{from(address:' + json.dumps(IMAGE) + '){sync}}}\n')
            for attempt in range(60):
                if subprocess.run([str(args.cli), "api", "query", "--doc", "prime.graphql"], cwd=prime, env=env,
                                  capture_output=True).returncode == 0:
                    break
                time.sleep(1)

            regular = ["api", "call", "rust", "artifacts", "sync"]
            development = ["api", "call", "rust", "dev-artifacts", "sync"]

            dagger("first build", "dagger artifacts", *regular)
            native("first build", "cargo", 0, "build")
            native("first build", "cargo incremental", 1, "build")
            dagger("no change", "dagger artifacts", *regular)
            native("no change", "cargo", 0, "build")
            dagger("first build at HEAD", "dagger dev-artifacts", *development)

            edit(top)
            dagger("edit: top crate", "dagger artifacts", *regular)
            dagger("edit: top crate", "dagger dev-artifacts", *development)
            native("edit: top crate", "cargo", 0, "build")
            native("edit: top crate", "cargo incremental", 1, "build")
            if internal:
                edit(internal)
                dagger("edit: internal crate", "dagger artifacts", *regular)
                dagger("edit: internal crate", "dagger dev-artifacts", *development)
                native("edit: internal crate", "cargo", 0, "build")
                native("edit: internal crate", "cargo incremental", 1, "build")

            with (source / "README.md").open("a") as readme:
                readme.write("\nbench probe\n")
            sh("docker", "exec", cargo, "sh", "-c", "echo 'bench probe' >> /src/README.md")
            dagger("edit: README", "dagger dev-artifacts", *development)
            native("edit: README", "cargo incremental", 1, "build")

            git(source, "add", "-A", ":!dagger.toml")
            git(source, "commit", "--quiet", "-m", "edits")
            dagger("after a commit", "dagger dev-artifacts", *development)

            if tests:
                check = ["check", "--rust", "--check=test"]
                dagger("tests: first run", "dagger check test", *check)
                native("tests: first run", "cargo incremental", 1, "test")
                dagger("tests: no change", "dagger check test", *check)
                native("tests: no change", "cargo incremental", 1, "test")
                edit(top)
                dagger("tests: after top edit", "dagger check test", *check)
                native("tests: after top edit", "cargo incremental", 1, "test")
                edit(top)
                dagger("tests: one package", "dagger check test", "check", "--rust", f"--rust-crate={tests}")
                native("tests: one package", "cargo incremental", 1, "test",
                       f"--package {tests}" + (" --locked" if locked else ""))

            if tests:
                # The workspace's packages, for Cargo's CI cache: their own
                # artifacts are dropped, third-party crates are kept.
                metadata = json.loads(sh("docker", "exec", cargo, "sh", "-c",
                                         "cd /src && cargo metadata --no-deps --format-version=1 2>/dev/null"))
                members = " ".join(f"-p {package['name']}" for package in metadata["packages"])
                sh("docker", "exec", cargo, "sh", "-c",
                   f"cd /src && CARGO_INCREMENTAL=0 CARGO_TARGET_DIR=/t0 cargo test --no-run {flags} > /dev/null 2>&1; true")

                def ci(scenario, changed):
                    edit(changed)
                    dagger(scenario, "dagger check test", *check)
                    sh("docker", "exec", cargo, "sh", "-c", f"cd /src && CARGO_TARGET_DIR=/t0 cargo clean {members} > /dev/null 2>&1; true")
                    native(scenario, "cargo, dependencies cached", 0, "test")

                ci("ci: top crate changed", top)
                if internal:
                    ci("ci: inner crate changed", internal)

            # The other checks, each with the Cargo command it stands for. They
            # start from a clean tree, as CI does: with uncommitted changes, a
            # first run also compiles HEAD's version of each changed crate.
            git(source, "add", "-A", ":!dagger.toml")
            git(source, "commit", "--quiet", "--allow-empty", "-m", "before the checks")
            sh("docker", "exec", cargo, "sh", "-c", "cd /src && rustup component add clippy rustfmt > /dev/null 2>&1")
            for kind in ("check", "clippy"):
                selected = ["check", "--rust", f"--check={kind}"]
                dagger(f"{kind}: first run", f"dagger check {kind}", *selected)
                native(f"{kind}: first run", "cargo incremental", 1, kind)
                dagger(f"{kind}: no change", f"dagger check {kind}", *selected)
                native(f"{kind}: no change", "cargo incremental", 1, kind)
            edit(top)
            for kind in ("check", "clippy"):
                dagger(f"{kind}: after top edit", f"dagger check {kind}", "check", "--rust", f"--check={kind}")
                native(f"{kind}: after top edit", "cargo incremental", 1, kind)
            dagger("fmt", "dagger check fmt", "check", "--rust", "--check=fmt", passing=(0, 1))
            native("fmt", "cargo incremental", 1, "fmt", "--all -- --check", passing=(0, 1))
        finally:
            for container in (engine, cargo):
                subprocess.run(["docker", "rm", "--force", container], capture_output=True)
            subprocess.run(["docker", "volume", "rm", engine], capture_output=True)
            shutil.rmtree(source, ignore_errors=True)

summary = {"engine_image": ENGINE, "rust_image": IMAGE, "rounds": args.rounds,
           "projects": {name: {"repository": PROJECTS[name][0], "revision": PROJECTS[name][1]} for name in PROJECTS},
           "dagger_timing": "Complete CLI command", "cargo_timing": "Inside the same Rust image; excludes docker exec startup",
           "results": {}}
for row in rows:
    cell = summary["results"].setdefault(row["project"], {}).setdefault(row["scenario"], {}).setdefault(
        row["tool"], {"samples": [], "failures": 0})
    cell["samples"].append(row["seconds"])
    cell["failures"] += 0 if row["ok"] else 1
for project in summary["results"].values():
    for scenario in project.values():
        for cell in scenario.values():
            cell["median"] = statistics.median(cell["samples"])
(args.output / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
print(json.dumps(summary, indent=2))
