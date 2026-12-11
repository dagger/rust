# `compiler/planner`

`/w/planner` turns an unmodified Cargo invocation into a content-addressed compilation DAG without ever compiling workspace source code during planning.

It is compiled once per toolchain directly with `rustc --edition=2021 -C opt-level=0` from pure Rust `std` — zero external crates, zero network, zero Python or shell runtime dependencies. Compiling at `opt-level=0` keeps cold helper builds ~1 s while planning itself runs in a few milliseconds.

---

## 1. The Cache Firewall (`/w/planner` vs `/w/unit`)

`/w/planner` and `/w/unit` are deliberately separate binaries built from disjoint source directories:

- `/w/planner` is mounted **only** into planning containers.
- `/w/unit` is mounted into every crate compile and test execution container.

Changing planning logic, `Cargo.toml` parsing, or `ptrace` discovery changes only `/w/planner`'s digest. Cached third-party crates, workspace compiles, and passing test binaries stay untouched. Never share source files across this boundary.

---

## 2. Two-Phase Planning Model

Cargo owns resolution (workspace layout, feature unification, target triples, `build.rs` directives, exact `rustc` flags). Dagger owns execution and caching.

Planning splits into two phases so editing any `.rs` file skips Cargo entirely:

### Phase A — Recording (`record.rs`)

The planner runs Cargo over real manifests (`Cargo.toml`, `Cargo.lock`, `.cargo/config.toml`) and empty `.rs` stubs (`planner stub`), interposing four symlinks to `/w/planner`:

| Symlink | Hook | Recorded `kind` |
| --- | --- | --- |
| `/tmp/record` | `RUSTC_WRAPPER` | `rustc` |
| `/tmp/record-rustdoc` | `RUSTDOC` | `rustdoc` |
| `/tmp/record-runner` | `target."cfg(all())".runner` | `run` (rewritten to `run-custom` when compiled without `--test`) |
| `/tmp/record-script` | stubbed `build_script_*` binary | `script` |

Each invocation writes one canonical sorted-JSON `ActionSpec` (`{"argv", "cwd", "env", "kind"}`) under `/rec/actions/<stem>.json`, strips transient launcher/tracing environment variables (`OWN`, `OWN_PREFIXES`, and `LAUNCHER` unless a crate reads them), and emits empty placeholder artifacts (`.d`, `.rmeta`, `.rlib`, `.so`, `.a`, stub binaries) so Cargo advances through the full build graph.

### Phase B — Wave & Final Graph Construction (`plan.rs`, `graph.rs`)

Build scripts (`build.rs`) can alter downstream compiler flags (`cargo:rustc-cfg`, `cargo:rustc-env`) and generate code in `OUT_DIR`, so Cargo cannot finish planning until they answer:

1. **Wave passes (`coverage = wave`):** `graph::select_wave` partitions unanswered build scripts. External build scripts whose transitive dependencies are all external and settled run in isolated Dagger steps (`WavePlan.scripts`), and their `OUT_DIR`s are archived deterministically (`<key>.tar`) and replayed via `/answers/<key>`. Any external crates needed to compile workspace build scripts are pre-built once (`WavePlan.serve`) and symlinked from `/built/`.
2. **Project pass (`coverage = partial | full`):** Once only workspace build scripts remain, Cargo compiles and executes them against a minimal workspace view. `plan.rs` reads `cargo.jsonl`, `.d` dep-info files, and recorded specs, then `graph::order_units` and `graph::detach_units` produce:
   - `plan.json` — full topologically ordered DAG of typed `Unit`s.
   - `detached.json` — maximal downward-closed subset of third-party `lib` units with zero workspace reads (`external && lib && !clippy && view.is_empty()` and all deps detached). Keyed purely by `detached.json`'s content hash, so third-party builds are shared across branches and unaffected by workspace edits.

---

## 3. Zero-Config `build.rs` Discovery (`trace.rs` & `plan_inputs.rs`)

A workspace `build.rs` often reads files without emitting `cargo:rerun-if-changed` (or probes optional paths that do not exist yet, like `.git/HEAD` or optional config overrides). Mounting the entire workspace into planning would invalidate Cargo planning on every unrelated `README.md` or doc edit.

### Linux (`ptrace`, `x86_64` and `aarch64`)

When `record.rs` compiles a real workspace `build_script_*` binary, it wraps the executable with `/w/planner trace`. `trace.rs` traces the script and all forked/cloned/execed descendants via `ptrace`:

- Intercepts path and directory syscalls (`open`, `openat`, `openat2`, `stat`/`lstat`/`newfstatat`/`statx`, `access`/`faccessat`/`faccessat2`, `readlink`/`readlinkat`, `chdir`, `execve`/`execveat`, `getdents`/`getdents64`) on syscall entry — capturing both existing reads and negative `ENOENT` probes before the kernel returns.
- Tracks per-TID syscall entry/exit parity across `PTRACE_EVENT_EXEC` (handling Linux's non-leader-thread TID-to-TGID reassignment via `PTRACE_GETEVENTMSG`) and guards concurrent appends with `flock(LOCK_EX)`.
- Records `DIR\t/src/...` for directory listings/opens (`O_DIRECTORY`, `getdents*`) and `PATH\t/src/...` for file probes.
- If `ptrace` is unavailable (`EPERM` / seccomp) or the arch is unsupported, emits `UNSUPPORTED` and execs the script directly; `plan_inputs.rs` falls back cleanly to mounting the full workspace (`full`).

`plan_inputs.rs` (`narrow_needed`) combines traced accesses, depfiles, and `cargo:rerun-if-changed` directives into minimal mount globs (including both `!path` and `!path/**` for `ENOENT` probes so creating either later busts the cache, following intra-workspace symlinks up to depth 8, and excluding nested workspace members).

### Future macOS Contract (`sandbox-exec` / Seatbelt)

When native macOS containers arrive, macOS will fulfill the exact same `PATH`/`DIR`/`UNSUPPORTED` discovery contract without `ptrace`:

- Run workspace `build.rs` under a deny-default Seatbelt profile (`sandbox-exec`) permitting reads only within the current narrow planning view (`CARGO_MANIFEST_DIR` + `OUT_DIR` + toolchain + declared `extraInputs`).
- Any read or negative probe outside the view is denied and logged with the exact attempted path, feeding directly into the same `plan_inputs.rs` widening loop (or pre-declared upfront via `extraInputs` for zero extra rounds).
- Neither `plan.rs` nor `plan_inputs.rs` depends on `ptrace` mechanics — only on the line-oriented `SCRIPT` / `DIR` / `PATH` / `UNSUPPORTED` trace stream.

---

## 4. Outputs & Key Invariants

### Output files under `/rec/actions/`

| Artifact | Purpose |
| --- | --- |
| `<stem>.json` | Canonical sorted-JSON `ActionSpec` for one compiler, runner, or doctest invocation. |
| `plan.json` | Typed `Plan`: `{crates, prebuilt, supported, units}` in dependency-first topological order. |
| `detached.json` | Typed `DetachedPlan`: `{crates, prebuilt, reads, units}` for workspace-independent third-party crates. |
| `wave.json` | Typed `WavePlan`: `{crates, prebuilt, scripts, serve, supported, units}` for one bootstrap wave. |
| `views/<sha256>.tar` | Deterministic POSIX/GNU tar (`uid=0`, `gid=0`, `mtime=0`, sorted entries, GNU LongLink `L`/`K` for >100-byte UTF-8 paths) of generated inputs or unpinned git/path crate sources. |

### Pre-computed unit metadata (`commandHash`, `optLevel`, `lto`)

Every `Unit` in `plan.json` (and `wave.json` / `detached.json`) carries three pre-computed fields derived from the emitted `ActionSpec` (after stripping `LAUNCHER` vars on external plain `rustc` units) so `compiler/replay` never scrapes command strings with substring heuristics:

- **`commandHash`**: 64-char lowercase hex SHA-256 over the exact NUL-delimited canonical byte sequence:
  ```text
  "dir\0" + dir + "\0out\0" + out + "\0argv\0" + join(argv, "\0") + "\0env\0" + join(sorted "k=v", "\0")
  ```
  `compiler/replay` mixes the toolchain key with `commandHash` to derive each workspace crate's `rustc -C incremental` `CacheVolume` key.
- **`optLevel`**: value of the last `-C opt-level=X`, `-Copt-level=X`, or `--codegen[=]opt-level=X` flag in `argv[1..]` (`"0"`, `"1"`, `"2"`, `"3"`, `"s"`, `"z"`), or `""` if unset.
- **`lto`**: boolean from the last `-C lto` / `-Clto` / `-C lto=<mode>` flag in `argv[1..]` (`true` for bare `lto` or `fat|thin|yes|true|y`, `false` if unset or overridden by `off|no|false|n`).

### Determinism & Safety Invariants

- **Strict output ownership:** Every unit's `--out-dir` must be unique, under `/t`, and end in `/out`. Response files (`@file`) in compiler args are rejected so hidden input paths cannot escape the DAG.
- **Benign Cargo config allowlist (`registry.rs`):** `Cargo.lock` crates.io checksums are used only when Cargo config/env does not override registries, sources, or HTTP proxies; benign `[net]` keys (`git-fetch-with-cli`, `offline`, `retry`) are allowed.
- **No silent under-approximation:** Any `UNSUPPORTED` trace, symlink escaping `/src`, or directory scan of `/src` itself forces a safe fallback to `full` planning.

---

## 5. Module Map

| File | Responsibility |
| --- | --- |
| `main.rs` | CLI & `argv[0]` symlink dispatch (`plan`, `stub`, `fetch`, `registry`, `registry-cache`, `script-cache`, `trace`) |
| `record.rs` | `RUSTC_WRAPPER`, `RUSTDOC`, runner, and build-script recorder; placeholder emission; build-script `trace` wrapping |
| `trace.rs` | Linux `ptrace` tracer (`x86_64` & `aarch64`) for `build.rs` and child processes |
| `schema.rs` | Typed wire schemas (`Plan`, `WavePlan`, `DetachedPlan`, `Unit`, `UnitKind`, `CrateRef`, etc.) and `JsonWriter` serialization |
| `plan.rs` | Cargo artifact/depfile ingestion, canonical `commandHash`/`optLevel`/`lto`, wave/project pass orchestration |
| `graph.rs` | DAG topology (`topo_sort`), reachability (`closure`, `holding`), `select_wave`, `detach_units` |
| `plan_inputs.rs` | `CoverageSet` and `NarrowCollector` translating traces, depfiles, and `rerun-if-changed` into narrow mount globs |
| `package_files.rs` | `Cargo.toml` `package.include` glob evaluation and workspace inheritance |
| `script_cache.rs` | Cross-command caching and restoration of genuinely compiled build-script units |
| `registry.rs` | `Cargo.lock` crates.io checksum extraction and config/env safety checks |
| `json.rs`, `toml.rs`, `sha256.rs`, `tar.rs` | Zero-dependency RFC-8259 JSON parser & streaming `JsonWriter`, TOML parser, FIPS 180-4 SHA-256, deterministic GNU tar writer |
| `tests.rs` | Native `rustc --test` unit test suite |
