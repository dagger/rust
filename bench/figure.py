#!/usr/bin/env python3
"""Render local edit and package-selection benchmarks from saved observations."""
import argparse
from html import escape
import json
from pathlib import Path

# Keep both tools on the same local development workload in every row.
ROWS = [
    ("Build after editing the top crate", "edit: top crate", "dagger dev-artifacts"),
    ("Build after editing a shared crate", "edit: internal crate", "dagger dev-artifacts"),
    ("Build after editing the README", "edit: README", "dagger dev-artifacts"),
    ("Build after committing the edits", "after a commit", "dagger dev-artifacts"),
    ("Type-check after a code edit", "check: after top edit", "dagger check check"),
    ("Run Clippy after a code edit", "clippy: after top edit", "dagger check clippy"),
    ("Check formatting after a code edit", "fmt: after top edit", "dagger check fmt"),
    ("Test the workspace after a code edit", "tests: after top edit", "dagger check test"),
    ("Edit the top crate and test one package", "tests: one package", "dagger check test"),
    ("Run tests after introducing a failing assertion", "feedback: failing test", "dagger check test"),
    ("Verify the repaired assertion", "feedback: repaired test", "dagger check test"),
]
SWITCH_ROWS = [
    ("Switch from workspace tests to the application", "switch to one package"),
    ("Test the application again", "same package again"),
]


def timing(cells, tool):
    cell = cells.get(tool)
    return None if not cell or cell["failures"] else cell["median"]


def switch_rows(summary, tools):
    scenarios = summary["results"]["ripgrep"]
    return [(name, [timing(scenarios[scenario], tool) for tool in tools], "")
            for name, scenario in SWITCH_ROWS]


def render(summary, switch=None, trace=None, paired=None, engine_traces=(), artifact_builds=False,
           project_name=None, first_commands=False):
    projects = summary["results"]
    sections = []
    for project, scenarios in projects.items():
        if project_name and project != project_name:
            continue
        rows = []
        for label, scenario, tool in ROWS:
            if not any(scenario in data for data in projects.values()):
                continue
            cells = scenarios.get(scenario, {})
            if tool == "dagger dev-artifacts" and (artifact_builds or tool not in cells):
                if "dagger artifacts" in cells:
                    tool = "dagger artifacts"
            dagger, cargo = timing(cells, tool), timing(cells, "cargo incremental")
            spread = ""
            if dagger is not None and cargo is not None:
                samples = [cells[name]["samples"] for name in (tool, "cargo incremental")]
                if any(max(values) - min(values) >= 3 for values in samples):
                    values = [" / ".join(f"{v:.2f}" for v in series) for series in samples]
                    spread = f"All runs in seconds     Dagger  {values[0]}     ·     Cargo  {values[1]}"
            delta = None if dagger is None or cargo is None else f"{dagger - cargo:+.2f} s"
            rows.append((label, [dagger, cargo, delta], spread))
        sections.append((project, rows))

    svg = ['<title id="title">Local Rust feedback</title>',
           '<desc id="desc">Command times with warm caches for edits and switches between package selections.</desc>',
           '<rect width="100%" height="100%" fill="white"/>']

    def label(x, y, words, *, size=15, weight=400, end=False, color="#14212b"):
        svg.append(f'<text x="{x}" y="{y}" font-size="{size}" font-weight="{weight}" '
                   f'text-anchor="{"end" if end else "start"}" fill="{color}">{escape(words)}</text>')

    def table(y, columns, rows):
        for x, title in columns:
            label(x, y, title, weight=600, end=True)
        y += 10
        for i, (action, values, detail) in enumerate(rows):
            row_height = 55 if detail else 34
            if i % 2 == 0:
                svg.append(f'<rect x="24" y="{y}" width="932" height="{row_height}" rx="4" fill="#f0f4f6"/>')
            label(35, y + 23, action)
            for (x, _), value in zip(columns, values):
                seconds = f"{value:.2f} s" if isinstance(value, (int, float)) else value
                label(x, y + 23, seconds if seconds is not None else "—", end=True)
            if detail:
                label(35, y + 44, detail, size=14, color="#526370")
            y += row_height
        return y

    label(32, 49, "Local Rust feedback", size=31, weight=700)
    label(32, 80, "Both tools keep their caches between commands. Timings cover each command through exit.", size=17)
    rounds = summary["rounds"]
    cohort = "One round on a shared host" if rounds == 1 else f"Medians of {rounds} rounds on one shared host"
    version = summary["engine_image"].rsplit(":", 1)[-1]
    rust = summary["rust_image"].split("@")[0].rsplit(":", 1)[-1]
    label(32, 109, f'{summary["date"]}  ·  {cohort}  ·  Dagger {version}  ·  Rust {rust}', color="#526370")
    y = 147
    for project, rows in sections:
        label(32, y, f"{project} after an edit", size=21, weight=700)
        y = table(y + 33, [(559, "Dagger"), (718, "Cargo"), (942, "Dagger − Cargo")], rows) + 24

    if first_commands:
        # Up to three projects fit side by side. Keep the CLI usable for a
        # single checkout and for the full five-project suite.
        names = list(projects)
        for start in range(0, len(names), 3):
            group = names[start:start + 3]
            label(32, y + 18, "The first time you run each command", size=21, weight=700)
            label(32, y + 45, "Dagger / Cargo in seconds. Only the first build started with empty build caches.",
                  color="#526370")
            rows = []
            for title, stage, tool, native in [
                ("Build the workspace", "first build", "dagger artifacts", "cargo"),
                ("Test the workspace", "tests: first run", "dagger check test", "cargo incremental"),
                ("Type-check", "check: first run", "dagger check check", "cargo incremental"),
                ("Run Clippy", "clippy: first run", "dagger check clippy", "cargo incremental"),
                ("Check formatting", "fmt: first run", "dagger check fmt", "cargo incremental"),
            ]:
                cells = [projects[name].get(stage, {}) for name in group]
                pairs = [(timing(cell, tool), timing(cell, native)) for cell in cells]
                values = [f"{d:.2f} / {c:.2f}" if d is not None and c is not None else "—" for d, c in pairs]
                rows.append((title, values, ""))
            y = table(y + 77, list(zip((549, 745, 942), group)), rows) + 25

    if switch or trace:
        label(32, y + 18, "Switching test scope without editing ripgrep", size=21, weight=700)
        y += 44
    if switch:
        label(32, y, f'{switch["date"]}  ·  Median of {switch["rounds"]} rounds on one shared host', color="#526370")
        rows = switch_rows(switch, ["dagger check test", "cargo incremental"])
        y = table(y + 29, [(559, "Dagger"), (942, "Local Cargo")], rows) + 30
    if trace:
        traced, diagnosis = trace
        label(32, y, f'{traced["date"]}  ·  One round with detailed Dagger tracing', color="#526370")
        rows = switch_rows(traced, ["dagger check test", "dagger fallback check test", "cargo incremental"])
        y = table(y + 29, [(559, "Dagger"), (750, "Cargo inside Dagger"), (942, "Local Cargo")], rows) + 28

        switch_time = rows[0][1][0]
        spans = diagnosis["engine_spans_seconds"]
        if switch_time is None:
            raise ValueError("The traced package switch needs a passing Dagger observation")
        label(32, y, f"Inside the {switch_time:.2f} s Dagger run", size=17, weight=700)
        stages = [
            ("Prepare dependencies", f'{spans["dependency_preparation"]:.1f} s'),
            ("Plan the build twice", f'{spans["partial_plan"] + spans["full_plan"]:.1f} s'),
            (f'Prepare {diagnosis["compiler_steps"]} compiler targets', f'{spans["prepare_test_binaries"]:.1f} s'),
            ("Run both test programs", f'{spans["unit_test"]:.1f} s and {spans["integration_test"]:.1f} s'),
        ]
        for i, (title, seconds) in enumerate(stages):
            x = 32 + i * 232
            label(x, y + 30, title, size=14, color="#526370")
            label(x, y + 55, seconds, size=17, weight=600)
        label(32, y + 83, "Timings are measured inside the engine. Some steps overlap.", size=14, color="#526370")
        y += 93

    if paired:
        label(32, y + 18, "Earlier ripgrep runs with a change in test selection", size=21, weight=700)
        y += 44
        label(32, y, f'{paired["rounds"]} paired rounds on one host. The first row starts with empty build caches.',
              color="#526370")
        scenarios = paired["results"]["ripgrep"]
        tools = ("comparison check test", "dagger check test", "cargo incremental")
        rows = [("Workspace tests from empty caches",
                 [timing(scenarios["warm workspace tests"], tool) for tool in tools], "")]
        rows += switch_rows(paired, tools)
        y = table(y + 28, [(559, "Saved module"), (750, "Cache experiment"), (942, "Local Cargo")], rows) + 25

    if engine_traces:
        colors = {"Cargo planning": "#526f9c", "HEAD compiles": "#ab5a27",
                  "Compiles": "#287a86", "Tests": "#4f804c", "Setup": "#798994"}
        label(32, y + 18, "Where these earlier runs spent their time", size=21, weight=700)
        y += 45
        for column, (phase, color) in enumerate(colors.items()):
            x = 32 + 184 * column
            svg.append(f'<rect x="{x}" y="{y - 11}" width="13" height="13" rx="2" fill="{color}"/>')
            label(x + 20, y, phase, size=14)
        y += 35
        for case in engine_traces:
            label(32, y, f'{case["project"]} · {case["scenario"]}', size=17, weight=600)
            y += 24
            scale = 678 / max(row["seconds"] for row in case["rows"])
            for index, row in enumerate(case["rows"]):
                label(32, y + 17, ("Candidate" if index == 0 else "Saved module"), size=14)
                svg.append(f'<rect x="178" y="{y}" width="{row["seconds"] * scale:.2f}" height="25" rx="3" fill="#f0f4f6"/>')
                for lane, (phase, color) in enumerate(colors.items()):
                    windows = row["phases"].get(phase, [])
                    for start, finish in windows:
                        x = 178 + start * scale
                        width = max(1, (finish - start) * scale)
                        svg.append(f'<rect x="{x:.2f}" y="{y + 5 * lane}" width="{width:.2f}" '
                                   f'height="4" fill="{color}"><title>{phase} {start:.2f}–{finish:.2f} s</title></rect>')
                label(942, y + 17, f'{row["seconds"]:.2f} s', weight=600, end=True)
                counts = " · ".join(f"{len(windows)} {phase.lower()}" for phase, windows in row["phases"].items())
                label(178, y + 43, counts, size=13, color="#526370")
                y += 53
            y += 25
        label(32, y, "Bars show actual container executions. The two runs in each example share a time scale.",
              size=14, color="#526370")
        y += 18

    if any(value is None for _, rows in sections for _, values, _ in rows for value in values):
        label(32, y + 10, "A dash means a comparable timing is unavailable.", size=14, color="#526370")
        y += 16
    header = (f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 980 {y + 12}" role="img" '
              'aria-labelledby="title desc" font-family="system-ui, sans-serif" fill="#14212b">')
    return "\n".join([header, *svg, "</svg>"]) + "\n"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("summary", type=Path)
    parser.add_argument("output", type=Path, help="SVG file or directory")
    parser.add_argument("--project", help="show only this project's edit timings")
    parser.add_argument("--first-commands", action="store_true", help="show the first run of each command on every project")
    parser.add_argument("--artifact-builds", action="store_true", help="prefer artifacts when a run timed both artifact commands")
    parser.add_argument("--switch-summary", type=Path, help="summary of the no-edit package switch benchmark")
    parser.add_argument("--switch-trace", type=Path, help="directory holding the traced switch summary and diagnostics")
    parser.add_argument("--paired-switch", type=Path, help="summary from the paired cache experiment")
    parser.add_argument("--engine-trace", type=Path, action="append", default=[], help="JSON from trace_compare.py")
    args = parser.parse_args()
    target = args.output if args.output.suffix == ".svg" else args.output / "benchmark.svg"
    target.parent.mkdir(parents=True, exist_ok=True)
    switch = json.loads(args.switch_summary.read_text()) if args.switch_summary else None
    trace = None
    if args.switch_trace:
        trace = [json.loads((args.switch_trace / file).read_text()) for file in ("summary.json", "diagnostics.json")]
    paired = json.loads(args.paired_switch.read_text()) if args.paired_switch else None
    engine_traces = [case for file in args.engine_trace for case in json.loads(file.read_text())]
    summary = json.loads(args.summary.read_text())
    if args.project and args.project not in summary["results"]:
        parser.error(f"no observations for {args.project}")
    target.write_text(render(summary, switch, trace, paired, engine_traces, args.artifact_builds,
                             args.project, args.first_commands))
