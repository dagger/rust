Bring your Rust workspace’s everyday checks into Dagger. Cargo builds and
type-checks your code, Clippy lints it, rustfmt checks formatting, and
Cargo runs your tests. Use `dagger check -l --all --rust` to see what’s
available in your checkout. Use `dagger check --rust` to run it all.

On supported workspaces, Dagger saves the output of each crate and the
result of each test program. After you edit a file, you can ask for the
whole suite again. A teammate, a coding agent or CI can reuse the same
results on a shared engine. In the ripgrep run below, adding one CLI test
ran **2 test programs**. Dagger reused **21 test and doctest results** from
the other nine packages. The last frame shows the counts from that run’s trace.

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

On module `b04461e`, warm local Cargo finished most edits sooner. On one developer machine, the
full ripgrep test suite took **7.34 s
with Dagger and 7.91 s with Cargo** after an edit to the CLI. Building that
kind of edit took **2.57 s and 1.16 s**. Both tools kept their local build
results. Our goal is to stay close to Cargo even for a single package.
The biggest gap in this run was switching from the workspace to just that
package after another edit. [What took longer](docs/benchmark-notes.md#switching-from-the-workspace-to-one-package)

<img src="docs/benchmark.svg" alt="Eleven local ripgrep timings covering builds, type-checks, Clippy, formatting, workspace tests, package selection and a failing test and its repair.">

In CI, what the runner can reuse makes a difference. We tested two ripgrep
changes against a previously tested commit. Dagger kept the engine cache.
Cargo restored third-party dependencies. These are median whole-workspace
test times from three rounds on one machine.

| Change in the pull request | Dagger | Cargo |
|---|---:|---:|
| Edit the CLI | 4.38 s | 9.77 s |
| Edit a library used by several crates | 6.53 s | 9.37 s |

The shared-library edit varied most. In the slowest round Dagger took
28.81 s and Cargo took 9.53 s. [All three rounds](docs/benchmarks.md#what-changes-on-a-ci-runner)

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
