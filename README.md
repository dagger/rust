Run your Cargo workspace’s builds, tests, Clippy and formatting checks
with `dagger check --rust`. The same command runs on your laptop and in
CI. Point both at the same Dagger engine to share the cache.

Cargo decides what to build. When it gives each compiler invocation its
own output directory, Dagger can cache individual crates and test
programs. Change the CLI and an independent library can keep its passing
test result. Other Cargo layouts run as a whole command in the engine.

## Try it

From the directory with your workspace’s `Cargo.toml`, using Dagger
v1.0.0-beta.31 with a Linux (amd64 or arm64) engine:

```sh
dagger init
dagger module install --name rust https://github.com/dagger/rust
dagger check -l --all --rust
dagger check --rust
```

The engine reads `rust-toolchain.toml` or `rust-toolchain` at the
workspace root. Without one, the default image uses Rust 1.100.1.
Commit `dagger.toml` and `dagger.lock` to pin the module for CI. To
create or update `Cargo.lock`, run `dagger generate --rust -y`.

Want to test just one package? Run `dagger check --rust --rust-crate=NAME`.
Use the names from the listing. The trace shows which packages passed and
prints the compiler error or assertion when one fails.

In this ripgrep run, adding one CLI test ran two test programs. Dagger
reused 21 test and doctest results from the other nine packages.

<img src="docs/demo-check.gif?v=ripgrep-test-cache" alt="Dagger lists the ripgrep checks and runs the workspace tests after one edit. Two test programs run and 21 test results come from cache." width="900">

## How fast is it after an edit?

After a CLI edit in ripgrep, Dagger ran two test programs and reused the
rest. The two programs finished in **0.94 s**. The whole command took
**10.72 s**, compared with **4.77 s** for local Cargo. Most of the wait in
Dagger came from preparing and compiling the edited code.

The chart measures the experimental cache at `05c4f7b` on one machine.
The quick start above installs the release candidate. The benchmark guide
also compares the two revisions.

<img src="docs/benchmark.svg" alt="Dagger and Cargo timings for ripgrep edits, first invocations on three Rust projects, and an earlier test-selection comparison.">

[Benchmark methods and raw timings](docs/benchmarks.md)

Use `perCrate = false` if your tests need a Cargo target runner or read
fixtures outside their own package (or declare cross-package paths with
`extraInputs`). Dagger will run Cargo over the workspace.

- [Commands, settings and when caching applies](docs/reference.md)
- [Architecture and cache-key boundaries](docs/architecture.md)
- [Compiler implementation guide](compiler/README.md)
