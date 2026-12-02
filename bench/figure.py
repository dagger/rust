#!/usr/bin/env python3
"""Draw the benchmark's results as one figure: a row per project, a column per scenario.

    python3 bench/figure.py bench/results.json docs

writes docs/benchmark.svg. Every number in the figure is a median from the
results file.
"""
import json
from pathlib import Path
import statistics
import sys

results_path, target = Path(sys.argv[1]), Path(sys.argv[2])
summary = json.loads(results_path.read_text())
results = summary["results"]

# Each block of the grid: its title, then per column the title, the scenario,
# this module's command and the Cargo command it is compared with.
BLOCKS = [
    ("Build", [
        ("First build", "first build", "dagger artifacts", "cargo"),
        ("Nothing changed", "no change", "dagger artifacts", "cargo"),
        ("Edit the top crate", "edit: top crate", "dagger dev-artifacts", "cargo incremental"),
        ("Edit an inner crate", "edit: internal crate", "dagger dev-artifacts", "cargo incremental"),
        ("Edit a README", "edit: README", "dagger dev-artifacts", "cargo incremental"),
    ]),
    ("Test", [
        ("First run", "tests: first run", "dagger check test", "cargo incremental"),
        ("Nothing changed", "tests: no change", "dagger check test", "cargo incremental"),
        ("After an edit", "tests: after top edit", "dagger check test", "cargo incremental"),
        ("One package", "tests: one package", "dagger check test", "cargo incremental"),
    ]),
    ("Check", [
        ("First run", "check: first run", "dagger check check", "cargo incremental"),
        ("Nothing changed", "check: no change", "dagger check check", "cargo incremental"),
        ("After an edit", "check: after top edit", "dagger check check", "cargo incremental"),
    ]),
    ("Clippy and fmt", [
        ("First run", "clippy: first run", "dagger check clippy", "cargo incremental"),
        ("Nothing changed", "clippy: no change", "dagger check clippy", "cargo incremental"),
        ("After an edit", "clippy: after top edit", "dagger check clippy", "cargo incremental"),
        ("Formatting check", "fmt", "dagger check fmt", "cargo incremental"),
    ]),
]

THEMES = {
    "light": {"bg": "#ffffff", "fg": "#14212b", "muted": "#5b6b78", "empty": "#f1f4f6",
              # faster than Cargo, then within 1 s, 3 s and 10 s of it, then beyond
              "scale": ["#1f8f4d", "#a9dcb9", "#f3e6b3", "#f2c188", "#e58f6c"],
              "on": ["#ffffff", "#14212b", "#14212b", "#14212b", "#14212b"]},
}


def median(project, scenario, tool):
    cell = results.get(project, {}).get(scenario, {}).get(tool)
    return None if cell is None or cell["failures"] else cell["median"]


def seconds(value):
    return f"{value:.2f} s" if value < 1 else f"{value:.1f} s" if value < 10 else f"{value:.0f} s"


def bucket(ours, cargo):
    # By seconds lost, not by ratio: half a second against Cargo's instant
    # no-op is a large ratio and a short wait.
    gap = ours - cargo
    return 0 if gap <= 0 else 1 if gap <= 1 else 2 if gap <= 3 else 3 if gap <= 10 else 4


def across(scenario, tool):
    values = [median(project, scenario, tool) for project in results]
    return [value for value in values if value is not None]


projects = list(results)
unchanged = statistics.median(across("no change", "dagger artifacts"))
edit_gap = statistics.median([median(p, s, "dagger dev-artifacts") - median(p, s, "cargo incremental")
                              for p in projects for s in ("edit: top crate", "edit: internal crate")
                              if median(p, s, "dagger dev-artifacts") is not None])
first_ratio = statistics.median([median(p, "first build", "dagger artifacts") / median(p, "first build", "cargo")
                                 for p in projects])
tests_unchanged = across("tests: no change", "dagger check test")
tests_cargo = across("tests: no change", "cargo incremental")
TILES = [
    ("Nothing changed", seconds(unchanged), "Cargo is not started"),
    ("An edit, over Cargo", f"+{edit_gap:.1f} s", "median, incremental builds"),
    ("First build, against Cargo", f"{first_ratio:.2f}x", "median of the projects"),
    ("Tests, nothing changed", seconds(statistics.median(tests_unchanged)),
     f"Cargo: {seconds(statistics.median(tests_cargo))}"),
]


def draw(theme):
    c = THEMES[theme]
    width, left, row, cell = 1240, 40, 46, 118
    # Two blocks side by side, like a spread: build and check, test and clippy.
    sides = [(BLOCKS[0], BLOCKS[2]), (BLOCKS[1], BLOCKS[3])]
    block_height = 74 + row * len(projects)
    top = 258
    height = top + 2 * block_height + 100
    out = [f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {width} {height}" width="{width}" height="{height}" '
           f'font-family="-apple-system, BlinkMacSystemFont, Segoe UI, Helvetica, Arial, sans-serif" role="img" '
           f'aria-label="Benchmark of the Dagger Rust module against plain Cargo on {len(projects)} projects">',
           f'<rect width="{width}" height="{height}" fill="{c["bg"]}"/>',
           f'<text x="40" y="58" font-size="30" font-weight="700" fill="{c["fg"]}">What a Rust developer waits for</text>',
           f'<text x="40" y="90" font-size="15" fill="{c["fg"]}">Seconds for the whole <tspan font-family="ui-monospace, Menlo, monospace">dagger</tspan> '
           f'command, with plain Cargo underneath each. Colour is the seconds lost or gained.</text>',
           f'<text x="40" y="112" font-size="12.5" fill="{c["muted"]}">Medians of {summary["rounds"]} round{"" if summary["rounds"] == 1 else "s"}, each on a fresh engine, '
           f'on an 8-core laptop. Dagger {summary["engine_image"].split(":")[-1]}, Rust 1.100.1.</text>']
    tile = (width - 80 - (len(TILES) - 1) * 12) / len(TILES)
    for index, (title, figure, note) in enumerate(TILES):
        x = 40 + index * (tile + 12)
        out += [f'<rect x="{x}" y="132" width="{tile}" height="92" rx="6" fill="{c["empty"]}"/>',
                f'<text x="{x + 16}" y="158" font-size="13.5" font-weight="600" fill="{c["fg"]}">{title}</text>',
                f'<text x="{x + 16}" y="196" font-size="30" font-weight="700" fill="{c["fg"]}">{figure}</text>',
                f'<text x="{x + 16}" y="214" font-size="12" fill="{c["muted"]}">{note}</text>']
    for side, blocks in enumerate(sides):
        # The left side holds the project names; the wider build block is on it.
        origin = left if side == 0 else left + 96 + 5 * cell + 28
        names = 96 if side == 0 else 0
        for level, (title, columns) in enumerate(blocks):
            y0 = top + level * block_height
            out.append(f'<text x="{origin + names}" y="{y0 + 14}" font-size="15" font-weight="700" fill="{c["fg"]}">{title}</text>')
            for index, (heading, *_rest) in enumerate(columns):
                out.append(f'<text x="{origin + names + index * cell + cell / 2}" y="{y0 + 44}" font-size="11.5" font-weight="600" '
                           f'text-anchor="middle" fill="{c["muted"]}">{heading}</text>')
            for r, project in enumerate(projects):
                y = y0 + 56 + r * row
                if side == 0:
                    out.append(f'<text x="{origin}" y="{y + 28}" font-size="15" font-weight="600" fill="{c["fg"]}">{project}</text>')
                for index, (_heading, scenario, ours_tool, cargo_tool) in enumerate(columns):
                    x = origin + names + index * cell
                    ours, cargo = median(project, scenario, ours_tool), median(project, scenario, cargo_tool)
                    if ours is None or cargo is None:
                        out.append(f'<rect x="{x + 2}" y="{y + 2}" width="{cell - 4}" height="{row - 4}" rx="4" fill="{c["empty"]}"/>')
                        out.append(f'<text x="{x + cell / 2}" y="{y + 27}" font-size="11.5" text-anchor="middle" fill="{c["muted"]}">not measured</text>')
                        continue
                    shade = bucket(ours, cargo)
                    out += [f'<rect x="{x + 2}" y="{y + 2}" width="{cell - 4}" height="{row - 4}" rx="4" fill="{c["scale"][shade]}"/>',
                            f'<text x="{x + cell / 2}" y="{y + 22}" font-size="15" font-weight="700" text-anchor="middle" '
                            f'fill="{c["on"][shade]}">{seconds(ours)}</text>',
                            f'<text x="{x + cell / 2}" y="{y + 37}" font-size="11" text-anchor="middle" '
                            f'fill="{c["on"][shade]}" opacity="0.85">Cargo {seconds(cargo)}</text>']
    y = top + 2 * block_height + 20
    legend = ["faster than Cargo", "within 1 s of Cargo", "within 3 s", "within 10 s", "more than 10 s slower"]
    x = 40
    for shade, text in enumerate(legend):
        out += [f'<rect x="{x}" y="{y - 12}" width="16" height="16" rx="3" fill="{c["scale"][shade]}"/>',
                f'<text x="{x + 22}" y="{y + 1}" font-size="12.5" fill="{c["muted"]}">{text}</text>']
        x += 44 + len(text) * 7.2
    out.append(f'<text x="40" y="{y + 34}" font-size="12.5" fill="{c["muted"]}">Edits are development builds against Cargo with incremental '
               f'compilation; first builds are regular builds against Cargo without it. One machine, not a guarantee for other projects.</text>')
    out.append("</svg>")
    (target / "benchmark.svg").write_text("\n".join(out) + "\n")


target.mkdir(parents=True, exist_ok=True)
draw("light")
print(f"wrote {target}/benchmark.svg")
