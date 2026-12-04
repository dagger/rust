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
| Scheduling | A ready compiler waits for an unrelated branch, or a compiler starts without its required output. |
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

## Cache design

Cargo chooses the targets, features, compiler invocations and test commands.
Dagger executes each recorded compile or test with its own inputs. The plan
can change without changing an individual command or the files it reads.
For example, selecting one package can enable a different feature on a
dependency. That dependency needs a new result, while an invocation whose
inputs still agree should reuse its result. The [cache map](reference.md#how-caching-works)
lists those inputs and the [reference](reference.md#will-it-work-in-my-workspace)
explains when the module runs a whole Cargo command.

| Version | What determines reuse and when work starts |
|---|---|
| Release candidate (`fix/v1-beta-readiness` at `f65bdee`) | Each compiler starts from a container built from the selected plan. The development path can compile `HEAD` to provide rustc’s incremental files. |
| Local experiment (`experiment/rust-cache-baseline`) | Each compiler starts from the toolchain and receives its own command, sources, generated files and dependency artifacts. Cargo can reuse build-script units across commands. Both artifact commands build the working tree with incremental compilation off. Each compiler gets a Dagger module call so independent jobs can start together. |
| Single-client prototype | One scheduler waits for each compiler’s own dependencies and a worker slot. It resolves a produced file once and passes it to consumers. The single fd comparison has yet to establish the timing range. |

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
doctest, adds the whole selection to a key and hides a helper binary from
an integration test that embeds it. The contract must catch all four.
The TLA+ model enumerates edits, commits, reversions and selections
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
macros and test programs. The TLA+ model covers crate and test keys. Both
can pass while a real build script repeats inside two different plans.
[TLA+ model](../tests/tla/RustCache.tla)

## Reuse across Cargo commands

Build, test, type-check and lint an untouched checkout in that order. Use
the benchmark’s `--command-sequence build test check clippy` mode for
end-to-end timings. Count build-script executions as well. Cargo’s
`--timings` report lists each execution as a `run-custom-build` unit.
Cargo can report previously generated build-script outputs in its JSON
messages even when the script stayed cached.

For a command-by-command profile on fd, run the benchmark with
`--only fd --rounds 1 --command-sequence build test check clippy --wcprof --script-timings`.
It keeps a wcprof dump for each Dagger command and Cargo’s timing reports.
The fd regression target is one jemalloc build across all four commands.
To see when each ordinary compiler started on both tools, read the same run
with `bench/trace_compare.py RUN --single --project fd --scenario '2 test' --compiler-schedule`.
The report identifies which compiler commands also appeared in the preceding
build. For a scheduling comparison, add `--no-cargo-incremental` to the
benchmark so native Cargo uses the module’s incremental setting and target path.
[Before and after](benchmarks.md#switching-commands-on-fd)

The cache contract builds a small C library, edits a header and switches a
Cargo feature. It also changes a `cargo:rustc-env` instruction while the C
archive stays identical. Each executable must print the same value as fresh
Cargo. Each build script writes a unique ID to stderr, so the test can
compare which executions both tools reused. A workspace member’s build
script, for example, can get its own Clippy unit. A separate case exercises a
normal dependency that reads `CLIPPY_ARGS` with `option_env!`. Switching from
check to Clippy must surface the same compile error as a clean Cargo build.

Go’s module gets the native compiler commands for a cgo package from
the Go toolchain’s dry run. It executes them in that package’s cached
build and passes the resulting archive to consumers by content. Its
module proxy supplies versioned source downloads. Cargo build scripts
can discover flags and generate files while they run, so those executions
need a place in the Rust graph too.
[Go’s cgo example](https://github.com/dagger/go/blob/c33e468d0d3d5d6eef02688951a6f8f8d3e88767/gobuild/plan_test.go#L100-L133) · [Go compiler graph](https://github.com/dagger/go/blob/c33e468d0d3d5d6eef02688951a6f8f8d3e88767/gobuild/walk.go#L269-L299) · [Go source proxy](https://github.com/dagger/go/blob/c33e468d0d3d5d6eef02688951a6f8f8d3e88767/gobuild/proxy.go#L18-L35)

### Checking the compiler schedule

Two builds can reuse exactly the same files and still finish seconds apart.
On an unchanged build followed by tests, add `--dependency-waits` to the
trace command above. It reports each compiler’s start time, which of its
prerequisites actually ran, and how long it waited after those finished.
For a crate whose inputs were already built, the clock starts at the first
Rust compile. It also reports how long no Rust compiler was running
between the first and last compile. The report finds the longest chain of
measured compiles if local file lookup and dispatch were free and enough
workers were available. Compare that estimate with a real run before
claiming a speedup.

To reproduce either fd scheduling experiment, apply the matching patch
to a disposable checkout of `8fb5e01`. Use that checkout as `--module`
and an unmodified checkout as `--compare-module`. Run the benchmark with
`--only fd --rounds 3 --command-sequence build test --no-cargo-incremental`.
[Final test programs](../bench/results/2026-12-04/fd-scheduling/request-test-programs.patch) · [Earlier compiler starts](../bench/results/2026-12-04/fd-scheduling/ready/request-ready-units.patch)

Run `dagger check --check=scheduling` to check the order of execution.
One branch waits for an independent compile before publishing its output.
The independent compile must start and release it. The dependent compile
must receive that output. A timeout only bounds a deadlock. [Scheduling check](../tests/dispatch.dang)

### How other build tools schedule compilers

Bazel’s `rules_rust` 0.74.0 declares a `Rustc` action with the tool,
arguments, environment, input artifacts and output names. A build script
has a separate action that publishes its generated files, compiler flags,
linker flags and environment. Those outputs feed its consumers. The
optional `RustcMetadata` action gives dependents a library’s metadata
before its full archive. It costs another compiler invocation. Our fixture
used the default, which disables it. [Compiler actions](https://github.com/bazelbuild/rules_rust/blob/0.74.0/rust/private/rustc.bzl#L1958-L1995) · [Build-script outputs](https://github.com/bazelbuild/rules_rust/blob/0.74.0/cargo/private/cargo_build_script.bzl#L703-L740) · [Pipelining default](https://github.com/bazelbuild/rules_rust/blob/0.74.0/rust/settings/settings.bzl#L104-L116)

Buck2 also gets its actions from declared targets. Its daemon can reuse
that graph between commands. Our globset rules for both tools already
name the test sources and its dependencies. The Rust module has to learn
them from Cargo so a project can use it without writing a second set of
build rules. [Benchmark targets](../bench/results/2026-12-03/globset-four-tool/fixture.json) · [Buck2 actions and artifacts](https://buck2.build/docs/concepts/glossary/#action) · [Buck2 daemon](https://buck2.build/docs/concepts/daemon/)

Native Go uses one key to look up a compilation and another to identify
the output bytes. Bazel’s action cache also maps the command and its inputs
to a set of output file hashes. This distinction matters after a rebuild.
If a dependent reads identical files, it can keep its cached result.
[Go’s cache keys](https://go.dev/src/cmd/go/internal/cache/cache.go#L28) · [Bazel’s action cache](https://bazel.build/remote/caching#overview)

Erik’s Dagger module asks Go for its build plan and turns each package
into a job. A job waits for its own imports and a worker slot. Each producer
resolves its archive by content once and hands the same file to every
importer. Where the Go compiler produces separate export data and object
code, compiles can reuse the export data and the linker receives the
object code. The walker also writes the command into the compiler action
directly, saving a trip to the engine to fetch the script. [Go plan](https://github.com/dagger/go/blob/c33e468d0d3d5d6eef02688951a6f8f8d3e88767/gobuild/plan.go#L124-L153) · [Job scheduling and output files](https://github.com/dagger/go/blob/c33e468d0d3d5d6eef02688951a6f8f8d3e88767/gobuild/walk.go#L170-L310)

The Rust module now describes all compiler jobs before requesting them
together. Each job waits for the files Cargo told it to read. It mounts
metadata, archives and proc-macro libraries by content. Each consumer
requests the files it needs. In the original fd trace,
the three final compiles requested 165 references to 58 output directories.
Go resolves an archive once at its producer. That remains a difference
to measure in Rust, along with getting metadata before a compile finishes.
The Rust module supplies helper binaries at compile time and test time
because either can read them.
[Measured fd graph](../bench/results/2026-12-04/fd-scheduling/timeline.json) · [Cargo’s compiler timings](https://doc.rust-lang.org/cargo/reference/timings.html#reading-the-graphs)

Mr. Boxington caches Rust compiler outputs with a wrapper around `rustc`.
Cargo still starts each job and receives its artifact notifications, so
dependent compilers can start as soon as the metadata they need is ready.
The Dagger module schedules the recorded compiler invocations itself.
That lets it put both compiles and test results on Dagger’s graph.
[How Mr. Boxington works](https://github.com/jdx/mr-boxington/blob/v2.0.0/docs/how-it-works.md#from-command-to-result)

## Performance roadmap

1. **Start ready compilers sooner.** Repeat the single-client comparison on
   fd. Verify that both schedulers reuse the same build outputs and compile
   the same test targets. Report all samples and the time before the first
   compile, between compiles and after the last one.
2. **Shorten preparation and share metadata earlier.** On fd, measure the
   time from the Cargo command to the first ready compiler. Find which
   ready jobs could start from metadata while an upstream crate finishes
   compiling. Compare the compiler graph and test results with fresh Cargo.
3. **Reuse incremental state from a real development compile.** Save
   `rustc`’s state as an optional output of a successful compile. After an
   artifact miss, check the compiler, target, profile, features, flags,
   dependency inputs and paths for compatibility. Compile from scratch if
   the state is missing or unusable. Keep regular `artifacts`
   independent of the saved state. Measure edit time including state
   transfer, and count compiles of old revisions. The earlier `HEAD` path
   ran 56 extra compiles on fd and 57 on Serde. Include a revert and a
   commit of an already-built edit in the comparison. [Mr. Boxington v2](https://github.com/jdx/mr-boxington/pull/1086) · [Earlier fd trace](../bench/results/2026-12-03/cache-actions/fd-phases.json) · [Earlier Serde trace](../bench/results/2026-12-03/cache-actions/serde-phases.json)
