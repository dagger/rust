# Rust benchmark notes

[Benchmark results and workloads](benchmarks.md)

## Why can a cached test show a long wait?

Each of ripgrep’s ten package checks first asks for the binaries needed by
the whole selection. The module waits for that shared compilation and its
diagnostics, then fetches or runs each package’s tests. An unrelated
package can spend time waiting even when its own tests are cache hits.
[How the collection runs tests](../main.dang) · [Test preparation](../compiler/main.dang)

After editing `grep-matcher`, the `globset` check finished at 25.9 s in
the 28.81 s run and at 3.7 s in the 6.53 s run. The last check finished
about two seconds after `globset` in both. This locates most of the
difference before the first package results appeared. The original trace
only recorded check totals.

We repeated the three-round workload on fresh engines with
`--ci-tests --trace-dagger`. Each time Dagger reran 18 compiler steps
and reused 27. It executed 15 test binaries or doctest steps across the
seven affected packages and reused all eight for `globset`, `ignore`
and `grep-cli`. The complete commands took 6.28, 6.08 and 6.18 s.
The slow round did not recur with tracing, so its extra time cannot yet
be assigned to a particular compiler or engine operation.
[Per-package times, step counts and cache hits](../bench/results/2026-12-02/ci-ripgrep/shared-edit-traces.json)

## Switching from the workspace to one package

The first test of just the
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
