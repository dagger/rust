"""What each Dagger command of a benchmark run actually executed.

Reads a run made by benchmark.py with --wcprof (a command sequence or a
commit history) and prints, per command, the seconds, the compiler, planning
and test steps that ran, and how much engine traffic it took. Where Cargo's
own timing report exists for the same command, it is the reference: a command
that ran more compiler steps than fresh Cargo ran units is a reuse failure.

  python3 bench/reuse.py RUN [--report /path/to/wcprof-report] [--max-compiles N]

Exits 1 on a reuse failure, or when a command ran more compiler steps than
--max-compiles allows (for a replayed commit, where Cargo left no report).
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
        print(f"{'command':26} {'dagger':>8} {'cargo':>8} {'cargo inc':>9} {'compiles':>8} {'cargo units':>11} {'plans':>5} {'tests':>5} {'clients':>7} {'calls':>7}")
        for window in map(json.loads, open(windows)):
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
            verdict = ""
            if units is not None and counts["compiles"] > units:
                verdict = "  <-- more than Cargo"
                failed = True
            if args.max_compiles is not None and counts["compiles"] > args.max_compiles:
                verdict = "  <-- over the limit"
                failed = True
            print(f"{window['scenario']:26} {window['end'] - window['start']:7.1f}s "
                  f"{shown(clean, 8)} {shown(incremental, 9)} {counts['compiles']:8} "
                  f"{(units if units is not None else '-'):>11} {counts['plans']:5} {counts['tests']:5} "
                  f"{(clients.group(1) if clients else '-'):>7} {(calls.group(1) if calls else '-'):>7}{verdict}")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
