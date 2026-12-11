# dagger/rust

Fast, cached, reproducible Rust builds and tests on Dagger — with your existing `Cargo.toml` unchanged.

- **Per-crate and per-target caching** — every crate, library, binary, and test target compiles in its own step, so editing one file rebuilds only what actually depends on it.
- **One shared cache across branches, worktrees, and CI** — content-addressed artifacts replace mutable `target/` directories, eliminating lock contention and letting laptops and CI share builds out of the box.
- **Workspace feature unification by default** — full workspace builds and single-crate checks (`--rust-crate=NAME`) share one plan and one set of compiled dependencies, with automatic isolation for non-default members and opt-out packages.
- **Fast, parallel, cached tests** — every test case runs in its own isolated process in parallel, and unchanged test suites return straight from cache.
- **Zero-config `build.rs` and proc-macros** — build scripts and macros run hermetically while discovering their own workspace inputs automatically, so unrelated edits keep them cached without manual configuration.
- **Composable in one Dagger DAG** — Rust checks, test suites, artifacts, and generators plug directly alongside Go, TypeScript, containers, and services in any polyglot workspace.

<img src="docs/demo-check.gif?v=ripgrep-test-cache" alt="Dagger lists the ripgrep checks and runs the workspace tests after one edit. Two test programs run and 21 test results come from cache." width="900">

## Quick start

From a Cargo workspace root, using Dagger `v1.0.0-beta.31` on a Linux (`amd64` or `arm64`) engine:

```sh
dagger init
dagger module install --name rust https://github.com/dagger/rust
dagger check -l --all --rust
dagger check --rust
dagger check --rust --rust-crate=NAME
```

The module reads `rust-toolchain.toml` or `rust-toolchain` at your workspace root (defaulting to Rust `1.100.1` pinned by digest). Commit `dagger.toml` and `dagger.lock` to share cache across laptops and CI. Update `Cargo.lock` or format the workspace with `dagger generate --rust -y`.

## Fast, isolated tests

- **One process per test case, in parallel** — panics, aborts, env mutations, or directory changes never poison sibling tests, and leaked child processes are reaped automatically.
- **Cached per test binary** — edit one crate and only affected test suites re-run; unchanged crates return from cache immediately.
- **Hermetic by default** — every test binary runs in its own container with a private `/tmp` and loopback network, eliminating port collisions and host-state leaks between laptops and CI.
- **Targeted retries** — tests run against a narrow package view first; if a case needs files outside its package, only the failing cases re-run against the full workspace.

## Benchmarks

<img src="docs/benchmark.svg" alt="Dagger and Cargo timings for ripgrep edits, first invocations on three Rust projects, and an earlier test-selection comparison.">

See [docs/benchmarks.md](docs/benchmarks.md) for methodology and full measurements.

## Configuration and internals

- [docs/reference.md](docs/reference.md) documents checks, functions, generators, and module settings (`image`, `base`, `cargoProfile`, `target`, `linker`, `extraInputs`, `packageEnv`, `denyWarnings`, `unifyFeatures`, `incremental`, `perCrate`).
- [docs/architecture.md](docs/architecture.md) covers the overall execution model and cache-key boundaries.
- [compiler/planner/README.md](compiler/planner/README.md) covers `/w/planner`, Cargo stub recording, unified waves, and `build.rs` read discovery.
- [compiler/unit/README.md](compiler/unit/README.md) covers `/w/unit`, the cache firewall, streaming `.rlib` normalization, and the isolated test runner.
- [compiler/replay/README.md](compiler/replay/README.md) covers the Go critical-path scheduler, `.rmeta`/`.rlib` pipelining, and bounded test execution.
