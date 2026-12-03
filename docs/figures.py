#!/usr/bin/env python3
"""Draw the README's explanatory figures.

    python3 docs/figures.py docs
"""
import json
from pathlib import Path
from statistics import median
import sys

target = Path(sys.argv[1])
FONT = "-apple-system, BlinkMacSystemFont, Segoe UI, Helvetica, Arial, sans-serif"
MONO = "ui-monospace, SFMono-Regular, Menlo, Consolas, monospace"
THEMES = {
    "light": {"bg": "#ffffff", "fg": "#14212b", "muted": "#5b6b78", "line": "#b9c4cd", "box": "#f1f4f6",
              "hot": "#c2410c", "hot_fill": "#fde6d8", "ok": "#1f8f4d", "ok_fill": "#dff3e6"},
}


class Figure:
    def __init__(self, theme, width, height, title, subtitle, label):
        self.c, self.width, self.height = THEMES[theme], width, height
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

    def save(self, name, theme):
        self.parts.append("</svg>")
        (target / f"{name}.svg").write_text("\n".join(self.parts) + "\n")


def feedback_chart(theme, name, title, subtitle, tools, rounds, stages, ticks):
    # Both panels start at zero and use the same seconds scale.
    height = 164 + 34 * len(tools)
    f = Figure(theme, 960, height, title, subtitle, title + ". " + subtitle)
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
    f.save(name, theme)


def feedback_figures(theme):
    root = Path(__file__).resolve().parents[1] / "bench/results/2026-12-02"

    def read_rounds(run, stage_field):
        observations = json.loads((root / run / "observations.json").read_text())
        rounds = {}
        for row in observations:
            if not row["ok"]:
                raise ValueError(f"Invalid benchmark observation in {run}: {row}")
            rounds.setdefault(row["round"], {})[row[stage_field], row["tool"]] = row["seconds"]
        return list(rounds.values())

    rounds = read_rounds("selected-plan", "scenario") + read_rounds("scoped-repeat", "scenario")
    feedback_chart(theme, "globset-feedback", "Testing ripgrep’s glob matcher",
                   f"Time to finish the package tests · median of {len(rounds)} rounds · December 2, 2026",
                   [("Dagger, workspace plan", "comparison check globset", "#647986"),
                    ("Dagger, package plan", "dagger check globset", "#246477"),
                    ("Cargo", "cargo incremental", "#a25429")],
                   rounds, ("globset: regression", "globset: repair"), (0, 2, 4, 6))

    rounds = read_rounds("elapsed", "stage")
    feedback_chart(theme, "four-tool-feedback", "Four tools run the same four Rust tests",
                   f"Standalone Codex crate · Rust 1.99.1 · warm local caches · median of {len(rounds)} rounds · December 2, 2026",
                   [("Cargo", "cargo", "#a25429"), ("Buck2", "buck2", "#596c85"),
                    ("Bazel", "bazel", "#478057"), ("Dagger", "dagger", "#246477")],
                   rounds, ("regression", "repair"), (0, 0.5, 1, 1.5))


def plan(theme):
    f = Figure(theme, 1100, 518, "From a Cargo workspace to the Dagger graph",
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
    f.save("plan", theme)


def cache(theme):
    f = Figure(theme, 1100, 490, "An edit rebuilds only what it reaches",
               "ripgrep example. Editing globset reaches the crates shown in orange.",
               "The dependency layer is reusable. An edit to globset reaches four dependents. Build scripts can rerun planning.")
    f.box(32, 110, 210, 56, "Dependency layer", "third-party crates")
    f.box(32, 196, 210, 56, "Plan layer", "Cargo's recorded commands")
    f.arrow(137, 166, 137, 194)
    f.text(32, 280, "Dependencies can stay cached.")
    f.text(32, 297, "A build script can rerun planning.")
    crates = {"grep-matcher": (320, 130), "grep-regex": (500, 100), "grep-searcher": (500, 150), "grep-pcre2": (500, 200),
              "grep-printer": (680, 150), "globset": (320, 330), "grep-cli": (500, 300), "ignore": (500, 360),
              "grep": (830, 230), "rg": (960, 310)}
    hot = {"globset", "grep-cli", "ignore", "grep", "rg"}
    edges = [("grep-matcher", "grep-regex"), ("grep-matcher", "grep-searcher"), ("grep-matcher", "grep-pcre2"),
             ("grep-searcher", "grep-printer"), ("globset", "grep-cli"), ("globset", "ignore"), ("grep-regex", "grep"),
             ("grep-printer", "grep"), ("grep-cli", "grep"), ("grep", "rg"), ("ignore", "rg")]
    for a, b in edges:
        (x1, y1), (x2, y2) = crates[a], crates[b]
        f.arrow(x1 + 130, y1 + 18, x2, y2 + 18, hot=a in hot and b in hot)
    for name, (x, y) in crates.items():
        f.box(x, y, 130 if name != "rg" else 100, 36, name, kind="hot" if name in hot else "box")
    f.arrow(242, 224, 300, 224)
    f.text(320, 420, "runs again", muted=False, weight="600")
    f.box(296, 408, 16, 16, "", kind="hot")
    f.box(420, 408, 16, 16, "")
    f.text(444, 420, "cache hit", muted=False, weight="600")
    f.text(32, 458, "Each dependent reads the compiled output of the crate before it. Development builds reuse compiler work saved at HEAD.")
    f.save("cache", theme)


def without(theme):
    f = Figure(theme, 1100, 500, "Without the module: one directory holds the cache",
               "Cargo decides what to rebuild from target/: fingerprints, file times, a lock. That works on one machine.",
               "Three situations with plain Cargo: fast on a laptop with a warm target directory, slow in CI where the directory is restored as one archive, and not shareable between machines")
    c = f.c
    cards = [
        ("On your laptop", "ok", ["src/  +  target/ (warm)", "cargo build"],
         ["Fast. Cargo compares file times", "and rebuilds what is newer.", "", "Nothing here to improve on:", "see the benchmarks."]),
        ("In CI", "hot", ["restore target.tar", "git checkout", "cargo build", "save target.tar"],
         ["One archive under one key,", "usually the lockfile's hash:", "all of it or none of it.", "A fresh checkout has new file", "times, so your own crates", "are rebuilt anyway."]),
        ("Across machines", "hot", ["machine A: target/", "machine B: target/"],
         ["Two directories, two builds.", "A target directory holds", "absolute paths and a lock;", "it is not made to be shared", "or written by two builds."]),
    ]
    for index, (title, kind, steps, notes) in enumerate(cards):
        x = 32 + index * 352
        f.parts.append(f'<rect x="{x}" y="104" width="332" height="362" rx="8" fill="none" stroke="{c["line"]}" stroke-width="1.3"/>')
        f.text(x + 18, 134, title, size=16, weight="700", muted=False)
        for row, step in enumerate(steps):
            f.box(x + 18, 150 + row * 42, 296, 34, step, kind="box" if row < len(steps) - 1 or kind == "ok" else "box", mono=True)
            if row:
                f.parts.append(f'<line x1="{x + 34}" y1="{150 + row * 42 - 8}" x2="{x + 34}" y2="{150 + row * 42 - 1}" stroke="{c["line"]}" stroke-width="1.6"/>')
        top = 150 + len(steps) * 42 + 20
        for row, note in enumerate(notes):
            f.text(x + 18, top + row * 19, note, size=13, muted=row != 0 or kind == "ok" and False)
        colour = c["ok"] if kind == "ok" else c["hot"]
        verdict = "works well" if kind == "ok" else "the cache does not follow"
        f.parts.append(f'<text x="{x + 314}" y="134" font-size="12.500" font-weight="600" text-anchor="end" fill="{colour}">{verdict}</text>')
    f.save("without", theme)


def distributed(theme):
    """Animated: crates that do not depend on each other are picked up by
    different engines. What the design allows; not a measurement."""
    c = THEMES[theme]
    width, height, loop = 1100, 430, 14
    w, h = 150, 36
    engines = [("engine 1", "#0550ae", "#dbe9f9"), ("engine 2", "#8250df", "#ecdcfb"), ("engine 3", "#9a6700", "#f6e7b5")]
    # name, x, y, wave it runs in, engine that runs it
    nodes = [("grep-matcher", 300, 152, 0, 0), ("globset", 300, 280, 0, 1),
             ("grep-regex", 500, 110, 1, 0), ("grep-searcher", 500, 195, 1, 2), ("ignore", 500, 280, 1, 1),
             ("grep", 700, 152, 2, 0), ("rg", 900, 216, 3, 0)]
    edges = [(0, 2), (0, 3), (1, 4), (2, 5), (3, 5), (5, 6), (4, 6)]
    css = [f"@keyframes whole {{ 0% {{ opacity: 0 }} 3%, 95% {{ opacity: 1 }} 100% {{ opacity: 0 }} }}", f".whole {{ animation: whole {loop}s linear infinite }}"]
    body = []
    for a, b in edges:
        x1, y1, x2, y2 = nodes[a][1] + w, nodes[a][2] + h / 2, nodes[b][1] - 2, nodes[b][2] + h / 2
        body.append(f'<line x1="{x1}" y1="{y1}" x2="{x2}" y2="{y2}" stroke="{c["line"]}" stroke-width="1.5" marker-end="url(#a)"/>')
    for index, (name, x, y, wave, engine) in enumerate(nodes):
        label, stroke, fill = engines[engine]
        start = 10 + wave * 18
        plain = f"fill: {c['box']}; stroke: {c['line']}"
        css.append(f"@keyframes run{index} {{ 0%, {start - 1}% {{ {plain} }} {start}%, {start + 12}% {{ fill: {fill}; stroke: {stroke} }} {start + 15}%, 100% {{ fill: {c['ok_fill']}; stroke: {c['ok']} }} }}")
        css.append(f".run{index} {{ fill: {c['ok_fill']}; stroke: {c['ok']}; animation: run{index} {loop}s linear infinite }}")
        css.append(f"@keyframes by{index} {{ 0%, {start - 1}% {{ opacity: 0 }} {start}%, {start + 12}% {{ opacity: 1 }} {start + 15}%, 100% {{ opacity: 0 }} }}")
        css.append(f".by{index} {{ opacity: 0; animation: by{index} {loop}s linear infinite }}")
        body.append(f'<rect class="run{index}" x="{x}" y="{y}" width="{w}" height="{h}" rx="6" stroke-width="1.400"/>'
                    f'<text x="{x + w / 2}" y="{y + h / 2 + 4.5}" font-size="13" font-weight="600" text-anchor="middle" fill="{c["fg"]}" font-family="{MONO}">{name}</text>'
                    f'<text class="by{index}" x="{x + w / 2}" y="{y - 7}" font-size="11.500" font-weight="700" text-anchor="middle" fill="{stroke}">{label}</text>')
    css.append("@media (prefers-reduced-motion: reduce) { * { animation: none !important } }")
    out = [
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {width} {height}" width="{width}" height="{height}" font-family="{FONT}" role="img" '
        f'aria-label="Animation: crates that do not depend on each other are compiled at the same time by three engines, wave after wave, and each result is stored once for all of them">',
        f'<defs><marker id="a" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto"><path d="M0 0 L10 5 L0 10 z" fill="{c["line"]}"/></marker>',
        "<style>" + "\n".join(css) + "</style></defs>",
        f'<rect width="{width}" height="{height}" fill="{c["bg"]}"/>',
        f'<text x="32" y="46" font-size="24" font-weight="700" fill="{c["fg"]}">What it makes possible: a build spread over engines</text>',
        f'<text x="32" y="72" font-size="14" fill="{c["muted"]}">A step needs its inputs and nothing else: no directory to mount, no lock to hold. Any engine can run it; all of them can reuse it.</text>',
        f'<rect x="32" y="130" width="230" height="206" rx="8" fill="none" stroke="{c["line"]}" stroke-width="1.300" stroke-dasharray="6 5"/>',
        f'<text x="48" y="158" font-size="13.500" font-weight="600" fill="{c["fg"]}">Shared cache</text>',
        f'<text x="48" y="182" font-size="12.500" fill="{c["muted"]}">toolchain image</text>',
        f'<text x="48" y="202" font-size="12.500" fill="{c["muted"]}">third-party crates</text>',
        f'<text x="48" y="222" font-size="12.500" fill="{c["muted"]}">build plan</text>',
        f'<text x="48" y="256" font-size="12.500" fill="{c["muted"]}">+ every crate, once built,</text>',
        f'<text x="48" y="274" font-size="12.500" fill="{c["muted"]}">under the key of its inputs</text>',
        '<g class="whole">', *body, "</g>",
        f'<text x="32" y="384" font-size="12.500" fill="{c["muted"]}">Crates in the same column do not depend on each other, so nothing forces them onto one machine. With a target directory, they would share its lock.</text>',
        f'<text x="32" y="404" font-size="12.500" font-weight="600" fill="{c["fg"]}">This is what the design allows. Reuse and scheduling across several engines have not been measured yet.</text>',
        "</svg>"]
    (target / "distributed.svg").write_text("\n".join(out) + "\n")


target.mkdir(parents=True, exist_ok=True)

def story(theme):
    """An animated figure: Cargo's target directory becomes keyed steps on the
    DAG, then an edit shows what runs again. The crates and their edges are
    ripgrep's own, from `cargo metadata`. Plain SVG and CSS, so it plays where
    a README is rendered; with reduced motion it shows the end state."""
    c = THEMES[theme]
    width, height, loop = 1100, 640, 24
    w, h = 132, 34
    cols = [300, 458, 616, 774, 932]
    # name, label, monospace, where it lands on the graph, order built
    chips = [
        ("deps", "third-party crates", False, (cols[1], 118), 1),
        ("plan", "build plan", False, (cols[2], 118), 2),
        ("matcher", "grep-matcher", True, (cols[0], 249), 3),
        ("globset", "globset", True, (cols[0], 387), 3),
        ("regex", "grep-regex", True, (cols[1], 226), 4),
        ("searcher", "grep-searcher", True, (cols[1], 272), 4),
        ("pcre2", "grep-pcre2", True, (cols[1], 318), 4),
        ("cli", "grep-cli", True, (cols[1], 364), 4),
        ("ignore", "ignore", True, (cols[1], 410), 4),
        ("printer", "grep-printer", True, (cols[2], 272), 5),
        ("grep", "grep", True, (cols[3], 295), 6),
        ("rg", "ripgrep", True, (cols[4], 352), 7),
    ]
    place = {name: at for name, _label, _mono, at, _order in chips}
    # Edges of the workspace; those implied by a longer path are not drawn.
    edges = [("matcher", "regex"), ("matcher", "searcher"), ("matcher", "pcre2"), ("globset", "cli"), ("globset", "ignore"),
             ("searcher", "printer"), ("regex", "grep"), ("printer", "grep"), ("cli", "grep"), ("grep", "rg"), ("ignore", "rg")]
    # After an edit to globset: when each crate it reaches runs again.
    again = {"globset": 56, "cli": 60, "ignore": 60, "grep": 64, "rg": 68}
    captions = [
        (0, 18, "Cargo keeps everything it has built in one directory, on one machine."),
        (19, 37, "The module gives each piece a step of its own on Dagger's graph. These are ripgrep's ten crates."),
        (38, 54, "First build: each step runs once. Its result is stored under a key made of what it read."),
        (55, 77, "Edit globset: its key changes, and so do the keys of the four crates that depend on it. Those five run again."),
        (78, 96, "The other five crate outputs and third-party dependencies can be reused."),
    ]
    css = [f"@keyframes scene {{ 0% {{ opacity: 0 }} 2%, 96% {{ opacity: 1 }} 100% {{ opacity: 0 }} }}",
           f".scene {{ animation: scene {loop}s linear infinite }}",
           f"@keyframes appear {{ 0%, 31% {{ opacity: 0 }} 36%, 100% {{ opacity: 1 }} }}",
           f".graph {{ animation: appear {loop}s linear infinite }}",
           f"@keyframes edit {{ 0%, 54% {{ opacity: 0 }} 56%, 64% {{ opacity: 1 }} 68%, 100% {{ opacity: 0 }} }}",
           f".edit {{ animation: edit {loop}s linear infinite }}"]
    for index, (start, end, _text) in enumerate(captions):
        css.append(f"@keyframes cap{index} {{ 0%, {max(start - 1, 0)}% {{ opacity: {1 if start == 0 else 0} }} {start + 1}%, {end - 1}% {{ opacity: 1 }} {end}%, 100% {{ opacity: 0 }} }}")
        css.append(f".cap{index} {{ opacity: {1 if index == len(captions) - 1 else 0}; animation: cap{index} {loop}s linear infinite }}")
    body = []
    plain = f"fill: {c['box']}; stroke: {c['line']}"
    stored = f"fill: {c['ok_fill']}; stroke: {c['ok']}"
    running = f"fill: {c['hot_fill']}; stroke: {c['hot']}"
    for index, (name, label, mono, (x, y), order) in enumerate(chips):
        fromx, fromy = 66, 146 + index * 38
        leave = 19 + index * 0.8
        built = 38 + order * 2
        css.append(f"@keyframes move-{name} {{ 0%, {leave}% {{ transform: translate({fromx}px, {fromy}px) }} {leave + 9}%, 100% {{ transform: translate({x}px, {y}px) }} }}")
        css.append(f".move-{name} {{ transform: translate({x}px, {y}px); animation: move-{name} {loop}s cubic-bezier(.6, 0, .3, 1) infinite }}")
        frames = f"0%, {built - 1}% {{ {plain} }} {built}% {{ {running} }} {built + 2}% {{ {stored} }}"
        mark = ""
        if name in again:
            at = again[name]
            frames += f" {at - 1}% {{ {stored} }} {at}%, {at + 6}% {{ {running} }} {at + 8}%, 100% {{ {stored} }}"
            css.append(f"@keyframes mark-{name} {{ 0%, {at + 6}% {{ opacity: 0 }} {at + 8}%, 100% {{ opacity: 1 }} }}")
            css.append(f".mark-{name} {{ animation: mark-{name} {loop}s linear infinite }}")
            mark = f'<circle class="mark-{name}" cx="{w - 3}" cy="3" r="5.500" fill="{c["hot"]}" stroke="{c["bg"]}" stroke-width="1.500"/>'
        else:
            frames += f" 100% {{ {stored} }}"
        css.append(f"@keyframes paint-{name} {{ {frames} }}")
        css.append(f".paint-{name} {{ {stored}; animation: paint-{name} {loop}s linear infinite }}")
        family = f' font-family="{MONO}"' if mono else ""
        body.append(f'<g class="move-{name}"><rect class="paint-{name}" width="{w}" height="{h}" rx="6" stroke-width="1.400"/>'
                    f'<text x="{w / 2}" y="{h / 2 + 4.5}" font-size="12.500" font-weight="600" text-anchor="middle" fill="{c["fg"]}"{family}>{label}</text>{mark}</g>')
    css.append("@media (prefers-reduced-motion: reduce) { * { animation: none !important } }")

    def line(x1, y1, x2, y2):
        return f'<line x1="{x1}" y1="{y1}" x2="{x2}" y2="{y2}" stroke="{c["line"]}" stroke-width="1.500" marker-end="url(#a)"/>'

    graph = [
        f'<rect x="{cols[0]}" y="118" width="{w}" height="{h}" rx="6" fill="{c["ok_fill"]}" stroke="{c["ok"]}" stroke-width="1.400"/>',
        f'<text x="{cols[0] + w / 2}" y="139.500" font-size="12.500" font-weight="600" text-anchor="middle" fill="{c["fg"]}">toolchain image</text>',
        line(cols[0] + w, 135, cols[1] - 2, 135), line(cols[1] + w, 135, cols[2] - 2, 135),
        f'<path d="M{cols[2] + w / 2} 152 V190 H{cols[0]}" fill="none" stroke="{c["line"]}" stroke-width="1.500" stroke-dasharray="4 4"/>',
        f'<text x="{cols[2] + w / 2 + 14}" y="182" font-size="12" fill="{c["muted"]}">Cargo\'s own compiler commands, replayed one step per crate</text>',
    ]
    for a, b in edges:
        (x1, y1), (x2, y2) = place[a], place[b]
        graph.append(line(x1 + w, y1 + h / 2, x2 - 2, y2 + h / 2))
    legend_y = 492
    graph += [
        f'<rect x="{cols[0]}" y="{legend_y}" width="14" height="14" rx="3" fill="{c["ok_fill"]}" stroke="{c["ok"]}"/>',
        f'<text x="{cols[0] + 22}" y="{legend_y + 11.500}" font-size="12.500" fill="{c["muted"]}">result stored under its key</text>',
        f'<rect x="{cols[0] + 200}" y="{legend_y}" width="14" height="14" rx="3" fill="{c["hot_fill"]}" stroke="{c["hot"]}"/>',
        f'<text x="{cols[0] + 222}" y="{legend_y + 11.500}" font-size="12.500" fill="{c["muted"]}">running</text>',
        f'<circle cx="{cols[0] + 307}" cy="{legend_y + 7}" r="5.500" fill="{c["hot"]}"/>',
        f'<text x="{cols[0] + 320}" y="{legend_y + 11.500}" font-size="12.500" fill="{c["muted"]}">ran again after the edit</text>',
        f'<text x="{cols[0]}" y="{legend_y + 46}" font-size="12.500" fill="{c["muted"]}">A crate\'s key is its package directory and the outputs of the crates it depends on. Edges implied by a longer path are not drawn.</text>',
        f'<text x="{cols[0]}" y="{legend_y + 66}" font-size="12.500" fill="{c["muted"]}">Nothing is kept in a volume: every result, incremental state included, is an immutable value on the graph.</text>',
    ]
    out = [
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {width} {height}" width="{width}" height="{height}" font-family="{FONT}" role="img" '
        f'aria-label="Animation: the contents of Cargo\'s target directory become separate keyed steps on the Dagger graph, one per ripgrep crate; after an edit to globset, globset and the four crates that depend on it run again and the other crate outputs are reused">',
        f'<defs><marker id="a" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto"><path d="M0 0 L10 5 L0 10 z" fill="{c["line"]}"/></marker>',
        "<style>" + "\n".join(css) + "</style></defs>",
        f'<rect width="{width}" height="{height}" fill="{c["bg"]}"/>',
        f'<text x="32" y="46" font-size="24" font-weight="700" fill="{c["fg"]}">With the module: Cargo\'s cache, moved onto the graph</text>',
    ]
    for index, (_start, _end, text) in enumerate(captions):
        out.append(f'<text class="cap{index}" x="32" y="74" font-size="15" fill="{c["fg"]}">{text}</text>')
    out += [
        '<g class="scene">',
        f'<rect x="32" y="104" width="200" height="512" rx="8" fill="none" stroke="{c["line"]}" stroke-width="1.400" stroke-dasharray="6 5"/>',
        f'<text x="48" y="130" font-size="13.500" font-weight="600" fill="{c["fg"]}" font-family="{MONO}">target/</text>',
        f'<text class="graph" x="132" y="360" font-size="13" text-anchor="middle" fill="{c["muted"]}">no cache volume</text>',
        f'<text x="{cols[0]}" y="106" font-size="12" font-weight="600" fill="{c["muted"]}" class="graph">DAGGER GRAPH</text>',
        f'<g class="graph">' + "".join(graph) + "</g>",
        f'<text class="edit" x="{cols[0] + w / 2}" y="378" font-size="12" font-weight="700" text-anchor="middle" fill="{c["hot"]}">edited</text>',
        *body, "</g>", "</svg>"]
    (target / "story.svg").write_text("\n".join(out) + "\n")


for theme in THEMES:
    feedback_figures(theme)
    plan(theme)
    cache(theme)
    without(theme)
    distributed(theme)
    story(theme)
print(f"wrote the figures to {target}")
