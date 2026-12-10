# `compiler/` — Implementation Guide

This directory implements the per-crate Cargo planner, DAG scheduler, and unit runtime. It contains **zero Python and zero shell scripts**: everything that runs inside the toolchain container is zero-dependency `std` Rust, and everything that orchestrates the Dagger DAG is Dang + Go.

## Layout and cache-isolation boundary

```
compiler/
├── planner/      ──► compiled once per toolchain (-C opt-level=0) ──► /w/planner
├── unit/         ──► compiled once per toolchain (-C opt-level=2) ──► /w/unit
├── replay/       ──► private Go Dagger module (goroutine scheduler)
├── main.dang     ──► decodes plan.json, slices package sources, runs settledUnits
├── inputs.dang   ──► typed plan.json schema (RustPlan, RustUnit, ...)
└── tests.dang    ──► PreparedTests.run (narrow mount + full-/src fallback + test settings)
```

> **Invariant — never merge `planner/` and `unit/`:** `main.dang` mounts `/w/unit` into every crate compile and test container (`stepTools`), while `/w/planner` is mounted **only** into planning containers. Keeping them in separate directories guarantees that edits to planning logic never change `/w/unit`'s digest and never invalidate cached crate compilations.

## Data flow between the four pieces

1. **Plan (`compiler/planner/` → `/w/planner`):**
   - `main.dang` creates a stubbed copy of the workspace (real `Cargo.toml`/`Cargo.lock`/`.cargo/config.toml`, empty `.rs` stubs) and runs `/w/planner plan <kind> <wave|partial|full> ...`.
   - `/w/planner` sets `RUSTC_WRAPPER=/tmp/record`, `RUSTDOC=/tmp/record-rustdoc`, and Cargo's target runner to `/tmp/record-runner` (all symlinks to `/w/planner`).
   - Cargo resolves features, targets, and flags, invoking those symlinks instead of compiling real `.rs` files. `record.rs` writes one canonical JSON action spec per invocation (`/rec/actions/<stem>.json`).
   - Workspace `build.rs` binaries run under Linux `ptrace` (`trace.rs`) so `plan_inputs.rs` learns every workspace file they probe (including `ENOENT` probes and child processes).
   - `plan.rs` reads Cargo's JSON messages, `.d` dep-info files, and recorded specs, emitting `/rec/actions/plan.json` and `/rec/actions/detached.json` (third-party crates with zero workspace reads).
2. **Slice (`compiler/main.dang`):**
   - Decodes `plan.json` into `RustPlan`.
   - Computes per-package extra mounts (`declaredExtras`: symlinks, cross-package `include_str!` / `#[path]`, and user-declared `extraInputs`) and per-target `.rs` exclusions (`targetExcludedRs`: walks `mod`/`#[path]`/`include!` from each target's `crate_root` so editing `src/main.rs` leaves `src/lib.rs` cached).
   - Applies per-package scoped environment variables (`withPackageEnv`) only to matching compile/test containers.
   - Loops in `settledUnits`: if any compile unit fails because it read outside its narrowed view, `/w/unit` writes `.outside` (`tolerate=1`), and `settledUnits` widens that package's mounts and retries.
3. **Schedule (`compiler/replay/main.go`):**
   - Receives the unit graph and container bases from `compiler/main.dang`.
   - Runs third-party crates once in `Detached` (keyed by content of `detached.json`, unaffected by workspace edits).
   - Runs workspace units in a goroutine critical-path scheduler (`Schedule`): unblocks downstream libraries as soon as upstream `.rmeta` settles (`KeyByContent: true`), hashes `.rlib` archives asynchronously behind `r.linkDone`, and prepares test runner containers in parallel.
4. **Execute (`compiler/unit/` → `/w/unit`):**
   - `compile` / `meta`: parses `<stem>.json`, spawns `rustc` directly (no shell), terminates early on `.rmeta` emission in `meta` mode (`quit-on-rmeta`), normalizes `.rlib` archive headers (`normalize_rlib`), counts workspace warnings for `denyWarnings`, and detects `.outside` reads.
   - `run`: executes compiled `libtest` binaries (`kind == "run"`) via the nextest-style per-test-case runner (`runner.rs`), or runs doctests (`rustdoc`) and custom harnesses (`run-custom`) directly.
   - `script-run`: runs third-party `build.rs` binaries in isolated steps and archives `OUT_DIR` deterministically.
   - `links`: discovers workspace symlinks under `/src` on `nonRust` so `.rs` edits stay cached.

## File map

### `compiler/planner/` (zero external crates)

| File | Responsibility |
| --- | --- |
| `main.rs` | CLI dispatch (`plan`, `stub`, `fetch`, `registry`, `registry-cache`, `trace`, `package-files`) + `argv[0]` symlink dispatch (`record*`) |
| `record.rs` | `RUSTC_WRAPPER` / runner / rustdoc recorder; writes canonical `/rec/actions/<stem>.json` and wraps workspace `build.rs` binaries with `/w/planner trace` |
| `trace.rs` | Linux `ptrace` tracer (`x86_64` & `aarch64`) for `openat`, `statx`, `readlinkat`, `getdents64`, `chdir`, `execve` across child processes |
| `plan.rs` | Cargo artifact & dep-info graph builder, wave scheduler, `plan.json` / `detached.json` emitter, marks `harness = false` test runners as `run-custom` |
| `plan_inputs.rs` | Classifies traced `build.rs` reads into narrow workspace mount globs (`narrow_needed`) or `full` fallback |
| `package_files.rs` | Evaluates `Cargo.toml` `package.include` / `package.exclude` globs (including `**/` boundaries) |
| `script_cache.rs` | Deterministic build-script `OUT_DIR` hashing and archiving across commands |
| `registry.rs` | Parses `Cargo.lock` into locked crates.io checksum manifests |
| `json.rs`, `toml.rs`, `sha256.rs`, `tar.rs` | Minimal zero-dependency `std` primitives |
| `tests.rs` | Native `rustc --test` unit test suite (run in `tests/planning`) |

### `compiler/unit/` (zero external crates)

| File | Responsibility |
| --- | --- |
| `main.rs` | `compile`, `meta` (`quit-on-rmeta`), `run`, `script-run`, `links`, `.rlib` normalization, `.outside` detection |
| `runner.rs` | Nextest-style per-test-case runner (`setsid()` process groups, worker pool, timeouts, orphan/leaked-FD reaping, per-test retries, filtering) + 9 native adversarial unit tests |
| `json.rs` | Minimal `ActionSpec` parser |

## Common footguns & what check to run

| If you edit... | Run this check first | Watch out for |
| --- | --- | --- |
| `compiler/planner/*.rs` | `dagger check tests/planning` | Must compile cleanly with `rustc --edition=2021 -D warnings`. Never import from `compiler/unit/`. |
| `compiler/unit/*.rs` | `dagger check tests/planning tests/scheduling` | Must compile cleanly with `rustc --edition=2021 -D warnings`. Any edit invalidates cached crate compiles. |
| `compiler/replay/main.go` | `dagger generate -y "dag://?generator=go-sdk/generate"` then `dagger check go-sdk/generate/stale tests/scheduling` | Editing `main.go` shifts line numbers in generated source maps (`internal/dagger/entrypoint/main.dang`), failing `go-sdk/generate/stale` if not regenerated. |
| `main.dang` or `compiler/*.dang` | `dagger check tests/impact tests/cache-contract tests/smoke` | Verify default settings leave existing cache digests unchanged (`tests/impact` catches accidental cache busts). |
