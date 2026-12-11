# compiler/unit

`/w/unit` is the zero-dependency `std` Rust binary mounted into every crate compile, third-party build-script, and test container. It executes recorded JSON action specs directly without a shell, normalizes incremental `.rlib` archives for byte reproducibility, detects narrow-mount misses, and isolates `libtest` cases in per-test process groups.

## Cache firewall

`/w/unit` is compiled once per toolchain (`rustc --edition=2021 -C opt-level=2`) from its own source directory (`main.rs`, `json.rs`, `runner.rs`). Because every byte of `/w/unit` enters the cache key of every compile and test container, no planning, Cargo, TOML, or `ptrace` code belongs here; keeping this binary small and stable makes planner improvements cache-free for downstream compiles.

## Subcommands and action specs

`json.rs` parses canonical `ActionSpec` files (`{"kind", "cwd", "env", "argv"}`) and `rustc --error-format=json` lines with a streaming RFC-8259 parser (strict number grammar, surrogate-pair decoding, depth cap 128, zero DOM allocations for skipped diagnostic subtrees).

`compile` unpacks `/view/inputs.tar` if present, symlinks `<script>.reads` into `/reads/*`, invokes `spec.argv` directly (appending `-C incremental=<state>` when enabled), normalizes `.rlib` headers, writes rendered diagnostics to `/res/log`, and records warning counts in `/res/<id>.status`. `meta` runs the same setup inside a fresh `setsid()` process group and sends `SIGKILL` to `-pid` the instant `rustc` emits `{"$message_type":"artifact","emit":"metadata"}`, removing half-written temp directories so downstream libraries unblock before LLVM finishes codegen.

`run` unpacks `/view/inputs.tar`, creates `<cargo-tmpdir>`, executes the test spec through `runner.rs`, and writes exit status to `/res/<id>.test`. `script-run` executes a third-party `build.rs`, captures stdout to `/res/stdout`, flags `/res/status` as `workspace` if any `cargo:rerun-if-changed` target resolves under `/src`, and writes a deterministic `/res/out.tar`. `links` scans `/src` for intra-workspace symlinks.

When `packageEnv` targets a package, `compile` and `run` re-apply the variables listed in `DAGGER_RUST_PACKAGE_ENV_KEYS` over plan-time `spec.env` and strip that control variable via `Command::env_remove` before spawning. When `tolerate=1` and a compile fails due to a missing path under `/src` (from `include_str!`, `#[path]`, `rust-embed`, or broken symlinks) or an upstream `<dep>/.outside` marker, `/w/unit` writes `<out>/.outside` and `<own_rel>\t<rel>` pairs to `/res/<id>.status` and exits `0` so the scheduler widens mounts and retries.

## Incremental determinism (`normalize_rlib`)

Shared `rustc -C incremental` embeds random session tokens into codegen-unit object names (`<crate>.<token>.rcgu.o`), which would otherwise defeat `KeyByContent` early cutoff and reproducibility audits. Those tokens appear only in 16-byte `ar` member headers, the GNU `//` long-filename table, and `lib.rmeta*` members. `normalize_rlib` edits `.rlib` archives in place, seeking past `.rcgu.o` payloads in O(metadata) time and streaming `//` and `lib.rmeta*` in 4 MiB chunks with a 256-byte overlap to zero every session token to same-length `'0'` bytes regardless of archive size.

## Per-test-case runner (`runner.rs`)

Running all tests inside one process allows `env::set_var`, `set_current_dir`, poisoned locks, or `abort()`/`SIGSEGV` to corrupt or kill sibling tests. For standard `libtest` binaries (`spec.kind == "run"` without `--list`, `--exact`, `--help`, or `--test-threads`), `runner.rs` enumerates cases via `--list --format terse` (falling back immediately to direct execution for doctests and `harness = false` targets) and executes each case in its own `setsid()` child process across a bounded worker pool (`DEFAULT_MAX_THREADS = 16`, overridable via `UNIT_TEST_THREADS`), draining stdout and stderr on dedicated reader threads to avoid 64 KiB pipe deadlocks.

To reap timeouts and orphaned grandchildren holding pipes open without PID-reuse races, the parent waits via `waitid(P_PID, pid, &mut info, WEXITED | WNOWAIT)`. Leaving the exited child unreaped pins its PID in the kernel table while `kill(-pid, SIGKILL)` terminates any stragglers past the timeout or 100 ms `PIPE_DRAIN_GRACE`; `child.wait()` reaps the zombie only after pipes reach EOF. On pass-1 failures, failing case names are written to `/res/failed` (`UNIT_TEST_FAILED_OUT`) so pass 2 re-runs only those cases via `UNIT_TEST_CASES_FILE` under full `/src`.
