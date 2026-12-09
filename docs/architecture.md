# Architecture

`dagger/rust` turns an unmodified Cargo workspace into a per-crate Dagger DAG without using `cacheVolume`. Cargo still decides *what* to build (dependency resolution, features, target triples, and `rustc` flags); Dagger schedules and caches each compiler invocation, build script, and test target independently.

## End-to-end pipeline

```
main.dang
  Public checks (`build`, `test`, `check`, `clippy`, `fmt`), workspace views
  (`source`, `nonRust`, `manifests`), toolchain container, and two compiled
  Rust helpers: `/w/planner` and `/w/unit`.
    │
    ▼
compiler/planner/  ──►  /w/planner  (compiled once per toolchain, -C opt-level=0)
  Pure-std Rust binary (zero external crates, zero Python/Bash runtime deps).
  Runs Cargo over empty `.rs` stubs with `RUSTC_WRAPPER` and `ptrace`-traced
  workspace build scripts. Emits:
    • `/rec/actions/plan.json`  (crate graph, deps, outputs, target roots)
    • `/rec/actions/<stem>.json` (per-unit canonical JSON action specs)
    │
    ▼
compiler/main.dang
  Decodes `plan.json`, slices each crate's package directory (read-only),
  excludes sibling target `.rs` files in multi-target packages
  (`targetExcludedRs`), and widens mounts automatically if a unit probes
  outside its slice (`settledUnits`).
    │
    ▼
compiler/replay/main.go
  Private Go Dagger module (Rust counterpart of `dagger/go`'s `gobuild`).
  Goroutine critical-path scheduler that executes units as soon as their
  upstream dependencies settle, with `KeyByContent` early cutoff on `.rmeta`
  and async `.rlib` hashing.
    │
    ▼
compiler/unit/     ──►  /w/unit     (compiled once per toolchain, -C opt-level=2)
  Pure-std Rust runtime helper (`compile`, `meta`, `run`, `script-run`, `links`).
  Reads `<stem>.json`, spawns `rustc` directly (no shell), normalizes `.rlib`
  archive headers for determinism, records `.outside` if a compile reads outside
  its narrowed source view, and executes compiled `libtest` binaries via a
  nextest-style per-test-case runner (`runner.rs`).
```

## Why two separate Rust binaries (`/w/planner` and `/w/unit`)

Both helpers are zero-dependency `std` Rust binaries compiled inside the workspace's own toolchain container (so they always match the container's architecture and libc without shipping prebuilt binaries or requiring `python3` or `bash`).

They are intentionally split into two separate directories and binaries:

- **`compiler/planner/` (`/w/planner`)** is mounted only into planning containers. Compiled at `-C opt-level=0` (~1.1 s cold) because planning runs infrequently and its workload is small JSON/TOML parsing and graph construction.
- **`compiler/unit/` (`/w/unit`)** is mounted into every crate compile and test container. Compiled at `-C opt-level=2` (~0.9 s cold) because it runs on every unit and normalizes `.rlib` archives.

Keeping them separate ensures that edits to planner logic never change `/w/unit`'s digest and never invalidate cached crate compilations.

## Action spec contract (`/rec/actions/<stem>.json`)

During planning, Cargo invokes `/w/planner` via `RUSTC_WRAPPER`, `RUSTDOC`, and target runner symlinks (`record`, `record-script`, `record-runner`, `record-rustdoc`). Instead of generating shell scripts, `compiler/planner/record.rs` writes one canonical JSON file per unit:

```json
{
  "argv": ["rustc", "--crate-name", "foo", "..."],
  "cwd": "/src",
  "env": { "CARGO_PKG_NAME": "foo", "OUT_DIR": "/t/..." },
  "kind": "rustc"
}
```

- `kind` is one of `"rustc"`, `"script"`, `"run"` (`libtest` test binary), `"run-custom"` (`harness = false` test binary), or `"rustdoc"` (doctest).
- `env` keys are serialized in deterministic sorted order (`BTreeMap`) so identical Cargo invocations produce byte-identical JSON specs and identical Dagger cache keys.
- `/w/unit` parses the JSON directly (`compiler/unit/json.rs`) and spawns `Command::new(&spec.argv[0])` without a shell, avoiding shell-escaping bugs and `bash` startup overhead.

## Per-test-case execution (`compiler/unit/runner.rs`)

For standard Rust `libtest` binaries (`kind == "run"`), `/w/unit run` discovers test cases with `--list --format terse` (and `--list --ignored --format terse`) and runs each test case in its own child process (`--exact <name> --nocapture`) across a bounded worker pool:

- **Process isolation:** `set_var`, `set_current_dir`, global mutex poisoning, or `abort()`/`SIGSEGV` in one test cannot corrupt or terminate sibling tests.
- **Process-group timeouts and leak cleanup:** Each test runs in its own `setsid()` session. When `testTimeoutSeconds > 0` expires (or if a leaked grandchild holds stdout/stderr open after exit), the runner sends `SIGKILL` to `-pid` to reap the entire process group.
- **Per-test flake retries:** When `testRetries > 0`, only failing test cases are re-run (reporting `FLAKY` on recovery); passing sibling tests never re-run.
- **Safe fallbacks:** Doctests (`kind == "rustdoc"`), custom test harnesses (`harness = false`, marked `kind == "run-custom"` at plan time because Cargo compiled them without `--test`), and any binary whose `--list --format terse` output is non-standard execute directly without probing or splitting.
- **Cache invariance:** `testRetries`, `testTimeoutSeconds`, and `testFilter` apply only on the test execution container (`compiler/tests.dang`), so changing them never recompiles any crate or test binary.

## Cache-key boundaries

| Layer | Inputs in `Call.Digest` | Excluded from `Call.Digest` | Why |
| --- | --- | --- | --- |
| Toolchain & helpers (`main.dang`) | Pinned `rust:1.100.1-bookworm` digest, `make.deb` (`amd64`/`arm64`), `rust-toolchain(.toml)`, one helper source directory | All workspace files, `README.md`, `compiler/planner/` (for `/w/unit`) | Workspace edits never recompile helpers; planner edits never bust crate caches |
| Planner (`/w/planner`) | Toolchain, `/w/planner`, `Cargo.toml`, `Cargo.lock`, `.cargo/config.toml`, empty `.rs` stubs, workspace paths traced by `planner trace` | Real `.rs` contents, unrelated non-Rust files (`README.md`, CI, docs) | Editing `.rs` code or unrelated docs skips Cargo planning completely |
| Third-party crates (`Replay.Detached`) | Toolchain, `/w/unit`, pinned crates.io source (`Cargo.lock`), JSON action spec, upstream content-hashed `.rmeta`/`.rlib` | All workspace files | Shared across every branch, PR, and workspace |
| Workspace crate (`Replay.Schedule`) | Toolchain, `/w/unit`, JSON action spec, crate's own package slice (read-only, sibling targets excluded), upstream `.rmeta` (`.rlib` for linkers) | Sibling crates, sibling target `.rs` files | Editing crate B never rebuilds crate A; editing `src/main.rs` keeps `src/lib.rs` cached |

## Key invariants and where they live

- **Zero `cacheVolume`:** enforced by `tests/smoke.py`. Every cached unit is a pure content-addressed DAG step.
- **Planner soundness on workspace `build.rs`:** `compiler/planner/trace.rs` (`/w/planner trace`) traces `openat`/`statx`/`readlinkat`/`getdents64`/`chdir`/`execve` (including `ENOENT` probes and child processes) via Linux `ptrace` (`x86_64` and `aarch64`) so `compiler/planner/plan_inputs.rs` (`narrow_needed`) discovers every workspace path a build script inspects. If `ptrace` is unavailable or a path escapes `/src`, planning falls back safely to mounting the full workspace.
- **Per-target `.rs` slicing soundness:** `compiler/main.dang` (`targetExcludedRs`) walks `mod`/`#[path]`/`include!` from each target's `crate_root` (`compiler/planner/plan.rs`) to exclude sibling targets' `.rs` files. If a macro-generated read fails because a file was excluded, `/w/unit` records `.outside` (`tolerate=1`) and `settledUnits` widens that unit's mounts and retries.
- **`.rmeta` early cutoff:** `compiler/replay/main.go` syncs `.rmeta` with `KeyByContent: true` before unblocking downstream library compiles, and hashes `.rlib` asynchronously behind `r.linkDone`; `compiler/unit/main.rs` (`normalize_rlib`) zeroes non-deterministic `.rlib` archive metadata.
- **Go SDK dispatch files:** editing `compiler/replay/main.go` shifts line numbers referenced in generated source maps (`compiler/replay/internal/dagger/entrypoint/main.dang`). Run `dagger generate -y "dag://?generator=go-sdk/generate"` after modifying `compiler/replay/main.go`.

## Verification

- `dagger check tests/planning`: native `rustc --test` unit suite (`compiler/planner/tests.rs`) covering JSON, TOML, SHA-256, deterministic tar, `package_files`, `wave`, `script_cache`, and adversarial `narrow_needed` cases, plus `trace_steps` checks.
- `dagger check tests/scheduling`: verifies ready compiles start without waiting on unrelated branches.
- `dagger check tests/cache-contract`: differential check comparing recorded graph, test targets, and failure modes against fresh Cargo, plus fault-injection mutations (`cache-contract-mutations`).
- `dagger check tests/impact`: end-to-end cache-invalidation checks (including multi-target isolation, planner-revision isolation, and adversarial `build.rs` cases).
- `dagger check tests/smoke`: public CLI checks across workspace layouts, features, build scripts, profiles, and toolchain fallback.
- `dagger check tests/soundness`: randomized edit/commit/revert differential fuzzer asserting output identity against `perCrate = false`.
- `dagger check go-sdk/generate/stale`: verifies `compiler/replay` generated files match `compiler/replay/main.go`.
- `tests/tla/RustCache.tla`: TLC model check for `PlanComplete`, `CacheSound`, `ReuseUnchanged`, and `EmitsEveryUnit`.
