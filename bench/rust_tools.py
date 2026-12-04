#!/usr/bin/env python3
"""Compare four tools on one Rust test target in prepared checkouts."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import statistics
import subprocess

from command import run_logged

WORKLOADS = {
    "globset": {
        "revision": "6892bc2b7efe5909cbbeec8f757ed2c4c76b1d30",
        "package": "globset", "file": "src/glob.rs", "cargo": ["--lib"],
        "needle": "self.re.is_match(&path.path)",
        "broken": "!path.path.is_empty() && self.re.is_match(&path.path)",
        "assertion": "glob::tests::matchrec6", "target": "//:globset_test",
    },
    "serde": {
        "revision": "5be4690236e16d8a16d80f76703e59091ac3be2e",
        "package": "serde_test_suite", "file": "test_suite/tests/test_de.rs", "cargo": ["--test", "test_de"],
        "needle": "test(true, &[Token::Bool(true)]);",
        "broken": "test(false, &[Token::Bool(true)]);",
        "assertion": "test_bool", "target": "//:test_de",
    },
}


def inventory(log):
    return set(re.findall(r"\btest ([\w:]+) \.\.\. (?:ok|ignored)\b", log))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("workload", choices=WORKLOADS)
    for name in ("native", "dagger-workspace", "cli", "rust-bin", "bazel", "buck2", "output"):
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--bazel-option", action="append", default=[], help="Bazel startup option, as --bazel-option=VALUE")
    parser.add_argument("--rounds", type=int, default=5)
    args = parser.parse_args()
    if args.rounds < 1:
        parser.error("--rounds must be positive")
    args.output.mkdir(parents=True)
    work = WORKLOADS[args.workload]
    tracked = {root / work["file"] for root in (args.native.resolve(), args.dagger_workspace.resolve())}
    original = {path.read_bytes() for path in tracked}
    if len(original) != 1:
        raise ValueError("The tools must see the same initial source bytes")
    before = original.pop()
    needle = work["needle"].encode()
    if before.count(needle) != 1:
        raise ValueError(f"Cannot find the pinned assertion edit in {work['file']}")
    locks = {hashlib.sha256((root / "Cargo.lock").read_bytes()).hexdigest()
             for root in (args.native.resolve(), args.dagger_workspace.resolve())}
    if len(locks) != 1:
        raise ValueError("Dagger and Cargo must use the same Cargo.lock")
    env = dict(os.environ, PATH=f"{args.rust_bin.resolve()}:{os.environ['PATH']}",
               CARGO_INCREMENTAL="1", DAGGER_NO_NAG="1")
    if "rustc 1.100.1 " not in subprocess.check_output(["rustc", "--version"], env=env, text=True):
        raise ValueError("Use the matching rustc 1.100.1 toolchain")
    cargo = [str(args.rust_bin.resolve() / "cargo"), "test", "--locked", "--package", work["package"], *work["cargo"]]
    dagger = [str(args.cli.resolve()), "check", "--rust", f"--rust-crate={work['package']}"]
    bazel = [str(args.bazel.resolve()), *args.bazel_option, "test", work["target"]]
    buck = [str(args.buck2.resolve()), "test", work["target"]]
    tools = ["cargo", "dagger", "bazel", "buck2"]
    commands = dict(zip(tools, (cargo, dagger, bazel, buck)))
    expected_codes = {"cargo": 101, "dagger": 1, "bazel": 3, "buck2": 32}
    rows = []

    def capture(tool, command, label, diagnostic=None):
        log = args.output / f"{label}-{tool}.log"
        root = args.dagger_workspace if tool == "dagger" else args.native
        timing = run_logged(command, log, cwd=root, env=env, timeout=240, diagnostic=diagnostic)
        return timing, log.read_text(errors="replace")

    try:
        # Check the actual harness inventory before measuring any edits.
        expected = None
        for tool, command in zip(tools, (cargo, [dagger[0], "--progress=plain", "-vvv", *dagger[1:]],
                                       [*bazel, "--test_output=all"], buck)):
            timing, output = capture(tool, command, "inventory")
            names = inventory(output)
            if timing["exit_code"] or not names or (expected is not None and names != expected):
                raise RuntimeError(f"{tool} ran {len(names)} tests. See {args.output / f'inventory-{tool}.log'}")
            if tool == "dagger" and "/w/run.sh" not in output:
                raise RuntimeError(f"Dagger did not use per-crate execution. See {args.output / 'inventory-dagger.log'}")
            expected = names
            print(f"{tool}: same {len(expected)} tests", flush=True)

        for round_no in range(args.rounds):
            for label in ("regression", "repair", "unchanged control"):
                broken = label == "regression"
                if label != "unchanged control":
                    edit = before.replace(needle, work["broken"].encode()) if broken else before
                    for path in tracked:
                        path.write_bytes(edit + f"\n// Rust feedback round {round_no}: {label}.\n".encode())
                order = tools[round_no % len(tools):] + tools[:round_no % len(tools)]
                if label == "repair":
                    order.reverse()
                for tool in order:
                    command = commands[tool] + (["--test_output=errors"] if tool == "bazel" else [])
                    timing, output = capture(tool, command, f"{round_no}-{label}", "panicked at" if broken else None)
                    code = timing["exit_code"]
                    ok = (code == expected_codes[tool] and "panicked at" in output and work["assertion"] in output
                          if broken else code == 0)
                    rows.append({"round": round_no, "scenario": label, "tool": tool, **timing, "ok": ok})
                    (args.output / "observations.json").write_text(json.dumps(rows, indent=2) + "\n")
                    print(f"{round_no} {label:17} {tool:8} {timing['seconds']:.2f}s {'PASS' if ok else 'INVALID'}", flush=True)
                    if not ok:
                        raise RuntimeError(f"{tool} did not observe the expected outcome. See {args.output}")
    finally:
        for path in tracked:
            path.write_bytes(before)

    results = {}
    for row in rows:
        results.setdefault(row["scenario"], {}).setdefault(row["tool"], []).append(row["seconds"])
    summary = {"workload": work, "cargo_lock_sha256": locks.pop(), "test_names": sorted(expected),
               "machine": {"system": platform.system(), "arch": platform.machine(), "cpus": os.cpu_count()},
               "commands": commands,
               "timing": "Whole CLI command. Build caches and native daemons stay warm between edits.",
               "results": {name: {tool: {"samples": values, "median": statistics.median(values)}
                                  for tool, values in arms.items()} for name, arms in results.items()}}
    (args.output / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")


if __name__ == "__main__":
    main()
