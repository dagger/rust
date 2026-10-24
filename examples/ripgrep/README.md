# Try Dagger as a ripgrep maintainer

This walkthrough uses direct Dagger commands. The normal module runs Cargo
with Dagger cache volumes; `dev-artifacts` also enables rustc incremental
compilation. It does not use the experimental per-crate compiler cache.

Use a matching Dagger beta.21 CLI and engine. For a local engine selected by
the CLI, set:

```sh
export DAGGER_ENGINE=image://registry.dagger.io/engine:v1.0.0-beta.21
```

## Initialize and install

From a ripgrep checkout:

```sh
cd ripgrep
dagger init
dagger module install --name rust https://github.com/grouville/dagger-rust
```

The repository URL is the current host for the module. To try an unpublished
checkout, use its absolute local path in the install command instead.

Configure the installed module in `dagger.toml`:

```toml
[modules.rust]
source = "https://github.com/grouville/dagger-rust"
legacy-default-path = true

[modules.rust.settings]
locked = true
cacheKey = "ripgrep"
```

Keep the local source path if you installed a local checkout. Commit
`dagger.toml` and `dagger.lock`. The module runs in the pinned Rust image;
Rust does not need to be installed on the host.

## Check and build

```sh
dagger check --rust --check=check     # cargo check --workspace
dagger check --rust --check=fmt       # cargo fmt --all -- --check
dagger check --rust --check=clippy    # cargo clippy --workspace
dagger check --rust --check=test      # cargo test --workspace
```

Build and write the final artifacts into the workspace:

```sh
dagger generate --rust -y
target/dagger/debug/rg --no-config --version
target/dagger/debug/rg --no-config -n 'ripgrep' README.md
```

After generating, run every check, including generated-artifact freshness:

```sh
dagger check --rust
```

## Edit, fail a lint, fix it, and see the cache

A misspelled word in a comment is valid Rust. It changes the build input, but
Clippy does not check English spelling and tests should still pass.

Start with a passing check and a development build:

```sh
dagger check --rust --check=clippy
dagger api call rust dev-artifacts sync
```

Use `sync` for these timings. It builds in the engine and finishes with a
Dagger object ID. It does not download a binary. The unchanged second call
should show `CACHED`:

```sh
dagger api call rust dev-artifacts sync
```

Use a behavior change in code compiled into `rg`. Files under
`crates/globset/benches` are separate benchmark targets and are not part of the
normal binary build. Comment-only edits can leave the resulting executable
byte-identical. The generator writes only changed artifacts, so an unchanged
file modification time does not establish whether Cargo ran.

Edit `crates/core/main.rs` in your editor. Add this helper above `main`:

```rust
#[deny(clippy::needless_return)]
fn demo_message() -> &'static str {
    return "Hello from the Dagger demo";
}
```

Add these lines at the start of the existing `main` body, keeping its other
code:

```rust
if std::env::var_os("DAGGER_RUST_DEMO").is_some() {
    eprintln!("{}", demo_message());
}
```

Now run Clippy again. It must fail with an unneeded `return` error. The local
`deny` attribute makes this example an error without changing the project's
other warning settings:

```sh
dagger check --rust --check=clippy
```

Fix the helper in your editor:

```rust
#[deny(clippy::needless_return)]
fn demo_message() -> &'static str {
    "Hello from the Dagger demo"
}
```

Check the fix, rebuild, and repeat unchanged:

```sh
dagger check --rust --check=clippy
dagger api call rust dev-artifacts sync
dagger api call rust dev-artifacts sync
```

The edited build uses Cargo's warm compilation cache. The unchanged call reuses
the complete Dagger result. Development builds have a separate cache lane from
regular artifacts, so each lane's first build must populate its own state.

Export once when you want to run the new binary locally:

```sh
dagger api call rust dev-artifacts file --path debug/rg export --path target/demo/rg
DAGGER_RUST_DEMO=1 target/demo/rg --no-config --version
```

The binary must print `Hello from the Dagger demo`. Its normal behavior remains
unchanged when the demo environment variable is absent. Exporting copies the
binary from the engine to the host, which can take seconds even when the build
shows `CACHED`. Build-cache timing and export timing are separate.

## Understand test timings

```sh
dagger check --rust --check=test
```

This runs `cargo test --workspace --locked`, including all ten ripgrep workspace
packages and their doctests. Plain `cargo test` selects only the `ripgrep`
package in this repository. A `test result: ... finished in ...` line measures
one test executable, after compilation; the command's elapsed time includes
all phases.

An unchanged source tree can reuse the complete successful check. Any source
edit, including a comment, invalidates that result. Cargo then recompiles what
it considers stale and reruns the selected tests and doctests; this module does
not cache individual test results.

For regular artifacts exported elsewhere:

```sh
dagger api call rust artifacts export --path ./target/export
```

Live export times include writing the binary to the host. The reproducible
benchmark in `bench/erik_builds.py` separates export and verification from the
timed build. Its pinned ripgrep revision is
`6892bc2b7efe5909cbbeec8f757ed2c4c76b1d30`.
