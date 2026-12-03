# Rust module for Dagger

Run Cargo checks on your laptop and in CI with the same Rust toolchain. On
supported workspaces Dagger caches each compiled crate and each test
program separately. When you edit a CLI, its tests can run again while a
library it uses keeps its passing result.

## Quick start

Use the Dagger **v1.0.0-beta.31** CLI and engine on Linux/amd64. The module
expects the top-level `Cargo.toml` at the Dagger workspace root.

```sh
dagger init
dagger module install --name rust https://github.com/grouville/dagger-rust@fix/v1-beta-readiness
dagger check --rust
```

The install follows the development branch. Commit `dagger.toml` and
`dagger.lock` to pin the revision. If the project needs its first
`Cargo.lock`, run `dagger generate --rust -y` and commit that file too.

## Commands

| To do this | Run |
|---|---|
| Discover available checks and packages | `dagger check -l --all --rust` |
| Run one check | `dagger check --rust --check=clippy` (also `fmt`, `check`, `build`, or `test`) |
| Test one package, such as ripgrep’s globset | `dagger check --rust --rust-crate=globset` |
| Build incrementally and keep the result in the engine | `dagger api call rust dev-artifacts sync` |
| Export binaries and libraries using the configured profile | `dagger api call rust artifacts export --path ./target/dagger` |

A failed check reports the compiler diagnostic or test assertion. The
ripgrep walkthrough takes you from a passing check to a real failure and
through the repair. [Try the demo](docs/ripgrep.md) · [All commands and settings](docs/reference.md)

## Local feedback after an edit

Selecting `globset` now asks Cargo to plan just that package and its
dependencies. Across three ripgrep runs, the median time to report a real
failing assertion fell from **5.18 s to 3.94 s**. A successful repair fell
from **4.24 s to 2.92 s**. Native Cargo took **1.96 s** and **1.38 s**.

<img src="docs/benchmark.svg" alt="Wall-clock times for Dagger and Cargo after local edits on ripgrep.">

The chart shows a broader run on the same implementation. Switching from
workspace tests to the ripgrep application alone took **46.56 s**. That
switch and the cost of dispatching short checks are still open performance
issues. Erik’s proposed selection can help skip unrelated checks once their
inputs are narrower. Extra workers can run independent test binaries in
parallel. The measurements used one engine.
[Benchmarks and four-tool comparison](docs/benchmarks.md) · [Historical five-project chart](docs/benchmark-history.svg)

## How it works

Cargo describes the packages, compiler commands and test executables.
Dagger connects them using the compiled files each step needs. In this
example, the CLI and the parser’s integration test share one copy of the
parser library.

<img src="docs/plan.svg" alt="After a CLI edit the CLI test program rebuilds and runs. The parser library and its own integration test can be reused.">

[How the graph and cache work](docs/architecture.md) · [Supported projects and limits](docs/reference.md#limits) · [Development and performance roadmap](docs/development.md#roadmap) · [Apache-2.0 license](LICENSE)
