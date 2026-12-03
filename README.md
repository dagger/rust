# Rust module for Dagger

Run `dagger check --rust` to build and test your Cargo workspace, run Clippy
and check formatting.
You can run the same command on your laptop and in CI. Cargo chooses what to
compile. On supported workspaces, Dagger caches each crate’s build and each
test program’s result, so a change to one package can leave another package’s
passing tests cached.

<img src="docs/demo-check.gif" alt="Terminal recording of the Rust checks in a ripgrep checkout before and after editing globset." width="900">

*Watch the commands on ripgrep. This recording uses an earlier revision of
the module. The [benchmarks below](#local-feedback-after-an-edit) give the measured times.*

## Quick start

Start in a Dagger workspace with the top-level `Cargo.toml` at its root.
We tested the module with the **Dagger v1.0.0-beta.31** CLI and engine on
Linux/amd64. The engine supplies Rust.

```sh
dagger init
dagger module install --name rust https://github.com/grouville/dagger-rust@fix/v1-beta-readiness
dagger check --rust
```

The install follows the development branch. Commit `dagger.toml` and
`dagger.lock` to pin the revision. If the project needs its first
`Cargo.lock`, run `dagger generate --rust -y` and commit that file too.

## Commands

| What you want to do | Command |
|---|---|
| List checks and package names | `dagger check -l --all --rust` |
| Run Clippy | `dagger check --rust --check=clippy` |
| Run the workspace tests | `dagger check --rust --check=test` |
| Test just one package | `dagger check --rust --rust-crate=globset` |
| Build incrementally | `dagger api call rust dev-artifacts sync` |
| Copy the compiled binaries and libraries to your machine | `dagger api call rust artifacts export --path ./target/dagger` |

Use `--check=fmt`, `--check=check` or `--check=build` to run formatting,
type-checking or compilation on its own. The build ending in `sync` leaves
the files inside the engine. An export also includes the time to download
them. [All commands and settings](docs/reference.md)

## What happens when I edit a crate?

Take ripgrep. Its `ignore` crate uses `globset` to match paths. Change the
matcher and a workspace build has to revisit `globset`, `ignore` and the
crates that depend on them. The `grep-regex` crate sits on another branch of
the graph and can keep its compiled output. Follow the orange boxes in the diagram.

<img src="docs/cache.svg" alt="Ripgrep’s crate graph. Editing globset reaches its dependents and the rg binary. Independent crates stay cached.">

When you only want `globset`’s tests, select that package. Dagger asks Cargo
to plan it with `--package globset`. If you select several packages, Dagger
prepares their test binaries together. A library they all use can compile
once, and you still get a test result for each package. The official Go
module uses the same idea. [Go test preparation](https://github.com/dagger/go/blob/c33e468d0d3d5d6eef02688951a6f8f8d3e88767/go.dang#L1537)

## Local feedback after an edit

How long until you see the failure? We changed ripgrep’s matcher so that
`**` stopped matching an empty path. Its existing `glob::tests::matchrec6`
test caught the bug. We timed the command, fixed the matcher, and timed
the command again. [Try the same edit](docs/ripgrep.md#break-a-matcher-and-catch-it-with-an-existing-test)

<img src="docs/globset-feedback.svg" alt="Across three rounds, the failing test took 5.18 s with the old workspace plan, 3.94 s with the package plan, and 1.96 s with Cargo. After the fix the times were 4.24, 2.92 and 1.38 s.">

Both Dagger versions ran just `globset`’s tests. The older version first
asked Cargo to plan tests for the whole workspace. Planning only the
selected package cut the median wait on both edits. Local Cargo still
finished sooner.

### Why did switching to one package take 46 seconds?

That row comes from a different run. We tested the whole workspace, edited
the CLI again, then asked for just the `ripgrep` application package for the
first time. That package builds the final binary and depends on much of the
workspace. Dagger now needs a plan for a different set of packages. Cargo
can keep using the same local `target/` directory.

<img src="docs/benchmark.svg" alt="Ripgrep edit timings. The first switch from workspace tests to the application package took 46.56 s with Dagger and 2.75 s with Cargo.">

Of those 46.56 seconds, **45.8 s were inside the package check**. The trace
didn’t tell us how much was planning, compiling, linking or running tests.
On the next two edits to that package, Dagger reported a failure in 4.33 s
and verified the fix in 7.39 s. Timing each part of that first switch is
the next step. [Run details and raw timings](docs/benchmarks.md#local-edits-on-ripgrep)

### How does Dagger compare with Bazel and Buck2?

We took one small library and its four tests from Codex. All four tools
ran the same Rust source with warm local caches. Each had to report the
same broken assertion, then pass after the fix.

<img src="docs/four-tool-feedback.svg" alt="Median failure and repair times in seconds. Cargo 0.22 and 0.17, Buck2 0.37 and 0.42, Bazel 0.54 and 0.52, Dagger 1.32 and 1.39.">

This benchmark used module revision `6197c34`. Cargo 1.99.1 wrote compiler
outputs to a shared directory, so Dagger ran an ordinary Cargo command
inside the engine. In one failing run, Cargo took 0.3 s inside Dagger and
the CLI took 1.17 s end to end. Even for four small tests, there’s time to
save outside the compiler. [Build rules, versions and results](docs/benchmarks.md#cargo-dagger-bazel-and-buck2-on-the-same-edit)

<details>
<summary>Earlier results on ripgrep, fd, bat, serde and Tokio</summary>

Three rounds per project, measured on the December 1 implementation.
[Workloads and coverage](docs/benchmarks.md#earlier-five-project-comparison)

<img src="docs/benchmark-history.svg" alt="Historical five-project comparison of Dagger and Cargo builds and tests.">

</details>

## How it works

Cargo already knows your packages, features, build scripts and tests.
The module reads `cargo metadata`, records the commands Cargo sends to
`rustc` and `rustdoc`, and reads Cargo’s JSON messages to find the test
executables. The compiled files connect the steps in Dagger’s graph.

For example, suppose a CLI calls a function in a parser library. The CLI’s
tests and the parser’s integration test both need that library. Build it
once and both test programs can use the same file.

<img src="docs/plan.svg" alt="The parser library feeds the CLI tests and the parser integration test. After editing only the CLI, Dagger can reuse the parser test result.">

On a CI run, an engine that has already tested the base commit can reuse
those results. For an incremental development build, a changed crate can
start with the compiler state saved from `HEAD`. The module uses Dagger’s
cache without a mutable Cargo cache volume. [How the graph and cache work](docs/architecture.md) · [Supported projects and limits](docs/reference.md#limits)

### What could make edits faster?

One opportunity is to skip unrelated package checks before they start.
Dagger PR 15325 proposes `dagger check --uncommitted` for that purpose.
Our package checks still receive the whole workspace. Giving each check
just the files it needs would let the engine make a more precise choice.
The benchmarks above used the beta.31 CLI. [Check selection proposal](https://github.com/dagger/dagger/pull/15325)

Another is to run independent test programs on separate workers. That
could help a workspace with many packages. A test that needs a changed
binary still has to wait for that binary to link. The published runs used
one engine. [Development and performance roadmap](docs/development.md#roadmap) · [Apache-2.0 license](LICENSE)
