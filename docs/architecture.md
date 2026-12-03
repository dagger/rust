# How Cargo becomes a Dagger graph

## Without the module, and with it

<img alt="Three situations with plain Cargo: fast on a laptop with a warm target directory, slow in CI where the directory is restored as one archive, and not shareable between machines" src="without.svg">

Cargo keeps compiled files in `target/`. Keeping that directory makes local
builds fast. A fresh CI runner has to rebuild or restore the files it needs.

<img alt="Animation: the contents of Cargo's target directory become separate keyed steps on the Dagger graph; after an edit to globset, only globset, ignore and rg run again" src="story.svg">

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
  See [Limits](reference.md#limits) for projects that need the full Cargo execution.

<img alt="Animation: crates that do not depend on each other are compiled at the same time by three engines, wave after wave, and each result is stored once for all of them" src="distributed.svg">

The animation illustrates how independent steps could run on different engines
with a shared cache. The published measurements use one engine at a time.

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

<img alt="The compiled parser library feeds two test programs. One is built from the CLI source and the other from parser/tests/parse.rs. After a CLI edit, Dagger rebuilds and runs the CLI test program and reuses the parser test result." src="plan.svg">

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
[Supported inputs and limits](reference.md#limits)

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
[Cargo's tool interfaces](https://doc.rust-lang.org/cargo/reference/external-tools.html) · [Compiler hooks](https://doc.rust-lang.org/cargo/reference/environment-variables.html) · [Module limits](reference.md#limits).

To see this for yourself on ripgrep, the first command below lists Cargo's
packages and targets. The second shows Dagger's compile and test steps.

```sh
cargo metadata --no-deps --format-version=1
dagger check --rust --rust-crate=globset --progress=plain -vvv
```

</details>

### An edit rebuilds only what it reaches

<img alt="In the ripgrep example, editing globset reaches four dependent crates. Build scripts can require another planning pass." src="cache.svg">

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
and from rustc's own "couldn't read" error otherwise. See [Limits](reference.md#limits)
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
- **Early cutoff.** Editing a README runs the plan again. A byte-identical plan lets its consumers reuse it. A crate that also receives the edited README as a direct input can still recompile. A step that reruns does not force its dependents to.
- **Incremental compilation as a pure function.** rustc's incremental state
  is normally a directory that every build mutates. Here the state left by
  compiling `HEAD` is an immutable input: a changed crate's result is a
  function of its source and that state, so it can be cached like any other.

What this buys is stated above: the same cache behaviour on a laptop and in
CI, and steps that any engine can run. What it costs is in the benchmarks:
planning is a pass of its own, and each step starts a container.
