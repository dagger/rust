# Reading the Rust module benchmarks

Start with the command you run after an edit. A developer with a warm Cargo
target directory, an empty engine, and a CI runner with a restored cache
start with different amounts of work already done.

## Current implementation on ripgrep

December 2, 2026. One round on a shared Linux/amd64 host with eight logical
CPUs, Dagger CLI and engine v1.0.0-beta.31, Rust 1.100.1. Other builds ran on
the host. The chart compares local commands after edits. The table also records first invocations and unchanged inputs as cache controls. Each cell is **Dagger / Cargo in seconds** for the same source.
Dagger includes the whole CLI invocation. Cargo is timed inside the same
Rust image, excluding Docker CLI startup. The Rust image was already present.
[54 individual observations](../bench/results/2026-12-02/ripgrep/observations.json) · [Revision, image digest and module file hashes](../bench/results/2026-12-02/ripgrep/summary.json)

| Command | First invocation | Same input again | After an edit to the top crate |
|---|---:|---:|---:|
| Build | 42.86 / 25.46 | 1.27 / 0.12 | 3.62 / 1.40 |
| Workspace tests | 61.87 / 35.35 | 1.77 / 12.04 | 15.15 / 14.34 |
| Type-check | 15.50 / 10.72 | 1.02 / 0.12 | 3.28 / 0.46 |
| Clippy | 11.39 / 3.26 | 0.97 / 0.19 | 3.47 / 0.70 |
| Format check | 2.78 / 0.83 | 0.82 / 0.76 | 1.52 / 0.76 |

Only the first **build** started with empty build caches. It used regular
`artifacts` and Cargo with incremental compilation off. The two other build
cells compare `dev-artifacts` with incremental Cargo. The first workspace
test followed builds. Type-checking, Clippy and formatting followed tests.
Every build finished inside the engine with `sync`. Exporting a binary also
takes time to copy its bytes to the host.

### What a developer waits for

| Change and command | Dagger | Cargo |
|---|---:|---:|
| Edit a shared crate, then build incrementally | 5.19 s | 2.08 s |
| Edit the README, then build incrementally | 5.93 s | 1.34 s |
| Commit the edits, then build incrementally | 12.29 s | 0.26 s |
| Edit the top crate, then test only its package | 12.35 s | 7.37 s |
| Introduce a failing assertion, then test that package | 12.59 s | 2.06 s |
| Repair the assertion, then test that package | 12.95 s | 5.17 s |

The build edits add a private function in the selected crate. The red and
green test cases check the intended panic and its repair on both tools.

### What changes on a CI runner?

Imagine a pull request against a previously tested commit. The Dagger engine
still has the compiled crates and passing test results from that commit. In
this benchmark Cargo restores compiled third-party dependencies, drops the
workspace packages' outputs with `cargo clean -p`, and builds with
`CARGO_INCREMENTAL=0`. Both tools run the workspace tests after the same
edit. This models one CI cache configuration. Keeping the full Cargo target
directory gives the local comparison above.

| Pull request edit | Dagger workspace tests | Cargo workspace tests |
|---|---:|---:|
| Top crate | 10.69 s | 24.85 s |
| Shared crate | 17.15 s | 27.03 s |

## Where the extra time goes

For a subsecond feedback target, the native command tells us which work
already fits the budget. On the measured ripgrep edit, Cargo's type-check
took 0.46 s, Clippy 0.70 s, and formatting 0.76 s. Dagger added 2.82 s,
2.77 s and 0.76 s respectively. These differences include all work from the
CLI through the engine and the tools. The timings alone cannot assign the
difference to startup. The module runs `cargo fmt --all -- --check` on the
whole workspace on a visible edit.

In a separate development-build trace, connecting took 0.4 s, loading the
workspace took 0.7 s and evaluating `dev-artifacts` took 4.2 s. The whole
command took 5.6 s. This trace and the chart were captured in separate runs.

**Planning.** Cargo records which files a build script watches. If a script
gives no rerun directives, Cargo watches the package by default. For a
ripgrep edit on Linux the module planned again using the full source tree.
It then compiled the selected package’s targets. Two separate verbose traces
of the same kind of edit showed the following durations. These are nested
engine spans. Compilation and linking happen inside preparation.

| Single-package test stage | First edit | Next edit |
|---|---:|---:|
| Full-source Cargo planning pass | 5.8 s | 2.6 s |
| Prepare the selected test binaries | 7.2 s | 6.3 s |
| Run the integration-test executable | 5.1 s | 4.7 s |
| Entire package check | 18.8 s | 13.9 s |

**Building.** A warm local Cargo process can reuse the files already in
`target/`, including the state from the previous edit. The module gives
each changed crate an immutable copy of the compiler state saved at
`HEAD`. It also waits for a dependency’s complete output before starting
a dependent crate. Cargo can sometimes start the dependent from metadata
while the first crate is still generating code. Those are implementation
differences. The older timings below measured only the total wait.
[Cargo build timings](https://doc.rust-lang.org/cargo/reference/timings.html)

**Running tests.** Selecting several packages shares preparation. Selecting
one package leaves little opportunity to save time by skipping other
packages’ tests. Each selected test binary still has to run when its inputs
change. A `finished in` line from Rust’s test harness measures one executable.
The whole command also includes discovery, compilation and linking.

A native compiler experiment on ripgrep compared starting from `HEAD` with
starting from the previous edit across six successive function edits, in
three rounds. After the first edit, the medians were 1.53 s and 1.51 s.
This measured native builds and excluded snapshot copying. It gives little
reason to expect that changing the seed alone would close the gap on this
workload. [All 36 builds](../bench/results/2026-12-02/compiler-state.json)

### Time to catch a real regression

On the same pinned ripgrep revision, the driver changed the glob matcher to
reject an empty path. The existing `glob::tests::matchrec6` assertion
caught it. The repair used different source bytes from the starting version.
Each scope had its own edit. These are whole-command times in a separate
single round, including the time to print the final result.

| Scope | Report regression, Dagger / Cargo | Verify repair, Dagger / Cargo |
|---|---:|---:|
| globset package tests | 16.46 / 2.19 s | 14.65 / 2.49 s |
| Workspace tests | 22.58 / 2.16 s | 42.45 / 6.11 s |
| All module checks | 19.22 s / — | 16.77 s / — |

Cargo can stop after the failing test binary. The module also reports
outcomes for other selected packages. The current harness times the command
exit. Measuring the first printed assertion separately would show how soon
a developer can begin the fix. [All 15 outcomes](../bench/results/2026-12-02/globset/observations.json)

### Does the internal compiler module cost time?

A separate ripgrep run compared the release candidate, an inline version of
the same planner, and native Cargo. The two Dagger versions had separate
engines. The driver alternated their order on edits. Both used the same
project and Rust toolchain.

| Test workload | Release candidate | Inline compiler | Cargo |
|---|---:|---:|---:|
| Workspace, empty caches (one run) | 59.65 s | 48.18 s | 35.86 s |
| Workspace, top crate edited (one run) | 6.28 s | 7.69 s | 8.49 s |
| One package, median of four successive edits | 6.79 s | 6.34 s | 2.54 s |

Both Dagger versions incurred a substantial wait on package edits. The
direction of the difference between them varied across edits. The first
Cargo package edit also took 20.87 s on this shared host. More independent
rounds would be needed to isolate the cost of the compiler module.
[All 18 timings](../bench/results/2026-12-02/test-preparation/observations.json)

## Earlier five-project comparison

The December 1 benchmark used three rounds per project and an earlier
implementation. It measured builds and tests. Here are the medians in
**Dagger / incremental Cargo seconds**. In particular, the 3.03 / 1.50
ripgrep package result predates the internal compiler module.

| Project | Edit top crate and build | Edit shared crate and build | Workspace tests after edit | One package after edit |
|---|---:|---:|---:|---:|
| ripgrep | 1.47 / 0.46 | 1.67 / 0.75 | 3.37 / 4.67 | 3.03 / 1.50 |
| fd | 1.02 / 0.43 | — | 2.22 / 1.22 | 2.22 / 1.23 |
| bat | 1.92 / 0.64 | 1.97 / 0.99 | 12.39 / 8.50 | 12.50 / 8.54 |
| serde | 0.82 / 0.15 | 1.32 / 0.54 | 5.88 / 4.37 | 1.17 / 2.16 |
| tokio | 0.97 / 0.15 | 2.62 / 1.31 | — | — |

For bat, the inner edit changes the library in the same package. fd has one
package. Tokio’s test suite needs a non-root user for one test, so the
root-container benchmark omitted test timings on both tools. Mixing these
medians with the December 2 single run would confound the module changes
with changes in machine load.
[Historical chart](benchmark-history.svg) · [339 observations](../bench/results/observations.json) · [Pinned project revisions and medians](../bench/results/summary.json)

## Real commits in a larger workspace

The Codex replay uses the `codex-rs` workspace and its specified Rust 1.99.1
toolchain. The harness checks out the base revision. It applies the exact
upstream changes as working-tree edits, measures both tools, then commits
that revision before advancing. The formatting check covers the whole
workspace. All six formatting commands passed in this single round.

| Upstream revision | What changed | Dagger fmt | Cargo fmt |
|---|---|---:|---:|
| `40c425a380d5` | Base revision, including toolchain setup | 85.68 s | 79.83 s |
| `d37436912104` | Deliver oversized Guardian inbox posts as truncated evidence | 64.76 s | 62.49 s |
| `411e0f62356a` | Trim Guardian evidence by serialized JSON size | 64.66 s | 61.78 s |

These commits changed one part of the project, but formatting still visits
the workspace. The format run used the same formatter path before the shared
compiler refactor. A separate run selected three Guardian packages for
tests. Both Dagger and Cargo reached the ten-minute limit on the base revision.
The driver skipped the edit timings because that baseline never completed.
[Cold test attempts and exit codes](../bench/results/2026-12-02/codex-tests/observations.json)
[Formatting observations](../bench/results/2026-12-02/codex-format/observations.json) · [Pinned revisions](../bench/results/2026-12-02/codex-format/summary.json)

## Reproduce a workload

Use the matching beta.31 CLI with Docker running. Each output path must be
new. The driver creates isolated engines and Cargo containers for the timed
rounds. It records exit codes, validates expected failures, and keeps logs.

```sh
python3 bench/benchmark.py --cli "$(command -v dagger)" --checkouts /tmp/checkouts --output /tmp/rust-bench --only ripgrep --rounds 3
python3 bench/benchmark.py --cli "$(command -v dagger)" --checkouts /tmp/checkouts --output /tmp/cold-tests --only ripgrep --test-preparation
python3 bench/benchmark.py --cli "$(command -v dagger)" --checkouts /tmp/checkouts --output /tmp/codex-history --history codex --actions fmt
python3 bench/figure.py /tmp/rust-bench/summary.json /tmp/rust-bench/chart.svg
```

The next performance experiments target the planning pass, the wait for
upstream compiler metadata, and selection of affected checks. Each should
be measured on a changed tree and must preserve failure reporting and cache
invalidation. [Implementation roadmap](../README.md#roadmap)
