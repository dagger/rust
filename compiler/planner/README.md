# compiler/planner

`/w/planner` turns an unmodified Cargo invocation into a content-addressed compilation DAG without compiling workspace source code during planning. It is pure Rust `std` with zero external crates, compiled once per toolchain at `opt-level=2` (milliseconds at runtime).

## Cache firewall

`/w/planner` is mounted only into planning and traced workspace build-script containers, while `/w/unit` is mounted into every crate compile, third-party build script, and test container. Keeping their source trees strictly disjoint ensures changes to Cargo resolution, TOML parsing, or `ptrace` discovery never change `/w/unit`'s digest and never invalidate cached crate compiles or third-party build scripts.

## Unified recording and build-script resolution

Cargo owns workspace resolution, feature unification, target selection, and exact `rustc` flags. Planning runs Cargo over real manifests (`Cargo.toml`, `Cargo.lock`, `.cargo/config.toml`) and empty `.rs` stubs (`planner stub`), interposing four symlinks to `/w/planner`: `RUSTC_WRAPPER` (`/tmp/record`), `RUSTDOC` (`/tmp/record-rustdoc`), Cargo's target runner (`/tmp/record-runner`, rewritten to `run-custom` when compiled without `--test`), and stubbed `build_script_*` binaries (`/tmp/record-script`). Each invocation writes a canonical sorted-JSON `ActionSpec` under `/rec/actions/<stem>.json` and emits empty placeholder outputs so Cargo walks the entire graph without ever mounting workspace source files.

Because `build.rs` scripts can emit `cargo:rustc-cfg`, `cargo:rustc-env`, and generated files in `OUT_DIR`, planning runs via `planner plan <kind> wave-ext` first for third-party build scripts (never mounting workspace source) and then `planner plan <kind> wave` for workspace build scripts when any remain. Each pass calls `graph.rs:select_wave` to find every unanswered build script whose build-dependencies and upstream script outputs are settled. `Replay.ResolveBuildScripts` (`compiler/replay/build_scripts.go`) compiles and executes each ready script in its own isolated container, archives `OUT_DIR` by content digest, and feeds cached stdout and stderr back into `/answers/<key>` for the next pass. Once no unanswered build scripts remain, `plan.rs` and `graph.rs` emit topologically ordered `plan.json` and `detached.json` (the maximal downward-closed subset of workspace-independent third-party `lib` units compiled by `Replay.CompileDependencies`, keyed purely by its own content digest).

## Zero-config build.rs read discovery

Workspace build scripts frequently read files without emitting `cargo:rerun-if-changed` or probe optional paths that do not exist yet. Mounting the entire workspace would bust that script's cache on every unrelated edit.

On Linux (`x86_64` and `aarch64`), `compiler/replay` executes each workspace build script (and any third-party build script whose `cargo:rerun-if-changed` resolves under `/src`) via `/w/planner script-run`, which invokes `/w/planner trace` over a narrow mount containing only that package's manifest, script root, and configured `extraInputs`. `trace.rs` traces the script and all forked, cloned, and execed descendants via `ptrace`, intercepting `open`, `openat`, `openat2`, `stat`/`lstat`/`newfstatat`/`statx`, `access`/`faccessat`/`faccessat2`, `readlink`/`readlinkat`, `chdir`, `execve`/`execveat`, and `getdents`/`getdents64` on syscall entry so both existing reads and negative `ENOENT` probes are recorded before the kernel returns. It tracks per-TID entry/exit parity across `PTRACE_EVENT_EXEC` (handling Linux non-leader-thread TID-to-TGID transitions via `PTRACE_GETEVENTMSG`) and serializes log appends with `flock(LOCK_EX)`. If `ptrace` is blocked (`EPERM`/seccomp), it emits `UNSUPPORTED` and `compiler/replay` falls back to mounting full `/src` for that single script.

When native macOS containers arrive, macOS will provide the same `SCRIPT`/`DIR`/`PATH`/`UNSUPPORTED` discovery stream via a deny-default `sandbox-exec` (Seatbelt) profile permitting only the script's current narrow view (`CARGO_MANIFEST_DIR`, `OUT_DIR`, toolchain, and `extraInputs`) and logging any denied read or probe back into `plan_inputs.rs`. Neither `plan.rs` nor `plan_inputs.rs` depends on `ptrace` mechanics.

`plan_inputs.rs` merges each script's trace and `cargo:rerun-if-changed` directives into minimal mount globs (emitting both `!path` and `!path/**` for `ENOENT` probes, following intra-workspace symlinks up to depth 8, and widening to the package directory when a script declares neither `rerun-if-changed` nor `rerun-if-env-changed`).

## Outputs and invariants

Under `/rec/actions/`, the planner writes `<stem>.json` specs, `plan.json`, `detached.json`, `wave.json`, and deterministic POSIX/GNU tarballs in `views/<sha256>.tar` (`uid=0`, `gid=0`, `mtime=0`, sorted paths, GNU LongLink for >100-byte names). Every unit must own a unique `--out-dir` under `/t` ending in `/out`, and `@file` response files are rejected so hidden inputs cannot bypass the DAG. `registry.rs` extracts locked crates.io checksums only when Cargo config does not override registries, sources, or proxies, while allowing benign `[net]` keys (`git-fetch-with-cli`, `offline`, `retry`).

Each `Unit` carries three pre-computed fields derived from the emitted `ActionSpec` so `compiler/replay` never parses command strings: `commandHash` (64-char lowercase hex SHA-256 over `"dir\0" + dir + "\0out\0" + out + "\0argv\0" + join(argv, "\0") + "\0env\0" + join(sorted "k=v", "\0")`), `optLevel` (last `-C`/`--codegen` `opt-level=X`, or `""`), and `lto` (bool from last `-C`/`--codegen` `lto[=mode]`, honoring `off|no|false|n`).
