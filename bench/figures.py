#!/usr/bin/env python3
"""Draw the README's explanatory figures.

    python3 bench/figures.py docs
"""
import json
from pathlib import Path
from statistics import median
import sys

target = Path(sys.argv[1])
FONT = "-apple-system, BlinkMacSystemFont, Segoe UI, Helvetica, Arial, sans-serif"
MONO = "ui-monospace, SFMono-Regular, Menlo, Consolas, monospace"
COLORS = {
    "bg": "#ffffff", "fg": "#14212b", "muted": "#5b6b78", "line": "#b9c4cd", "box": "#f1f4f6",
    "hot": "#c2410c", "hot_fill": "#fde6d8", "ok": "#1f8f4d", "ok_fill": "#dff3e6",
}


class Figure:
    def __init__(self, width, height, title, subtitle, label):
        self.c = COLORS
        self.parts = [
            f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {width} {height}" width="{width}" height="{height}" '
            f'font-family="{FONT}" role="img" aria-label="{label}">',
            f'<defs><marker id="a" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto">'
            f'<path d="M0 0 L10 5 L0 10 z" fill="{self.c["line"]}"/></marker>'
            f'<marker id="h" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto">'
            f'<path d="M0 0 L10 5 L0 10 z" fill="{self.c["hot"]}"/></marker></defs>',
            f'<rect width="{width}" height="{height}" fill="{self.c["bg"]}"/>',
            f'<text x="32" y="46" font-size="24" font-weight="700" fill="{self.c["fg"]}">{title}</text>',
            f'<text x="32" y="72" font-size="14" fill="{self.c["muted"]}">{subtitle}</text>',
        ]

    def box(self, x, y, w, h, title, note="", kind="box", mono=False):
        fill = {"box": self.c["box"], "hot": self.c["hot_fill"], "ok": self.c["ok_fill"], "none": "none"}[kind]
        stroke = {"box": self.c["line"], "hot": self.c["hot"], "ok": self.c["ok"], "none": self.c["line"]}[kind]
        dash = ' stroke-dasharray="5 4"' if kind == "none" else ""
        family = f' font-family="{MONO}"' if mono else ""
        self.parts.append(f'<rect x="{x}" y="{y}" width="{w}" height="{h}" rx="6" fill="{fill}" stroke="{stroke}" stroke-width="1.3"{dash}/>')
        self.parts.append(f'<text x="{x + 12}" y="{y + (22 if note else h / 2 + 5)}" font-size="13.5" font-weight="600" '
                          f'fill="{self.c["fg"]}"{family}>{title}</text>')
        if note:
            self.parts.append(f'<text x="{x + 12}" y="{y + 41}" font-size="12" fill="{self.c["muted"]}">{note}</text>')

    def arrow(self, x1, y1, x2, y2, text="", hot=False, dx=0, dy=-7):
        colour, marker = (self.c["hot"], "h") if hot else (self.c["line"], "a")
        self.parts.append(f'<line x1="{x1}" y1="{y1}" x2="{x2}" y2="{y2}" stroke="{colour}" stroke-width="1.6" marker-end="url(#{marker})"/>')
        if text:
            self.parts.append(f'<text x="{(x1 + x2) / 2 + dx}" y="{(y1 + y2) / 2 + dy}" font-size="12" text-anchor="middle" '
                              f'fill="{self.c["muted"]}">{text}</text>')

    def text(self, x, y, text, size=12.5, anchor="start", weight="400", muted=True, mono=False):
        family = f' font-family="{MONO}"' if mono else ""
        self.parts.append(f'<text x="{x}" y="{y}" font-size="{size}" text-anchor="{anchor}" font-weight="{weight}" '
                          f'fill="{self.c["muted" if muted else "fg"]}"{family}>{text}</text>')

    def save(self, name):
        self.parts.append("</svg>")
        (target / f"{name}.svg").write_text("\n".join(self.parts) + "\n")


def feedback_chart(name, title, subtitle, tools, rounds, stages, ticks):
    # Both panels start at zero and use the same seconds scale.
    height = 164 + 34 * len(tools)
    f = Figure(960, height, title, subtitle, title + ". " + subtitle)
    scale = 282 / ticks[-1]
    axis_bottom = height - 42
    for row, (tool, _, _) in enumerate(tools):
        f.text(32, 145 + 34 * row, tool, size=16, weight="600", muted=False)
    for left, stage, label in zip((240, 605), stages, ("Report the failing test", "Verify the fix")):
        f.text(left, 112, label, size=18, weight="600", muted=False)
        for tick in ticks:
            x = left + scale * tick
            f.parts.append(f'<path d="M{x} 124 V{axis_bottom}" stroke="{f.c["line"]}" stroke-opacity="0.65"/>')
            f.text(x, axis_bottom + 21, f"{tick} s", anchor="middle")
        for row, (_, tool, color) in enumerate(tools):
            seconds = median(sample[stage, tool] for sample in rounds)
            y = 130 + 34 * row
            width = scale * seconds
            f.parts.append(f'<rect x="{left}" y="{y}" width="{width:.2f}" height="18" rx="3" fill="{color}"/>')
            f.text(left + width + 8, y + 15, f"{seconds:.2f} s", size=15, weight="600", muted=False)
    f.save(name)


def feedback_figures():
    data = Path(__file__).resolve().parent / "results/2026-12-03/cache-actions/clean-baseline/globset"
    rounds = {}
    for row in json.loads((data / "observations.json").read_text()):
        if not row["ok"]:
            raise ValueError(f"Invalid globset observation: {row}")
        metric = "first_diagnostic_seconds" if row["scenario"] == "regression" else "seconds"
        rounds.setdefault(row["round"], {})[row["scenario"], row["tool"]] = row[metric]
    samples = list(rounds.values())
    subtitle = f"ripgrep’s 292 globset unit tests · warm caches · median of {len(samples)} rounds on one machine · December 3, 2026"
    stages = ("regression", "repair")
    ticks = (0, 1, 2, 3)
    feedback_chart("globset-feedback", "How long to catch a failing test and check the fix?",
                   subtitle, [("Dagger", "dagger", "#246477"), ("Cargo", "cargo", "#a25429")],
                   samples, stages, ticks)
    feedback_chart("four-tool-feedback", "How soon do you see the failing assertion?",
                   subtitle,
                   [("Cargo", "cargo", "#a25429"), ("Buck2", "buck2", "#596c85"),
                    ("Bazel", "bazel", "#478057"), ("Dagger", "dagger", "#246477")],
                   samples, stages, ticks)


def fd_compilers():
    source = Path(__file__).resolve().parent / "results/2026-12-04/fd-scheduling/timeline.json"
    data = json.loads(source.read_text())
    cargo = {(u["package"], u["target"]): (u["start"], u["end"]) for u in data["cargo_units"]}
    test_ids = {u["unit"] for u in data["test_programs"]}
    dagger = {}
    for unit in data["dagger_compilers"]["units"]:
        name = unit["unit"].rsplit("-", 1)[0]
        if name == "fd":
            name = 'fd "bin" (test)' if unit["unit"] in test_ids else 'fd "bin"'
        elif name == "tests":
            name = 'tests "test" (test)'
        dagger[name] = (unit["start_ms"] / 1000, unit["end_ms"] / 1000)
    jobs = [("syn", "syn", ""), ("rustix", "rustix", ""), ("diff", "diff", ""),
            ("clap_builder", "clap_builder", ""), ("fd executable", "fd-find", 'fd "bin"'),
            ("fd unit tests", "fd-find", 'fd "bin" (test)'),
            ("fd integration tests", "fd-find", 'tests "test" (test)')]
    f = Figure(960, 495, "When each compiler started on fd",
               "First workspace test after a build · same checkout · incremental compilation off · selected jobs from one paired round",
               "Cargo starts independent crates early and compiles the three fd programs together. The current Dagger scheduler starts them in sequence.")
    left, scale = 185, 51
    for x, label, color in [(32, "Cargo", "#a25429"), (127, "Dagger", "#246477")]:
        f.parts.append(f'<rect x="{x}" y="92" width="17" height="9" rx="2" fill="{color}"/>')
        f.text(x + 23, 102, label, size=14, weight="600", muted=False)
    for tick in range(0, 15, 2):
        x = left + scale * tick
        f.parts.append(f'<path d="M{x} 130 V439" stroke="{f.c["line"]}" stroke-opacity="0.55"/>')
        f.text(x, 123, f"{tick} s", anchor="middle")
    for i, (title, package, target_name) in enumerate(jobs):
        y = 139 + 44 * i
        f.text(32, y + 17, title, size=14, weight="600", muted=False)
        native, replay = cargo[package, target_name], dagger[target_name or package]
        for dy, (start, end), color in ((0, native, "#a25429"), (12, replay, "#246477")):
            f.parts.append(f'<rect x="{left + scale * start:.2f}" y="{y + dy}" width="{scale * (end - start):.2f}" '
                           f'height="9" rx="2" fill="{color}"><title>{start:.2f}–{end:.2f} s</title></rect>')
    f.text(32, 460, "Each bar spans one compiler job. Its left edge is the time since that tool’s command started.", size=14)
    f.text(32, 481, "Both tools compiled 18 Rust targets. The bars for the fd tests show compilation of their executables.", size=13)
    f.save("fd-test-schedule")


def plan():
    f = Figure(1100, 518, "From a Cargo workspace to the Dagger graph",
               "dagger check --rust --rust-crate=cli --rust-crate=parser",
               "Cargo records compiler commands and test executables. The parser library feeds the cli and parser tests. "
               "Editing cli rebuilds and runs its test program while the parser library and its tests stay cached.")
    c = f.c
    f.parts.append('<style>@keyframes flow { to { stroke-dashoffset:-30 } } '
                   '.flow { animation:flow 1.6s linear infinite } '
                   '@keyframes compile { 0%,10%,50%,100% { stroke-width:1.3 } 15%,40% { stroke-width:3.4 } } '
                   '@keyframes test { 0%,50%,95%,100% { stroke-width:1.3 } 55%,88% { stroke-width:3.4 } } '
                   '.compile rect { animation:compile 6s linear infinite } .test rect { animation:test 6s linear infinite } '
                   '@media (prefers-reduced-motion:reduce) { * { animation:none !important } }</style>')
    f.text(32, 94, "Cargo equivalent    cargo test --package cli --package parser", size=13, mono=True)
    f.text(32, 124, "What Cargo tells the module", size=15, weight="700", muted=False)
    f.box(32, 136, 273, 57, "Workspace metadata", "Package names and target paths")
    f.box(384, 136, 273, 57, "Compiler invocations", "Sources, flags and linked libraries")
    f.box(738, 136, 330, 57, "Cargo artifact messages", "Which executables contain tests")
    f.arrow(306, 164, 381, 164)
    f.arrow(659, 164, 735, 164)
    f.parts.append(f'<path d="M32 213 H1068" stroke="{c["line"]}"/>')
    f.text(32, 244, "Two test programs use the same library", size=17, weight="700", muted=False)
    f.text(32, 267, "Edit cli/src/main.rs. Orange steps run again. Green steps reuse their outputs. Arrows carry compiled files.")
    f.box(32, 346, 225, 55, "Build the parser library", "parser/src/lib.rs defines parse()", kind="ok")
    f.parts.append('<g class="compile">')
    f.box(384, 302, 273, 55, "Build the CLI test program", "cli/src/main.rs contains its tests", kind="hot")
    f.parts.append('</g><g class="test">')
    f.box(738, 302, 330, 55, "Run the CLI tests", "Execute the program and report assertions", kind="hot")
    f.parts.append('</g>')
    f.box(384, 392, 273, 55, "Build the parser test program", "parser/tests/parse.rs calls parse()", kind="ok")
    f.box(738, 392, 330, 55, "Run the parser tests", "Reuse this program’s passing result", kind="ok")
    for y in [329, 419]:
        f.parts.append(f'<path d="M257 373 H312 V{y} H381" fill="none" stroke="{c["line"]}" '
                       'stroke-width="1.6" marker-end="url(#a)"/>')
    for y in [329, 419]:
        f.arrow(659, y, 735, y, hot=y == 329)
    f.parts.append(f'<path class="flow" d="M659 329 H727" stroke="{c["hot"]}" '
                   'stroke-width="3" stroke-dasharray="5 10" fill="none"/>')
    f.text(32, 480, "Build creates an executable. Run executes its assertions. The library supplies code to both executables.")
    f.text(32, 500, "This is an excerpt. Cargo can also request dependencies, other test programs, build scripts and doctests.")
    f.save("plan")



feedback_figures()
fd_compilers()
plan()
print(f"wrote the figures to {target}")
