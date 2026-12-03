# How long does a Rust edit take?

Every number in the local chart comes from changing a ripgrep checkout.
The installed Rust module stays fixed. We timed the same edit using Dagger
and Cargo. The next table follows two upstream commits instead of edits
made by the benchmark driver.

## Local edits on ripgrep

Each row is the median of three runs on one shared Linux/amd64 machine
with eight logical CPUs. The toolchain was Rust 1.100.1, the module was
`0f2560b` and the Dagger CLI and engine were beta.31. Each round started
fresh, then both tools kept their build results between edits. Dagger’s
time includes the CLI. Cargo was timed inside the same Rust image.

<img src="benchmark.svg" alt="Median time for eleven local ripgrep actions. Workspace tests after a CLI edit took 4.53 seconds with Dagger and 4.78 with Cargo.">

The driver edits `crates/core/main.rs`, edits the shared `grep-matcher`
library, changes the README and commits the changes. It also adds a test
with a failing assertion and repairs it. Builds finish inside the engine.
[All 162 observations](../bench/results/2026-12-02/ripgrep-dev-loop/observations.json) · [Revisions, versions and medians](../bench/results/2026-12-02/ripgrep-dev-loop/summary.json) · [Why switching packages takes longer](benchmark-notes.md#switching-from-the-workspace-to-one-package)

<details>
<summary>First runs and unchanged runs</summary>

Only the first build started with empty caches. Tests ran after the build.
Type-checking, Clippy and formatting followed tests. The second invocation
of each command used the same source.

| Command | First Dagger | First Cargo | Repeat Dagger | Repeat Cargo |
|---|---:|---:|---:|---:|
| Build | 12.54 s | 8.29 s | 0.57 s | 0.04 s |
| Workspace tests | 18.31 s | 11.83 s | 1.07 s | 4.26 s |
| Type-check | 6.43 s | 4.29 s | 0.67 s | 0.04 s |
| Clippy | 4.12 s | 1.38 s | 0.67 s | 0.08 s |
| Format check | 1.57 s | 0.38 s | 0.57 s | 0.37 s |

</details>

## Two real ripgrep commits

Starting at `2d4fa85`, we applied two consecutive upstream diffs as
working-tree edits. Dagger and Cargo received the same bytes, ran all five
commands, then advanced to the next commit. Each cell is **Dagger / Cargo
in seconds**. This was one replay with verbose Dagger tracing on one engine.
The first command after each edit was the build. Later commands could
reuse work already done.

| Change in ripgrep | Build | Workspace tests | Type-check | Clippy | Format |
|---|---:|---:|---:|---:|---:|
| Reject impossible literal lengths in `globset` | 3.52 / 2.05 | 7.69 / 5.83 | 1.92 / 0.70 | 2.27 / 0.84 | 0.87 / 0.37 |
| Use byte keys for parent lookups in `ignore` | 6.23 / 1.31 | 41.00 / 5.20 | 2.52 / 0.34 | 2.97 / 0.50 | 0.87 / 0.37 |

The `globset` change ran tests or doctests in 5 of ten packages.
The `ignore` change ran them in 5. Both whole-workspace test commands passed.
In the 41 s run, Dagger spent about 37 s compiling targets from the new
base commit and the edited tree. Several compiler steps each reported
about five seconds waiting on I/O. Those waits overlapped. The tests and
doctests ran in 1.41 s. [Compiler timings and I/O measurements](../bench/results/2026-12-02/ripgrep-upstream/diagnostics.json)

[First upstream diff](https://github.com/BurntSushi/ripgrep/commit/1752fb78f1735e517f731944707a79eb064e8669) · [Second upstream diff](https://github.com/BurntSushi/ripgrep/commit/6892bc2b7efe5909cbbeec8f757ed2c4c76b1d30) · [All timings and exit codes](../bench/results/2026-12-02/ripgrep-upstream/observations.json) · [Test steps by package](../bench/results/2026-12-02/ripgrep-upstream/test-steps.json)

### How soon can I fix a failing test?

In an earlier run on module `b04461e`, we broke the path matcher in ripgrep, ran the tests for its package
(`globset`), fixed it and ran the same tests again. The chart gives the
median wait across three rounds for each tool.

<img src="globset-feedback.svg" alt="Detecting the failure took 3.94 seconds with Dagger and 1.96 with Cargo. Checking the fix took 2.92 and 1.38 seconds.">

[Try the edit yourself](ripgrep.md#break-a-matcher-and-catch-it-with-an-existing-test) · [First round](../bench/results/2026-12-02/selected-plan/observations.json) · [Two more rounds](../bench/results/2026-12-02/scoped-repeat/observations.json)

## What changes on a CI runner?

We committed the preceding edits and tested that base before measuring two
more changes to ripgrep. Dagger kept its engine cache. For Cargo the driver
retained third-party dependencies, cleared workspace outputs and disabled
incremental compilation. Both tools ran every package’s tests. Each pair
is **Dagger / Cargo in seconds**.

| Pull request edit | Round 1 | Round 2 | Round 3 | Median |
|---|---:|---:|---:|---:|
| Change the CLI | 4.58 / 9.38 | 4.47 / 9.58 | 4.42 / 9.61 | 4.47 / 9.58 |
| Change the shared matcher library | 9.24 / 9.35 | 6.48 / 9.21 | 6.44 / 9.49 | 6.48 / 9.35 |

An earlier isolated CI run on the previous module took 28.81 s with Dagger
and 9.53 s with Cargo for the shared-library edit. Its check totals
show where the waiting occurred. Seven instrumented replays did not
reproduce that delay. [Earlier CI rounds](../bench/results/2026-12-02/ci-ripgrep/observations.json) · [What the traces show](benchmark-notes.md#why-can-a-cached-test-show-a-long-wait)

## Earlier five-project comparison

Ripgrep, fd, bat, serde and Tokio ran on **one developer machine**. Each
edit used a warm local Dagger engine or Cargo target directory. The chart
also shows the first build from empty caches. These are medians of three
rounds on the December 1 module. Tokio’s tests were omitted because one
requires a non-root user.

<img src="benchmark-history.svg" alt="Historical build and test times for five Rust projects on one machine. Each cell gives Dagger’s time above Cargo’s.">

[339 observations](../bench/results/observations.json) · [Project revisions and medians](../bench/results/summary.json)

## Cargo, Dagger, Bazel and Buck2 on the same edit

All four tools ran the same four tests from a standalone Codex library
with warm local caches. We timed the failing edit and the repair across
four rounds. On Rust 1.99.1 this module ran Cargo in a single step.

<img src="four-tool-feedback.svg" alt="Failure and repair took 0.22 and 0.17 seconds with Cargo, 0.37 and 0.42 with Buck2, 0.54 and 0.52 with Bazel, and 1.32 and 1.39 with Dagger.">

[32 observations](../bench/results/2026-12-02/elapsed/observations.json) · [Build rules, commands and edits](../bench/results/2026-12-02/elapsed/workload.json)

## Reproduce a workload

With Docker running and the beta.31 CLI installed, choose a new output
directory for each run.

```sh
python3 bench/benchmark.py --cli "$(command -v dagger)" --checkouts /tmp/checkouts --output /tmp/rust-bench --only ripgrep --rounds 3
python3 bench/benchmark.py --cli "$(command -v dagger)" --checkouts /tmp/checkouts --output /tmp/rust-ci --only ripgrep --ci-tests --rounds 3
```

[Trace breakdowns and earlier experiments](benchmark-notes.md) · [Real commits on Codex](benchmark-notes.md#real-commits-in-a-larger-workspace) · [More benchmark commands](development.md#development)
