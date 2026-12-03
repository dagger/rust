# Rust module for Dagger

Check, lint, test and build a Cargo workspace with one command, on your laptop
and in CI. On supported workspaces Dagger saves each crate's build and test
results separately. Edit one crate and unrelated packages can reuse their
results.

```sh
dagger check --rust
```

<img alt="Terminal recording: dagger check --rust on ripgrep with nothing changed, then again after an edit to the globset crate: 15 checks pass in under six seconds" src="docs/demo-check.gif" width="900">

*A ripgrep development session using the earlier module. The recording shows the checks and their output.*

[Install the module](#quick-start) · [Available commands](#commands) · [How Cargo becomes a Dagger graph](#how-it-works) · [Read the benchmarks](docs/benchmarks.md) · [Try an edit on ripgrep](docs/ripgrep.md)

## Quick start

Tested with the **Dagger v1.0.0-beta.31 CLI and engine** on Linux/amd64.
The engine supplies the Rust toolchain.

Run these commands from the directory containing the workspace’s top-level `Cargo.toml`.

```sh
dagger init
dagger module install --name rust https://github.com/grouville/dagger-rust@fix/v1-beta-readiness
dagger check --rust
```

The install command follows the development branch on GitHub. To try changes
from a local checkout, use its absolute directory in place of the GitHub URL.
To pass `--locked` to Cargo, add this setting to `dagger.toml`.

```toml
[modules.rust.settings]
locked = true
```

If you have no `Cargo.lock` yet, run `dagger generate --rust -y` once and
commit the file it writes. Commit `dagger.toml` and `dagger.lock` too; the
lockfile pins the module revision.

## Without the module, and with it

<img alt="Three situations with plain Cargo: fast on a laptop with a warm target directory, slow in CI where the directory is restored as one archive, and not shareable between machines" src="docs/without.svg">

Cargo keeps compiled files in `target/`. Keeping that directory makes local
builds fast. A fresh CI runner has to rebuild or restore the files it needs.

<img alt="Animation: the contents of Cargo's target directory become separate keyed steps on the Dagger graph; after an edit to globset, only globset, ignore and rg run again" src="docs/story.svg">

The module takes that directory apart. Third-party crates, Cargo's build plan,
each workspace compiler invocation and each test executable become separate steps on Dagger's
graph. A step's result is stored under a key made of what the step read, so:

- **After an edit**, each affected package recompiles and its test targets
  run again. The workspace check can reuse test results from unrelated
  packages. Cargo's workspace test command runs those binaries again.
- **CI runs the same command.** An engine that has the previous build can
  reuse individual crate outputs and test results. The module uses Dagger's
  normal cache and requires no Cargo cache volumes.
- **Plain Cargo underneath.** The module records Cargo's compiler commands
  and replays them with the features, profiles and proc macros Cargo selected.
  See [Limits](#limits) for projects that need the full Cargo execution.

<img alt="Animation: crates that do not depend on each other are compiled at the same time by three engines, wave after wave, and each result is stored once for all of them" src="docs/distributed.svg">

The animation illustrates how independent steps could run on different engines
with a shared cache. The published measurements use one engine at a time.

## Is it faster?

The ripgrep edit benchmark measures how long you wait after changing a file.
In one run, building after a CLI edit took **3.62 s with Dagger and 1.40 s
with incremental Cargo**. Type-checking that edit took **3.28 s and 0.46 s**.
Dagger also took longer for Clippy, formatting and testing the edited package.
Both tools kept their local build results between edits.

<img alt="Local ripgrep edit timings from December 2. The chart compares the complete Dagger command with warm Cargo for builds, checks, tests and repairs." src="docs/benchmark.svg">

The guide covers cold starts, the time spent planning and running tests, and
a separate CI workload where the runner restores third-party dependencies
for Cargo. It also includes earlier measurements on four other projects.
[Benchmarks and methods](docs/benchmarks.md) · [Five-project historical chart](docs/benchmark-history.svg)

### What could make edits faster?

- **Prepare less work for a selected test.** Today a request for one package
  still asks Cargo for a workspace-wide build plan. On two ripgrep edits,
  planning took 2.6–5.8 s. Moving package selection into that step is the
  first experiment. A shared-crate edit must still reach every selected
  dependent, and the same broken assertion must still appear.
- **Skip unrelated checks before starting them.** Erik’s proposed
  `dagger check --uncommitted` compares each check’s inputs before and after
  an edit. Our Rust checks receive the workspace today. Giving a package
  check its actual sources, dependencies and test data could let the engine
  skip it for an unrelated edit. The ordinary commands in the chart use
  beta.31. [Dagger PR 15325](https://github.com/dagger/dagger/pull/15325)
- **Use more workers where work can overlap.** Independent test programs
  from several packages can run at the same time. Building a changed library,
  linking its dependent and running that dependent’s test still happen in
  order. Moving those steps between machines can also cost time. The chart
  measures one engine. A useful follow-up is the same edit on one and two
  workers with the same total CPU and the same cache state.

## Commands

Run these from the Cargo workspace root:

| Command | What it does |
|---|---|
| `dagger check --rust` | Run every check below. |
| `dagger check -l --all --rust` | List the Rust checks and package names without running them. |
| `dagger check --rust --check=check` | `cargo check --workspace` |
| `dagger check --rust --check=fmt` | `cargo fmt --all -- --check`: report formatting changes without applying them. |
| `dagger check --rust --check=clippy` | `cargo clippy --workspace` under your project's lint policy. |
| `dagger check --rust --check=test` | `cargo test --workspace`: unit tests, integration tests, and doctests, one check per package. |
| `dagger check --rust --rust-crate=NAME` | One package's tests (`cargo test --package NAME`). `dagger check -l --all --rust` lists the packages. |
| `dagger check --rust --check=build` | `cargo build --workspace`; nothing is written to the project. |
| `dagger generate --rust -y` | Create or update `Cargo.lock`, the only file the module writes. |
| `dagger api call rust artifacts export --path ./target/dagger` | Build and export the final binaries and libraries. |
| `dagger api call rust dev-artifacts export --path ./target/dagger` | The same for development: crates changed since `HEAD` are compiled incrementally. |

Checks fail when Cargo's commands fail, with the compiler's own messages.
`dagger check --rust` also verifies that `Cargo.lock` is current.

### One package's tests

<img alt="Terminal recording: listing the per-package test checks of ripgrep, then running the globset package's tests alone after an edit, in 1.3 seconds" src="docs/demo-package.gif" width="900">

Every package has its own test check. Repeat `--rust-crate` to select several. If you select three packages, Dagger
prepares their test binaries together. A library they all use compiles once.
If preparation fails, each package retries with just its own dependencies.
You can see which packages passed alongside the compiler error.

Each test executable runs in its own cached step. The Rust test harness runs
the functions inside that executable, and rustdoc runs the crate's doctests.
Selecting just `globset` builds and runs the targets its tests need. This
follows the Go module's approach to preparing the selected packages.
[Go test preparation](https://github.com/dagger/go/blob/c33e468d0d3d5d6eef02688951a6f8f8d3e88767/go.dang#L1537).

### What each command caches

| Command | Cached per | After an edit to one crate | What would make it better |
|---|---|---|---|
| `check` | crate | That crate and its dependents are checked again, incrementally. | Starting dependents from a crate's metadata, as Cargo does. |
| `clippy` | crate; third-party crates are shared with `check` | The same crates are linted again. | The same. |
| `build` | crate; third-party crates are shared with `test` | The same crates are compiled again. | The same. |
| `test` | crate to compile, test target to run | Dagger reuses unaffected runs and reports results by package. | Running one test by name. |
| `fmt` | the whole source | Runs rustfmt across the workspace after a source edit. | One step per package. |
| `Cargo.lock` check | manifests | Cached: it reads manifests only. | Nothing. |
| `artifacts` | crate, always from scratch | The same crates are compiled again, without incremental state. | Metadata, as above. |

Use `dagger check --rust --rust-crate=NAME` to rerun a failing package. A
failed compile reports the compiler's diagnostic and source location. A
failed test reports the assertion from the test binary. Successful checks
show their status and duration by default.

**Warnings.** Compiler and Clippy warnings in successful checks are hidden
in the default view.
Set `denyWarnings = true` to make it fail: every warning in your own code is
then printed, including those of crates that were not compiled again, because
each crate's diagnostics are kept with its cached result. Turning the setting
on or off recompiles nothing. Without it, warnings follow your project's own
lint policy and are visible only with `--progress=plain -vvv`.

`artifacts` compiles every crate without incremental state, so identical
sources give identical files; use it for anything you publish. `dev-artifacts`
is faster after an edit, and its output differs from a clean build in the way
any incremental build's does. Replace `export --path …` with `sync` to build
without downloading.

## How it works

### From a Cargo workspace to the Dagger graph

Cargo decides what to build using the project’s manifests, lockfile, target
and features. The module asks Cargo for its package list, then records the
commands Cargo gives `rustc` and `rustdoc`. For supported layouts it turns
each workspace compiler invocation into a Dagger step.

Suppose a workspace contains a command-line program named `cli` and a library
named `parser`. In this example, `parser/src/lib.rs` defines `parse()` and
the CLI uses it. Select both packages with one command.

```sh
dagger check --rust --rust-crate=cli --rust-crate=parser
```

<img alt="The compiled parser library feeds two test programs. One is built from the CLI source and the other from parser/tests/parse.rs. After a CLI edit, Dagger rebuilds and runs the CLI test program and reuses the parser test result." src="docs/plan.svg">

Read the graph from left to right. **Build** turns source into a file.
**Run** is when the assertions execute.

- **The shared library** contains the compiled implementation of `parse()`.
  Both arrows out of it carry the same library file.
- **The upper test program** contains tests written in `cli/src/main.rs`.
  Cargo tells rustc where to find the parser library through `--extern`.
  Dagger supplies that file to the compile step and runs the resulting program.
- **The lower test program** comes from `parser/tests/parse.rs`. It calls
  the library’s public API as another program would. Cargo calls this an
  *integration test*. Editing only the CLI leaves both inputs to this
  program unchanged, so Dagger can reuse its passing result.

The names here are examples. Cargo discovers the actual packages and test
targets in your repository. A single package can have several test programs.
When the module cannot use Cargo’s output layout, it runs ordinary Cargo.
[Supported inputs and limits](#limits)

<details>
<summary>Which Cargo commands and files does the module read?</summary>

| What the module needs | What it reads | How Dagger uses it |
|---|---|---|
| Toolchain and dependencies | rustup reads the root `rust-toolchain.toml` or `rust-toolchain` inside the image. Cargo reads the manifests, lockfile and project `.cargo/` configuration. | The selected Cargo resolves the workspace. The module installs the rustfmt or Clippy component for the corresponding action. |
| Package names | `cargo metadata --no-deps --format-version=1` | The returned package names become collection keys such as `--rust-crate=globset`. |
| A compiler invocation | Cargo calls the recorder through `RUSTC_WRAPPER`. For doctests, a separate `cargo test --doc` pass sets `RUSTDOC`. | The recorder saves the working directory, arguments and relevant environment, including `--extern` paths and build-script variables. The module replays each command on real source in its own step. |
| Tests and generated files | Cargo's JSON message stream identifies test executables (`compiler-artifact`) and build-script output directories (`build-script-executed`). | The planner connects recorded output directories to their consumers. An integration test gets its binary at Cargo's `CARGO_BIN_EXE_*` path. Doctests run through rustdoc. |
| Diagnostics | rustc and Clippy emit diagnostics with rendered text. Test binaries print their own assertion failures. | A failing check shows the diagnostic and its source location. Each compiled unit retains its diagnostics so the module can also enforce `denyWarnings` on a cached result. |

During planning, Cargo compiles third-party dependencies and runs build
scripts. The module reads each build script's path from Cargo metadata. It
supplies those files, their sibling modules for nested scripts, and the
workspace's non-Rust files. Placeholders stand in for ordinary Rust sources.
The actual workspace compiles use real package files and the environment
Cargo supplied, including values a build script set with `cargo:rustc-env`.

The recorder hooks and JSON messages are documented Cargo interfaces. The
on-disk layout used to connect compilation units is toolchain-specific. The
planner checks that each compiled unit has its own usable output directory
and falls back to a full Cargo command when it cannot construct the plan.
Rust's dependency files tell the module which source files compiled a build
script. Cargo's saved build-script output tells it which files the script
watches. If a required Rust file was missing from the planning view, or Cargo
watches the whole package by default, the module repeats planning with the
real source tree. A successful plan still gives each crate its own step.
[Cargo's tool interfaces](https://doc.rust-lang.org/cargo/reference/external-tools.html) · [Compiler hooks](https://doc.rust-lang.org/cargo/reference/environment-variables.html) · [Module limits](#limits).

To see this for yourself on ripgrep, the first command below lists Cargo's
packages and targets. The second shows Dagger's compile and test steps.

```sh
cargo metadata --no-deps --format-version=1
dagger check --rust --rust-crate=globset --progress=plain -vvv
```

</details>

### An edit rebuilds only what it reaches

<img alt="In the ripgrep example, editing globset reaches four dependent crates. Build scripts can require another planning pass." src="docs/cache.svg">

Each step is keyed by what it reads, and reads as little as possible:

| Step | Reads | Runs again when |
|---|---|---|
| Dependency layer | Manifests, `Cargo.lock`, the names of Rust files | Dependencies, features or profiles change, or a file is added or removed. |
| Plan layer | The above, non-Rust files, build scripts and their inputs | An input changes. A script that requires the whole tree can trigger planning on any edit. Identical plan output lets subsequent steps reuse their results. |
| One step per crate | Its package directory and its dependencies' outputs | That crate, or a crate it depends on, changes. |
| One step per test target | The binary or doctest command, its inputs and the package directory | The test or a dependency it reads changes. |

A crate step sees its own package and nothing else of the workspace. If the
crate reads a file outside its package (`include_str!("../../README.md")`, a
`#[path]` module, a symlink), the module adds the owning package to that
crate's inputs: from symlinks and a search of the sources before compiling,
and from rustc's own "couldn't read" error otherwise. See [Limits](#limits)
for reads Cargo or the test binary does not expose to the planner.

Changed crates are compiled incrementally without mutable state. rustc's
incremental data for each crate comes from compiling your `HEAD` commit, as an
ordinary immutable result. A crate you changed starts from a copy of it; the
next edit starts from the same copy. A crate unchanged since `HEAD` is
`HEAD`'s own build. This applies to `check`, `clippy`, `test`, `build` and
`dev-artifacts`; `artifacts` always compiles from scratch.

## The theory

Build systems differ mainly in how they decide that a step is up to date
(Mokhov, Mitchell and Peyton Jones, *Build Systems à la Carte*, 2018). The
choices this module makes are the ones that let a cache leave the machine.

- **Store results, not just a verdict.** Cargo keeps a fingerprint per unit in
  `target/` and compares file times against it. That record says "this is up
  to date here"; it is no use to another machine. Dagger, like Bazel and Nix,
  stores each step's output under a key made of the step's inputs (the paper's
  *constructive traces*). Whoever computes the same key gets the output
  without running anything.
- **A step sees only its inputs.** A key is only sound if it covers
  everything the step read. A crate's step is given its own package and its
  dependencies' outputs, nothing else. A read outside them fails by name
  instead of quietly using a file the key does not cover, and the module then
  adds that file's package to the inputs.
- **The graph is discovered, and the discovery is cached.** What the crates
  are, and what each needs, is not known until Cargo has planned the build.
  The plan is itself a step: its output decides which steps exist after it
  (*dynamic dependencies*, as in Shake).
- **Early cutoff.** Editing a README runs the plan again. If the plan it
  produces is byte-identical, every later step has the key it had before and
  nothing else runs. A step that reruns does not force its dependents to.
- **Incremental compilation as a pure function.** rustc's incremental state
  is normally a directory that every build mutates. Here the state left by
  compiling `HEAD` is an immutable input: a changed crate's result is a
  function of its source and that state, so it can be cached like any other.

What this buys is stated above: the same cache behaviour on a laptop and in
CI, and steps that any engine can run. What it costs is in the benchmarks:
planning is a pass of its own, and each step starts a container.

## What it handles

Each of these is exercised by the test suite, by a passing and, where it makes
sense, a failing case:

- workspaces and single-crate projects; build scripts, including ones split
  over a `build/` directory, and the environment they set with
  `cargo:rustc-env`;
- procedural macros; third-party, git and `[patch]`ed dependencies, including
  registry crates that depend back on a workspace crate;
- unit tests, integration tests that start the package's binaries, doctests,
  tests without the harness, examples;
- binaries, libraries, `cdylib` and `staticlib` outputs;
- features (named, all, none), profiles, an explicit `--target`;
- files read from outside a package, directly or through a symlink;
- shallow clones, projects without a commit yet, projects without a
  `Cargo.lock`.

Verified by hand on ripgrep, fd, bat, serde and tokio: every check passes
where plain Cargo's does. (One tokio test needs a non-root user and fails
under Cargo in the same container.)

## Limits

- **Build scripts and runtime inputs.** The module uses ordinary Cargo when
  it cannot plan the workspace even with the full source tree, or when the
  image lacks Python 3 for reading Cargo's build messages. Use
  `perCrate = false` for scripts whose explicit rerun directives omit Rust
  files they read, Cargo target runners, and tests that
  open fixtures outside their own package at runtime. This path starts a
  fresh Cargo build after an input change.
- **Cargo older than 1.91** has no per-crate output directories and gets the
  same single-command mode.
- **A project's ignored files are not part of the build.** The module builds
  what Git tracks plus uncommitted changes, without what `.gitignore` names
  (`Cargo.lock` excepted).
- **First builds are slower than Cargo's**, most of all where the workspace's
  own crates dominate: planning costs a pass, and a crate's dependents wait
  for its full compile where Cargo starts them as soon as its metadata is
  ready.
- **Linux/amd64 only**, with artifacts for Linux/GNU by default. Cross targets
  need an image that provides the target and its linker.

## Benchmarks

The [benchmark guide](docs/benchmarks.md) lists the workloads, commands,
timings, raw observations and gaps in coverage. All development build timings
finish with the artifacts inside the engine. Exporting a binary also measures
the transfer to your machine.

### What a change costs

Performance depends on the cache following your edits exactly: a step that
runs without need is a regression even when the result is right. This table is
a test (`tests/impact.py`), run by `dagger check` on every change to the
module. In this fixture the workspace root contains no package. For each kind of change the test reads the build's trace and requires that
these steps run again, and no others:

| You change | Dependency layer | Plan layer | Crates compiled |
|---|---|---|---|
| Nothing | cached | cached | none |
| Code in a crate nothing depends on | cached | cached | that crate |
| Code in a crate others depend on | cached | cached | it and its dependents |
| A comment | cached | cached | as for code in that crate |
| The top-level `README.md` | cached | runs, same output | none |
| A crate's `README.md` or build script | cached | runs, same output | that crate and its dependents |
| A manifest, or a new Rust file | runs | runs | all |
| `dagger.toml`, anything under `target/` | cached | cached | none |

It asserts the same for tests: with nothing changed none run; an edit to a
test file runs that package's tests only; an edit to a crate others depend on
runs its tests and its dependents'. And building twice in a row must run
nothing the second time.

A second test (`tests/soundness.py`) checks the outputs of cached builds
against the expected behavior after a sequence of edits and commits.

## Settings

Set these under `[modules.rust.settings]` in `dagger.toml`:

| Setting | Default | Meaning |
|---|---|---|
| `image` | Rust 1.100.1 bookworm/amd64, pinned by digest | Container toolchain. The module's pinned Debian package requires bookworm/amd64. |
| `locked` | `false` | Pass `--locked` to Cargo. |
| `perCrate` | `true` | Build each workspace crate in its own cached step. `false` runs one Cargo command per action. |
| `extraPackages` | `[]` | Extra Debian packages for build scripts, such as `cmake`, `pkg-config`, or `libssl-dev`. GCC and make are already installed. |
| `cargoProfile` | unset | Pass `--profile`; otherwise each action uses Cargo's usual profile. |
| `target` | unset | Pass `--target`; the image must provide that target and its linker. |
| `features` | `[]` | Cargo features to enable, as `package/feature` in a workspace. |
| `allFeatures` | `false` | Pass `--all-features`. |
| `noDefaultFeatures` | `false` | Pass `--no-default-features`. |
| `denyWarnings` | `false` | Fail check, clippy, build and tests on a compiler or Clippy warning in your own code. |

A root `rust-toolchain` or `rust-toolchain.toml` selects the project's
toolchain, and the module installs it when needed.

## Development

This repository tests itself with Dagger; there is no CI-specific YAML.

```sh
dagger check
```

That runs three checks, each against a pinned Dagger engine started as a
Dagger service:

- **`smoke`** ([`tests/smoke.py`](tests/smoke.py)) installs the module into a
  fresh Cargo workspace and drives it as a user would, including a broken
  package built alongside healthy packages.
- **`impact`** ([`tests/impact.py`](tests/impact.py)) checks
  [what each kind of change costs](#what-a-change-costs).
- **`soundness`** ([`tests/soundness.py`](tests/soundness.py)) looks for stale
  cache results. It applies a seeded random sequence of edits, commits and
  reversions to a generated workspace; after each one, the development and the
  regular build must print the number the script computes for itself, and the
  tests must pass on the right expectation and fail on a wrong one. With
  `--project DIR` it edits a real workspace instead and requires every
  artifact to match one plain Cargo command, byte for byte.

Only the module's own files are inputs to those checks, so documentation
edits are cache hits.

The benchmark and the figures are reproducible:

```sh
python3 bench/benchmark.py --cli "$(command -v dagger)" --checkouts /tmp/checkouts --output /tmp/bench
python3 bench/benchmark.py --cli "$(command -v dagger)" --checkouts /tmp/checkouts --output /tmp/test-preparation --only ripgrep --test-preparation
python3 bench/benchmark.py --cli "$(command -v dagger)" --checkouts /tmp/checkouts --output /tmp/globset-loop --globset-loop
python3 bench/figure.py bench/results/2026-12-02/ripgrep/summary.json docs/benchmark.svg
python3 docs/figures.py docs
```

[`docs/ripgrep.md`](docs/ripgrep.md) walks through the module on ripgrep.

## Roadmap

1. **Reduce planning time after an edit.** In two traced ripgrep package
   checks, Cargo’s planning pass alone took 2.6 s and 5.8 s. The first
   experiment is to reuse a plan when a build script runs again with real
   inputs and produces identical commands and generated files. An edit
   that changes a generated file must still reach its consumers.
2. **Let dependent compiles start sooner.** Cargo can start a dependent
   when rustc emits the upstream crate’s metadata. Today a Dagger step
   waits for the complete output, including code generation. Measure a
   prototype on a cold build and an edit to a widely used crate.
   [Cargo build timings](https://doc.rust-lang.org/cargo/reference/timings.html)
3. **Select affected checks earlier.** The current collection can select a
   package by name and reuse unaffected test runs. Dagger PR 15325 proposes
   comparing check inputs before execution. Our checks currently take the
   whole workspace. Moving each package’s sources, dependencies and fixtures
   onto its check object could make that comparison more precise. It would
   help skip unrelated checks while compilation of an affected crate would
   still take time. [Dagger PR 15325](https://github.com/dagger/dagger/pull/15325)
4. **Measure the developer’s wait on larger workspaces.** Replay consecutive
   upstream commits and report both tools’ time to the first failure and to
   a passing repair. Track single-package, workspace and CI results
   separately. [Benchmark coverage](docs/benchmarks.md)

## License

[Apache-2.0](LICENSE).
