# Rust module reference

## Commands

Run these from the Cargo workspace root.

| Command | What it does |
|---|---|
| `dagger check --rust` | Run every check, including `fmt.stale` and `lockfile.stale`. |
| `dagger check -l --all --rust` | List checks and package names. |
| `dagger check --rust --check=check` | Type-check with `cargo check --workspace`. |
| `dagger check --rust --check=clippy` | Run Clippy under your project’s lint policy. |
| `dagger check rust/fmt/stale` | Check formatting staleness against `cargo fmt --all`. |
| `dagger check --rust --check=test` | Run workspace unit tests, integration tests and doctests. |
| `dagger check --rust --rust-crate=NAME` | Test one package. Repeat the flag to test several. |
| `dagger api call rust build` | Build the workspace in the engine (`cargo build`, discarding outputs). |
| `dagger generate --rust -y` | Format Rust sources (`cargo fmt --all`) and update `Cargo.lock`. |
| `dagger generate --rust --generator=fmt -y` | Format Rust sources in-place without touching `Cargo.lock`. |
| `dagger generate --rust --generator=lockfile -y` | Write or update `Cargo.lock` alone. |
| `dagger api call rust artifacts export --path ./target/dagger` | Build and export binaries and libraries. |
| `dagger api call rust binary --name NAME export --path ./NAME` | Build and export one compiled binary. |
| `dagger api call rust run --name NAME --args ARG1,ARG2` | Build and run a workspace binary inside the toolchain container. |
| `dagger api call rust doc` | Build workspace API documentation (`cargo doc --no-deps`). |
| `dagger api call rust bench` | Build and run workspace benchmarks (`--no-run` to compile only). |
| `dagger api call rust audit` | Build twice from clean across a 1 s clock tick and fail on any non-deterministic artifact SHA-256. |
| `dagger api call rust dev-artifacts export --path ./target/dagger` | Alias for `artifacts`. |

Use `sync` in place of `export --path …` to build inside the engine and time
the build without transferring the files to your machine.

Failed checks show Cargo’s diagnostics or the failing assertion. For
successful checks, use `--progress=plain -vvv` to see warnings, or set
`denyWarnings = true` to make warnings in your project fail the check.

## How caching works

Cargo decides what to compile and which tests to run. Dagger records those
commands, then gives each build or test the files it needs. Each result lives
in the engine’s cache, where another client on the same engine can reuse it.

| Cached work | What makes it run again |
|---|---|
| Toolchain and installed packages | The image, project toolchain file, components or system packages change. |
| Downloaded crates from crates.io | A different crate name, version or lockfile checksum. Cargo handles registry overrides and other sources. |
| Cargo’s plan and generated files | The requested command, selected packages, manifests, target, toolchain, source layout or watched build-script inputs change. |
| One compiler invocation | Its command, environment, visible sources, generated files or dependency file contents change. |
| One test program | Its executable, helper binaries, dynamic libraries, arguments, environment or visible fixtures change. Rustdoc has its own step for doctests. |
| Formatting and lockfile checks | Formatting sees the workspace. Lockfile resolution sees manifests, configuration and the lockfile. |

When a library compiles again, an unchanged output can keep downstream work
cached. A compiler invocation that only needs `.rmeta` can reuse it when
the linked archive changes. A test can reuse its result when its executable
and runtime inputs are identical.

<img src="plan.svg" alt="Cargo’s compiler commands become Dagger steps. The compiled parser library is reused by the CLI tests and the parser integration tests.">

An edit to the CLI in the diagram changes its source and test program.
The parser library and its tests can stay cached. Switching from both
packages to the CLI asks Cargo for a new plan. Cargo can change features or
the compiler environment for a library that becomes a dependency. Identical
downloads, compiler inputs and test inputs can still reuse their results.

Cargo runs build scripts while it prepares the plan. The module keeps the
files a script generated, its instructions to Cargo and Cargo’s freshness
records. Later commands for the same selection can reuse those units from
the build plan. Cargo decides whether each one is still usable. If a script
needs a wider view of the workspace, the planner reruns it with the real
sources. [What happens when fd switches commands](benchmarks.md#switching-commands-on-fd)

The `crates` collection has one test check per Cargo package. Select
several packages to plan and prepare their binaries together. Each test
binary and doctest runs in its own cached step. If preparation fails,
the module retries by package so other results can still appear.

Both artifact commands build the working tree. Commit an already-built
edit and they can reuse the same compiler results.

## Will it work in my workspace?

Put `Cargo.toml` at Dagger’s workspace root. In a monorepo, use the Cargo
subtree as the workspace. The default engine image runs Debian bookworm on
Linux (amd64 or arm64). Your build dependencies must be available inside that image.

| What Cargo needs | What Dagger does |
|---|---|
| Separate output directories for compiler invocations, and a build plan the module can replay | Caches crate builds and test results individually. Verified with ripgrep, fd and Serde on the default toolchain. |
| A shared compiler output directory, a custom Cargo runner or compiler wrapper, or a build script the planner cannot replay | Runs one Cargo command for the requested action and caches the result. The tests exercise the shared-directory path with Cargo 1.90. |
| Arbitrary reads outside a package, such as fixtures in a sibling package or build scripts that omit inputs from their `rerun-if-changed` rules | Set `perCrate = false` to give Cargo the whole workspace for the action. |

Ignored files stay outside the build, except for `Cargo.lock`. With
`--progress=plain -vvv`, a per-crate test run shows `/w/unit compile` and
`/w/unit run` in its trace. The fallback runs one `cargo test` for the selected
packages, so Cargo resolves their features together. If that command fails,
the selected checks show the shared Cargo diagnostic.

## Which Rust version runs?

A `rust-toolchain.toml` or `rust-toolchain` at `cargoDir` or an ancestor up to the workspace root tells rustup which toolchain to use inside the engine. With no file, Cargo uses the configured image’s default toolchain, Rust 1.100.1 by default. The laptop’s installed toolchain and local rustup overrides live outside the engine. `rust-version` in `Cargo.toml` declares a minimum version that Cargo enforces. When `target` is set, the module adds it via `rustup target add` if not already installed. [rustup toolchain selection](https://rust-lang.github.io/rustup/overrides.html) · [Cargo’s rust-version field](https://doc.rust-lang.org/cargo/reference/rust-version.html)

## Settings

Set these under `[modules.rust.settings]` in `dagger.toml`.

| Setting | Default | Meaning |
|---|---|---|
| `image` | Rust 1.100.1 on Debian bookworm, pinned by digest | Container image for the toolchain. |
| `base` | unset | Optional pre-built toolchain `Container` (overrides `image` for programmatic callers supplying custom tools). |
| `locked` | `false` | Pass `--locked` to Cargo. |
| `perCrate` | `true` | Cache crate builds and test results separately. |
| `incremental` | `true` | Enable `rustc -C incremental` for workspace crates backed by a shared `CacheVolume` (`CacheSharingMode.SHARED`). Third-party crates and release/LTO builds stay non-incremental. |
| `extraPackages` | `[]` | Extra Debian packages such as `cmake` or `libssl-dev`. |
| `cargoProfile` | Cargo’s default for the command | Pass `--profile`. |
| `target` | Cargo’s default target | Pass `--target` and ensure the rustup target is installed. |
| `features` | `[]` | Features to enable. Use `package/feature` in a workspace. |
| `allFeatures` | `false` | Pass `--all-features`. |
| `noDefaultFeatures` | `false` | Pass `--no-default-features`. |
| `cargoDir` | `""` | Workspace-relative subdirectory to run Cargo from, resolving the nearest `rust-toolchain.toml` and `.cargo/config.toml` up to the root. |
| `packages` | `[]` | Subset of workspace package names for `check`, `clippy`, `build`, `artifacts`, `binary`, `test`, and `doc` (`--workspace` when empty). |
| `bin` | unset | Binary target (`--bin <name>`) for `check`, `clippy`, `build`, and `artifacts`. |
| `clippyArgs` | `[]` | Extra lint flags passed after `--` to `cargo clippy`. |
| `clippyConfDir` | unset | Workspace-relative directory containing `clippy.toml` (`CLIPPY_CONF_DIR`). |
| `denyWarnings` | `false` | Fail compiler and Clippy warnings in your code, including cached warnings. |
| `testRetries` | `0` | Retries per failing test case in compiled `libtest` binaries (only failing cases re-run). Changing this recompiles nothing. |
| `testTimeoutSeconds` | `0` | Hard per-test-case timeout in seconds (`0` disables). Kills the test's process group (`setsid` + `SIGKILL`) on timeout. Changing this recompiles nothing. |
| `testFilter` | unset | Optional substring filter selecting which test cases run. Changing this recompiles nothing. |
| `linker` | unset | Fast ELF linker (`"mold"` or `"lld"`). Installs the linker package and appends `-C link-arg=-fuse-ld=<linker>` via Cargo config without overriding project rustflags. |
| `extraInputs` | `[]` | Extra workspace paths a package reads outside its directory (`"<package>:<path>"`, e.g. `["app:../fixtures"]`). Mounted upfront on narrow planning, compile, and test steps. |
| `unifyFeatures` | `true` | Unify dependency features across the workspace during single-crate `--rust-crate` runs so workspace and single-crate checks share the same Cargo plan and compiled dependencies. Automatically falls back to isolated `--package` planning on feature incompatibility. |
| `unifyExclude` | `[]` | Extra packages excluded from workspace feature unification upfront (e.g. WASM or `no_std` roots) to skip even the fallback retry. Non-default members omitted from `[workspace].default-members` are also excluded automatically. |
| `packageEnv` | `[]` | Scoped per-package env vars (`"<package>[@<profile>]:<KEY>=<VALUE>"`, e.g. `["app@release:COMMIT_SHA=abc"]`). Changing a value recompiles only the matching package and skips Cargo planning. |
| `packageApt` | `[]` | Scoped per-package Debian packages (`"<pkg1>[,<pkg2>]:<apt1>[,<apt2>]"`, e.g. `["proto:protobuf-compiler", "zstd-sys:cmake,pkg-config"]`). Derives one cached `apt-get install` layer per unique sorted package set on top of `toolchain`, leaving sibling and unrelated third-party crates untouched. |
| `gitCredentials` | unset | `Secret` for private HTTP/HTTPS Git dependencies: standard `git-credentials` lines (`https://user:token@host[/path]`, one per host) or a single bare token (scoped to `https://github.com` as `x-access-token`). Mounted only during dependency fetch and sealed behind a content-addressed archive so rotating short-lived tokens preserves all downstream caches and never exposes credentials to `build.rs`, recorded specs, or tests. |

### Programmatic scoped tools (`withPackageTool`)

Programmatic callers can attach pinned binary or asset directories to specific workspace or third-party packages without mutating the shared `toolchain`:

```dang
rust.withPackageTool(
  packages: ["proto"],
  name: "protoc",
  tool: protocDir,
  bin: "bin",           # optional, default "bin"; set "" to skip PATH
  envVar: "PROTOC_BIN", # optional; sets <envVar>=/tools/<name>/<bin> (or /tools/<name> when bin is "")
).check(ws)
```

`tool` is mounted read-only at `/tools/<name>` only on the named packages' build scripts, compiles, tests, and `run` containers, prepending `/tools/<name>/<bin>` to `PATH`. Unrelated sibling crates and unrelated third-party crates keep the untouched `toolchain` and incur zero cache invalidation.
