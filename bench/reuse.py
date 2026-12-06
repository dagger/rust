"""What each Dagger command of a benchmark run actually executed.

Reads a run made by benchmark.py with --wcprof (a command sequence or a
commit history) and prints, per command, the seconds, the compiler, planning
and test steps that ran, and how much engine traffic it took. Where Cargo's
own timing report exists for the same command, it is the reference: a command
that ran more compiler steps than fresh Cargo ran units is a reuse failure.

  python3 bench/reuse.py RUN [--report /path/to/wcprof-report] [--max-compiles N] [--max-plan SECONDS]

Exits 1 on a reuse failure, when a command ran more compiler steps than
--max-compiles allows (for a replayed commit, where Cargo left no report), or
when a command after the first revision planned for longer than --max-plan.
"""
import argparse
import glob
import json
import os
import re
import shutil
import subprocess
import sys

STEPS = {"compiles": r"(unit\.sh)", "plans": r"(plan\.sh)", "tests": r"(run\.sh)"}


def find_report(explicit):
    for candidate in (explicit, os.environ.get("WCPROF_REPORT"), shutil.which("wcprof-report")):
        if candidate and os.path.isfile(candidate):
            return candidate
    sys.exit("wcprof-report not found: pass --report or set WCPROF_REPORT")


def view(report, dump, *flags):
    return subprocess.run([report, *flags, dump], capture_output=True, text=True, check=True).stdout


def steps(report, dump, label):
    out = view(report, dump, "-view", "occupancy", "-class", "exec.processRun", "-label", label,
               "-by", "label", "-buckets", "1", "-limit", "0")
    return sum(int(m.group(1)) for m in re.finditer(r"^\s*(\d+)\s+[\d.]+\s+\d+\s+\|", out, re.M))


def union(intervals):
    """Seconds covered by at least one of the (start, end) intervals."""
    covered, edge = 0.0, None
    for start, end in sorted(intervals):
        if edge is None or start > edge:
            covered, edge = covered + end - start, end
        elif end > edge:
            covered, edge = covered + end - edge, end
    return covered / 1000


def phases(report, dump, total):
    """Where a command's seconds went, from the engine's own record of it.

      fixed    outside the module's function: the CLI, the session, loading
      plan     steps that ran before the first compiler was scheduled
      glue     inside the module, with no step and no scheduler running
      walk     inside the scheduler with no compiler running
      compile  at least one compiler running
      tests    steps that ran after the last compiler
    """
    ops = [json.loads(line) for line in view(report, dump, "-view", "events", "-limit", "0").splitlines()
           if line.startswith('{"type":"op"') or line.startswith('{"type": "op"')]
    span = lambda op: (op["start_ms"], op["start_ms"] + op["dur_ms"])
    calls = [op for op in ops if op["kind"] == "call" and re.match(r"rust:Rust(Crate)?\.", op["class"])]
    if not calls:
        return None
    start, end = min(span(op)[0] for op in calls), max(span(op)[1] for op in calls)
    scheduled = [span(op) for op in ops if op["kind"] == "call" and op["class"] in ("replay:Replay.schedule", "replay:Replay.detached")]
    execs = [op for op in ops if op["class"] == "exec.processRun" and not op.get("children")]
    first = min((s for s, _ in scheduled), default=end)
    last = max((e for _, e in scheduled), default=end)
    inside = lambda op: any(s <= op["start_ms"] <= e for s, e in scheduled)
    compile_ = union(span(op) for op in execs if inside(op))
    plan = union(span(op) for op in execs if op["start_ms"] < first)
    tests = union(span(op) for op in execs if op["start_ms"] > last)
    walk = union(scheduled) - compile_
    module = (end - start) / 1000
    return {"fixed": total - module, "plan": plan, "glue": module - plan - walk - compile_ - tests,
            "walk": walk, "compile": compile_, "tests": tests}


def cargo_units(directory):
    """Units fresh Cargo compiled or ran, from its --timings report."""
    path = os.path.join(directory, "cargo.html")
    if not os.path.isfile(path):
        return None
    found = re.search(r"const UNIT_DATA = (\[.*?\]);\n", open(path).read(), re.S)
    return len(json.loads(found.group(1))) if found else None


def shown(value, width):
    return f"{value:{width - 1}.1f}s" if value is not None else "-".rjust(width)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("run")
    parser.add_argument("--report")
    parser.add_argument("--max-compiles", type=int)
    parser.add_argument("--max-plan", type=float, metavar="SECONDS",
                        help="fail when a command after the first revision spends longer than this planning")
    args = parser.parse_args()
    report = find_report(args.report)
    seconds = {}
    observations = os.path.join(args.run, "observations.json")
    if os.path.isfile(observations):
        for o in json.load(open(observations)):
            if o["tool"].startswith("cargo"):
                seconds[(o.get("project"), o["round"], o["scenario"], o["tool"])] = o["seconds"]
    failed = False
    for project in sorted(glob.glob(os.path.join(args.run, "[0-9]*-*"))):
        windows = os.path.join(project, "windows.jsonl")
        if not os.path.isfile(windows):
            continue
        round_, name = os.path.basename(project).split("-", 1)
        print(f"== {name} (round {round_})")
        print(f"{'command':26} {'dagger':>8} {'cargo':>8} {'cargo inc':>9} {'compiles':>8} {'cargo units':>11} {'plans':>5} {'tests':>5} {'clients':>7} {'calls':>7}  |"
              f" {'fixed':>5} {'plan':>5} {'glue':>5} {'walk':>5} {'compile':>7} {'tests':>5}")
        first = None
        for window in map(json.loads, open(windows)):
            first = first or window["scenario"].split()[0]
            dump = os.path.join(project, window["log"].replace(".log", ".wcprof"))
            if not os.path.isfile(dump):
                continue
            counts = {key: steps(report, dump, label) for key, label in STEPS.items()}
            summary = view(report, dump, "-view", "summary")
            clients = re.search(r"top clients \(of (\d+)\)", summary)
            calls = re.search(r"calls: (\d+)", summary)
            units = cargo_units(os.path.join(project, window["scenario"].replace(" ", "-") + "-reports"))
            clean, incremental = (seconds.get((name, int(round_), window["scenario"], tool))
                                  for tool in ("cargo", "cargo incremental"))
            where = phases(report, dump, window["end"] - window["start"])
            budget = "  | " + (" ".join(f"{where[key]:{width}.1f}" for key, width in
                                         (("fixed", 5), ("plan", 5), ("glue", 5), ("walk", 5), ("compile", 7), ("tests", 5)))
                               if where else "-")
            verdict = ""
            if units is not None and counts["compiles"] > units:
                verdict = "  <-- more than Cargo"
                failed = True
            if (args.max_plan is not None and where and where["plan"] > args.max_plan
                    and window["scenario"].split()[0] != first):
                verdict = "  <-- planning over the limit"
                failed = True
            if args.max_compiles is not None and counts["compiles"] > args.max_compiles:
                verdict = "  <-- over the limit"
                failed = True
            print(f"{window['scenario']:26} {window['end'] - window['start']:7.1f}s "
                  f"{shown(clean, 8)} {shown(incremental, 9)} {counts['compiles']:8} "
                  f"{(units if units is not None else '-'):>11} {counts['plans']:5} {counts['tests']:5} "
                  f"{(clients.group(1) if clients else '-'):>7} {(calls.group(1) if calls else '-'):>7}{budget}{verdict}")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
