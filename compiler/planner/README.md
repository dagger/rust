# compiler/planner

`/w/planner` turns an unmodified Cargo invocation into a content-addressed compilation DAG without compiling workspace source code during planning. It is pure Rust `std` with zero external crates, compiled once per toolchain at `opt-level=0` (~1 s cold, milliseconds at runtime).

## Cache firewall

`/w/planner` is mounted only into planning containers, while `/w/unit` is mounted into every crate compile and test container. Keeping their source trees strictly disjoint ensures changes to Cargo resolution, TOML parsing, or `ptrace` discovery never change `/w/unit`'s digest and never invalidate cached crate compiles.

## Two-phase recording and waves

Cargo owns workspace resolution, feature unification, target selection, and exact `rustc` flags. Planning runs Cargo over real manifests (`Cargo.toml`, `Cargo.lock`, `.cargo/config.toml`) and empty `.rs` stubs (`planner stub`), interposing four symlinks to `/w/planner`: `RUSTC_WRAPPER` (`/tmp/record`), `RUSTDOC` (`/tmp/record-rustdoc`), Cargo's target runner (`/tmp/record-runner`, rewritten to `run-custom` when compiled without `--test`), and stubbed `build_script_*` binaries (`/tmp/record-script`). Each invocation writes a canonical sorted-JSON `ActionSpec` under `/rec/actions/<stem>.json` and emits empty placeholder outputs so Cargo walks the entire graph.

Because `build.rs` scripts can emit `cargo:rustc-cfg`, `cargo:rustc-env`, and generated files in `OUT_DIR`, planning runs in waves. During `wave` passes, `graph.rs` selects external build scripts whose dependencies are settled so `compiler/replay` can execute them in isolated steps and feed deterministic `OUT_DIR` archives and `/answers/<key>` stdout back into Cargo, while pre-serving external crates needed by workspace build scripts under `/built/`. During `partial`/`full` passes, Cargo builds and runs workspace build scripts against a narrowed workspace view, and `plan.rs` + `graph.rs` emit topologically ordered `plan.json` and `detached.json` (the maximal downward-closed subset of workspace-independent third-party `lib` units, keyed purely by its own content digest).

## Zero-config build.rs read discovery

Workspace build scripts frequently read files without emitting `cargo:rerun-if-changed` or probe optional paths that do not exist yet. Mounting the entire workspace would bust planning on every unrelated edit.

On Linux (`x86_64` and `aarch64`), `record.rs` wraps compiled workspace `build_script_*` binaries with `/w/planner trace`. `trace.rs` traces the script and all forked, cloned, and execed descendants via `ptrace`, intercepting `open`, `openat`, `openat2`, `stat`/`lstat`/`newfstatat`/`statx`, `access`/`faccessat`/`faccessat2`, `readlink`/`readlinkat`, `chdir`, `execve`/`execveat`, and `getdents`/`getdents64` on syscall entry so both existing reads and negative `ENOENT` probes are recorded before the kernel returns. It tracks per-TID entry/exit parity across `PTRACE_EVENT_EXEC` (handling Linux non-leader-thread TID-to-TGID transitions via `PTRACE_GETEVENTMSG`) and serializes log appends with `flock(LOCK_EX)`. If `ptrace` is blocked (`EPERM`/seccomp), it emits `UNSUPPORTED` and `plan_inputs.rs` safely falls back to `full` planning.

When native macOS containers arrive, macOS will provide the same `SCRIPT`/`DIR`/`PATH`/`UNSUPPORTED` discovery stream via a deny-default `sandbox-exec` (Seatbelt) profile permitting only the current narrow planning view (`CARGO_MANIFEST_DIR`, `OUT_DIR`, toolchain, and `extraInputs`) and logging any denied read or probe back into `plan_inputs.rs`. Neither `plan.rs` nor `plan_inputs.rs` depends on `ptrace` mechanics.

`plan_inputs.rs` merges traces, depfiles, and `cargo:rerun-if-changed` directives into minimal mount globs (emitting both `!path` and `!path/**` for `ENOENT` probes, following intra-workspace symlinks up to depth 8, and excluding nested workspace members).

## Outputs and invariants

Under `/rec/actions/`, the planner writes `<stem>.json` specs, `plan.json`, `detached.json`, `wave.json`, and deterministic POSIX/GNU tarballs in `views/<sha256>.tar` (`uid=0`, `gid=0`, `mtime=0`, sorted paths, GNU LongLink for >100-byte names). Every unit must own a unique `--out-dir` under `/t` ending in `/out`, and `@file` response files are rejected so hidden inputs cannot bypass the DAG. `registry.rs` extracts locked crates.io checksums only when Cargo config does not override registries, sources, or proxies, while allowing benign `[net]` keys (`git-fetch-with-cli`, `offline`, `retry`).

Each `Unit` carries three pre-computed fields derived from the emitted `ActionSpec` so `compiler/replay` never parses command strings: `commandHash` (64-char lowercase hex SHA-256 over `"dir\0" + dir + "\0out\0" + out + "\0argv\0" + join(argv, "\0") + "\0env\0" + join(sorted "k=v", "\0")`), `optLevel` (last `-C`/`--codegen` `opt-level=X`, or `""`), and `lto` (bool from last `-C`/`--codegen` `lto[=mode]`, honoring `off|no|false|n`).
