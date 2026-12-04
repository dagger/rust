# How long does a Rust edit take?

We edit the Rust project, keep its build results and time the next command.
Dagger’s time includes the CLI, the engine and reporting the result. Cargo
runs inside the same Rust image. Its time includes the Cargo process and
excludes starting the Docker client. Builds stop with the artifact in the
engine. Exporting adds the time to copy it to your machine.

## After editing a crate

We added a private function to the application or top-level library in
each project. Each cell shows **Dagger / incremental Cargo**, in seconds.
This is one round on a shared eight-CPU Linux machine with Rust 1.100.1,
Dagger v1.0.0-beta.31 and module commit `05c4f7b`. Each project had its
own engine and Cargo target directory.

| Next command | ripgrep | fd | Serde |
|---|---:|---:|---:|
| Build | 5.74 / 0.56 | 2.01 / 0.45 | 1.87 / 0.16 |
| Test the workspace | 10.72 / 4.77 | 4.95 / 1.27 | 22.05 / 4.79 |
| Type-check | 4.31 / 0.23 | 1.49 / 0.22 | 1.68 / 0.17 |
| Run Clippy | 4.10 / 0.33 | 1.48 / 0.30 | 1.67 / 0.21 |
| Check formatting | 1.06 / 0.39 | 0.65 / 0.10 | 0.86 / 0.27 |

On this revision, `artifacts` and `dev-artifacts` build the same graph.
The original driver called both after the code edit. The table uses the
first call. For fd that was 2.01 s. The 0.79 s second call already had the
edited binary. The driver now measures one build per edit.
[159 observations](../bench/results/2026-12-03/cache-actions/clean-baseline/edit-loop/observations.json) · [Project revisions, toolchains and module hashes](../bench/results/2026-12-03/cache-actions/clean-baseline/edit-loop/summary.json)

![Full ripgrep edit loop and first invocations on all three projects](benchmark.svg)

## Why does fd spend a minute starting its tests?

Both tools had already built fd. Cargo reused that build and took 5.53 s
to prepare two test programs. Its 170 unit tests and 126 integration tests
finished in 0.02 s and 0.74 s. With Dagger the two programs also finished
in under a second. Most of the extra wait came before the first test.

| First invocation in the session | Dagger, whole command | Cargo, whole command | Dagger’s main planning pass |
|---|---:|---:|---:|
| Build | 65.43 s | 52.87 s | 47.30 s |
| Test | 61.45 s | 6.31 s | 48.29 s |
| Type-check | 58.15 s | 3.65 s | 48.01 s |
| Clippy | 70.34 s | 2.43 s | 49.27 s |

A second run used the same files throughout, with one engine and one Cargo
target directory. Build, test, check and Clippy took **65.34, 60.85, 58.62
and 61.31 s** with Dagger. Cargo took **56.86, 6.25, 3.77 and 0.59 s**.
The gap persists when switching commands is the only change.
[Unedited sequence and engine spans](../bench/results/2026-12-03/cache-actions/clean-baseline/fd-sequence/)

The plans do real work. fd uses jemalloc, a C library compiled by a
dependency’s Cargo build script. We ran the planner again on the pinned
checkout with Cargo’s own `--timings` report. It built jemalloc for
45.62 s during build, 45.90 s during test, 44.93 s during check and
45.01 s during Clippy. All four produced the same two archive checksums.
With one warm target directory, Cargo built jemalloc once. During tests it
ran only the build scripts for `getrandom` and `rustix`. During check and
Clippy it ran zero build scripts. This replay identifies the work inside
the earlier spans. Its timings are a separate measurement.
[Executed build scripts, Cargo report hashes and archive checksums](../bench/results/2026-12-03/cache-actions/clean-baseline/fd-build-scripts.json)

The module already keeps individual Rust compiler results. A build
script’s generated files and linker instructions still belong to the
whole command’s plan. The next cache change needs to give that script
its own result. The four commands above should build jemalloc once. A
change to a watched C source, build flag or toolchain must still reach
the library and the code that links it. [Cargo build scripts](https://doc.rust-lang.org/cargo/reference/build-scripts.html)

## What accounts for the wait on other projects?

**ripgrep tests.** After the builds, the first workspace test command
took 24.72 s with Dagger and 11.72 s with Cargo. Dagger spent 5.67 s in
planning containers. Its 25 compiler steps spanned 14.95 s, then 23 test
and doctest steps spanned 2.49 s. Cargo reported its test targets ready
in 7.52 s.

**ripgrep type-check.** The first check took 27.01 s with Dagger and
4.22 s with Cargo. Planning used 4.87 s. Then 10.93 s passed before the
first compiler started. The engine logged 200 API requests and 90 content
digest events in that gap. The 37 compiler steps spanned a further 10.31 s.
The log locates the delay but gives no elapsed time for each digest.
[ripgrep engine timings](../bench/results/2026-12-03/cache-actions/clean-baseline/edit-loop/ripgrep-engine-diagnostics.json)

**Serde tests.** After an edit to the top crate, 28 compiler steps spanned
17.89 s of Dagger’s 22.05 s. Four test steps followed and spanned 1.56 s.
Cargo prepared its targets in 3.04 s and finished the suite in 4.79 s.
Counting which Rust actions ran and how long they waited matters even
after build-script reuse improves. [Engine spans and Cargo summaries](../bench/results/2026-12-03/cache-actions/clean-baseline/edit-loop/engine-phases.json)

## Time to see a failing assertion

All four tools ran the same 292 globset unit tests from ripgrep and the
same 96 tests from Serde’s `test_de` target. We broke an existing test,
waited for the assertion to appear, repaired the code and waited for
success. Each tool had a warm cache. These are medians of five rounds
with rotating tool order. Bazel and Buck2 used explicit rules for these
targets. Each tool used its own default compiler and linker settings.

| Tool | globset, failure / repair | Serde, failure / repair |
|---|---:|---:|
| Cargo | 0.40 / 0.42 s | 0.59 / 0.60 s |
| Buck2 | 1.30 / 1.30 s | 1.35 / 1.40 s |
| Bazel | 1.95 / 1.97 s | 1.94 / 1.92 s |
| Dagger | 2.37 / 2.29 s | 3.15 / 2.99 s |

![Time to the globset assertion and to a passing repair](four-tool-feedback.svg)

On Serde the Dagger repairs ranged from 2.69 to 8.23 s. The 8.23 s
repair compiled one test target in 1.61 s, then waited 4.95 s before
the test started. The engine removed 603 filesystem snapshots during
that interval. The 6.46 s repair overlapped 91 removals before the
package check started. On a failing run the test had already failed at
2.75 s, but the assertion appeared at 4.58 s. The engine spent 1.37 s
flushing telemetry during that interval. These are observed overlaps.
The logs cannot attribute every millisecond of the wait.
[globset samples](../bench/results/2026-12-03/cache-actions/clean-baseline/globset/) · [Serde samples and engine events](../bench/results/2026-12-03/cache-actions/clean-baseline/serde/)

## Earlier experiments

- **Switch from workspace tests to one package without an edit.** In five paired ripgrep runs, narrowing compiler inputs reduced the median switch from 15.82 to 13.11 s. Cargo took 0.94 s. The first test from an empty cache went from 26.48 to 35.43 s. Cargo can change features or compiler environment when the package selection changes. The traces compare commands and dependency files across the two selections. [Five pairs](../bench/results/2026-12-03/cache-actions/selection-repeat/) · [Compared commands and files](../bench/results/2026-12-03/selection-trace/cache-comparison.json)
- **Build from an incremental snapshot of HEAD.** The snapshot helped a warmed ripgrep edit in all three pairs, at 4.00 s versus 5.11 s at the median. Counting preparation, the edit and the subsequent commit, the median total was 10.63 s with the snapshot and 6.79 s with clean compiler actions. One clean edit took 13.77 s. The compiler itself ran for 1.60 s. The module now uses the same immutable build for both artifact commands. [Paired timings and engine traces](../bench/results/2026-12-03/cache-actions/seed-versus-clean/)
- **Real commits and CI.** Two upstream ripgrep commits exercised all five commands. A separate CI simulation kept Dagger’s tested base and restored Cargo’s third-party dependencies. Earlier runs on fd, bat, Serde and Tokio show how much the project matters. [Upstream commits](../bench/results/2026-12-02/ripgrep-upstream/) · [CI runs](../bench/results/2026-12-02/ci-ripgrep/) · [Five-project history on one machine](benchmark-history.svg)

## Reproduce

Use the beta.31 CLI with Docker running. Each output directory must be
new. The benchmark checks the expected pass or failure and keeps the
logs, module hashes, project revisions and lockfile hashes. The first
command holds the project files fixed and asks what carries over from
one Cargo command to the next. The second also measures edits.

```sh
python3 bench/benchmark.py --cli "$(command -v dagger)" --checkouts /tmp/checkouts --output /tmp/fd-sequence --only fd --rounds 1 --command-sequence build test check clippy
python3 bench/benchmark.py --cli "$(command -v dagger)" --checkouts /tmp/checkouts --output /tmp/rust-edits --only ripgrep fd serde --rounds 3
python3 bench/trace_compare.py /tmp/fd-sequence --project fd --single --scenario '2 test'
```

Compare a change with `--compare-module /path/to/baseline`. Run paired
rounds on an idle host, keep the full range, and check which actions ran.
Use `--cold-action test` for tests on empty build caches or `--history
ripgrep --actions build test check clippy fmt` for consecutive commits.
The four-tool runner verifies the list of tests before timing the edits.
[globset fixture](../bench/results/2026-12-03/globset-four-tool/fixture.json) · [Serde fixture](../bench/results/2026-12-03/serde-four-tool/fixture.json)

To regenerate the charts for these results, run from the module root.

```sh
data=bench/results/2026-12-03/cache-actions
python3 bench/figure.py "$data/clean-baseline/edit-loop/summary.json" docs/benchmark.svg --project ripgrep --artifact-builds --first-commands --paired-switch "$data/selection-repeat/summary.json"
python3 bench/figures.py docs
```
