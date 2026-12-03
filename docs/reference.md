# Rust module reference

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

<img alt="Terminal recording: listing the per-package test checks of ripgrep, then running the globset package's tests alone after an edit, in 1.3 seconds" src="demo-package.gif" width="900">

Every package has its own test check. Repeat `--rust-crate` to select several.
The module passes each selected name to Cargo with `--package` when preparing
dependencies and planning tests. Cargo resolves the features for that selection.
The packages share one preparation and a library they all use compiles once.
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

- The module reads `Cargo.toml` from the Dagger workspace root. In a
  monorepo, changing the shell’s current directory can still leave Dagger
  rooted at the Git checkout. The Codex history benchmark uses its
  `codex-rs` subtree as the workspace.

- **Build scripts and runtime inputs.** The module uses ordinary Cargo when
  it cannot plan the workspace even with the full source tree, or when the
  image lacks Python 3 for reading Cargo's build messages. Use
  `perCrate = false` for scripts whose explicit rerun directives omit Rust
  files they read, Cargo target runners, and tests that
  open fixtures outside their own package at runtime. This path starts a
  fresh Cargo build after an input change.
- **Cargo’s output layout.** The per-crate cache needs a separate output
  directory for each compiler invocation. If Cargo puts several crates in
  the same directory, the module runs ordinary Cargo. The pinned Rust
  1.100.1 image used separate directories on ripgrep. The Codex fixture’s
  Rust 1.99.1 toolchain used a shared directory.
- **A project's ignored files are not part of the build.** The module builds
  what Git tracks plus uncommitted changes, without what `.gitignore` names
  (`Cargo.lock` excepted).
- **First builds are slower than Cargo's**, most of all where the workspace's
  own crates dominate: planning costs a pass, and a crate's dependents wait
  for its full compile where Cargo starts them as soon as its metadata is
  ready.
- **Linux/amd64 only**, with artifacts for Linux/GNU by default. Cross targets
  need an image that provides the target and its linker.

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
