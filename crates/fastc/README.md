# `fastc` — Drop-In Sub-Crate Release & ThinLTO Accelerator for Stock `rustc`

`fastc` is a drop-in Cargo wrapper (`RUSTC_WRAPPER` + `-C linker=`) that accelerates Rust `--release` and `lto = "thin"` builds on **100% stock stable & nightly `rustc`** (zero compiler forks, zero upstream PRs, fail-open fallback to stock `rustc`).

## Quickstart

```bash
# Build fastc
cargo build --release --manifest-path crates/fastc/Cargo.toml

# Run inside any unmodified Cargo workspace (Cargo.toml untouched)
/path/to/crates/fastc/target/release/fastc build --release
/path/to/crates/fastc/target/release/fastc test --release

# Inspect per-crate & ThinLTO cache telemetry
cat target/fastc-telemetry.jsonl
```

### Environment Variables

| Variable | Default | Purpose |
|---|---|---|
| `FASTC_MODE` | `auto` | `auto` (Mode B workspace ThinLTO + stock `-O3` deps), `thinlto`, `native-cgu` (Mode A `rust-lld -r`), or `off` |
| `FASTC_DEP_MODE` | `stock` | Override third-party dep handling under `auto`: `stock` (default, preserves SIMD `thin-local` inlining), `native-cgu`, or `thinlto` |
| `FASTC_PRELINK_OPT` | `O1` | Pre-link LLVM pass tier (`O1` default, or `O2`) |
| `FASTC_CACHE_DIR` | `~/.cache/fastc` | Shared content-addressed cache root (ThinLTO cache + Mode A CGU CAS) |
| `FASTC_TELEMETRY` | `1` | Set `0` to disable `fastc-telemetry.jsonl` |
| `FASTC_VERBOSE` | `0` | Set `1` to print wrapper/fallback diagnostics |

---

## How It Works

1. **`fastc`** resolves direct sysroot `rustc` (skipping the `rustup` proxy shim) and bundled sysroot `rust-lld`, then invokes `cargo`.
2. **`fastc-wrapper`** classifies every `rustc` invocation:
   - **Passthrough (untouched stock `rustc`):** dev (`-O0`), `opt-level` outside `{"2", "3"}` (including `"s"`/`"z"`), `--test` / `test` profile, `build.rs`, `proc-macro`, `staticlib`, `cdylib`/`dylib`, multi-crate-type calls, `--emit=metadata`-only, sanitizers, PGO/CSPGO, coverage, CFI, user `-C passes=*`, non-default `relocation-model`/`code-model`/`frame-pointer`, `-C lto=fat`, and third-party deps under `auto`.
   - **Mode B (Workspace release crates & final release binaries):** Keeps `-C incremental` enabled inside the checkout's own `<target>/<profile>/fastc-incr/<crate>` (skipping unchanged MIR→bitcode lowering and eliminating size-ranked `cgu.XX` renumbering), runs `-C no-prepopulate-passes -C passes=thinlto-pre-link<O1> -C linker-plugin-lto -C codegen-units=256` (guarded by a cached 20ms pass-string probe per `rustc_commit`), and links via `fastc-linker`.
   - **Mode A (`FASTC_MODE=native-cgu`, Linux ELF):** Unpacks `.rcgu.o` bitcode chunks (`BC\xc0\xde` magic), copies native C `.o` members verbatim, looks up each chunk in `fastc-cas`, compiles cache misses in parallel via bundled `rust-lld -flavor gnu -r`, repacks deterministically (`ar rcDs`) with atomic `rename()`, and buffers `{"emit":"link"}` JSON until post-rename so Cargo pipelining never reads a half-repacked archive.
3. **`fastc-linker`** invokes bundled `rust-lld` with a **BLAKE3-namespaced, size-bounded ThinLTO cache** (`cache_size_bytes=4g:prune_interval=1h`), keying the namespace on `(rustc_commit, llvm_ver, target, opt_level, sorted_link_and_lto_flags)` (including expanded `@response_file` tokens while ignoring ephemeral temp-path flags like `--version-script=`).
4. **`fastc-cas`** stores immutable `0o444` blobs using Linux `FICLONE` reflinks (with `io::copy` fallback) — **never same-UID hardlinks**.

---

## Correctness, Worktree Isolation & Safety Guards

### Implemented Guardrails
- **No cross-worktree wrong-binary bug by default:** Each checkout keeps its own Cargo `target/` directory and its own `<target>/<profile>/fastc-incr/<crate>` directory. Only `~/.cache/fastc/` (ThinLTO cache + Mode A CGU CAS) is shared across checkouts, and it is **100% content-addressed by cryptographic hash**, never by file timestamps.
- **ThinLTO cache-poisoning defense:** Namespacing `--thinlto-cache-dir` by compiler commit, LLVM version, target, opt-level, and all link/LTO flags prevents silent cache poisoning (e.g., `--lto-cs-profile-generate`, `--lto-basic-block-sections`).
- **Tamper-proof CAS:** `FICLONE` reflinks / copies + `0o444` permissions prevent `build.rs` or in-process proc-macros from poisoning shared CAS blobs via `chmod(0644) + open(O_RDWR)`.
- **Zero `cargo test` ThinLTO thrashing:** Multi-binary `cargo test` always bypasses ThinLTO (`0` ThinLTO cache entries created).
- **No double-compile on normal Rust errors & fail-open fallback:** Normal Rust syntax/type/borrowck errors exit immediately without retrying; LLVM pass, ThinLTO, or linker errors transparently fall back to unmodified stock `rustc`.

### Operational Rules & Known Caveats (To Keep Builds 100% Sound)
1. **Do NOT manually share `CARGO_TARGET_DIR` across multiple git worktrees:** Just like with stock Cargo (the classic shared-`target/` timestamp bug), sharing one `CARGO_TARGET_DIR` across two checkouts allows Cargo's mtime checks to run checkout B's binary inside checkout A (`CARGO_INCREMENTAL=0` does *not* fix this either). Keep a separate `target/` per worktree and share **`FASTC_CACHE_DIR`** (`~/.cache/fastc`) instead.
2. **Isolate `CARGO_TARGET_DIR` when switching `FASTC_*` modes or mixing `build --release` with non-`lld` `test --release`:** Cargo hashes `RUSTC_WRAPPER` (so switching between `cargo` and `fastc` is safe), but Cargo does *not* track `FASTC_MODE`, `FASTC_DEP_MODE`, or `FASTC_PRELINK_OPT` in its unit fingerprint. Likewise, `fastc build --release` emits Mode B bitcode `.rlib`s into `target/release/deps`; a subsequent `fastc test --release` in the same `target/` reuses those `.rlib`s (fine on Linux `rust-lld`, incompatible with non-`lld` linkers or macOS `ld64`). Use a dedicated `CARGO_TARGET_DIR` (e.g., `target/fastc/<mode>`) when switching modes or linking tests with non-`lld` linkers.
3. **Never publish `-C incremental` `.rlib`s to a shared remote Org CAS:** Incremental builds can carry session-specific CGU partitioning history; remote Org CAS publishing (Milestone 2) must only ingest clean (`INCR=0`) CI builds with normalized archive headers.
4. **Bare non-Cargo `rustc` invocations without `--out-dir` or `-o`:** Currently fall back to `<FASTC_CACHE_DIR>/fastc-incr/<crate_id>` (`crates/fastc/crates/fastc-wrapper/src/lib.rs`); scope by `cwd` hash before running concurrent bare non-Cargo `rustc` invocations from multiple directories.

---

## Verified Real-World Benchmarks (`rustc 1.98.1`, 8 CPUs)

Measured by `bench/gates/` (results in `bench/results/gates-m0.json`):

| Repo | Metric | Stock ThinLTO (`INCR=0` / `INCR=1`) | Stock Plain `--release` (`INCR=0` / `INCR=1`) | **`fastc` (`auto`, `O1`)** | Runtime Parity vs ThinLTO | Stripped Size |
|---|---|---:|---:|---:|---:|---:|
| **`ripgrep`** | Warm priv edit (`main.rs`) | `14.00s` / `16.98s` | `6.24s` / `0.89s` | **`0.82s`** (**17–21×** vs LTO) | **`-4.93%` / `-2.12%` / `-0.36%`** (faster!) | **`-7.79%`** |
| **`ripgrep`** | Warm upstream generic | `15.49s` / `11.54s` | `9.12s` / `2.66s` | **`3.98s`** (**2.9–3.9×** vs LTO) | exact match counts (`1600`/`2080`) | `4.74 MiB` |
| **`fd`** | Cold release | `54.55s` / `88.28s` | `93.57s` / `70.09s` | **`43.83s`** (**1.24–2.01×** faster cold!) | **`-0.22%` / `-5.07%`** (faster!) | **`-14.61%`** |
| **`fd`** | Warm generic (`walk.rs`) | `18.51s` / `20.04s` | `3.47s` / `2.62s` | **`1.06s`** (**17–19×** vs LTO; **2.5×** vs `INCR=1`!) | exact parity (`1,024` entries) | `4.03 MiB` |
