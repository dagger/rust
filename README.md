# Rust module for Dagger

Check, lint, test and build a Cargo workspace with one command, on your laptop
and in CI. Every crate is its own cached step, so a change rebuilds, and
retests, only what it reaches.

```sh
dagger check --rust
```

<img alt="Terminal recording: dagger check --rust on ripgrep with nothing changed, then again after an edit to the globset crate: 15 checks pass in under six seconds" src="docs/demo-check.gif" width="900">

*Recorded on ripgrep, not sped up: every check with nothing changed, then
again after an edit to a crate that others depend on.*

- [Why](#without-the-module-and-with-it): what changes compared with plain Cargo
- [Is it faster?](#is-it-faster): where it wins and where it loses, measured
- [Using it](#quick-start): install, commands, settings
- [The theory](#the-theory): why a build on a graph can be cached and shared

## Without the module, and with it

<img alt="Three situations with plain Cargo: fast on a laptop with a warm target directory, slow in CI where the directory is restored as one archive, and not shareable between machines" src="docs/without.svg">

Cargo's cache is a directory. On the machine that built it, nothing beats it.
Everywhere else it has to be moved as a whole, and it is only as good as the
last machine that wrote it.

<img alt="Animation: the contents of Cargo's target directory become separate keyed steps on the Dagger graph; after an edit to globset, only globset, ignore and rg run again" src="docs/story.svg">

The module takes that directory apart. Third-party crates, Cargo's build plan,
each of your crates and each package's tests become separate steps on Dagger's
graph. A step's result is stored under a key made of what the step read, so:

- **Unchanged code costs under a second.** Dagger returns the stored results.
  Cargo is not started.
- **An edit reruns only what it reaches,** tests included. Edit one crate and
  the tests of crates that do not depend on it are cache hits. `cargo test`
  reruns them all.
- **CI is the same command with the same cache behaviour.** There is no
  archive to restore and no file times to preserve, and no CI-specific YAML.
- **Nothing to manage.** There are no cache volumes: nothing to warm, lock or
  prune, and nothing that lives on one machine.
- **Plain Cargo underneath.** The module records the compiler commands Cargo
  issues and replays them. Features, profiles, build scripts and proc macros
  are Cargo's own, and release artifacts match `cargo build` byte for byte.

<img alt="Animation: crates that do not depend on each other are compiled at the same time by three engines, wave after wave, and each result is stored once for all of them" src="docs/distributed.svg">

Because a step needs only its inputs, any engine can run it and every engine
can reuse it. That is what the Go module's design gives Go, and it is the
reason for building Rust the same way. It follows from the design; reuse
across several engines has not been measured yet.

## Is it faster?

Sometimes. On one warm machine, Cargo is hard to beat, and this module does
not beat it at everything.

BENCHMARK-VERDICT

<img alt="Seconds per scenario for five projects, with plain Cargo underneath each cell" src="docs/benchmark.svg">

[How the benchmark is run, and what each number means](#benchmarks).

## Quick start

Requirements: Dagger **v1.0.0-beta.31 or later**, with matching CLI and engine
versions, on Linux/amd64. Rust does not need to be installed on the host.

From your Cargo workspace root:

```sh
dagger init
dagger module install --name rust https://github.com/grouville/dagger-rust
dagger check --rust
```

To pass `--locked` to Cargo, add this to `dagger.toml`:

```toml
[modules.rust.settings]
locked = true
```

If you have no `Cargo.lock` yet, run `dagger generate --rust -y` once and
commit the file it writes. Commit `dagger.toml` and `dagger.lock` too; the
lockfile pins the module revision.

## Commands

Run these from the Cargo workspace root:

| Command | What it does |
|---|---|
| `dagger check --rust` | Run every check below. |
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

Every package of the workspace has its own test check. It builds what that
package's tests need and nothing else, so a failure elsewhere in the workspace
is not its failure.

### What each command caches

| Command | Cached per | After an edit to one crate | What would make it better |
|---|---|---|---|
| `check` | crate | That crate and its dependents are checked again, incrementally. | Starting dependents from a crate's metadata, as Cargo does. |
| `clippy` | crate; third-party crates are shared with `check` | The same crates are linted again. | The same. |
| `build` | crate; third-party crates are shared with `test` | The same crates are compiled again. | The same. |
| `test` | crate to compile, package to run | The tests of the packages the edit reaches run again; the others are cache hits. | Running one test by name. |
| `fmt` | the whole source | Runs again on any source edit; it takes about a second. | One step per package. |
| `Cargo.lock` check | manifests | Cached: it reads manifests only. | Nothing. |
| `artifacts` | crate, always from scratch | The same crates are compiled again, without incremental state. | Metadata, as above. |

**Warnings.** Dagger does not show the output of a check that passes, so a
warning from the compiler or Clippy goes unseen unless it fails the check.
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

### The build plan is Cargo's own

<img alt="Cargo plans the build over stub sources; its compiler commands are recorded and replayed one crate per step" src="docs/plan.svg">

Cargo has no stable way to print its build plan, so the module asks it to
build. It replaces your Rust files with stubs and runs the real Cargo command
through `RUSTC_WRAPPER`, Cargo's documented hook, which records each `rustc`
and `rustdoc` invocation with its arguments and environment. Third-party
crates are compiled for real in that pass; the workspace's own crates are
then compiled one step each, by replaying their recorded commands on the real
sources.

Nothing about your build is re-implemented. Feature resolution, profiles,
`cfg`s, build-script output and lint settings arrive in the recorded commands,
decided by Cargo.

### An edit rebuilds only what it reaches

<img alt="After an edit to globset, the dependency layer, the plan layer and five crates are cache hits; globset and its four dependents run again" src="docs/cache.svg">

Each step is keyed by what it reads, and reads as little as possible:

| Step | Reads | Runs again when |
|---|---|---|
| Dependency layer | Manifests, `Cargo.lock`, the names of Rust files | Dependencies, features or profiles change, or a file is added or removed. |
| Plan layer | The above, non-Rust files, build scripts | A build script or non-Rust file changes. If it records the same commands, its output is byte-identical and nothing after it runs. |
| One step per crate | Its package directory and its dependencies' outputs | That crate, or a crate it depends on, changes. |
| One step per package's tests | Its test binaries, its doctests and its package directory | One of its test binaries changes. |

A crate step sees its own package and nothing else of the workspace. If the
crate reads a file outside its package (`include_str!("../../README.md")`, a
`#[path]` module, a symlink), the module adds the owning package to that
crate's inputs: from symlinks and a search of the sources before compiling,
and from rustc's own "couldn't read" error otherwise. A crate can therefore
never be compiled against a file its cache key does not cover.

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

- **A build script that depends on a workspace crate** cannot be planned over
  stubs. The module detects that planning failed and runs one Cargo command
  per action for that project, as `perCrate = false` does. That mode is
  correct but rebuilds the workspace on every source change, and nothing but
  the build's log says it was chosen.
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

The figure at the top is the whole benchmark: five open-source projects at
pinned revisions, three rounds each on a fresh engine, medians in seconds. The
module's time is the whole `dagger` command; plain Cargo runs in the same Rust
image and is timed inside its container.

What it shows:

- **Nothing changed: 0.7 s**, on every project. Cargo is not started.
- **An edit costs about a second more than Cargo.** A development build after
  editing the top crate takes 0.8 to 1.9 s where Cargo's incremental build
  takes 0.1 to 0.6 s; after editing a crate others depend on, 1.3 to 2.6 s
  against 0.5 to 1.3 s.
- **Tests are where the cache pays.** With nothing changed, `cargo test`
  still links and runs everything (4.1 s on ripgrep, 7.8 s on bat); the module
  answers in about a second. After an edit to ripgrep's top crate, the tests
  it can affect take 3.4 s; Cargo's full run takes 4.7 s.
- **First builds are slower:** 1.04 to 1.9 times Cargo's, closest where
  third-party crates dominate (fd) and furthest where the workspace's own
  crates do (tokio). First test runs are 1.3 to 1.5 times Cargo's.
- **A project made of one large crate gains least.** bat is a single package,
  so every edit rebuilds it and reruns all its tests: 12 s against Cargo's
  8.5 s.

Tests were not timed on tokio: one of its tests needs a non-root user and
fails under Cargo in the same container. In a few cells one round was several
times slower than the other two; plain Cargo slowed down in the same window,
so the medians stand.

[All samples](bench/results/observations.json) and
[medians](bench/results/summary.json) are in the repository.

### What a change costs

Performance depends on the cache following your edits exactly: a step that
runs without need is a regression even when the result is right. This table is
a test (`tests/impact.py`), run by `dagger check` on every change to the
module. For each kind of change it reads the build's trace and requires that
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

A second, separate test (`tests/soundness.py`) checks the other direction:
that a cached build is always the build a clean one would give.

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
  fresh Cargo workspace and drives it as a user would, through 80 cases.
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
python3 bench/figure.py /tmp/bench/summary.json docs
python3 docs/figures.py docs
```

[`docs/ripgrep.md`](docs/ripgrep.md) walks through the module on ripgrep.

## Roadmap

- **Faster first builds:** compile a library's metadata as its own step, so
  dependents start before its code is generated, as Cargo does.
- **One test by name:** a collection of tests inside each package, as the Go
  module has, to run a single test.
- **Shared caches:** measure and document reuse across engines.

## License

[Apache-2.0](LICENSE).
