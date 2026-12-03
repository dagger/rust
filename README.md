Say your pull request changes a CLI flag. The parser library still builds
from the same code, and its tests already passed. With Dagger’s build
cache, CI can reuse both the compiled library and those test results.

Run `dagger check --rust` from your checkout and in CI against a shared
Dagger engine. The module reads your existing Cargo workspace. On supported
projects, Dagger can compile independent crates in parallel and reuse each
crate’s output and each test program’s result when its inputs match.

<img src="docs/demo-check.gif?v=globset-test" alt="A developer runs the Rust checks on ripgrep, adds a path-matching test to globset, and runs the same checks again." width="900">

*One new test in ripgrep. Watch the live Dagger CLI run the same workspace checks before and after the edit, at real speed.* [Terminal recording (.cast)](docs/demo-check.cast)

## Try it in your project

From the directory with your workspace’s top-level `Cargo.toml`, initialize
Dagger if the project is new to it, then install the module and run the checks.

```sh
dagger init
dagger module install --name rust https://github.com/grouville/dagger-rust@fix/v1-beta-readiness
dagger check --rust
```

That builds the workspace, runs its tests and doctests, checks formatting
and runs Clippy. The engine supplies Rust and honors your project’s toolchain
file. Commit `dagger.toml` and `dagger.lock` so CI uses the same module revision.
If your project needs its first `Cargo.lock`, run `dagger generate --rust -y`.
These commands were tested with Dagger v1.0.0-beta.31 on Linux/amd64.

## From a local edit to a pull request

Suppose you maintain ripgrep and you’re changing which files it searches.
You’re working in `globset`, the package that matches paths against patterns.
While you edit, you can ask for just its tests.

```sh
dagger check --rust --rust-crate=globset
```

Before opening the PR, run `dagger check --rust` for the whole workspace.
A change to `globset` also matters to `ignore`, which uses it, and to the
`rg` binary. Another crate, `grep-regex`, handles search expressions.
It has no dependency on `globset`, so Dagger can reuse its compiled code and
passing tests.

<img src="docs/cache.svg" alt="Ripgrep’s crate graph. Editing globset reaches ignore and the rg binary. Crates on independent branches stay cached.">

To see what CI can reuse, we ran `dagger check --rust` in two fresh
checkouts of the same ripgrep commit on one engine. All 15 checks passed.
The second checkout reused all ten packages’ test results.

To share that cache with CI, point both clients at the same engine. For
example, teams using Dagger Cloud Engines can run this from a checkout and in CI.

```sh
dagger check --rust --engine=cloud
```

That same crate graph makes distributed compilation possible. For example,
one worker could build `globset` while another builds `grep-regex`. The final
binary needs both outputs before it can link. The diagram shows how work
could be split across three engines. The benchmarks below used one.
[Engine options](https://docs.dagger.io/reference/cli/#dagger-engine) · [Follow the ripgrep demo](docs/ripgrep.md)

<img src="docs/distributed.svg" alt="An example of independent crates compiling on three workers and sharing their outputs before the final rg binary links.">

## How long do you wait after an edit?

On a single developer machine, the full ripgrep test suite took **7.34 s
with Dagger and 7.91 s with Cargo** after an edit to the CLI. Building that
kind of edit took **2.57 s and 1.16 s**. Both tools kept their local build
results. Here’s the whole run, including the slow first switch to one package.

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

[Commands, settings and supported projects](docs/reference.md) · [How Cargo becomes a Dagger graph](docs/architecture.md) · [Development and roadmap](docs/development.md) · [Apache-2.0 license](LICENSE)
