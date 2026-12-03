# Reading the Rust module benchmarks

Start with the command you run after an edit. A developer with a warm Cargo
target directory, an empty engine, and a CI runner with a restored cache
start with different amounts of work already done.

## Local edits on ripgrep

Module `b04461e`, December 2, 2026. One round on a shared Linux/amd64 host
with eight logical CPUs, Dagger v1.0.0-beta.31 and Rust 1.100.1. Each cell
is **Dagger / Cargo in seconds**. Dagger includes the full CLI invocation.
Cargo is timed inside the same Rust image, excluding Docker CLI startup.
[Current chart](benchmark.svg) · [54 observations](../bench/results/2026-12-02/scoped-ripgrep/observations.json) · [Revisions, images and module hashes](../bench/results/2026-12-02/scoped-ripgrep/summary.json)

| Command | First invocation | Unchanged cache control | After a top-crate edit |
|---|---:|---:|---:|
| Build | 39.30 / 17.74 | 1.12 / 0.08 | 2.57 / 1.16 |
| Workspace tests | 49.14 / 22.52 | 1.57 / 7.52 | 7.34 / 7.91 |
| Type-check | 11.76 / 5.64 | 0.67 / 0.05 | 1.57 / 0.23 |
| Clippy | 4.32 / 1.66 | 0.72 / 0.09 | 1.52 / 0.34 |
| Format check | 1.47 / 0.50 | 0.66 / 0.44 | 0.97 / 0.38 |

Only the first build started with empty build caches. It used regular
`artifacts` and Cargo with incremental compilation off. Build edits used
`dev-artifacts` and incremental Cargo. Builds finished inside the engine
with `sync`. The first tests followed builds, and type-check, Clippy and fmt
followed tests. The source edits add a private function.

| Local developer action | Dagger / Cargo |
|---|---:|
| Build after editing a shared crate | 3.78 / 1.08 |
| Build after editing the README | 4.08 / 1.83 |
| Build after committing the edits | 10.20 / 0.07 |
| Switch from the workspace to only the ripgrep package after another edit | 46.56 / 2.75 |
| Report an injected assertion in that package | 4.33 / 1.70 |
| Verify its repair | 7.39 / 3.14 |

**Switching selection is expensive here.** The first test of just the
`ripgrep` application after workspace tests took 46.56 s, including 45.8 s
inside its package check. Cargo took 2.75 s and its log lists only
`ripgrep` as recompiling. The module keys both dependency preparation and
the plan by the selected packages. Switching from the workspace to
`ripgrep` therefore requests a different set of cached steps. This trace
did not time the individual steps. The earlier revision took 12.35 s
on a different shared-host run. [Earlier observations](../bench/results/2026-12-02/ripgrep/observations.json)

A separate verbose trace shows where to look next. On module `cb1b253`, we
ran all ripgrep checks, added a private function in `crates/core/main.rs`,
then ran `dagger check --rust --rust-crate=ripgrep --progress=plain -vvv`
on the same engine with the default module settings. The package check
took 18.3 s. Cargo spent 5.5 s in the dependency build, which compiled
`regex-syntax` and `memchr` again, then 3.1 s preparing test dependencies.
The full-source planning script took 0.5 s. Preparing the actual test
binaries took 7.5 s and running them took 1.0 s. These are rounded engine
spans from this replay. They do not partition the earlier 46.56 s sample.
Reusing dependency outputs across selections when Cargo requests the same
compiler inputs is a concrete optimization to test.

### Did planning only the selected packages help?

Both module versions below ran only `globset`’s tests. The previous version
asked Cargo what it would take to test every workspace member
(`cargo test --no-run --workspace`), then used the part needed by `globset`.
The current version starts with `cargo test --no-run --package globset`.
Cargo includes the dependencies needed by that package. The distinction
matters because another workspace member can enable different features on a
shared dependency.

We broke the existing `glob::tests::matchrec6` test through the public
matcher and repaired it with fresh source bytes. Both Dagger versions and
Cargo had to report the same failed assertion. Each Dagger version had its
own engine, and their order alternated. These medians cover three independent
rounds with warm results at edit time.

| Test only globset | Previous module (`6197c34`) | Selected-package planning (`b04461e`) | Cargo |
|---|---:|---:|---:|
| Report the regression | 5.18 s | 3.94 s | 1.96 s |
| Verify the repair | 4.24 s | 2.92 s | 1.38 s |

The new module finished sooner on both edits in all three pairs. The change
also preserves Cargo’s package-specific feature selection. A regression
test covers a feature enabled by an unselected sibling. When the first
round widened the selection to workspace tests, the failing edit took
26.34 s on the new module and 8.04 s on the previous one. The repair took
7.19 s and 7.39 s. This single full-workspace pair does not establish a
workspace-wide improvement.
[First paired round and all scopes](../bench/results/2026-12-02/selected-plan/observations.json) · [Two additional package rounds](../bench/results/2026-12-02/scoped-repeat/observations.json)

### What changes on a CI runner?

Both tools start from a tested base commit. The Dagger engine keeps the
compiled crates and passing tests. Cargo keeps third-party outputs, drops
workspace outputs with `cargo clean -p` and runs with `CARGO_INCREMENTAL=0`.
This models one CI restore policy. A laptop with a full Cargo target
directory should use the local edit rows.

| Pull request edit | Dagger / Cargo workspace tests |
|---|---:|
| Top crate | 7.45 / 18.97 |
| Shared crate | 40.24 / 18.81 |

## Where the extra time goes

In the current ripgrep sample, Cargo's type-check took 0.23 s, Clippy
0.34 s and formatting 0.38 s. Dagger took 1.57 s, 1.52 s and 0.97 s.
These end-to-end numbers include the tools and dispatch. The traces below
were collected on the previous implementation, before package-scoped planning.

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

### Before the dispatch change

On module `6197c34` and the same pinned ripgrep revision, the driver changed the glob matcher to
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

## Cargo, Dagger, Bazel and Buck2 on the same edit

This is a small test of the time each tool adds around Rust. We took one
dependency-free library and its four real tests from Codex, placed identical
source in four standalone projects, and used Rust 1.99.1 throughout.
Each tool warmed its local build results first. On each edit all four tools
saw the same bytes. We changed how the library formats milliseconds, checked
for the same failed assertion, then repaired it with fresh source. The
runner rotated tool order across four rounds on a shared host.

| Whole local command | Report the broken assertion | Verify the repair |
|---|---:|---:|
| Cargo | 0.22 s | 0.17 s |
| Buck2 | 0.37 s | 0.42 s |
| Bazel | 0.54 s | 0.52 s |
| Dagger | 1.32 s | 1.39 s |

Values are medians. The Dagger trace on this Rust version used the module’s
single Cargo command fallback. Replaying the planner showed why: Rust 1.99.1 gave the test compiler the shared directory `/t/debug/deps`. The module currently requires a separate output directory per compiler invocation. In one failing round, the engine reported
0.3 s for the Cargo step and the client took 1.17 s end to end. The Rust
harness reported 0.00 s executing the four tests. That makes this an
example where getting the result back to the user is a large part of the
wait. The larger ripgrep benchmark exercises the per-crate implementation.
The tools used their own default compilation and linking settings.
[All 32 observations](../bench/results/2026-12-02/elapsed/observations.json) · [Source revision, build rules, commands and exact edits](../bench/results/2026-12-02/elapsed/workload.json)

## Which edits trigger work?

We ran build, type-check, Clippy, fmt and tests together on pinned ripgrep,
fd and serde checkouts using the same module snapshot. All 20 baseline and
edit cases passed. The trace confirmed all five checks and, on each Rust
edit, the edited target’s compilation, its package tests and formatting.

| Edit | ripgrep | fd | serde |
|---|---|---|---|
| Unchanged, or an ignored file in `target/` | No native steps | No native steps | No native steps |
| Root README or unrelated root text file | Root package tests reran | Package tests reran | All five packages’ tests reran |
| Top crate source | Only ripgrep’s tests reran | Only fd’s tests reran | All five packages’ tests reran |
| Shared crate source | Seven packages’ tests reran. globset stayed cached | Single-package project | All five packages’ tests reran |

The raw traces distinguish build, type-check, Clippy, formatting, planning
and test execution. Serde shows where the input boundary is still too
broad. The stricter four-crate fixture checks exact invalidation sets.
[All edit outcomes, paths, revisions and executed targets](../bench/results/2026-12-02/invalidation.json)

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
python3 bench/benchmark.py --cli "$(command -v dagger)" --checkouts /tmp/checkouts --output /tmp/glob-ab --globset-loop --globset-package-only --rounds 3 --compare-module /path/to/baseline-module
python3 bench/benchmark.py --cli "$(command -v dagger)" --checkouts /tmp/checkouts --output /tmp/cold-tests --only ripgrep --test-preparation
python3 bench/benchmark.py --cli "$(command -v dagger)" --checkouts /tmp/checkouts --output /tmp/codex-history --history codex --actions fmt
python3 bench/figure.py /tmp/rust-bench/summary.json /tmp/rust-bench/chart.svg
```

The next performance experiments target the planning pass, the wait for
upstream compiler metadata, and selection of affected checks. Each should
be measured on a changed tree and must preserve failure reporting and cache
invalidation. [Implementation roadmap](development.md#roadmap)
