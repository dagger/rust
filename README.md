# dagger/rust

An opinionated, content-addressed Rust build and test engine on Dagger that works with your existing `Cargo.toml` unchanged.

Running `cargo build` inside a container inherits a single mutable `target/` directory. Invalidation is coarse, concurrent jobs contend on directory locks, and cached state cannot move cleanly between laptops and CI. Instead of replacing Cargo, `dagger/rust` lets Cargo resolve your workspace once over empty `.rs` stubs, records the exact `rustc`, `rustdoc`, build-script, and test invocations Cargo produces, and replays each invocation as an isolated, content-addressed node on the Dagger DAG.

Every workspace crate compiles against a read-only slice of its own package directory, with sibling targets' `.rs` trees (`src/bin/*`, `tests/*`, `examples/*`) excluded so editing a binary leaves its library cached. If a crate reads an undeclared file outside its package via a macro or proc-macro, `/w/unit` records the missing path and the engine widens that package's mount and retries automatically; known cross-package paths can be mounted upfront via `extraInputs`. Third-party crates whose transitive inputs do not touch the workspace compile in a detached, content-keyed graph that workspace edits never revisit, with crates.io tarballs fetched once by `Cargo.lock` SHA-256.

Build scripts are handled without user configuration. Third-party build scripts run in isolated planning waves with content-keyed `OUT_DIR` archives. Workspace build scripts run under Linux `ptrace` (with macOS `sandbox-exec` planned for native macOS containers) to capture every file read, `ENOENT` probe, directory scan, and child-process access, narrowing the planning view while staying sound.

Downstream library crates unblock as soon as upstream content-keyed `.rmeta` settles, while `.rlib` codegen and hashing run asynchronously. Workspace dev and test builds reuse a shared `rustc -C incremental` volume per `(toolchain, commandHash)` without `target/` lock contention, and streaming `.rlib` header normalization strips random incremental session tokens so content-addressed early cutoff and `audit` remain byte-reproducible. Workspace-wide feature unification (`unifyFeatures = true`) lets full builds and single-crate checks (`--rust-crate=NAME`) share one plan and compiled dependency set while isolating non-default members and `unifyExclude` with automatic fallback.

Compiled `libtest` binaries run one test case per `setsid()` process group under bounded per-container and cross-container concurrency, reaped safely via `waitid(WNOWAIT)`. Pass 1 runs against each package's narrow mount; only failing cases re-run on pass 2 against full `/src`. All checks and generators compose naturally in polyglot Dagger workspaces, with custom `base` containers, scoped `packageEnv`, `linker`, `denyWarnings`, and a single-command Cargo fallback (`perCrate = false`).

## Quick start

From a Cargo workspace root, using Dagger `v1.0.0-beta.31` on a Linux (`amd64` or `arm64`) engine:

```sh
dagger init
dagger module install --name rust https://github.com/dagger/rust
dagger check -l --all --rust
dagger check --rust
dagger check --rust --rust-crate=NAME
```

The engine reads `rust-toolchain.toml` or `rust-toolchain` at the workspace root (defaulting to Rust `1.100.1` pinned by digest). Commit `dagger.toml` and `dagger.lock` to share cache across laptops and CI. Update `Cargo.lock` or format the workspace with `dagger generate --rust -y`.

<img src="docs/demo-check.gif?v=ripgrep-test-cache" alt="Dagger lists the ripgrep checks and runs the workspace tests after one edit. Two test programs run and 21 test results come from cache." width="900">

<img src="docs/benchmark.svg" alt="Dagger and Cargo timings for ripgrep edits, first invocations on three Rust projects, and an earlier test-selection comparison.">

## Architecture

The implementation splits across four components separated by a cache firewall so changes to planning never invalidate cached crate compiles. The root Dang files (`main.dang`, `compiler.dang`, `tests.dang`) expose the user-facing module, slice workspace directories, and drive pass-1/pass-2 test retries. Everything inside toolchain containers is zero-dependency `std` Rust, and DAG scheduling runs in a private Go module.

- [compiler/planner/README.md](compiler/planner/README.md) covers `/w/planner`, two-phase Cargo recording, wave resolution, and `build.rs` read discovery.
- [compiler/unit/README.md](compiler/unit/README.md) covers `/w/unit`, the cache firewall, streaming `.rlib` normalization, and the isolated test runner.
- [compiler/replay/README.md](compiler/replay/README.md) covers the Go critical-path scheduler, two-barrier `.rmeta`/`.rlib` pipelining, and bounded test execution.
- [docs/reference.md](docs/reference.md), [docs/architecture.md](docs/architecture.md), and [docs/benchmarks.md](docs/benchmarks.md) document commands, settings, cache-key boundaries, and measurements.
