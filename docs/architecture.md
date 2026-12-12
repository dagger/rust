# Architecture

`dagger/rust` turns an unmodified Cargo workspace into a per-crate Dagger DAG. Third-party dependencies (`Replay.CompileDependencies`), build scripts, test runs, and release/LTO builds stay 100% pure with zero `cacheVolume` usage; workspace debug/test compiles optionally mount a `CacheSharingMode.SHARED` `CacheVolume` for `rustc -C incremental` (enabled by default via `incremental = true`).

The central design split is simple:
- **Cargo** still decides *what* to build (dependency resolution, feature unification, target triples, `build.rs` outputs, and exact `rustc` flags).
- **Dagger** executes and caches every compiler invocation, build script, and test binary as an independent content-addressed step.

When you edit one `.rs` file, unchanged third-party crates, unchanged sibling workspace crates, unrelated binary/library targets in the same package, and passing test binaries all stay cached — locally and across remote caches.

---

## End-to-end pipeline

```
main.dang
  Public checks (`check`, `clippy`, `fmt`, `crates.<name>.test`), `build`/artifacts, and
  settings (`image`/`base`, `linker`, `extraInputs`, `unifyFeatures`,
  `packageEnv`, `testRetries`, `testTimeoutSeconds`, `testFilter`, `denyWarnings`).
  Builds workspace views (`source`, `nonRust`, `manifests`) and compiles two
  separate zero-dependency Rust helpers inside the workspace's own toolchain.
    │
    ▼
compiler/planner/  ──►  /w/planner  (-C opt-level=0, ~1.1 s cold)
  Runs Cargo over empty `.rs` stubs with `RUSTC_WRAPPER`, `RUSTDOC`, and runner
  symlinks. Traces workspace `build.rs` scripts via Linux `ptrace`.
  Emits:
    • `/rec/actions/plan.json`      (crate DAG, deps, outputs, target roots)
    • `/rec/actions/detached.json`  (third-party crates with zero workspace reads)
    • `/rec/actions/<stem>.json`    (canonical JSON action specs)
    │
    ▼
compiler/main.dang
  Decodes `plan.json`. Builds read-only package slices, excludes sibling target
  `.rs` files (`targetExcludedRs`), mounts `extraInputs` and `packageEnv` per
  package, and retries with widened mounts if any unit probes outside (`settledUnits`).
    │
    ▼
compiler/replay/  (private Go Dagger module, like dagger/go's gobuild)
  • `CompileDependencies`: builds all third-party crates once, keyed by `detached.json`.
  • `CompileWorkspace`: goroutine critical-path scheduler for workspace crates; syncs
    `.rmeta` with `KeyByContent: true` to unblock downstream libraries early and
    hashes `.rlib` archives asynchronously off the critical path.
    │
    ▼
compiler/unit/     ──►  /w/unit     (-C opt-level=2, ~0.9 s cold)
  Reads `<stem>.json`, spawns `rustc` directly (no shell), normalizes `.rlib`
  headers, records `.outside` if a compile misses a file, and runs compiled
  `libtest` binaries via a nextest-style per-test-case runner (`runner.rs`).
```

See [compiler/README.md](../compiler/README.md) for the file-by-file developer guide.

---

## Why every major mechanism exists

### 1. Stubbed planning (why `.rs` edits skip Cargo completely)
Running `cargo` directly over real `.rs` files would make the planning step depend on every `.rs` byte in the workspace — so every code edit would re-run Cargo planning.

Instead, `main.dang` constructs a stubbed workspace holding real manifests (`Cargo.toml`, `Cargo.lock`, `.cargo/config.toml`) and empty `.rs` stubs at the workspace's target roots. Cargo resolves the full dependency graph and invokes our `RUSTC_WRAPPER` (`/tmp/record` → `/w/planner`) instead of running real compiles. Because planning sees only manifest contents and `.rs` file *names*, editing code inside any existing `.rs` file skips planning completely.

### 2. Traced narrow `build.rs` planning (why `README.md` edits skip planning too)
When a workspace crate has a `build.rs`, Cargo must compile and run it during planning so its `cargo:rustc-cfg` / `cargo:rustc-env` / `OUT_DIR` outputs are captured. Mounting the whole workspace into that pass would invalidate planning on every unrelated `README.md` or CI file edit.

`compiler/planner/record.rs` wraps compiled workspace `build.rs` binaries with `/w/planner trace` (`compiler/planner/trace.rs`, Linux `ptrace` on `x86_64` and `aarch64`), which records `openat`, `statx`, `readlinkat`, `getdents64`, `chdir`, and `execve` — including `ENOENT` probes (optional files that don't exist yet) and reads inside child processes. `plan_inputs.rs` (`narrow_needed`) mounts only the traced paths (plus any user-declared `extraInputs`). If `ptrace` is unavailable or a script escapes `/src`, planning falls back safely to mounting the full workspace (`full`).

### 3. Two separate Rust binaries (`/w/planner` vs `/w/unit`)
Both helpers are zero-dependency `std` Rust binaries compiled inside the workspace's own toolchain image (zero `python3`, `bash`, `sha256sum`, or `grep` runtime deps; always matches target arch and libc):
- `/w/planner` (`compiler/planner/`, `-C opt-level=0`) is mounted **only** during planning. Compiled at `opt-level=0` because cold compile drops from ~4.8 s to ~1.1 s while runtime stays ~5–8 ms (6–8× faster than the former Python planner).
- `/w/unit` (`compiler/unit/`, `-C opt-level=2`) is mounted into every crate compile and test container. Compiled at `opt-level=2` (~0.9 s cold) because it runs on every crate and normalizes `.rlib` archives.

Keeping them in separate directories guarantees planner edits never invalidate compiled crate caches.

### 4. Canonical JSON action specs (`/rec/actions/<stem>.json`)
Each recorded Cargo step is serialized as one canonical JSON file with `BTreeMap`-sorted environment keys:

```json
{
  "argv": ["rustc", "--crate-name", "foo", "..."],
  "cwd": "/src",
  "env": { "CARGO_PKG_NAME": "foo", "OUT_DIR": "/t/..." },
  "kind": "rustc"
}
```

- `kind` is one of `"rustc"`, `"script"`, `"run"` (`libtest` test binary), `"run-custom"` (`harness = false` test binary), or `"rustdoc"` (doctest).
- `/w/unit` parses the JSON directly (`compiler/unit/json.rs`) and spawns `Command::new(&spec.argv[0])` without a shell, eliminating shell-escaping edge cases and `bash` startup overhead.

### 5. Per-target `.rs` slicing + `settledUnits` safety net
In packages with both a library and binaries (e.g. `src/lib.rs` + `src/main.rs`), mounting the whole package directory makes editing `src/main.rs` rebuild the library.

`plan.rs` records each target's `crate_root`, and `compiler/main.dang` (`targetExcludedRs`) walks `mod`, `#[path]`, and `include!` via in-engine `Directory.search` (no container spawn) to exclude sibling targets' `.rs` files while keeping all non-Rust files mounted. If a macro-generated read fails because a file was excluded, `/w/unit` records `.outside` (`tolerate=1`) and `settledUnits` widens that unit's mounts and retries automatically.

### 6. `.rmeta` early cutoff, incremental workspace compiles, and `.rlib` normalization
`compiler/replay/` schedules library compiles so downstream library units mount only upstream `.rmeta` files (synced with `KeyByContent: true`), while `.rlib` archives hash asynchronously off the critical path (`r.linkDone`).

- **Intra-crate incremental builds (`incremental = true`, default):** On workspace dev/test compiles (excluding external crates, doctests, build scripts, LTO, and `opt-level=3|s|z`), `compiler/replay/` mounts a `CacheSharingMode.SHARED` `CacheVolume` at `/inc/state` keyed by SHA-256 of `(toolchain, dir, out, argv, env)`. `rustc` isolates each compile in a private `s-*-working/` dir (`FLOCK WRITE`), holds `FLOCK READ` on the prior finalized session (working across concurrent Dagger containers), atomically renames on exit 0, and auto-GCs stale `-working/` dirs after 10 s. `/w/unit` normalizes random incremental session tokens in `.rlib` archive headers (`normalize_rlib`) so `KeyByContent` and `audit` remain byte-reproducible.
- **Optimized pipelining (`opt-level=1|2|3|s|z` on non-incremental builds):** A dedicated `meta` unit terminates `rustc` as soon as `.rmeta` is emitted (`quit-on-rmeta`) so downstream libraries start before LLVM finishes codegen across both third-party and workspace libraries.

### 7. Nextest-style per-test-case runner (`compiler/unit/runner.rs`)
For standard `libtest` binaries (`kind == "run"`), `/w/unit run` discovers test cases with `--list --format terse` and `--list --ignored --format terse`, then executes each test in its own child process (`--exact <name> --nocapture`) inside a `setsid()` process group across a bounded worker pool:
- **Isolation:** `set_var`, `set_current_dir`, poisoned global mutexes, or `abort()`/`SIGSEGV` cannot corrupt or kill sibling tests.
- **Timeouts & leak cleanup:** Dedicated reader threads drain stdout/stderr concurrently (no 64 KiB pipe deadlock). When `testTimeoutSeconds == 0`, waiting uses blocking `child.wait()`. When `testTimeoutSeconds > 0` expires (or if a leaked grandchild holds stdout/stderr open >100 ms after exit), `kill(-pid, SIGKILL)` terminates the entire process group.
- **Per-test retries:** When `testRetries > 0`, only failing test cases re-run (`FLAKY` on recovery); passing siblings never re-run.
- **Safe fallbacks:** Doctests (`rustdoc`) and `harness = false` targets (marked `run-custom` in `plan.rs` whenever Cargo compiled without `--test`) execute directly without probing `--list`.
- **Cache invariance:** `testRetries`, `testTimeoutSeconds`, and `testFilter` apply only on the test execution container (`compiler/tests.dang`), so changing them recompiles nothing.

### 8. Workspace ergonomics (`linker`, `extraInputs`, `unifyFeatures`, `packageEnv`, `base`)
- **`linker` (`"mold"` / `"lld"`):** Installs the linker into the toolchain layer and appends `--config 'target."cfg(all())".rustflags=["-C","link-arg=-fuse-ld=<linker>"]'` without overriding project `.cargo/config.toml` `rustflags`.
- **`extraInputs` (`"<package>:<path>"`):** Mounts declared cross-package/root inputs upfront on narrow planning and compile/test pass 1, avoiding narrow→wide full-`/src` fallbacks so unrelated sibling packages stay unmounted.
- **`unifyFeatures` + `unifyExclude`:** Plans single-crate `--rust-crate=NAME` checks with `--workspace [--exclude <excluded>]` while `requiredUnits(plan, only)` still compiles and tests only `NAME` and its deps — eliminating feature-drift recompiles between workspace and single-crate checks while isolating excluded roots (e.g. `wasm`).
- **`packageEnv` (`"<package>[@<profile>]:<KEY>=<VALUE>"`):** Injects env vars only onto the matching package's compile and test containers, so changing a build-stamped var like `COMMIT_SHA` skips Cargo planning and recompiles only that package (and `@release` changes leave `dev` builds 100% cached).
- **`base` (`Container`):** Optional custom base container for programmatic Dagger callers supplying pinned tools or custom toolchains.

---

## Cache-key boundaries

| Layer | Inputs in `Call.Digest` | Excluded from `Call.Digest` | Why |
| --- | --- | --- | --- |
| Toolchain & helpers (`main.dang`) | `base` or pinned `image` digest, `extraPackages`, `linker`, `make.deb`, `rust-toolchain(.toml)`, one helper source directory | All workspace files, `README.md`, `compiler/planner/` (for `/w/unit`) | Workspace edits never recompile helpers; planner edits never bust crate caches |
| Planner (`/w/planner`) | Toolchain, `/w/planner`, `Cargo.toml`, `Cargo.lock`, `.cargo/config.toml`, empty `.rs` stubs, traced `build.rs` paths + `extraInputs` | Real `.rs` contents, unrelated non-Rust files (`README.md`, docs, CI), `packageEnv` | Editing `.rs` code, docs, or `packageEnv` skips Cargo planning completely |
| Third-party crates (`Replay.CompileDependencies`) | Toolchain, `/w/unit`, pinned crates.io source (`Cargo.lock`), `detached.json`, upstream content-hashed `.rmeta`/`.rlib` | All workspace files, `packageEnv` | Shared across every branch, PR, and workspace |
| Workspace crate (`Replay.CompileWorkspace`) | Toolchain, `/w/unit`, JSON action spec, crate's package slice (read-only, sibling targets excluded), declared `extraInputs`, matching `packageEnv`, upstream `.rmeta` (`.rlib` for linkers) | Sibling crates, sibling target `.rs` files, non-matching `packageEnv`, `testRetries`/`testTimeoutSeconds`/`testFilter` | Editing crate B or `src/main.rs` keeps crate A and `src/lib.rs` cached |
| Test execution (`PreparedTests.run`) | Compiled test binary + helpers/dylibs, crate's package slice (+ `extraInputs`), matching `packageEnv`, non-default `testRetries`/`testTimeoutSeconds`/`testFilter` | Unrelated workspace crates (unless pass 1 fails and retries with full `/src`) | Editing crate B reuses crate A's passing test result |

---

## Verification

| Check | What it enforces |
| --- | --- |
| `dagger check tests/planning` | Native `rustc --test -D warnings` suites for both `compiler/planner/` (JSON, TOML, SHA-256, tar, `package_files`, `wave`, `script_cache`, adversarial `narrow_needed`) and `compiler/unit/` (9 adversarial runner tests: env/cwd isolation, `abort()` sibling survival, `setsid` timeout + orphan reaping, leaked-FD child cleanup, 512 KiB pipe drain, per-test flake retries, `run-custom`, ignored/filter), plus `trace_steps` checks. |
| `dagger check tests/scheduling` | Proves ready compiles start immediately without waiting on unrelated branches. |
| `dagger check tests/cache-contract` | Differential check comparing recorded DAG, test targets, and compiler/test failures against fresh Cargo. |
| `dagger check tests/cache-contract-mutations` | Fault-injection gate verifying `cache-contract` catches missing compiler inputs, skipped doctests, over-broad selection keys, and hidden helper binaries. |
| `dagger check tests/impact` | End-to-end trace assertions on exact compiled/tested sets across edits, commits, multi-target isolation, adversarial `build.rs` reads, `unifyFeatures`/`unifyExclude`, and `packageEnv`. |
| `dagger check tests/smoke` | Public CLI checks across workspace layouts, features, build scripts, profiles, `denyWarnings`, nextest runner settings, `linker = "mold"` ELF verification, `extraInputs` narrow-mount verification, `packageEnv`, and `perCrate = false` fallback. |
| `dagger check tests/soundness` | Randomized edit/commit/revert differential fuzzer asserting output identity against `perCrate = false`. |
| `dagger check go-sdk/generate/stale` | Verifies generated Go SDK dispatch files in `compiler/replay/` match `compiler/replay/`. |
