# Try Dagger as a ripgrep maintainer

Start in a ripgrep checkout. You can run every Cargo check, select one
package, or deliberately break a test and see the failure. The recording
and timings use ripgrep commit `6892bc2b7efe5909cbbeec8f757ed2c4c76b1d30`.

We used the Dagger v1.0.0-beta.31 CLI and engine. To select that local engine, run

```sh
export DAGGER_ENGINE=image://registry.dagger.io/engine:v1.0.0-beta.31
```

## Initialize and install

From a ripgrep checkout:

```sh
cd ripgrep
dagger init
dagger module install --name rust https://github.com/grouville/dagger-rust@fix/v1-beta-readiness
```

The repository URL is the current host for the module. To try an unpublished
checkout, use its absolute local path in the install command instead.

Configure the installed module in `dagger.toml`:

```toml
[modules.rust.settings]
locked = true
```

Commit
`dagger.toml` and `dagger.lock`. The module runs in the pinned Rust image;
Rust does not need to be installed on the host.

## Check and build

```sh
dagger check --rust --check=check     # cargo check --workspace
dagger check --rust --check=fmt       # cargo fmt --all -- --check
dagger check --rust --check=clippy    # cargo clippy --workspace
dagger check --rust --check=test      # tests for all packages
dagger check --rust --check=build     # cargo build --workspace
```

The build is a check: it proves the workspace builds and writes nothing. To
get the binaries, export them:

```sh
dagger api call rust artifacts export --path target/dagger
target/dagger/debug/rg --no-config --version
target/dagger/debug/rg --no-config -n 'ripgrep' README.md
```

Run every check at once, including that `Cargo.lock` is current:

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
normal binary build.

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

The edited build recompiles only the `rg` crate: its edit reaches no other
crate, and third-party crates are untouched. It starts from the incremental
state of `HEAD`'s build of that crate. The unchanged call reuses the complete
Dagger result.

Export once when you want to run the new binary locally:

```sh
dagger api call rust dev-artifacts file --path debug/rg export --path target/demo/rg
DAGGER_RUST_DEMO=1 target/demo/rg --no-config --version
```

The binary must print `Hello from the Dagger demo`. Its normal behavior remains
unchanged when the demo environment variable is absent. Exporting copies the
binary from the engine to the host, which can take seconds even when the build
shows `CACHED`. Build-cache timing and export timing are separate.

## Break a matcher and catch it with an existing test

Start from the pinned ripgrep revision below, with a passing package check.

```sh
dagger check --rust --rust-crate=globset
```

In `crates/globset/src/glob.rs`, edit the body of
`GlobMatcher::is_match_candidate` to reject an empty candidate.

```rust
let path_bytes = &path.path;
!path_bytes.is_empty() && self.re.is_match(path_bytes)
```

Run the same check. Look for `glob::tests::matchrec6` in the failure.
The pattern `**` should match the empty string. Removing the empty-path
guard fixes the behavior while keeping a source change relative to HEAD.

```rust
let path_bytes = &path.path;
self.re.is_match(path_bytes)
```

```sh
dagger check --rust --rust-crate=globset
```

For a local Cargo comparison, time `cargo test --locked --package globset`
on the same edits with its target directory warm. For the broader workspace
comparison, use the following commands.

```sh
dagger check --rust --check=test
cargo test --locked --workspace
```

This runs the tests and doctests of all ten ripgrep workspace packages with
the lockfile enforced. Plain `cargo test` selects only the `ripgrep` package
in this repository. A `test result: ... finished in ...` line measures one
test executable after compilation. The command's elapsed time covers all
phases. Use `dagger check --rust --rust-crate=globset` to run only `globset`'s
tests and `dagger check -l --all --rust` to list all package checks.

An unchanged source tree reuses the complete successful check. After an edit,
each test binary and each crate's doctests are their own steps: only the crates
the edit reaches are recompiled, and only their tests run again. Tests of the
other crates are cache hits.

For regular artifacts exported elsewhere:

```sh
dagger api call rust artifacts export --path ./target/export
```

Live export times include writing the binary to the host. The reproducible
benchmark in [`bench/benchmark.py`](../bench/benchmark.py) times build
materialization with `sync`. Its pinned ripgrep revision is
`6892bc2b7efe5909cbbeec8f757ed2c4c76b1d30`.

## Watch the commands

To reproduce the recording, run `dagger check --rust --check=test` once.
Add this test at the end of ripgrep’s `tests/feature.rs`.

```rust
rgtest!(search_files_with_rs_extension, |dir: Dir, mut cmd: TestCommand| {
    dir.create("lib.rs", "hello");
    dir.create("notes.md", "hello");
    eqnice!("lib.rs\n", cmd.args(["--files", "-g", "*.rs"]).stdout());
});
```

```sh
git diff -- tests/feature.rs
dagger check --rust --check=test
```

The CLI reports a pass for each package. The note on the final frame
uses that invocation’s Dagger trace. Two application test programs ran.
The other nine packages reused all 21 of their test and doctest steps.
The rerun plays at its original speed. Recorded with module `0f2560b`
and Dagger beta.31. [Download the terminal recording](demo-check.cast)

<img src="demo-check.gif?v=ripgrep-test-cache" alt="A real ripgrep test edit. The trace records two test programs running and 21 test or doctest steps reused.">
