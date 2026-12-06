"""Read executed build scripts from Cargo's own HTML timing report."""

import hashlib
import json
import re
from collections import Counter


def enable_reports(module):
    # Instrument only the disposable benchmark checkout. The passes over
    # stubs run placeholders. Only the partial and full passes have Cargo
    # execute real scripts: the workspace's own.
    script = module / "compiler/scripts/plan.sh"
    text = script.read_text()
    start = 'if ! RUSTC_WRAPPER=/w/record.sh cargo "$@"'
    if text.count(start) != 1:
        raise ValueError("Cannot locate the planner's real Cargo invocation")
    timing = 'time python3 -B /w/plan.py "$1" "$REC" "$coverage"'
    if text.count(timing) != 1:
        raise ValueError("Cannot locate Cargo plan projection")
    script.write_text(text.replace(start, start + " --timings").replace(timing,
        'TIMEFORMAT="%3R"\n  { time python3 -B /w/plan.py "$1" "$REC" "$coverage" 2>&3; } 3>&2 2>"$REC/$1.seconds"'))
    main = module / "main.dang"
    api = '''
  pub benchmarkReports(ws: Workspace!, kind: String!): Directory! {
    let source = projectSource(ws)
    assert("The build-script benchmark requires a supported per-crate plan") { compile(source, kind) != null }
    let rust = projectToolchain(source)
    let stubbed = stubbedManifests(source, rust)
    let passes = planning(source, rust, dependencySources(source, stubbed), metadata(stubbed).packages, kind, [])
    let partial = passes.partial
    let final = passes.plan
    let path = "/t/cargo-timings/cargo-timing.html"
    let records = "/rec/actions/project.seconds"
    let base = directory.withDirectory("commands", final.directory("/rec/actions").filter(include: ["*.sh.args", "*.sh.env"]))
    let indexed = if (partial.exists(records)) { base.withFile("partial.seconds", partial.file(records)) } else { base }
    let reports = if (partial.exists(path)) { indexed.withFile("partial.html", partial.file(path)) } else { indexed }
    if (partial.directory("/rec/actions").exists("needs-source")) {
      reports.withFile("full.html", final.file(path)).withFile("full.seconds", final.file(records))
    } else { reports }
  }
'''
    main.write_text(main.read_text().replace("type Rust {", "type Rust {" + api, 1))


def cargo_units(report, path):
    _, marker, data = report.decode().partition("const UNIT_DATA = ")
    if not marker:
        raise ValueError(f"Cannot locate Cargo's unit timings in {path}")
    units, _ = json.JSONDecoder().raw_decode(data)
    return units


def read_report(path):
    report = path.read_bytes()
    units = cargo_units(report, path)
    scripts = [{k: u[k] for k in ("name", "version", "features", "duration")}
               for u in units if u["mode"] == "run-custom-build"]
    return {"sha256": hashlib.sha256(report).hexdigest(), "other_units": len(units) - len(scripts),
            "executed": scripts}


def commands(directory):
    return {p.name: p for p in (directory / "commands").glob("*.sh.args")
            if p.read_bytes().startswith(b"rustc\0")}


def environment(path):
    return dict(entry.split(b"=", 1) for entry in path.with_suffix(".env").read_bytes().split(b"\0") if entry)


def compare_compilers(left, right):
    before, after = commands(left), commands(right)
    groups = Counter()
    for name in before.keys() & after.keys():
        a, b = before[name], after[name]
        older, newer = environment(a), environment(b)
        changed = tuple(sorted(k.decode() for k in older.keys() | newer.keys() if older.get(k) != newer.get(k)))
        groups[(a.read_bytes() == b.read_bytes(), changed)] += 1
    return {"earlier": len(before), "later": len(after),
            "matching_unit_names": [{"same_argv_and_cwd": same, "changed_env_names": keys, "count": count}
                                    for (same, keys), count in sorted(groups.items(), key=lambda v: (-v[1], v[0]))]}


def compiler_schedule(native_report, executions, records=None, previous_records=None):
    previous = commands(previous_records) if previous_records else {}
    current = commands(records) if records else {}
    common = {name for name in previous.keys() & current.keys()
              if previous[name].read_bytes() == current[name].read_bytes()
              and previous[name].with_suffix(".env").read_bytes() == current[name].with_suffix(".env").read_bytes()}
    replay, tests = [], []
    for command, start, end in executions:
        match = re.search(r"/w/unit\.sh /rec/([^ ]+\.sh) ", command)
        if match:
            name = match[1] + ".args"
            row = {"unit": match[1][:-3], "start": start, "end": end}
            if records is not None:
                record = current[name]
                args = record.read_bytes().split(b"\0")
                row.update(package=environment(record)[b"CARGO_PKG_NAME"].decode(),
                           crate=args[args.index(b"--crate-name") + 1].decode(), test=b"--test" in args,
                           same_record_as_previous_command=name in common)
            replay.append(row)
        run = re.search(r"/w/run\.sh ([^ ]+) /rec/([^ ]+)\.sh ", command)
        if run:
            tests.append({"package": run[1], "unit": run[2], "start": start, "end": end})
    units = cargo_units(native_report.read_bytes(), native_report)
    by_id = {u["i"]: u for u in units}
    native = []
    for unit in units:
        end = round(unit["start"] + unit["duration"], 3)
        row = {"package": unit["name"], "target": unit["target"].strip(), "mode": unit["mode"],
               "start": unit["start"], "end": end}
        # Cargo names the consumer unlocked by metadata, even while codegen continues.
        consumers = [by_id[i] for i in unit.get("unblocked_rmeta_units", []) if i in by_id]
        if consumers:
            row["metadata_unblocked"] = [{"package": dep["name"], "target": dep["target"].strip(),
                                          "start": dep["start"]} for dep in consumers]
        native.append(row)
    result = {"dagger_compilers": sorted(replay, key=lambda v: v["start"]),
              "dagger_test_programs": sorted(tests, key=lambda v: v["start"]), "cargo_units": native}
    if previous_records is not None:
        result["same_records_as_previous_command"] = len(common)
    return result
