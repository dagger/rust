# `compiler/unit/` — Per-Unit Execution Runtime (`/w/unit`)

`/w/unit` is the tiny, zero-dependency `std` Rust binary mounted into every crate compile, build-script, and test container. It executes canonical JSON action specs recorded by `/w/planner` without a shell, enforces determinism on `.rlib` outputs, detects narrow-mount misses, and runs `libtest` binaries with per-test-case process isolation.

```
compiler/unit/
├── main.rs    Subcommands (compile, meta, run, script-run, links), normalize_rlib, .outside detection
├── json.rs    Streaming RFC-8259 parser for ActionSpec and rustc --error-format=json messages
└── runner.rs  Per-test-case libtest runner (setsid + waitid WNOWAIT, worker pool, retries, /res/failed)
```

---

## 1. The Cache Firewall

`/w/unit` is deliberately isolated from `/w/planner` in its own source directory and compiled separately (`rustc --edition=2021 -C opt-level=2`) once per toolchain:

- **Every byte of `/w/unit` is in the cache key of every crate compile and test container.** Putting planning, Cargo/TOML parsing, `ptrace`, or registry logic into `/w/unit` would invalidate every cached compilation whenever the planner changes. Keeping `/w/unit` minimal and decoupled makes planner improvements free.
- **Zero external crates, zero runtime shims.** Compiling inside the workspace's own toolchain guarantees exact architecture and libc compatibility, finishes in under a second offline, and removes `bash`, `python3`, `perl`, `sed`, and `grep` from the hot path.
- **Keep this directory stable.** Only code that must execute inside per-crate/per-test containers belongs here. Never import from `compiler/planner/`.

---

## 2. Subcommand Contract & Action Spec

Every recorded Cargo step is serialized to a canonical JSON action spec (`BTreeMap`-sorted env keys):

```json
{
  "kind": "rustc",
  "cwd": "/src",
  "env": { "CARGO_PKG_NAME": "foo", "OUT_DIR": "/t/..." },
  "argv": ["rustc", "--crate-name", "foo", "..."]
}
```

`json.rs` parses both `ActionSpec` and `rustc --error-format=json` lines with a streaming RFC-8259 parser (strict number grammar, control-byte rejection, UTF-16 surrogate-pair decoding, nesting-depth cap `MAX_DEPTH = 128`, zero DOM allocations for skipped diagnostic subtrees like `spans` and `children`).

| Subcommand | Arguments | Contract |
| --- | --- | --- |
| `compile` | `<script> <out> <tolerate> <listed> <own> <state> [deps...]` | Unpacks `/view/inputs.tar` if present, symlinks `<script>.reads` into `/reads/*`, spawns `spec.argv` directly (adding `-C incremental=<state>` when `state != "-"`), normalizes `.rlib` headers, extracts rendered diagnostics to `/res/log`, counts workspace warnings in `/res/<id>.status`, and exits with `rustc`'s status. |
| `meta` | `<script> <out> <tolerate> <listed> <own> <state> [deps...]` | Same setup as `compile`, but runs `rustc` in its own `setsid()` process group and sends `SIGKILL` to `-pid` the instant `rustc` emits `{"$message_type":"artifact","emit":"metadata"}`. Removes half-written temp subdirs in `<out>` and returns `0`, letting downstream libraries start before LLVM finishes codegen. |
| `run` | `<package> <script> <cargo-tmpdir> [deps...]` | Unpacks `/view/inputs.tar`, ensures `<cargo-tmpdir>` exists, executes the test spec via `runner.rs`, and records exit status to `/res/<id>.test` (empty on `0`, `<code>\n` on failure). |
| `script-run` | `<script> <out> <package-dir>` | Runs a third-party `build.rs` with `NUM_JOBS`, captures stdout to `/res/stdout`, checks `cargo:[::]rerun-if-changed=` targets via `realpath_m` (marking `/res/status` as `workspace` if any resolve under `/src`), and deterministically archives `<out>` to `/res/out.tar` (`--sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner`). |
| `links` | *(none)* | Walks `/src` and prints `<rel>\t<target>` for every symlink resolving inside `/src`. |

### Precedence & Environment Hygiene

1. **Plan-time vs. scoped `packageEnv`:** `spec.env` captures Cargo's plan-time environment (including `.cargo/config.toml` `[env]`). When `packageEnv` targets a package, the container receives those variables plus `DAGGER_RUST_PACKAGE_ENV_KEYS=<k1>,<k2>`. Both `compile` and `run` re-apply the listed container env values onto `spec.env` so explicit `packageEnv` overrides stale plan-time values, then strip `DAGGER_RUST_PACKAGE_ENV_KEYS` from the spawned child via `Command::env_remove` without mutating process-global state.
2. **Runner controls (`UNIT_TEST_*`):** Read exclusively by `runner.rs` at test-execution time (`UNIT_TEST_RETRIES`, `UNIT_TEST_TIMEOUT`, `UNIT_TEST_SLOW_TIMEOUT`, `UNIT_TEST_FILTER`, `UNIT_TEST_CASES`, `UNIT_TEST_CASES_FILE`, `UNIT_TEST_FAILED_OUT`, `UNIT_TEST_THREADS`, `UNIT_TEST_FAIL_FAST`). None of them affect compile containers.
3. **Narrow-mount recovery (`.outside`):** When `tolerate=1` and compilation fails, `/w/unit` scans stderr for missing paths (`include_str!`/`include_bytes!`, `#[path]`, `rust-embed` `folder '...' does not exist`) and broken symlinks under `<own>`. If any missing path resolves inside `/src`, or if an upstream dependency already emitted `<dep>/.outside`, `/w/unit` writes `<out>/.outside` and the missing `<own_rel>\t<rel>` pairs to `/res/<id>.status` and exits `0` so the scheduler widens mounts and retries automatically.

---

## 3. Determinism & Early Cutoff (`normalize_rlib`)

Workspace dev/test compiles pass `-C incremental=<state>` backed by a shared `CacheVolume`. Incremental compilation embeds random session tokens into codegen-unit object names (`<crate>.<token>.rcgu.o`), which breaks content-addressed early cutoff (`KeyByContent`) and reproducibility audits even when the compiled code is semantically identical.

In a `.rlib` (`ar` archive), those `.([a-z0-9]+).rcgu.o` tokens appear in only three places:

1. 16-byte `ar` member header names (offset `0..16` of each 60-byte header)
2. The GNU `//` long-filename table member
3. `lib.rmeta*` metadata members

`normalize_rlib` edits the archive in place:

- **O(metadata) seek skipping:** All `.rcgu.o` object payloads are skipped via `seek`, so normalizing a 100 MiB archive takes under a millisecond.
- **Constant-RAM streaming with no size cap:** `//` and `lib.rmeta*` members are processed in 4 MiB chunks with a 256-byte overlap (`NORMALIZE_CHUNK_SIZE`, `NORMALIZE_OVERLAP`), zeroing every `.([a-z0-9]+).rcgu.o` token to same-length `'0'` bytes even when a token straddles a chunk boundary. Buffers are written back only when a byte actually changed.

Because `.rmeta` and `.rlib` headers become byte-identical across incremental sessions, unchanged downstream crates get exact `KeyByContent` cache hits.

---

## 4. Test Runner (`runner.rs`)

Executing all tests inside a single OS process lets `std::env::set_var`, `set_current_dir`, poisoned global mutexes, and `abort()`/`SIGSEGV` corrupt or terminate sibling tests.

For standard `libtest` binaries (`spec.kind == "run"` without `--list`, `--exact`, `--help`, or `--test-threads`), `runner.rs`:

1. **Discovers cases** via `--list --format terse` and `--list --ignored --format terse`. Any non-standard line triggers an immediate fallback to direct execution (`run_direct`), so doctests (`rustdoc`) and `harness = false` targets (`run-custom`) work unmodified.
2. **Isolates each test** in its own child process (`--exact <name> --nocapture`) inside a fresh `setsid()` session/process group across a bounded worker pool (`DEFAULT_MAX_THREADS = 16`, overridable via `UNIT_TEST_THREADS`).
3. **Drains pipes concurrently** on two dedicated reader threads per attempt, eliminating the 64 KiB OS pipe deadlock on verbose tests.
4. **Reaps process groups without PID-reuse races:**
   - The parent waits for the test binary using `waitid(P_PID, pid, &mut info, WEXITED | WNOWAIT [| WNOHANG])`.
   - `WNOWAIT` leaves the exited child as an unreaped zombie in the kernel PID table, guaranteeing `pid` cannot be recycled by another process.
   - If the per-test timeout expires, or if an orphaned grandchild holds stdout/stderr open past `PIPE_DRAIN_GRACE` (100 ms) after the main test exits, `kill(-pid, SIGKILL)` terminates the entire process group safely while `pid` is still pinned. Only after pipes hit EOF does `child.wait()` reap the zombie.
   - If `waitid` itself returns an OS error, the runner falls back to `child.wait()` and never issues a post-reap `kill(-pid)`.
5. **Retries only failing cases:** When `UNIT_TEST_RETRIES > 0`, only failing cases re-run (reporting `FLAKY` on recovery); passing siblings never re-execute.
6. **Pass-2 failed-case-only handoff (`/res/failed`):** Tests first run against a narrowed package mount so edits elsewhere stay cached. When a `libtest` run fails on pass 1, `runner.rs` writes the failing case names (one per line) to `/res/failed` (`UNIT_TEST_FAILED_OUT`). The pass-2 full-`/src` rerun supplies that list via `UNIT_TEST_CASES_FILE` (or `UNIT_TEST_CASES`), re-executing only the failed cases. Whenever a run is non-`libtest`, passes completely, or aborts early under `UNIT_TEST_FAIL_FAST`, `/res/failed` is truncated to empty so pass 2 never silently drops skipped tests.

---

## Verification

```sh
rustc --edition=2021 -D warnings -C opt-level=2 compiler/unit/main.rs -o /tmp/unit && rm -f /tmp/unit
rustc --edition=2021 -D warnings --test compiler/unit/main.rs -o /tmp/unit-test && /tmp/unit-test && rm -f /tmp/unit-test
clippy-driver --edition=2021 -D warnings -o /tmp/unit-clippy compiler/unit/main.rs && rm -f /tmp/unit-clippy
clippy-driver --edition=2021 -D warnings --test -o /tmp/unit-clippy-test compiler/unit/main.rs && rm -f /tmp/unit-clippy-test
```
