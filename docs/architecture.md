# Architecture

`dagger/rust` turns an unmodified Cargo workspace into a per-crate Dagger DAG without using `cacheVolume`. Unchanged dependencies and sibling crates stay cached in Dagger's content-addressed cache; on engines that support `Container.withExec(seedPath, seedKey)` (`dagger/dagger#15421`), cache-missed workspace crates receive a private copy-on-write fork of their previous `-C incremental` directory without entering `Call.Digest` or container outputs.

## Layers

```
main.dang                         Public API, workspace views (source / nonRust / manifests),
  │                               toolchain + 2 compiled Rust binaries (/w/planner, /w/unit)
  ▼
compiler/planner/                 Unified planner binary (/w/planner: plan, stub, fetch,
  + compiler/scripts/*.py         registry-cache, record via symlink, ptrace trace) + Python graph analysis
  │                               Runs Cargo over empty .rs stubs → produces plan.json + /rec/actions/*.sh
  ▼
compiler/main.dang                Decodes plan.json, slices each crate's package dir (read-only),
  │                               excludes sibling target .rs files (targetExcludedRs),
  │                               retries widened mounts if any unit reads outside (settledUnits)
  ▼
compiler/replay/main.go           Private Go Dagger module (Rust counterpart of dagger/go's gobuild):
  │                               goroutine critical-path scheduler, KeyByContent early cutoff,
  │                               optional volatile CoW seed wiring (supportsExecSeed / unitSeedKey)
  ▼
compiler/unit/main.rs             Unified runtime binary (/w/unit: compile, meta, run, script-run, links)
                                  Runs recorded rustc directly (-C incremental when seeded),
                                  normalizes .rlib archive headers, detects .outside reads
```

## Cache-key boundaries

| Step | Inputs in `Call.Digest` | Excluded from `Call.Digest` | Why |
| --- | --- | --- | --- |
| Toolchain & helpers (`main.dang`) | Pinned `rust:1.100.1-bookworm` digest, `make.deb` (`amd64`/`arm64`), `rust-toolchain(.toml)`, single helper `.rs` file | All workspace files, `README.md`, planner scripts (for `/w/unit`) | Planner edits never invalidate compiled crate caches |
| Planner (`/w/planner` + `plan.py`) | Toolchain, `Cargo.toml`, `Cargo.lock`, `.cargo/config.toml`, empty `.rs` stubs, workspace paths traced by `planner trace` | Real `.rs` contents, unrelated non-Rust files (`README.md`, CI, docs) | Editing `.rs` code or unrelated docs skips planning completely |
| Third-party crates (`Replay.Detached`) | Toolchain, `/w/unit`, pinned crates.io source (`Cargo.lock`), compiler flags, upstream content-hashed `.rmeta`/`.rlib` | All workspace files | Shared across every branch, PR, and workspace |
| Workspace crate (`Replay.Schedule`) | Toolchain, `/w/unit`, recorded command, crate's own package slice (read-only, sibling targets excluded), upstream `.rmeta` (`.rlib` for linkers), `seedPath` | Sibling crates, sibling target `.rs` files, `seedKey` (`.Volatile()`), `/inc` contents | Exact hits share across teammates/worktrees/`#15273`; misses reuse `/inc` via CoW |

## Key invariants and where they live

- **Zero `cacheVolume`:** enforced by `tests/smoke.py` (`assert "cacheVolume" not in ...`).
- **Planner soundness on workspace `build.rs`:** `compiler/planner/trace.rs` (`/w/planner trace`) traces `openat`/`statx`/`readlinkat`/`getdents64`/`chdir`/`execve` (including `ENOENT` probes and child processes) so `compiler/scripts/plan_inputs.py` (`narrow_needed`) catches optional or undeclared reads; falls back to `full` if `ptrace` is unavailable or a path escapes `/src`.
- **Per-target `.rs` slicing soundness:** `compiler/main.dang` (`targetExcludedRs`) walks `mod`/`#[path]`/`include!` from each target's `crate_root` (`plan.py`); if a macro-hidden read fails, `unit.rs` writes `.outside` (`tolerate=1`) and `settledUnits` widens that unit's mounts and retries.
- **`.rmeta` early cutoff:** `compiler/replay/main.go` syncs `.rmeta` with `KeyByContent: true` before unblocking downstream libraries and hashes `.rlib` asynchronously behind `r.linkDone`; `unit.rs` (`normalize_rlib`) zeroes `.rlib` archive session tokens/metadata for determinism.
- **Volatile CoW seed isolation (`dagger/rust#2`):** `compiler/replay/main.go` probes `Container.withExec(seedPath, seedKey)` once (`supportsExecSeed`) and scopes `unitSeedKey` by `(rustc path, package dir, out dir, exported Cargo env)` so distinct toolchains or workspaces never collide, falling back automatically on stock engines.

## Verification

- `tests/planning.py`: fast unit tests for `plan.py`, `plan_inputs.py` (`narrow_needed`), `crate_root`, and wave scheduling.
- `tests/impact.py`: end-to-end cache-invalidation checks against Cargo, including multi-target isolation and adversarial `build.rs` cases (`ENOENT` probes, undeclared child-process reads, `read_dir` additions).
- `tests/soundness.py`: randomized edit/commit/revert differential fuzzer asserting output identity against `perCrate = false`.
- `tests/tla/RustCache.tla`: TLC model check with fault-injection mutations for `PlanComplete`, `CacheSound`, `ReuseUnchanged`, and `EmitsEveryUnit`.
