Build, type-check and test your Rust workspace with Dagger. Clippy and
rustfmt are included.

```sh
dagger check -l --all --rust   # List your project’s checks
dagger check --rust            # Run them
```

On supported workspaces, Dagger caches each crate’s build and each test
program’s result. Your laptop and CI can share those results on one engine.

In ripgrep, adding one CLI test reran **2 test programs**. The other nine
packages reused **21 test and doctest results**.

<img src="docs/demo-check.gif?v=ripgrep-test-cache" alt="The Dagger CLI lists ripgrep’s checks. After an edit to its CLI tests, two test programs run and 21 test or doctest steps come from cache." width="900">

## Try it in your project

From the directory with your workspace’s top-level `Cargo.toml`, initialize
Dagger if the project is new to it, then install the module and run the checks.

```sh
dagger init
dagger module install --name rust https://github.com/grouville/dagger-rust@fix/v1-beta-readiness
dagger check --rust
```

- **Use your project’s Rust version.** The engine supplies Rust and reads your toolchain file if you have one.
- **Pin the module for CI.** Commit `dagger.toml` and `dagger.lock`. If you also need a first `Cargo.lock`, run `dagger generate --rust -y` and commit it.

Tested with Dagger v1.0.0-beta.31 on Linux/amd64.

## What happens after an edit?

While working on one Rust package, you can run just its tests. For
example, ripgrep’s `globset` package tests patterns like `*.rs`.

```sh
dagger check --rust --rust-crate=globset
```

When you’re ready to check the rest of the project, run `dagger check --rust`.
Dagger reruns the tests that use the code you changed. Packages with the
same inputs can reuse their last passing results. Formatting still checks
the whole workspace.

<img src="docs/cache.svg" alt="Ripgrep’s crate graph. Editing globset reaches ignore and the rg binary. Crates on independent branches stay cached.">

## What can CI reuse?

We ran `dagger check --rust` in two fresh
checkouts of the same ripgrep commit on one engine. All 15 checks passed.
The second checkout reused all ten packages’ test results.

To share that cache with CI, point both clients at the same engine. For
example, teams using Dagger Cloud Engines can run this from a checkout and in CI.

```sh
dagger check --rust --engine=cloud
```

The same graph exposes work that could run on separate workers. A worker
building the file matcher can run alongside one building the text matcher.
We measured one engine. The diagram illustrates a possible three-worker build.
[Engine options](https://docs.dagger.io/reference/cli/#dagger-engine) · [Try the ripgrep walkthrough](docs/ripgrep.md)

<img src="docs/distributed.svg" alt="Three workers build independent crates in parallel. The final link waits for its inputs.">

## How long do you wait after an edit?

We edited ripgrep with the module held fixed. After a CLI edit, the whole
workspace’s tests took **4.53 s with Dagger and 4.78 s with Cargo**.
Building after a CLI edit took **1.37 s and 0.50 s**. These are
medians of three runs with warm local caches on one machine. One Dagger
test run took **15.51 s**. Compiling the same three targets took 11.1 s
that time and about 1.1 s in each of the other two runs.
[Timings for all three runs](docs/benchmark-notes.md#why-did-one-workspace-test-run-take-1551-seconds)

<img src="docs/benchmark.svg" alt="Eleven local ripgrep timings covering builds, type-checks, Clippy, formatting, workspace tests, package selection and a failing test and its repair.">

The largest local gap was testing just the application for the first time
after testing the workspace and editing the CLI again. That took 16.52 s
with Dagger and 1.51 s with Cargo. Sharing more of the compilation
between those two commands is our next performance target.
[Where the time went](docs/benchmark-notes.md#switching-from-the-workspace-to-one-package)

We also replayed two upstream commits that changed how ripgrep matches
file names and reads ignore rules. [Build, test, Clippy, type-check and formatting times](docs/benchmarks.md#two-real-ripgrep-commits)

The earlier five-project benchmark shows how the edit loop varies across
Rust projects on one developer machine. [Workloads, current timings and raw data](docs/benchmarks.md)

<img src="docs/benchmark-history.svg" alt="Historical build and test timings on one machine for ripgrep, fd, bat, serde and Tokio.">

<details>
<summary>How do Cargo, Dagger, Bazel and Buck2 compare on a small edit?</summary>

All four tools tested the same standalone library from Codex, with four tests
and warm local caches. On this toolchain the module ran Cargo in one step.
[Commands, tool versions and raw measurements](docs/benchmarks.md#cargo-dagger-bazel-and-buck2-on-the-same-edit)

<img src="docs/four-tool-feedback.svg" alt="Median time to report a failure and verify the fix. Cargo took 0.22 and 0.17 seconds, Buck2 0.37 and 0.42, Bazel 0.54 and 0.52, and Dagger 1.32 and 1.39.">

</details>

## Commands to keep handy

| What you want | Command |
|---|---|
| See which checks and packages are available | `dagger check -l --all --rust` |
| Check formatting | `dagger check --rust --check=fmt` |
| Type-check or lint | `dagger check --rust --check=check` or `dagger check --rust --check=clippy` |
| Run every package’s tests | `dagger check --rust --check=test` |
| Build the workspace | `dagger check --rust --check=build` |
| Build incrementally for development | `dagger api call rust dev-artifacts sync` |
| Export binaries and libraries | `dagger api call rust artifacts export --path ./target/dagger` |

Some projects need ordinary Cargo, including workspaces with custom target runners.
Affected-check selection is a proposed Dagger feature. Today you can select a
package yourself, or run the full suite and reuse cached results.

[Commands, settings and supported projects](docs/reference.md) · [How Cargo becomes a Dagger graph](docs/architecture.md) · [Development and roadmap](docs/development.md) · [Apache-2.0 license](LICENSE)
