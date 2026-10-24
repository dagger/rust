# Rust module for Dagger

Build, check, lint, test, and export Cargo workspaces with Dagger.
The module uses Cargo and ordinary Dagger caching. It requires no experimental
engine extensions or Go compiler helper.

## Install

Use Dagger **v1.0.0-beta.20 or later**, with matching CLI and engine versions.
The compatibility tests cover beta.20 and beta.21 on Linux/amd64.

From your Cargo workspace root:

```sh
dagger init
dagger module install --name rust https://github.com/grouville/dagger-rust
```

Set the following entries in `dagger.toml`. Keep your other modules:

```toml
[modules.rust]
source = "https://github.com/grouville/dagger-rust"
legacy-default-path = true

[modules.rust.settings]
locked = true
cacheKey = "my-project"
```

`legacy-default-path` lets the module read the current workspace through its
contextual Directory arguments on these betas. `locked` requires an existing,
up-to-date `Cargo.lock`. Use a distinct `cacheKey` for each project. Commit
`dagger.toml` and `dagger.lock`; Dagger's lockfile pins the resolved module
revision. Use an explicit HTTPS URL to avoid extra Git transport discovery.

If your project has no `Cargo.lock` yet, omit `locked = true`, run
`dagger generate --rust -y`, and commit the generated Cargo lockfile before
enabling locked mode.

## Commands

Run these from the Cargo workspace root:

| Command | What it does |
|---|---|
| `dagger check --rust --check=check` | Run `cargo check --workspace`. |
| `dagger check --rust --check=fmt` | Run `cargo fmt --all -- --check`; report formatting changes without applying them. |
| `dagger check --rust --check=clippy` | Run `cargo clippy --workspace` with the project's lint policy. |
| `dagger check --rust --check=test` | Run `cargo test --workspace`. |
| `dagger check --rust` | Run all checks and check whether generated build artifacts are current. |
| `dagger generate --rust -y` | Build the workspace and replace `target/dagger` with the current final binaries and libraries. |
| `dagger api call rust artifacts export --path ./target/export` | Build and export regular artifacts to another directory. |
| `dagger api call rust dev-artifacts sync` | Build development artifacts with rustc incremental compilation, retaining results in the engine. |
| `dagger api call rust dev-artifacts export --path ./target/export` | Build and export development artifacts with rustc incremental compilation enabled. |

Use `sync` to build or demonstrate cache reuse without downloading artifacts.
`export` also copies the result to the host; that transfer can take time even
when the build is cached. Exporting under `target` keeps the exported files out
of the next source input.

Checks fail when Cargo fails. Clippy warnings follow the project's own policy;
the module does not automatically turn all warnings into errors.

The generator owns only `target/dagger`. It removes obsolete files there,
preserves other `target` contents, and rejects symlink outputs. In unlocked
mode it also returns the `Cargo.lock` Cargo generated. API calls return
immutable artifacts; exporting writes them to the requested host directory.

## How caching works

An unchanged source tree reuses Dagger's immutable result. An edit runs Cargo
again, using persistent cache volumes for the registry, Git dependencies,
source mirror, and intermediate compiler outputs.

The source mirror reconciles files by checksum. Unchanged files keep their
mtimes, allowing Cargo's normal freshness checks to reuse their compiled
outputs. Each action has a separate locked source/build lane, so checks,
Clippy, tests, and builds can run concurrently without sharing Cargo's build
lock. Registry and Git download caches are shared between lanes.

`artifacts` and the generator set `CARGO_INCREMENTAL=0` for repeatable regular
outputs. `dev-artifacts` sets `CARGO_INCREMENTAL=1` and keeps its compiler state
in a separate development lane. This speeds edited development builds at the
cost of additional cache storage. It does not change the regular artifact lane.
The project still controls other Cargo profile settings.

Cache volumes belong to the engine. A fresh engine or a pruned volume must
rebuild its compiler state. `.git`, `target`, `dagger.toml`, and `dagger.lock`
are excluded from Cargo's source input. Rust's `Cargo.lock`, Cargo configuration,
build scripts, procedural macros, and project sources remain inputs.

## Settings

| Setting | Default | Meaning |
|---|---|---|
| `image` | pinned Rust 1.99.1 bookworm/amd64 image | Container toolchain. The module's pinned Debian packages require bookworm/amd64. |
| `cacheKey` | `rust` | Project cache namespace; use a distinct value per project. |
| `locked` | `false` | Pass `--locked` to Cargo. |
| `extraPackages` | `[]` | Additional Debian packages, such as `cmake`, `pkg-config`, or `libssl-dev`. GCC and make are already available. |
| `cargoProfile` | unset | Pass `--profile`; otherwise Cargo uses the action's normal profile. |
| `target` | unset | Pass `--target`; the image must provide that target and its linker. |
| `features` | `[]` | Cargo features to enable. |
| `allFeatures` | `false` | Pass `--all-features`. |
| `noDefaultFeatures` | `false` | Pass `--no-default-features`. |

A root `rust-toolchain` or `rust-toolchain.toml` selects the project's toolchain.
The module installs that toolchain when needed and installs Clippy/rustfmt for
the checks that use them. Cargo >= 1.91 separates intermediate state from final
outputs with `build.build-dir`; older toolchains use the legacy target layout.
Default artifacts target Linux/GNU on amd64.

## Performance

Performance measurements cover the normal Cargo module, without collections.
The benchmark records first build, internal crate edit, top-level binary edit,
and unchanged build, following [dagger/go PR 74](https://github.com/dagger/go/pull/74).

Measured on ripgrep `6892bc2b7efe5909cbbeec8f757ed2c4c76b1d30` with matching
Dagger beta.21 CLI/engine and Rust 1.99.1. Times below are medians of four
independent sequences, in seconds.

| Mode | First build | Internal edit | Top-level edit | No changes |
|---|---:|---:|---:|---:|
| Dagger regular artifacts | 11.46 | 4.98 | 15.67 | 0.30 |
| Plain Cargo, incremental off | 9.84 | 2.69 | 1.83 | 0.04 |
| Dagger development artifacts | 14.32 | 2.12 | 2.12 | 0.28 |
| Plain Cargo, incremental on | 10.84 | 1.13 | 0.62 | 0.05 |

The host experienced substantial I/O contention during several samples. For
example, regular Dagger top-level edits ranged from 2.76 to 21.08 seconds,
and plain Cargo no-change builds ranged from 0.04 to 3.00 seconds. These
measurements retain every sample and establish correctness under edits; the
variance limits conclusions about latency. See [all samples and metadata](bench/results/2026-10-23.json)
and [raw observations](bench/results/2026-10-23-observations.json).
Two separate follow-up regular rebuilds took 3.46 and 2.75 seconds, with Cargo
reporting 2.42 and 1.82 seconds. The [execution profile](bench/results/2026-10-23-profile.json)
records those observations separately; they do not replace the four-round data.


To reproduce against a pinned ripgrep checkout and an official engine image:

```sh
python3 bench/erik_builds.py --cli /path/to/dagger \
  --source /path/to/ripgrep --output /tmp/rust-build-bench
```

This starts fresh Docker engines and volumes for Dagger and fresh containers for
plain Cargo. Four rounds alternate the execution order. The toolchain image is
prepared outside timing; compiler caches start empty and crate downloads are
included in the first build. Rust's standard library is prebuilt in the image.
The workload is a debug `cargo build --workspace --locked`.

Dagger times include the full CLI command through materialization of the binary.
Plain Cargo is timed inside the same Rust image, excluding Docker startup.
Untimed exports and execution verify every binary's search results and both
source edits. No-change builds must return the previous binary. Regular outputs
must match plain Cargo byte for byte; development runs must retain rustc
incremental state. Small samples on a shared host describe this environment,
not a performance guarantee for other projects or machines.

The separate [test-run profile](bench/results/2026-10-23-tests.json) measured
one warm comment-only edit in `globset`: 6.39 seconds overall, with Cargo
reporting 1.41 seconds of compilation and about 4.59 seconds remaining in the
container for tests, doctests, and Cargo bookkeeping. Dagger accounted for
about 0.39 seconds; the unchanged rerun took 0.3 seconds. These are individual
diagnostic samples, not benchmark medians. In ripgrep, plain `cargo test`
selects only the root package; this module's test check selects all ten
workspace packages. Compare full command times with matching selections,
rather than one test executable's printed runtime.

## Ripgrep walkthrough

Follow the [ripgrep maintainer walkthrough](examples/ripgrep/README.md) to
initialize a workspace, install the module, run checks, build and execute
ripgrep, and show unchanged and edited development builds using direct Dagger
commands.

## Compatibility tests

The beta compatibility workflow runs `tests/smoke.py` with official matching
CLI/engine pairs. It installs the module into a temporary workspace containing
a build script and a procedural macro, then verifies checks, generation,
lockfiles, stale artifact removal, preservation of unrelated outputs, failure
propagation, source repair, incremental edits and reversions, and symlink refusal.

To run against an existing engine:

```sh
python3 tests/smoke.py --cli /path/to/dagger \
  --runner-host tcp://127.0.0.1:1234 --output /tmp/rust-smoke
```

Package collections are developed on `experiment/cargo-collections`; this
module keeps workspace-wide Cargo actions.

## License

[Apache-2.0](LICENSE).
