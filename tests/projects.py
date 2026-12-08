#!/usr/bin/env python3
"""Exercise the five Rust checks after independent edits to pinned upstream projects."""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import time
import uuid

ROOT = Path(__file__).resolve().parents[1]
PINS = json.loads((ROOT / "bench/results/summary.json").read_text())["projects"]
# File compiled into a final target, and a workspace dependency where one exists.
SOURCES = {
    "ripgrep": ("crates/core/main.rs", "crates/matcher/src/lib.rs"),
    "fd": ("src/main.rs", None),
    "serde": ("serde/src/lib.rs", "serde_core/src/lib.rs"),
}
ACTIONS = ("build", "check", "clippy", "fmt", "test")
EDITED_TARGETS = {
    "ripgrep": {"leaf": ("rg", "ripgrep"), "shared": ("grep_matcher", "grep-matcher")},
    "fd": {"leaf": ("fd", "fd-find")},
    "serde": {"leaf": ("serde", "serde"), "shared": ("serde_core", "serde_core")},
}


def executed(log):
    """One entry per engine span. Several checks can print the same shared span."""
    calls, statuses = {}, {}
    for line in log.splitlines():
        m = re.match(r"^\s*(\d+)\s*: (.*)", re.sub(r"\x1b\[[0-9;]*[A-Za-z]", "", line))
        if not m:
            continue
        key, body = m.groups()
        start = re.search(r"\bwithExec (bash /w/(?:unit|plan|run)\.sh\b.*|cargo (?:build|check|clippy|test|fmt)\b.*)", body)
        if start:
            calls[key] = start[1]
        end = re.search(r"\bContainer.withExec (DONE|ERROR|CACHED) \[", body)
        if end:
            statuses[key] = end[1]
    result = {k: set() for k in ("fmt", "test", "plans", "cargo")}
    for key, command in calls.items():
        if statuses.get(key) not in {"DONE", "ERROR"}:
            continue
        parts = command.split()
        if parts[0] == "cargo":
            if parts[1] == "fmt":
                result["fmt"].add("workspace")
            else:
                result["cargo"].add(parts[1])
        elif parts[0] == "/w/planner" and len(parts) >= 4 and parts[1] == "plan":
            result["plans"].add(f"{parts[2]} {parts[3]}")
        elif len(parts) >= 5 and parts[1] == "/w/plan.sh":
            result["plans"].add(f"{parts[2]} {parts[4]}")
        elif parts[0] == "/w/unit" and len(parts) >= 3 and parts[1] == "run":
            result["test"].add(parts[2])
        elif parts[0] == "/w/unit" and len(parts) >= 3 and parts[1] in ("compile", "meta"):
            path = Path(parts[2])
            name = re.sub(r"-[0-9a-f]{16}$", "", path.stem)
            result.setdefault("compile " + path.parent.name, set()).add(name)
        elif len(parts) >= 3 and parts[1] == "/w/run.sh":
            result["test"].add(parts[2])
        elif len(parts) >= 3 and parts[1] == "/w/unit.sh":
            path = Path(parts[2])
            name = re.sub(r"-[0-9a-f]{16}$", "", path.stem)
            result.setdefault("compile " + path.parent.name, set()).add(name)
    return {k: sorted(values) for k, values in result.items() if values}


def validate(project, stage, code, log, ran):
    if code:
        return f"command exited {code}"
    checks = set(re.findall(r"(?:dag://\?check=rust/|rust/crates/)(\w+) (?:DONE|CACHED)", log))
    if checks != set(ACTIONS):
        return f"trace did not confirm all five checks: {sorted(checks)}"
    if stage in ("unchanged", "ignored") and ran:
        return "identical source inputs re-executed native steps"
    if stage in EDITED_TARGETS[project]:
        target, package = EDITED_TARGETS[project][stage]
        for kind in ("build", "check", "clippy", "test"):
            if target not in ran.get("compile " + kind, ()):
                return f"missing {kind} compilation of {target}"
        if package not in ran.get("test", ()) or not ran.get("fmt"):
            return f"missing test execution of {package} or workspace format check"
    return None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cli", type=Path, required=True)
    parser.add_argument("--module", type=Path, default=ROOT, help="module checkout to install")
    parser.add_argument("--engine", required=True)
    parser.add_argument("--checkouts", type=Path, required=True, help="clones of the projects in bench/results/summary.json")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--only", nargs="+", choices=SOURCES, default=list(SOURCES))
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=False)
    cli = str(args.cli.resolve())
    env = dict(os.environ, DAGGER_ENGINE=args.engine, DAGGER_NO_NAG="1", NO_COLOR="1", XDG_CONFIG_HOME=str(args.output.resolve() / "client"))
    for k in ("DAGGER_SESSION_PORT", "DAGGER_SESSION_TOKEN", "DAGGER_CLOUD_TOKEN", "_EXPERIMENTAL_DAGGER_RUNNER_HOST"):
        env.pop(k, None)
    rows = []
    probe = "release_probe_" + uuid.uuid4().hex[:12]
    for name in args.only:
        with tempfile.TemporaryDirectory(prefix="rust-edits-") as temp:
            src = Path(temp) / "source"
            subprocess.run(["git", "clone", "-q", "--no-local", "--no-checkout", str(args.checkouts / name), src], check=True)
            revision = PINS[name]["revision"]
            subprocess.run(["git", "-C", src, "checkout", "-q", "--detach", revision], check=True)
            (src / "dagger.toml").write_text('[modules.rust]\nsource = ' + json.dumps(str(args.module.resolve())) + '\n')
            if not (src / "Cargo.lock").exists():
                subprocess.run([cli, "generate", "--rust", "-y"], cwd=src, env=env, check=True, capture_output=True, timeout=600)
                subprocess.run(["git", "-C", src, "add", "-f", "Cargo.lock"], check=True)
                subprocess.run(["git", "-C", src, "-c", "user.name=benchmark", "-c", "user.email=bench@example.com",
                                "-c", "commit.gpgsign=false", "commit", "-qm", "Pin benchmark dependencies"], check=True)
            leaf, shared = SOURCES[name]
            edits = [("baseline", None), ("unchanged", None), ("ignored", "target/dagger-probe.txt"),
                     ("readme", "README.md"), ("unrelated", "release-notes-probe.txt"), ("leaf", leaf)]
            if shared:
                edits.append(("shared", shared))
            for stage, rel in edits:
                path = src / rel if rel else None
                original = path.read_bytes() if path and path.exists() else None
                if path:
                    path.parent.mkdir(parents=True, exist_ok=True)
                    change = (f"\n#[allow(dead_code)]\nfn {probe}() {{}}\n" if path.suffix == ".rs" else f"\n{probe}\n").encode()
                    path.write_bytes((original or b"") + change)
                log = args.output / f"{name}-{stage}.log"
                started = time.monotonic()
                with log.open("w") as stream:
                    try:
                        code = subprocess.run([cli, "check", "--rust", *["--check=" + k for k in ACTIONS],
                                               "--progress=plain", "-vvv"], env=env, cwd=src, stdout=stream,
                                              stderr=subprocess.STDOUT, timeout=900).returncode
                    except subprocess.TimeoutExpired:
                        code = 124
                trace = log.read_text(errors="replace")
                ran = executed(trace)
                failure = validate(name, stage, code, trace, ran)
                ok = failure is None
                rows.append(dict(project=name, revision=revision, edit=stage, path=rel, exit_code=code, ok=ok,
                                 failure=failure, seconds=round(time.monotonic()-started, 2), ran=ran))
                (args.output / "observations.json").write_text(json.dumps(rows, indent=2) + "\n")
                print(name, stage, "PASS" if ok else "FAIL", json.dumps(ran), flush=True)
                if path:
                    if original is None:
                        path.unlink()
                    else:
                        path.write_bytes(original)
                if stage == "baseline" and not ok:
                    break
    return int(any(not row["ok"] for row in rows))


if __name__ == "__main__":
    raise SystemExit(main())
