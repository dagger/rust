# How long does a Rust edit take?

On one developer machine, Cargo usually finished the ripgrep edits sooner.
Dagger came closest when testing the whole workspace. Editing the CLI and
running all ten packages’ tests took **7.34 s with Dagger and 7.91 s with
Cargo**. Building the same kind of edit took **2.57 s and 1.16 s**.

## Local edits on ripgrep

Both tools kept their local build results between edits. Each row is the
wait for one command. Builds finish in the engine before any binary is
downloaded. The largest gap was the first time we switched from testing
the workspace to testing only the application package.

<img src="benchmark.svg" alt="All 11 ripgrep edits. Testing the workspace took 7.34 seconds with Dagger and 7.91 with Cargo. Switching to the application package took 46.56 and 2.75 seconds.">

These are single observations on a shared eight-CPU Linux/amd64 machine
with module `b04461e`, Dagger beta.31 and Rust 1.100.1. Dagger includes
CLI startup. Cargo was timed inside the same Rust image.
[54 observations](../bench/results/2026-12-02/scoped-ripgrep/observations.json) · [Revisions and setup](../bench/results/2026-12-02/scoped-ripgrep/summary.json)

<details>
<summary>First runs and unchanged runs</summary>

Only the first build started with empty caches. Tests ran after the build.
Type-checking, Clippy and formatting followed tests. The second invocation
of each command used the same source.

| Command | First Dagger | First Cargo | Repeat Dagger | Repeat Cargo |
|---|---:|---:|---:|---:|
| Build | 39.30 s | 17.74 s | 1.12 s | 0.08 s |
| Workspace tests | 49.14 s | 22.52 s | 1.57 s | 7.52 s |
| Type-check | 11.76 s | 5.64 s | 0.67 s | 0.05 s |
| Clippy | 4.32 s | 1.66 s | 0.72 s | 0.09 s |
| Format check | 1.47 s | 0.50 s | 0.66 s | 0.44 s |

</details>

### How soon can I fix a failing test?

We broke the path matcher in ripgrep, ran the tests for its package
(`globset`), fixed it and ran the same tests again. The chart gives the
median wait across three rounds for each tool.

<img src="globset-feedback.svg" alt="Detecting the failure took 3.94 seconds with Dagger and 1.96 with Cargo. Checking the fix took 2.92 and 1.38 seconds.">

[Try the edit yourself](ripgrep.md#break-a-matcher-and-catch-it-with-an-existing-test) · [First round](../bench/results/2026-12-02/selected-plan/observations.json) · [Two more rounds](../bench/results/2026-12-02/scoped-repeat/observations.json)

## What changes on a CI runner?

We started with a tested commit and changed one file. Dagger kept the
engine cache. For Cargo we restored third-party dependencies, cleared
workspace outputs with `cargo clean -p`, and disabled incremental compilation.
Both tools then ran the whole workspace test suite on one machine. Each
round started with a fresh engine and Cargo container at the pinned
ripgrep commit. Each pair below is Dagger / Cargo in seconds.

| Pull request edit | Round 1 | Round 2 | Round 3 | Median |
|---|---:|---:|---:|---:|
| Change the CLI | 6.39 / 14.05 | 4.38 / 9.77 | 4.37 / 9.37 | 4.38 / 9.77 |
| Change the shared matcher library | 28.81 / 9.53 | 6.53 / 9.37 | 6.49 / 9.19 | 6.53 / 9.37 |

The first round’s shared-library edit took about three times as long with
Dagger. Two subsequent rounds finished sooner than Cargo. Three separate
traces confirm that Dagger reused the tests for the three independent
packages. The cause of the long wait in round one is still open.
[12 timings](../bench/results/2026-12-02/ci-ripgrep/observations.json) · [Revisions and setup](../bench/results/2026-12-02/ci-ripgrep/summary.json) · [What the package timers include](benchmark-notes.md#why-can-a-cached-test-show-a-long-wait)

In the earlier full benchmark, after the driver had committed its previous
edits, the CLI edit took 7.45 / 18.97 s and the shared-library edit took
40.24 / 18.81 s. [Original observations](../bench/results/2026-12-02/scoped-ripgrep/observations.json)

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
