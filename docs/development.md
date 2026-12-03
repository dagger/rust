# Developing the Rust module

### What a change costs

Performance depends on the cache following your edits exactly: a step that
runs without need is a regression even when the result is right. This table is
a test (`tests/impact.py`), run by `dagger check` on every change to the
module. In this fixture the workspace root contains no package. For each kind of change the test reads the build's trace and requires that
these steps run again, and no others:

| You change | Dependency layer | Plan layer | Crates compiled |
|---|---|---|---|
| Nothing | cached | cached | none |
| Code in a crate nothing depends on | cached | cached | that crate |
| Code in a crate others depend on | cached | cached | it and its dependents |
| A comment | cached | cached | as for code in that crate |
| The top-level `README.md` | cached | runs, same output | none |
| A crate's `README.md` or build script | cached | runs, same output | that crate and its dependents |
| A manifest, or a new Rust file | runs | runs | all |
| `dagger.toml`, anything under `target/` | cached | cached | none |

It asserts the same for tests: with nothing changed none run; an edit to a
test file runs that package's tests only; an edit to a crate others depend on
runs its tests and its dependents'. And building twice in a row must run
nothing the second time.

A second test (`tests/soundness.py`) checks the outputs of cached builds
against the expected behavior after a sequence of edits and commits.

## Development

This repository tests itself with Dagger; there is no CI-specific YAML.

```sh
dagger check
```

That runs three checks, each against a pinned Dagger engine started as a
Dagger service:

- **`smoke`** ([`tests/smoke.py`](../tests/smoke.py)) installs the module into a
  fresh Cargo workspace and drives it as a user would, including a broken
  package built alongside healthy packages.
- **`impact`** ([`tests/impact.py`](../tests/impact.py)) checks
  [what each kind of change costs](#what-a-change-costs).
- **`soundness`** ([`tests/soundness.py`](../tests/soundness.py)) looks for stale
  cache results. It applies a seeded random sequence of edits, commits and
  reversions to a generated workspace; after each one, the development and the
  regular build must print the number the script computes for itself, and the
  tests must pass on the right expectation and fail on a wrong one. With
  `--project DIR` it edits a real workspace instead and requires every
  artifact to match one plain Cargo command, byte for byte.

The smoke fixture exercises all seven nonempty selections of three packages.
It checks that a feature enabled by a sibling and Cargo’s primary-package
environment reach the correct compiler invocation. The impact fixture warms
overlapping selections, changes an integration test, then checks which
programs actually run. A comment-only module upgrade must also reuse the
workspace’s compiled outputs and tests. These fixtures cover known cases.
Build scripts and tests can read files outside the package at runtime.
[Supported inputs and fallback](reference.md#limits)

Only the module's own files are inputs to those checks, so documentation
edits are cache hits.

The benchmark and the figures are reproducible:

```sh
python3 bench/benchmark.py --cli "$(command -v dagger)" --checkouts /tmp/checkouts --output /tmp/bench
python3 bench/benchmark.py --cli "$(command -v dagger)" --checkouts /tmp/checkouts --output /tmp/test-preparation --only ripgrep --test-preparation
python3 bench/benchmark.py --cli "$(command -v dagger)" --checkouts /tmp/checkouts --output /tmp/globset-loop --globset-loop
python3 bench/figure.py bench/results/2026-12-02/ripgrep-dev-loop/summary.json docs/benchmark.svg
python3 bench/benchmark.py --cli "$(command -v dagger)" --checkouts /tmp/checkouts --output /tmp/ripgrep-history --history ripgrep --actions build test check clippy fmt --rounds 1 --trace-dagger
python3 docs/figures.py docs
```

[`docs/ripgrep.md`](ripgrep.md) walks through the module on ripgrep.

## Roadmap

1. **Reuse crates when the test selection changes.** Keep Cargo’s
   package-specific feature and environment choices. Separate the whole
   plan from the individual command and dependency files each compiler
   invocation reads. Exercise narrowing, widening and switching back on a
   warm workspace. [Two plans compared on the same source](benchmark-notes.md#switching-from-the-workspace-to-one-package)
2. **Let dependent compiles start sooner.** Cargo can start a dependent
   when rustc emits the upstream crate’s metadata. Today a Dagger step
   waits for the complete output, including code generation. Measure a
   prototype on a cold build and an edit to a widely used crate.
   [Cargo build timings](https://doc.rust-lang.org/cargo/reference/timings.html)
3. **Select affected checks earlier.** The current collection can select a
   package by name and reuse unaffected test runs. Dagger PR 15325 proposes
   comparing check inputs before execution. Our checks currently take the
   whole workspace. Moving each package’s sources, dependencies and fixtures
   onto its check object could make that comparison more precise. It would
   help skip unrelated checks while compilation of an affected crate would
   still take time. [Dagger PR 15325](https://github.com/dagger/dagger/pull/15325)
4. **Measure the developer’s wait on larger workspaces.** Replay consecutive
   upstream commits and report both tools’ time to the first failure and to
   a passing repair. Track single-package, workspace and CI results
   separately. [Benchmark coverage](benchmarks.md)
