#!/usr/bin/env python3
"""Read container execution times from a benchmark engine log."""

import argparse
from collections import defaultdict, deque
from datetime import datetime
import json
from pathlib import Path
import re


EVENT = re.compile(r'msg="(starting container|container done)" args="(.*?)" ')


def phase(command):
    if "/w/unit.sh" in command:
        return "HEAD compiles" if " tolerant " in command else "Compiles"
    if "/w/plan.sh" in command or "cargo fetch" in command or "cargo test --no-run" in command:
        return "Cargo planning"
    if "/w/run.sh" in command:
        return "Tests"
    return "Setup"


def intervals(path, start, end):
    pending = defaultdict(deque)
    steps = defaultdict(list)
    with path.open(errors="replace") as log:
        for line in log:
            event = EVENT.search(line)
            if event is None:
                continue
            timestamp = datetime.fromisoformat(line[:26] + "+00:00").timestamp()
            if not start <= timestamp <= end:
                continue
            status, command = event.groups()
            if status == "starting container":
                pending[command].append(timestamp - start)
            elif pending[command]:
                steps[phase(command)].append([round(pending[command].popleft(), 3), round(timestamp - start, 3)])
    return dict(steps)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("run", type=Path)
    parser.add_argument("--project", required=True)
    parser.add_argument("--round", type=int, default=0)
    parser.add_argument("--scenario", action="append", required=True)
    parser.add_argument("--single", action="store_true", help="read a run with one Dagger engine")
    parser.add_argument("--action", help="tool label suffix, when a scenario times several commands")
    parser.add_argument("--candidate-log", type=Path)
    parser.add_argument("--baseline-log", type=Path)
    args = parser.parse_args()
    output = args.run / f"{args.round}-{args.project}"
    windows = [json.loads(line) for line in (output / "windows.jsonl").read_text().splitlines()]
    cases = []
    for scenario in args.scenario:
        rows = []
        for window in windows:
            if window["scenario"] != scenario:
                continue
            tool = window["tool"]
            if args.action and not tool.endswith(" " + args.action):
                continue
            comparison = tool.startswith(("baseline ", "comparison "))
            log = args.baseline_log if comparison else args.candidate_log
            if not log:
                log = next(p for p in output.glob("rust-suite-*.log") if ("-comparison" in p.name) == comparison)
            start, end = window["start"], window["end"]
            rows.append({"tool": tool, "seconds": round(end - start, 3), "phases": intervals(log, start, end)})
        expected = 1 if args.single else 2
        if len(rows) != expected:
            parser.error(f"expected {expected} Dagger observation(s) for {scenario}, found {len(rows)}")
        rows.sort(key=lambda row: row["tool"].startswith(("baseline ", "comparison ")))
        cases.append({"project": args.project, "scenario": scenario, "rows": rows})
    print(json.dumps(cases, indent=2))


if __name__ == "__main__":
    main()
