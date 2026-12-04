# How long does a Rust edit take?

We change the Rust project and hold the Dagger module fixed. Both tools
see the same edits. For ripgrep, we time the whole Dagger CLI command
and time Cargo inside a container with the same Rust image.

## Cache experiment on ripgrep

The switch below changes only the test selection. The application’s
source stays the same. These are five paired rounds on the same checkout.

| Whole command | Saved module | Per-action cache | Native Cargo |
|---|---:|---:|---:|
| Workspace tests from an empty build cache | 26.48 s | 35.43 s | 17.90 s |
| Switch to the application’s tests | 15.82 s | 13.11 s | 0.94 s |
| Test the application again | 0.95 s | 1.09 s | 0.94 s |

The switch improved in all five pairs. Cold workspace tests had a slower
median, so this remains an experiment. The raw runs contain the engine,
toolchain and exact module file hashes. [Five pairs](../bench/results/2026-12-03/cache-actions/selection-repeat/summary.json)

One earlier switch took 31.22 s on the candidate and 18.50 s on the
saved module. Cargo’s first planning pass took 15.1 s on the candidate.
It updated the registry index and fetched crates again. The engine
recorded 4.3 s of I/O pressure during that pass. Preparing the test
binaries took about nine seconds on both.

With checksum-keyed archives and a shared Cargo download step, a separate
traced switch took 12.63 s. Cargo reported no downloads during the switch.
The planner’s Python passes took about 0.6 s in total and preparing test
binaries took 8.4 s. Native Cargo already had the two binaries and spent
0.03 s preparing them. [Trace notes](../bench/results/2026-12-03/cache-actions/trace-notes.json)

## Ripgrep on a developer machine

Three rounds on one shared Linux/amd64 host. Each round starts with a new
engine and Cargo target directory, then keeps both warm between edits.
The edit timings use Dagger v1.0.0-beta.31, module `0f2560b` and Rust 1.100.1.
[All 162 timings and exact revisions](../bench/results/2026-12-02/ripgrep-dev-loop/summary.json)

![The full ripgrep edit loop with Dagger and Cargo](benchmark.svg)

After the CLI edit, two Dagger workspace test runs took 4.53 s. The third
took 15.51 s. All three compiled the same three targets and ran the same
two test programs. Compilation took about 11.1 s in the slow run and
1.1 s in the others. Executing the tests took about one second each time.
The trace locates the delay in compilation and has no resource counters
to explain it. [Compiler timings for all three rounds](../bench/results/2026-12-02/ripgrep-dev-loop/diagnostics.json)

## What makes the short loop slower?

The December 3 replay changes one thing at a time. We switch package
selection on the same tree, and commit a tree both tools have already
built. These are medians of three rounds at the same ripgrep revision
and with module `f65bdee`, which has the same compiler code as the chart.

| Action | Dagger | Cargo |
|---|---:|---:|
| Switch from workspace tests to the application, with no edit | 15.75 s | 0.95 s |
| Test that package again | 0.92 s | 0.95 s |
| Build after committing the already built edit | 3.02 s | 0.04 s |
| Report a failing assertion in the application | 2.87 s | 0.68 s |
| Verify the repair | 3.92 s | 1.60 s |

**Switching packages.** Cargo reused the binaries and ran the tests.
Dagger took 6.1–6.9 s to prepare dependencies and another 6.6–6.8 s
compiling 11 targets. Cargo did change some inputs. For eight of those
targets it dropped `CARGO_PRIMARY_PACKAGE`, an environment variable Rust
code can read. The other three recorded commands were identical. Their
dependency outputs may still differ. Each compiler step inherits the
whole selection’s snapshot and plan archive, so a selection change alone
can invalidate a build whose own inputs agree.
[Compared Cargo commands](../bench/results/2026-12-02/cache-audit.json)

In a newer traced round, the switch took 23.43 s with per-crate replay,
10.43 s with one Cargo command inside Dagger, and 1.47 s with native Cargo.
Replay spent 6.2 s on dependencies, ran two planning passes, then prepared
11 compiler targets. The two test programs took 0.1 s and 1.4 s. The extra
work starts well before the assertions run.
[Trace breakdown and all three timings](../bench/results/2026-12-03/selection-trace/)

A separate `wcprof` replay recorded 18 container executions on the switch
and zero on the repeat. All 51 inspected files from registry dependencies
matched. Eight workspace `.rlib` archives differed, although their `.rmeta`
files matched. The application commands were identical and their linked
binaries came out identical, even though the commands read those changed
archives.

With incremental compilation turned off, all 11 targets produced matching
files across the two selections. The three application commands then had
matching dependency bytes as well. This gives a concrete workload for
testing reuse across selections. [Cache entries and compared artifacts](../bench/results/2026-12-03/selection-trace/cache-comparison.json)

We tried starting package tests from the workspace’s dependency build.
It reduced the package switch from 15.30 s to 9.84 s at the median. The
first `globset` run went from 8.79 s to 17.86 s because it compiled unused
dependencies. [Paired switch and cold-start samples](../bench/results/2026-12-03/workspace-seed/)

**Committing.** We tested a narrower seed that compiled only the ripgrep
executable at `HEAD`. In three paired rounds we warmed regular artifacts
on each engine, then built for development, edited the executable, and
built again after committing the edit. These are median command times.

| Development build | Git seed | Clean compiler actions |
|---|---:|---:|
| Start from a warmed regular build | 3.25 s | 0.85 s |
| Build after the edit | 4.00 s | 5.11 s |
| Build after committing the same bytes | 3.44 s | 0.85 s |
| Total wait for the three commands | 10.63 s | 6.79 s |

The warm seed saved time on the edit. The clean build reused its result
after the commit and was faster over the median cycle. One clean edit took
13.77 s. Its only compiler invocation ran for 1.60 s. Planning took 5.71 s,
with about 5.6 s between setup finishing and the compiler starting.
Both artifact commands now use the clean action cache.
[All paired samples and engine traces](../bench/results/2026-12-03/cache-actions/seed-versus-clean/)

**Failing and fixing a test.** Dagger took about 0.6 s to plan and
1.1–1.2 s to compile three targets on the failing edit. The failing unit
test itself finished in under 0.1 s. Cargo spent about 0.7 s preparing
its targets, then stopped at the failed unit-test program. On the repair
both tools ran the integration tests as well. Dagger’s compilation took
1.1 s in two rounds and 3.5 s in the slow round, where the whole command
took 6.28 s. These timings end when the command exits.
[All 57 observations](../bench/results/2026-12-03/ripgrep-feedback/observations.json) · [Engine timings](../bench/results/2026-12-03/ripgrep-feedback/diagnostics.json)

One round on `fd` took 105.40 s with Dagger and 56.86 s with Cargo to warm
the package tests from empty caches. After that, the failing assertion
appeared at 5.20 s and 0.60 s. Both commands saw the same edit and failed
at the expected assertion. [fd timings and revision](../bench/results/2026-12-03/fd-feedback/)

## Cargo, Bazel and Buck2

All four tools ran the same 292 `globset` unit tests from ripgrep and the
same 96 tests in Serde’s `test_de`. Each tool kept a warm cache. The table
shows the median time until the failing assertion appears and until the
repair passes, in seconds. We used Rust 1.100.1 and rotated tool order over
five rounds on one shared machine.

| Workload | Cargo | Buck2 | Bazel | Dagger |
|---|---:|---:|---:|---:|
| Ripgrep `globset`, failure / repair | 0.59 / 0.69 | 1.46 / 1.45 | 1.67 / 1.84 | 2.26 / 2.48 |
| Serde `test_de`, failure / repair | 0.59 / 0.59 | 1.46 / 1.38 | 1.70 / 1.46 | 2.47 / 1.90 |

Dagger replayed Cargo’s compiler commands. Bazel and Buck2 had explicit
rules for the selected target, and all four used their own default compiler
and linker settings. Dagger’s time to the assertion ranged from 1.60 to
4.11 s on globset and 1.82 to 5.64 s on Serde. The ranges are worth keeping
alongside the medians when comparing changes on this host.
[Ripgrep fixture and samples](../bench/results/2026-12-03/globset-four-tool/) · [Serde fixture and samples](../bench/results/2026-12-03/serde-four-tool/)

The older four-test Codex comparison used Rust 1.99.1 and Dagger’s
whole-Cargo fallback. It gives a separate look at dispatch overhead.
[Codex fixture and samples](../bench/results/2026-12-02/elapsed/)

## Real commits and CI

We replayed two upstream ripgrep diffs as working-tree edits and committed
each one before applying the next. Each cell is Dagger / Cargo, in seconds.

| Upstream change | Build | Workspace tests | Type-check | Clippy | Format |
|---|---:|---:|---:|---:|---:|
| Tighten literal matching in `globset` | 3.52 / 2.05 | 7.69 / 5.83 | 1.92 / 0.70 | 2.27 / 0.84 | 0.87 / 0.37 |
| Use byte keys for parent lookups in `ignore` | 6.23 / 1.31 | 41.00 / 5.20 | 2.52 / 0.34 | 2.97 / 0.50 | 0.87 / 0.37 |

Each edit ran tests in five packages. In the 41 s run, compiler steps
occupied about 37 s, including setup for the new baseline. Several
compiler steps each reported about five seconds waiting on I/O, with
overlapping waits. The tests ran in 1.41 s.
[Revisions and all five commands](../bench/results/2026-12-02/ripgrep-upstream/summary.json) · [Compiler timings and I/O counters](../bench/results/2026-12-02/ripgrep-upstream/diagnostics.json)

In a separate CI simulation, the Dagger engine kept the previous build and
test results. Cargo kept third-party outputs and dropped workspace outputs.
A shared matcher edit took 28.81 s with Dagger in one round and 6.49–6.53 s
in the other three. Cargo took 9.19–9.53 s. Seven traced replays had the same
affected test packages and took 6.08–6.53 s with Dagger. The original slow
run recorded package completion times only.
[CI observations](../bench/results/2026-12-02/ci-ripgrep/observations.json) · [Traced replays](../bench/results/2026-12-02/cache-audit.json)

## Reproduce

Use the beta.31 CLI with Docker running. The output path must be new.
Each round provisions its own engine and Cargo container.

```sh
python3 bench/benchmark.py --cli "$(command -v dagger)" --checkouts /tmp/checkouts --output /tmp/rust-feedback --feedback
python3 bench/benchmark.py --cli "$(command -v dagger)" --checkouts /tmp/checkouts --output /tmp/rust-selection --feedback --focus=selection --rounds 1 --compare-fallback --trace-dagger
python3 bench/benchmark.py --cli "$(command -v dagger)" --checkouts /tmp/checkouts --output /tmp/rust-bench --only ripgrep
python3 bench/figure.py bench/results/2026-12-02/ripgrep-dev-loop/summary.json docs/benchmark.svg \
  --switch-summary bench/results/2026-12-03/ripgrep-feedback/summary.json \
  --switch-trace bench/results/2026-12-03/selection-trace \
  --paired-switch bench/results/2026-12-03/cache-actions/selection-repeat/summary.json \
  --engine-trace bench/results/2026-12-03/cache-actions/fd-phases.json \
  --engine-trace bench/results/2026-12-03/cache-actions/serde-phases.json
```

Use `--focus=assertion` to measure only a failing test and its repair, or
`--focus=commit` to isolate the cost of changing `HEAD`. Assertion runs
record the first time the relevant diagnostic appears as well as the time
until exit. `--compare-fallback` adds an isolated engine running ordinary
Cargo. `--trace-dagger` records which steps ran. Use ordinary CLI output
for latency measurements and trace mode to investigate a slow run.
`bench/trace_compare.py` reads the saved engine logs and aligns the actual
container runs with each command.

For a performance change, run at least five paired rounds with
`--compare-module`. First compare the same module revision on both engines
to see the host’s variation. Keep the full range and verify which compiler
and test steps ran. A smaller median inside that variation needs another run.
`--cold-action test` measures the first test command on empty build caches.
`--history ripgrep --actions build test check clippy fmt` replays the same
upstream edits on both tools.

For the four-tool workloads, use the revision, lockfiles and build rules in
the saved `fixture.json`. `bench/rust_tools.py --help` lists the two checkout
paths and the tool binaries it needs. The driver compares the test inventory
before timing any edit.

[Historical five-project chart](benchmark-history.svg) · [All saved benchmark data](../bench/results/)
