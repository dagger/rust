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

## Show the cache

Build a development binary, then run exactly the same command again:

```sh
dagger api call rust dev-artifacts file --path debug/rg export --path target/demo/rg
dagger api call rust dev-artifacts file --path debug/rg export --path target/demo/rg
```

The second call reuses the unchanged Dagger result. Development builds use a
separate cache lane, so their first build populates that lane even if regular
artifacts were built earlier.

Now edit `crates/core/main.rs` in your editor. Add an observable line inside
`fn main()`, for example:

```rust
eprintln!("Hello from the Dagger demo");
```

Rebuild with the same command and execute the result:

```sh
dagger api call rust dev-artifacts file --path debug/rg export --path target/demo/rg
target/demo/rg --no-config --version
```

The rebuild uses the warm Cargo and rustc incremental caches. Run it unchanged
again to see the edited result reused. Restore your edit and repeat the build
to reuse the original result.

For regular artifacts exported elsewhere:

```sh
dagger api call rust artifacts export --path ./target/export
```

Live export times include writing the binary to the host. The reproducible
benchmark in `bench/erik_builds.py` separates export and verification from the
timed build. Its pinned ripgrep revision is
`6892bc2b7efe5909cbbeec8f757ed2c4c76b1d30`.
