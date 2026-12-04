# Developing the module

Run `dagger check` at the repository root. The test module uses a pinned
Dagger CLI and engine and installs the Rust module the way a project would.
Start with `dagger check --check=cache-contract` for a cache-key change.
It takes about a minute on the benchmark machine. Run `dagger check`
before merging a change.

For planner changes, `dagger check --check=planning` exercises file
selection without starting a nested engine. It checks metadata, link and
proc-macro inputs against the recorded Cargo command.

| Where to look | What it owns |
|---|---|
| [main.dang](../main.dang) | Public checks, settings, Cargo planning and fallback. |
| [compiler/](../compiler/) | The graph of compiler and test steps, and the scripts that record and replay Cargo commands. |
| [tests/](../tests/) | End-to-end compatibility, cache invalidation and soundness tests. |
| [bench/](../bench/) | Reproducible workloads, chart generators and raw timings. |

## How we check the cache

A warm build must produce the result a clean build would produce with the
same toolchain and inputs. If a command can see a file, its cache key has
to cover that file. A cache miss for an unchanged action costs time. A hit
for a changed action can return the wrong answer.

| Check | What makes it fail |
|---|---|
| Cache contract | A fresh Cargo run sees different compiler inputs, dependencies, test targets or failures. Editing an unselected workspace member runs the root package’s compiler or tests again. |
| Smoke | The public commands mishandle a fixture, including features, build scripts, profiles, test targets, or a toolchain that uses the fallback. |
| Impact | A fixture edit runs too many or too few compiler or test steps. The trace checks the set of affected crates, including a commit and switches between overlapping test selections. |
| Soundness | A generated workspace produces the wrong output after edits, commits or reversions. A warm test returns the wrong verdict or misses the expected assertion. |

Run this command from the module repository to check a real workspace.

```sh
dagger api call tests compare-project --project /path/to/project --steps 5
```

Dagger edits a copy of that workspace. After each edit it compares the
artifact names and bytes from the per-crate build with a fresh Cargo build
in the same image. Run timing benchmarks on an otherwise idle machine and
inspect all rounds.

## Changing a cache key

Cargo’s selected graph can change when you choose a different test package.
The compiler and test steps reuse their results whenever their own inputs
agree. The [cache map](reference.md#how-caching-works) lists those inputs.
Each compiler step starts from the toolchain and runs the recorded command
with its own files. The plan chooses which steps to request. Committing an
already-built edit leaves the compiler inputs unchanged.

The fast contract check compares the graph, test targets and failures with
fresh Cargo. The impact check catches excess work. For example, the first
selection of an unchanged package must reuse its compiler and test results
when the workspace run provided the same inputs.

Run the deliberate failures when changing a cache boundary.

```sh
dagger api call tests cache-contract-mutations
dagger api call tests cache-model
```

The first command removes a compiler environment variable, skips a
doctest and adds the whole selection to a key. The contract must catch all
three. The TLA+ model enumerates edits, commits, reversions and selections
on a small graph. It checks whether metadata, link artifacts and test
inputs reach every consumer and whether equal inputs reuse work.

When changing the Rust toolchain, compare against that exact version of
Cargo. Use `--expect=replay` for a version the module should replay and
`--expect=cargo` for a version that should use a whole Cargo command.

```sh
dagger api call tests cache-contract-for --toolchain=1.100.1 --expect=replay
dagger api call tests cache-contract-for --toolchain=1.99.1 --expect=cargo
```

With `--expect=auto`, the check reports the path it found and verifies its
targets and failures. A supported replay also has to match Cargo’s compiler
graph and reuse unchanged results across selections.

Cargo differential tests check the behavior of actual build scripts, proc
macros and test programs. The model covers the cache rules for inputs it
represents. [TLA+ model](../tests/tla/RustCache.tla)

Go uses the same division between downloads, planning, compiler commands
and test execution. Its per-version downloads and content-keyed archives
are the reference for this implementation.
[Go download keys](https://github.com/dagger/go/blob/c33e468d0d3d5d6eef02688951a6f8f8d3e88767/go.dang#L457-L475) · [Go compiler graph](https://github.com/dagger/go/blob/c33e468d0d3d5d6eef02688951a6f8f8d3e88767/gobuild/walk.go#L204-L309)
