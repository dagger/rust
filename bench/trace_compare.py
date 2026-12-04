#!/usr/bin/env python3
"""Read container execution times from a benchmark engine log."""

import argparse
from collections import defaultdict, deque
from datetime import datetime
from graphlib import TopologicalSorter
import json
from pathlib import Path
import re


EVENT = re.compile(r'msg="(starting container|container done)" args="(.*?)" ')


def phase(command):
    if "/w/unit.sh" in command:
        return "HEAD compiles" if " tolerant " in command else "Compiles"
    if "/w/script_cache.py index" in command:
        return "Index Cargo build-script units"
    if "/w/script_cache.py restore" in command:
        return "Restore Cargo build-script units"
    if "/w/plan.sh" in command or "cargo fetch" in command or "cargo test --no-run" in command:
        return "Cargo planning"
    if "/w/run.sh" in command:
        return "Tests"
    return "Setup"


def executions(path, start, end):
    pending = defaultdict(deque)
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
                yield command, round(pending[command].popleft(), 3), round(timestamp - start, 3)


def grouped_intervals(completed):
    steps = defaultdict(list)
    for command, begin, finish in completed:
        steps[phase(command)].append([begin, finish])
    return dict(steps)


def intervals(path, start, end):
    return grouped_intervals(executions(path, start, end))


def dependency_waits(build, test):
    """Compare observed launches with prerequisite completion on an unchanged build-to-test trace."""
    graph, names, observed = {}, {}, {}
    for is_test, events in ((False, build), (True, test)):
        for command, start, end in events:
            if "/w/unit.sh " not in command:
                continue
            # The engine prints argv as a space-separated list. Reject ambiguous paths.
            parts = command.removeprefix("[").removesuffix("]").split()
            if (len(parts) < 6 or parts[:2] != ["bash", "/w/unit.sh"]
                    or not parts[2].endswith(".sh") or parts[4] not in {"0", "1"}
                    or not all(path.startswith("/t/") and path.endswith("/out")
                               for path in [parts[3], *parts[6:]])):
                raise ValueError(f"Cannot read compiler inputs from {command}")
            _, _, script, output, _, _, *deps = parts
            name = Path(script).stem
            if output in graph and (graph[output] != deps or names[output] != name):
                raise ValueError(f"Conflicting compiler records for {output}")
            graph[output], names[output] = deps, name
            if is_test:
                if output in observed:
                    raise ValueError(f"Multiple executions of {output} during tests")
                observed[output] = (round(1000 * start), round(1000 * end))

    missing = {dep for deps in graph.values() for dep in deps} - graph.keys()
    if missing or not observed:
        raise ValueError(f"Need the complete warm-up build and test compiler trace. Missing {sorted(missing)}")
    first = min(start for start, end in observed.values())
    finish, actual_finish, critical_parent = {}, {}, {}
    rows = []
    for output in TopologicalSorter(graph).static_order():
        deps = graph[output]
        parent = max(deps, key=finish.get, default=None)
        ready = finish[parent] if parent else 0
        prior = max((actual_finish[d] for d in deps), default=first)
        finish[output], actual_finish[output] = ready, prior
        critical_parent[output] = parent
        if output in observed:
            start, end = observed[output]
            if start < prior:
                raise ValueError(f"{names[output]} started before its recorded prerequisite finished")
            finish[output] += end - start
            actual_finish[output] = end
            rows.append({"unit": names[output], "dependencies": [names[d] for d in deps],
                         "ran_during_test": [names[d] for d in deps if d in observed],
                         "start_ms": start, "end_ms": end,
                         "ms_after_last_prerequisite": start - prior,
                         "earliest_start_ms_from_first_compile": ready})
    last = max(observed, key=finish.get)
    chain, node = [], last
    while node is not None:
        if node in observed:
            chain.append(names[node])
        node = critical_parent[node]
    idle = 0
    running_until = first
    for start, end in sorted(observed.values()):
        idle += max(0, start - running_until)
        running_until = max(running_until, end)
    return {"first_compile_ms": first, "observed_compiler_span_ms": running_until - first,
            "idle_between_compiles_ms": idle,
            "critical_path_ms": finish[last], "critical_path": chain[::-1],
            "units": sorted(rows, key=lambda row: (row["start_ms"], row["unit"]))}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("run", type=Path)
    parser.add_argument("--project", required=True)
    parser.add_argument("--round", type=int, default=0)
    parser.add_argument("--scenario", action="append", required=True)
    parser.add_argument("--single", action="store_true", help="read a run with one Dagger engine")
    parser.add_argument("--compiler-schedule", action="store_true",
                        help="compare compiler start times from a --script-timings or --no-cargo-incremental command sequence")
    parser.add_argument("--dependency-waits", action="store_true",
                        help="for an unchanged build then test, compare launches with the module's recorded prerequisites")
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
            completed = list(executions(log, start, end))
            row = {"tool": tool, "seconds": round(end - start, 3), "phases": grouped_intervals(completed)}
            if args.dependency_waits:
                builds = [w for w in windows if w["scenario"] == "1 build" and w["end"] <= start
                          and w["tool"].startswith(("baseline ", "comparison ")) == comparison]
                if scenario != "2 test" or len(builds) != 1:
                    parser.error("--dependency-waits requires --command-sequence build test and --scenario '2 test'")
                build = builds[0]
                row["dependency_waits"] = dependency_waits(executions(log, build["start"], build["end"]), completed)
            if args.compiler_schedule:
                from script_timings import compiler_schedule
                reports = output / (scenario.replace(" ", "-") + "-reports")
                native_report = output / (scenario.replace(" ", "-") + "-cargo.html")
                previous = None
                if reports.is_dir():
                    native_report = reports / "cargo.html"
                    number = int(scenario.split()[0])
                    previous = next(output.glob(f"{number - 1}-*-reports")) if number > 1 else None
                if not native_report.is_file():
                    parser.error("--compiler-schedule needs Cargo's timing report for this command")
                row["schedule"] = compiler_schedule(native_report, completed, reports if reports.is_dir() else None, previous)
            rows.append(row)
        expected = 1 if args.single else 2
        if len(rows) != expected:
            parser.error(f"expected {expected} Dagger observation(s) for {scenario}, found {len(rows)}")
        rows.sort(key=lambda row: row["tool"].startswith(("baseline ", "comparison ")))
        cases.append({"project": args.project, "scenario": scenario, "rows": rows})
    print(json.dumps(cases, indent=2))


if __name__ == "__main__":
    main()
