#!/usr/bin/env python3
"""Render PR-ready Markdown perf-diff tables from bench/run.py summaries."""

import argparse
import json
from pathlib import Path
import sys


def _valid_median(cell):
    if not cell or cell.get("failures") or cell.get("invalid"):
        return None
    return cell.get("median")


def _fmt_sec(value):
    return f"{value:.2f} s" if value is not None else "—"


def _fmt_ratio(numerator, denominator):
    if numerator is None or denominator is None or denominator <= 0:
        return "—"
    return f"{numerator / denominator:.2f}x"


def _fmt_delta(baseline, candidate):
    if baseline is None or candidate is None:
        return "—"
    diff = candidate - baseline
    if baseline > 0:
        pct = (diff / baseline) * 100.0
        return f"{diff:+.2f} s ({pct:+.1f}%)"
    return f"{diff:+.2f} s"


def _tool_cell(cells, *names):
    for name in names:
        if name in cells:
            return cells[name]
    return None


def _cell_status(cell):
    if not cell:
        return None
    reasons = cell.get("invalid_reasons") or []
    if reasons:
        return f"INVALID: {', '.join(sorted(set(reasons)))}"
    if cell.get("failures"):
        return f"FAILED ({cell['failures']})"
    return None


def render_report(summary, baseline_summary=None, max_regression_pct=None):
    """Return (markdown_text, regressions) for a v2 summary.json."""
    candidate_results = summary.get("results", {})
    baseline_results = (baseline_summary or {}).get("results", {})
    regressions = []
    warnings = []

    machine = summary.get("machine", {})
    engine_ver = str(summary.get("engine_image", "")).rsplit(":", 1)[-1]
    rust_ver = str(summary.get("rust_image", "")).split("@")[0].rsplit(":", 1)[-1]
    meta = [
        f"Date: `{summary.get('date', 'unknown')}`",
        f"Rounds: `{summary.get('rounds', '?')}`",
        f"Dagger: `{engine_ver or 'unknown'}`",
        f"Rust: `{rust_ver or 'unknown'}`",
    ]
    if machine.get("arch"):
        meta.append(f"Host: `{machine.get('os', '')}/{machine['arch']}` ({machine.get('logical_cpus', '?')} CPUs)")

    lines = ["## Benchmark Report", "", " · ".join(meta), ""]

    for project, scenarios in candidate_results.items():
        lines.append(f"### {project}")
        lines.append("")
        lines.append("| Scenario | Baseline | Candidate | Delta | Speedup | Cargo (inc) | vs Cargo |")
        lines.append("|---|---:|---:|---:|---:|---:|---:|")
        base_project = baseline_results.get(project, {})
        for scenario, cells in scenarios.items():
            cand_cell = _tool_cell(cells, "dagger", "candidate")
            base_cell = _tool_cell(base_project.get(scenario, {}), "dagger", "baseline") if baseline_summary else _tool_cell(cells, "baseline")
            cargo_cell = _tool_cell(cells, "cargo", "cargo incremental")

            cand = _valid_median(cand_cell)
            base = _valid_median(base_cell)
            cargo = _valid_median(cargo_cell)

            notes = []
            for label, cell in (("baseline", base_cell), ("candidate", cand_cell), ("cargo", cargo_cell)):
                status = _cell_status(cell)
                if status:
                    warnings.append(f"{project} / {scenario} ({label}): {status}")
                    notes.append(f"{label} {status}")
            if cargo_cell and cargo_cell.get("cargo_lock_blocked"):
                notes.append("cargo lock blocked")

            label = f"`{scenario}`" + (f" ({'; '.join(notes)})" if notes else "")
            lines.append(
                f"| {label} | {_fmt_sec(base)} | {_fmt_sec(cand)} | {_fmt_delta(base, cand)} "
                f"| {_fmt_ratio(base, cand)} | {_fmt_sec(cargo)} | {_fmt_ratio(cargo, cand)} |"
            )

            if max_regression_pct is not None and base is not None and cand is not None and base > 0:
                pct = ((cand - base) / base) * 100.0
                if pct > max_regression_pct:
                    regressions.append({
                        "project": project,
                        "scenario": scenario,
                        "baseline": base,
                        "candidate": cand,
                        "regression_pct": round(pct, 2),
                    })
        lines.append("")

    if warnings:
        lines.append("> [!WARNING]")
        for item in warnings:
            lines.append(f"> - {item}")
        lines.append("")

    if regressions:
        lines.append(f"**Regression gate failed** (`--max-regression-pct={max_regression_pct:.1f}%`):")
        for reg in regressions:
            lines.append(
                f"- `{reg['project']}` / `{reg['scenario']}`: "
                f"{reg['baseline']:.2f} s -> {reg['candidate']:.2f} s (+{reg['regression_pct']:.1f}%)"
            )
        lines.append("")

    return "\n".join(lines).rstrip() + "\n", regressions


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("summary", type=Path, help="Candidate summary.json from bench/run.py")
    parser.add_argument("--baseline", type=Path, help="Optional separate baseline summary.json")
    parser.add_argument("--max-regression-pct", type=float, default=None,
                        help="Exit non-zero if any scenario regresses beyond this percentage")
    parser.add_argument("--output", type=Path, help="Write Markdown report to this file instead of stdout")
    args = parser.parse_args(argv)

    summary = json.loads(args.summary.read_text())
    baseline = json.loads(args.baseline.read_text()) if args.baseline else None
    markdown, regressions = render_report(summary, baseline, args.max_regression_pct)

    if args.output:
        args.output.write_text(markdown)
    else:
        sys.stdout.write(markdown)

    if regressions:
        print(f"ERROR: {len(regressions)} scenario(s) exceeded --max-regression-pct={args.max_regression_pct}",
              file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
