#!/usr/bin/env python3
"""Render the local edit benchmarks in a saved summary as an SVG."""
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
    ("Switch from workspace tests to one package", "tests: one package", "dagger check test"),
    ("See a failing assertion", "feedback: failing test", "dagger check test"),
    ("Verify the repaired assertion", "feedback: repaired test", "dagger check test"),
]


def timing(cells, tool):
    cell = cells.get(tool)
    return None if not cell or cell["failures"] else cell["median"]


def render(summary):
    projects = summary["results"]
    sections = []
    for project, scenarios in projects.items():
        rows = []
        for label, scenario, tool in ROWS:
            if not any(scenario in data for data in projects.values()):
                continue
            cells = scenarios.get(scenario, {})
            dagger, cargo = timing(cells, tool), timing(cells, "cargo incremental")
            spread = ""
            if dagger is not None and cargo is not None:
                samples = [cells[name]["samples"] for name in (tool, "cargo incremental")]
                if any(max(values) - min(values) >= 3 for values in samples):
                    values = [" / ".join(f"{v:.2f}" for v in series) for series in samples]
                    spread = f"All runs in seconds     Dagger  {values[0]}     ·     Cargo  {values[1]}"
            rows.append((label, dagger, cargo, spread))
        sections.append((project, rows))

    width = 980
    height = 142 + sum(66 + sum(55 if spread else 34 for *_, spread in rows) for _, rows in sections) + 52
    svg = [f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {width} {height}" role="img" aria-labelledby="title desc" '
           'font-family="system-ui, sans-serif" fill="#14212b">',
           '<title id="title">Local feedback after an edit</title>',
           '<desc id="desc">Wall-clock seconds per command with warm local caches. Missing or invalid samples appear as a dash.</desc>',
           '<rect width="100%" height="100%" fill="white"/>']

    def label(x, y, words, *, size=15, weight=400, end=False, color="#14212b"):
        svg.append(f'<text x="{x}" y="{y}" font-size="{size}" font-weight="{weight}" '
                   f'text-anchor="{"end" if end else "start"}" fill="{color}">{escape(words)}</text>')

    label(32, 49, "Local feedback after an edit", size=31, weight=700)
    label(32, 80, "Edits are in the Rust project. Both tools keep their build results. Times cover the whole command.", size=17)
    rounds = summary["rounds"]
    cohort = "One round on a shared host" if rounds == 1 else f"Medians of {rounds} rounds on one shared host"
    version = summary["engine_image"].rsplit(":", 1)[-1]
    rust = summary["rust_image"].split("@")[0].rsplit(":", 1)[-1]
    label(32, 109, f'{summary["date"]}  ·  {cohort}  ·  Dagger {version}  ·  Rust {rust}', color="#526370")
    y = 142
    for project, rows in sections:
        label(32, y + 5, project, size=21, weight=700)
        y += 38
        for x, title in ((559, "Dagger"), (718, "Cargo"), (942, "Dagger − Cargo")):
            label(x, y, title, weight=600, end=True)
        y += 10
        for i, (action, dagger, cargo, spread) in enumerate(rows):
            row_height = 55 if spread else 34
            if i % 2 == 0:
                svg.append(f'<rect x="24" y="{y}" width="932" height="{row_height}" rx="4" fill="#f0f4f6"/>')
            label(35, y + 23, action)
            for x, value in ((559, dagger), (718, cargo)):
                label(x, y + 23, "—" if value is None else f"{value:.2f} s", end=True)
            delta = "—" if dagger is None or cargo is None else f"{dagger - cargo:+.2f} s"
            label(942, y + 23, delta, end=True, weight=600)
            if spread:
                label(35, y + 44, spread, size=14, color="#526370")
            y += row_height
        y += 18
    label(32, y + 23, "A positive difference means a longer wait with Dagger. A dash means a comparable timing is unavailable.",
          size=14, color="#526370")
    svg.append("</svg>")
    return "\n".join(svg) + "\n"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("summary", type=Path)
    parser.add_argument("output", type=Path, help="SVG file or directory")
    args = parser.parse_args()
    target = args.output if args.output.suffix == ".svg" else args.output / "benchmark.svg"
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(render(json.loads(args.summary.read_text())))
