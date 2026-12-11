# Benchmarks

Reproducible, disk- and GC-guarded benchmark suite comparing `dagger/rust` revisions against each other and against local incremental Cargo inside the same pinned Rust image.

## Quick start

```sh
# Core scenarios on fd against local incremental Cargo
python3 bench/run.py --cli "$(command -v dagger)" --module . \
  --projects fd --scenarios core --rounds 1 --output /tmp/bench-fd

# Paired baseline vs candidate across the pinned open-source corpus
python3 bench/run.py --cli "$(command -v dagger)" --module . --baseline /path/to/main \
  --projects ripgrep,fd,hk,mise --scenarios all --rounds 3 --output /tmp/bench-full

# Benchmark any local Cargo workspace
python3 bench/run.py --cli "$(command -v dagger)" --module . \
  --project-dir /path/to/repo --scenarios core --rounds 3 --output /tmp/bench-local

# Render PR-ready Markdown table (optionally failing on regressions > 5%)
python3 bench/report.py /tmp/bench-full/summary.json --max-regression-pct 5
```

## Scenarios & safety guards

- **core**: `cold` (empty cache, image pull primed outside timing), `noop` (repeat with no edits), `edit_leaf` (two consecutive non-elided `black_box` body edits, reporting the stabilized second), `edit_shared_body`, and `edit_shared_abi`.
- **concurrent**: `concurrent_2wt` runs two edited worktrees 0.3 s apart against one Dagger engine vs one shared `CARGO_TARGET_DIR`, flagging Cargo lock contention.
- **flow**: `flow_build`, `flow_test`, `flow_crate`, and `flow_edit_crate` (`build` -> `test` -> `--rust-crate` -> edit + `--rust-crate`).
- **Preflight & cleanup**: exits `2` if `/`, Docker's root dir, or `--output` has `< 60 GiB` or `< 12%` free space. Each round runs an isolated `dagger-bench-*` engine with bounded GC and scans engine logs after teardown, marking any evicted round `invalid_reason: "engine_gc_triggered"`. Run `python3 bench/run.py --cleanup-orphans` to remove leftover `dagger-bench-*` containers and volumes without touching user engines.

## Reading the table

Columns report per-scenario medians in seconds. `Delta` is `Candidate - Baseline` (negative is faster). `Speedup` (`Baseline / Candidate`) and `vs Cargo` (`Cargo / Candidate`) are speed ratios where `> 1.00x` means the candidate is faster.
