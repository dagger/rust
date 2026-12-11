#!/usr/bin/env python3
"""Exercise the five Rust checks after independent edits to pinned upstream projects."""
import json
from pathlib import Path
import re
import subprocess
import tempfile
import time
import uuid

from harness import MODULE_ROOT, clean_env, common_parser, git_run, strip_ansi, write_dagger_toml
from trace_steps import trace_steps

PINS = json.loads((MODULE_ROOT / "bench/results/summary.json").read_text())["projects"]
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


def summarize(ran):
    return {
        k: sorted(v) if isinstance(v, set) else dict(v)
        for k, v in ran.items() if v and k in ("layers", "compiled", "tested", "counts")
    }


def validate(project, stage, code, trace, ran):
    if code:
        return f"command exited {code}"
    checks = set(re.findall(r"(?:dag://\?check=rust/|rust/crates/)(\w+) (?:DONE|CACHED)", strip_ansi(trace)))
    if checks != set(ACTIONS):
        return f"trace did not confirm all five checks: {sorted(checks)}"
    if stage in ("unchanged", "ignored") and (ran["layers"] or ran["compiled"] or ran["tested"] or ran["counts"]):
        return "identical source inputs re-executed native steps"
    if stage in EDITED_TARGETS[project]:
        target, package = EDITED_TARGETS[project][stage]
        if target not in ran["compiled"]:
            return f"missing compilation of {target}"
        if package not in ran["tested"] or "fmt" not in ran["layers"]:
            return f"missing test execution of {package} or workspace format check"
    return None


def main():
    parser = common_parser(__doc__)
    parser.add_argument("--module", type=Path, default=MODULE_ROOT, help="module checkout to install")
    parser.add_argument("--checkouts", type=Path, required=True, help="clones of the projects in bench/results/summary.json")
    parser.add_argument("--only", nargs="+", choices=SOURCES, default=list(SOURCES))
    args = parser.parse_args()
    args.output = args.output.resolve()
    args.output.mkdir(parents=True, exist_ok=False)
    cli = str(args.cli.resolve())
    env = clean_env(args.engine, args.output, extra={"NO_COLOR": "1"})
    rows, probe = [], "release_probe_" + uuid.uuid4().hex[:12]
    for name in args.only:
        with tempfile.TemporaryDirectory(prefix="rust-edits-") as temp:
            src = Path(temp) / "source"
            subprocess.run(["git", "clone", "-q", "--no-local", "--no-checkout", str(args.checkouts / name), src], check=True)
            revision = PINS[name]["revision"]
            git_run(src, "checkout", "-q", "--detach", revision, identity="benchmark")
            write_dagger_toml(src, source=args.module.resolve(), image=None)
            if not (src / "Cargo.lock").exists():
                subprocess.run([cli, "generate", "--rust", "-y"], cwd=src, env=env, check=True, capture_output=True, timeout=600)
                git_run(src, "add", "-f", "Cargo.lock", identity="benchmark")
                git_run(src, "commit", "-qm", "Pin benchmark dependencies", identity="benchmark")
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
                log, started = args.output / f"{name}-{stage}.log", time.monotonic()
                with log.open("w") as stream:
                    try:
                        code = subprocess.run([cli, "check", "--rust", *["--check=" + k for k in ACTIONS],
                                               "--progress=plain", "-vvv"], env=env, cwd=src, stdout=stream,
                                              stderr=subprocess.STDOUT, timeout=900).returncode
                    except subprocess.TimeoutExpired:
                        code = 124
                ran = trace_steps(log, require_steps=(code == 0))
                failure = validate(name, stage, code, log.read_text(errors="replace"), ran)
                ok, summary = failure is None, summarize(ran)
                rows.append(dict(project=name, revision=revision, edit=stage, path=rel, exit_code=code, ok=ok,
                                 failure=failure, seconds=round(time.monotonic() - started, 2), ran=summary))
                (args.output / "observations.json").write_text(json.dumps(rows, indent=2) + "\n")
                print(name, stage, "PASS" if ok else "FAIL", json.dumps(summary), flush=True)
                if path:
                    path.unlink() if original is None else path.write_bytes(original)
                if stage == "baseline" and not ok:
                    break
    return int(any(not row["ok"] for row in rows))


if __name__ == "__main__":
    raise SystemExit(main())
