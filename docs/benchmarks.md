# How long does a Rust edit take?

We edit the Rust project, keep its build results and time the next command.
Dagger’s time includes the CLI, the engine and reporting the result. Cargo
runs inside the same Rust image. Its time includes the Cargo process and
excludes starting the Docker client. Builds stop with the artifact in the
engine. Exporting adds the time to copy it to your machine.

## After editing a crate

We added a private function to the application or top-level library in
each project. Each cell shows **Dagger / incremental Cargo**, in seconds.
This is one round on a shared eight-CPU Linux machine with Rust 1.100.1,
Dagger v1.0.0-beta.31 and module commit `05c4f7b`. Each project had its
own engine and Cargo target directory.

| Next command | ripgrep | fd | Serde |
|---|---:|---:|---:|
| Build | 5.74 / 0.56 | 2.01 / 0.45 | 1.87 / 0.16 |
| Test the workspace | 10.72 / 4.77 | 4.95 / 1.27 | 22.05 / 4.79 |
| Type-check | 4.31 / 0.23 | 1.49 / 0.22 | 1.68 / 0.17 |
| Run Clippy | 4.10 / 0.33 | 1.48 / 0.30 | 1.67 / 0.21 |
| Check formatting | 1.06 / 0.39 | 0.65 / 0.10 | 0.86 / 0.27 |

The table uses the first build to see each edit. On this revision
`artifacts` and `dev-artifacts` use the same graph. For fd, calling the
second name immediately afterward returned the cached binary in 0.79 s.
[159 observations](../bench/results/2026-12-03/cache-actions/clean-baseline/edit-loop/observations.json) · [Project revisions, toolchains and module hashes](../bench/results/2026-12-03/cache-actions/clean-baseline/edit-loop/summary.json)

![Full ripgrep edit loop and first invocations on all three projects](benchmark.svg)

### Building an edited CLI

We added a private function to each project’s CLI. The release candidate
(`0f2560b`) and this branch (`8fb5e01`) each kept the engine that built
the original checkout. Cargo kept its build directory with incremental
compilation enabled. We timed the edit, committed those same bytes, and
timed the next build. These are medians of three paired rounds on December 4.

| Project and action | Release candidate | This branch | Incremental Cargo |
|---|---:|---:|---:|
| ripgrep, edit the CLI | 1.89 s | 3.57 s | 0.48 s |
| ripgrep, commit the built edit | 3.09 s | 0.88 s | 0.04 s |
| fd, edit the CLI | 1.27 s | 2.49 s | 0.45 s |
| fd, commit the built edit | 2.11 s | 0.78 s | 0.06 s |

Both modules compiled one target on each edit. The release candidate gave
`rustc` intermediate files from a build of `HEAD`. Compiling ripgrep’s
edited CLI took **0.56 s** with them. This branch compiled the same target
from scratch in **1.69 s**. Planning took **0.52 s** and **0.57 s**
respectively. On fd the compiler step took **0.52 s** and **1.11 s**.
After the commit this branch reused the finished binary on both projects.
[ripgrep timings](../bench/results/2026-12-04/ripgrep-build/observations.json) · [ripgrep compiler spans](../bench/results/2026-12-04/ripgrep-build/engine-traces.json) · [fd timings](../bench/results/2026-12-04/fd-build/observations.json) · [fd compiler spans](../bench/results/2026-12-04/fd-build/engine-traces.json)

<details>
<summary>Earlier ripgrep measurements and where the time went</summary>

Before the build-script fix, a separate three-round comparison measured **5.16 s**
on the edit, including **2.26 s** of planning. The release candidate
finished in **1.85 s** in that comparison. [Previous paired timings](../bench/results/2026-12-03/cache-actions/release-edit/observations.json)

The previous chart showed **1.37 s** after the regular build had already
seen the edit. The current chart’s **5.74 s** was the first build to see
it. The paired run above gives each revision the same starting point.
[Previous chart data](../bench/results/2026-12-02/ripgrep-dev-loop/summary.json)

Here is what ran on December 3 at `05c4f7b`. A compiler
or test interval goes from the first program starting to the last one
finishing. The whole-command column also includes the waits between steps.

| Command | Cargo planning inside Dagger | Compiler work inside Dagger | Test execution | Whole command, Dagger / Cargo |
|---|---:|---:|---:|---:|
| Build | 2.54 s | 1 target in 1.99 s | — | 5.74 / 0.56 s |
| Type-check | 2.60 s | 1 target in 0.44 s | — | 4.31 / 0.23 s |
| Clippy | 2.42 s | 1 target in 0.62 s | — | 4.10 / 0.33 s |
| Workspace tests | 2.55 s | 3 targets in 5.33 s | 2 programs in 0.94 s | 10.72 / 4.77 s |
| Switch to the application’s tests after another CLI edit | 3 steps across 2.01 s | 13 targets in 8.61 s | 2 programs in 0.98 s | 12.77 / 1.61 s |

Ripgrep’s build script on Linux uses Cargo’s default rule to watch the
package. The module therefore runs Cargo’s planning pass over the edited
source. For Clippy, that cost nearly four times as much as linting the
changed crate. Formatting calls rustfmt directly and skips that pass.
In the package switch, Cargo reported only ripgrep recompiling and had
the test executables ready in 0.65 s.
[Engine spans for each edit](../bench/results/2026-12-03/cache-actions/clean-baseline/edit-loop/engine-phases.json) · [ripgrep’s build script](https://github.com/BurntSushi/ripgrep/blob/6892bc2b7efe5909cbbeec8f757ed2c4c76b1d30/build.rs)

</details>

## Switching commands on fd

fd depends on jemalloc, a C library that takes about 45 seconds to compile.
The earlier module built it four times on an untouched checkout. At
`8fb5e01`, Dagger and Cargo each built it once. During tests both ran only
the newly required build scripts for `getrandom` and `rustix`. Both reused
all build-script results during type-checking and Clippy.
[Earlier build-script timings](../bench/results/2026-12-03/cache-actions/clean-baseline/fd-build-scripts.json) · [Cargo’s execution records for the fix](../bench/results/2026-12-04/fd-command-reuse/observations.json)

| Command, in order | Earlier Dagger | Dagger with the fix | Cargo in the same run | Extra wait over Cargo |
|---|---:|---:|---:|---:|
| Build from empty caches | 65.34 s | 65.35 s | 52.84 s | 12.51 s |
| Test | 60.85 s | 15.11 s | 6.05 s | 9.06 s |
| Type-check | 58.62 s | 11.20 s | 3.66 s | 7.54 s |
| Clippy | 61.31 s | 14.90 s | 0.57 s | 14.33 s |

Each column comes from one eight-CPU machine. Each sequence started with a
fresh engine and a fresh Cargo target. The earlier Dagger column is a
separate run. The new run enabled engine wall-clock profiling and Cargo
timings. The checkout stayed unchanged between commands.
[Earlier sequence](../bench/results/2026-12-03/cache-actions/clean-baseline/fd-sequence/) · [Versions, workload and timings](../bench/results/2026-12-04/fd-command-reuse/summary.json)

### Why do fd’s tests start late?

Testing fd enables `syn`’s `extra-traits` feature. Both tools need that
version. Dagger reused all 62 compiler commands it shared with the build.
Both tools compiled 18 additional Rust targets and ran the same two test
programs. Cargo reported 170 unit tests and 126 integration tests. The
test programs finished in under a second in the profiled run.
[Compiler records](../bench/results/2026-12-04/fd-command-reuse/test-dispatch.json)

We tested a scheduler that requests all required compiles together. Each
compile waits for its own inputs. In all three rounds the two Dagger
versions ran the same compiler commands and tests. Each tool warmed its
own build cache first. Incremental compilation was off throughout.

| First test after build | Round 1 | Round 2 | Round 3 | Median |
|---|---:|---:|---:|---:|
| Cargo | 5.62 s | 5.66 s | 5.81 s | 5.66 s |
| Dagger before (`dbd10af`) | 15.83 s | 14.61 s | 14.81 s | 14.81 s |
| Dagger, one module call per compiler (`3dbea18`) | 37.04 s | 11.51 s | 10.96 s | 11.51 s |

![Compiler start and finish times on fd in the second round](fd-test-schedule.svg)

`diff` has no compiler dependencies. In the second round, it started
at 0.12 s in Cargo, 9.68 s in the old Dagger graph and 3.15 s with the
new scheduler. The old graph requested it while preparing a later test
target. Cargo can also start a dependent when `rustc` emits metadata.
Dagger’s jobs wait for the complete compiler output.
[Three paired rounds and compiler timelines](../bench/results/2026-12-04/fd-scheduling/dependency-order/dispatch.json) · [Earlier scheduling experiments](../bench/results/2026-12-04/fd-scheduling/ready/dispatch.json)

**Why did one run take 37 seconds?** The first compiler started at
10.55 s. For 17.98 s between the first and last compile, no Rust
compiler was running. The longest gap was 10.27 s while the engine
handled module calls and keyed files by content. `syn` started at
29.96 s, with all its compiler dependencies already cached. It compiled
in 2.28 s. The engine initialized 71 clients and removed zero snapshots.
The two faster runs also initialized 71 clients, so the count alone
cannot explain the stall. [Trace timings](../bench/results/2026-12-04/fd-scheduling/dependency-order/dispatch.json)

**What remains with one scheduler?** In two fd rounds, making the
single-client prototype start jobs on longer dependency chains first cut
11.26 and 11.34 s to 11.09 and 10.49 s. Native Cargo took 5.66 and 5.62 s.
The two Dagger versions executed the same 18 compiles and two test
programs in each pair. In a separate profile, the driver used 0.16 s of
CPU time over 7.24 s of wall time. Two Cargo planning passes took 1.78 s
before any ordinary compile started. [Paired timings and profile](../bench/results/2026-12-04/fd-scheduling/single-client-follow-up.json)

**What does Python do during planning?** On an fd test plan, `cProfile`
attributed 93% of the plan converter’s recorded time to packaging inputs
into tar files. It processed 4,737 entries. An earlier run without that
profiler put the entire conversion at 0.86 s. Passing immutable source
and generated files directly to compiler steps could remove the packing
and unpacking. This profile identifies the work to measure before a
language rewrite. [Plan conversion profile](../bench/results/2026-12-04/fd-scheduling/single-client-follow-up.json)

**Where can the graph allow more overlap?** Cargo started compiling fd
and its integration tests together. In the single-client run, Dagger made
the integration-test compile wait for the fd executable. fd uses that
file at runtime. A test that embeds the executable with `include_bytes!`
also needs it during compilation. The cache contract changes the helper
and checks that the test sees the new bytes. [Compiler timings](../bench/results/2026-12-04/fd-scheduling/single-client-follow-up.json) · [Cache contract](../tests/cache_contract.py)

**How much time does one Dagger command add?** We ran ordinary `cargo test`
as a single Dagger step, three times. Each run started from the same snapshot
of a completed `cargo build`. We timed the same process from inside the
container and from the CLI. Time outside Cargo was **3.11 s, 0.45 s and
0.53 s** in run order. In the slowest sample, 2.05 s elapsed between the
container finishing and client shutdown, overlapping 0.55 s of snapshot
cleanup. A separate six-round control measured **0.48 s** at the median
for a simple engine query and **1.21 s** for an entirely cached fd test
check (range **1.07–4.98 s**). The compiler timeline above shows where
the module consistently made ready jobs wait.
[One Cargo process, two clocks](../bench/results/2026-12-04/fd-scheduling/one-cargo.json) · [Warm CLI measurements](../bench/results/2026-12-04/fd-scheduling/dispatch-control.json)

**Why was Clippy still 14 seconds behind?** The preceding type-check had
already built `memchr`. Clippy requested the same compiler and arguments
for that crate. Four launcher environment variables changed. Replaying
both commands produced byte-identical metadata, and `rustc` recorded
zero environment dependencies for `memchr`. Cargo reused the metadata
and checked only fd. [Replayed commands and output checksums](../bench/results/2026-12-04/fd-command-reuse/memchr.json)

The module looks up each compile by a script that includes its inherited
environment. A change to that script was enough to miss on 55 dependencies.
The compiler’s record of which variables the crate read does not inform
that lookup today. A dependency that reads `CLIPPY_ARGS` with `option_env!`
really does need another compile. The cache contract exercises that case.
[Compiler command comparison](../bench/results/2026-12-04/fd-command-reuse/observations.json) · [Clippy’s launcher](https://github.com/rust-lang/rust-clippy/blob/master/src/main.rs) · [Cargo’s environment tracking](https://doc.rust-lang.org/cargo/reference/build-scripts.html#rerun-if-env-changed)

The Python code that converts Cargo’s plan into compiler inputs took
**0.84 s** on Clippy. The helper that restored Cargo’s script units took
**0.15 s** including the file copies and container start. The 56 Rust
compiler steps spanned **10.49 s**. Dagger’s profiler also attributed
**1.29 s** on the critical path to looking up individual files. These
measurements overlap. [wcprof critical paths and compiler counts](../bench/results/2026-12-04/fd-command-reuse/profile.json)

## What accounts for the wait on other projects?

**ripgrep tests.** After the builds, the first workspace test command
took 24.72 s with Dagger and 11.72 s with Cargo. Dagger spent 5.67 s in
planning containers. Its 25 compiler steps spanned 14.95 s, then 23 test
and doctest steps spanned 2.49 s. Cargo reported its test targets ready
in 7.52 s.

**ripgrep type-check.** The first check took 27.01 s with Dagger and
4.22 s with Cargo. Planning used 4.87 s. Then 10.93 s passed before the
first compiler started. The engine logged 200 API requests and 90 content
digest events in that gap. The 37 compiler steps spanned a further 10.31 s.
The log locates the delay but gives no elapsed time for each digest.
[ripgrep engine timings](../bench/results/2026-12-03/cache-actions/clean-baseline/edit-loop/ripgrep-engine-diagnostics.json)

**Serde tests.** After an edit to the top crate, 28 compiler steps spanned
17.89 s of Dagger’s 22.05 s. Four test steps followed and spanned 1.56 s.
Cargo prepared its targets in 3.04 s and finished the suite in 4.79 s.
Counting which Rust actions ran and how long they waited matters even
after build-script reuse improves. [Engine spans and Cargo summaries](../bench/results/2026-12-03/cache-actions/clean-baseline/edit-loop/engine-phases.json)

## Time to see a failing assertion

All four tools ran the same 292 globset unit tests from ripgrep and the
same 96 tests from Serde’s `test_de` target. We broke an existing test,
waited for the assertion to appear, repaired the code and waited for
success. Each tool had a warm cache. These are medians of five rounds
with rotating tool order. Bazel and Buck2 used explicit rules for these
targets. Each tool used its own default compiler and linker settings.

| Tool | globset, failure / repair | Serde, failure / repair |
|---|---:|---:|
| Cargo | 0.40 / 0.42 s | 0.59 / 0.60 s |
| Buck2 | 1.29 / 1.29 s | 1.35 / 1.40 s |
| Bazel | 1.54 / 1.51 s | 1.94 / 1.92 s |
| Dagger | 2.36 / 2.36 s | 3.15 / 2.99 s |

![Time to the globset assertion and to a passing repair](four-tool-feedback.svg)

The globset timings use `3dbea18` from December 4. The Serde timings
come from the December 3 comparison. In the earlier globset repair
trace, Bazel compiled one test executable in
1.29 s. Buck2 recorded one Rust compile-and-link action in 1.09 s.
Both then ran globset’s tests. These rules declare the test target’s
sources and dependencies up front. [Actions from the same edit](../bench/results/2026-12-03/globset-four-tool/repair-actions.json) · [Rules and toolchains](../bench/results/2026-12-03/globset-four-tool/fixture.json)

On Serde the Dagger repairs ranged from 2.69 to 8.23 s. The 8.23 s
repair compiled one test target in 1.61 s, then waited 4.95 s before
the test started. The engine removed 603 filesystem snapshots during
that interval. The 6.46 s repair overlapped 91 removals before the
package check started. On a failing run the test had already failed at
2.75 s, but the assertion appeared at 4.58 s. The engine spent 1.37 s
flushing telemetry during that interval. These are observed overlaps.
The logs cannot attribute every millisecond of the wait.
[globset samples](../bench/results/2026-12-04/globset-four-tool/observations.json) · [Serde samples and engine events](../bench/results/2026-12-03/cache-actions/clean-baseline/serde/)

## Earlier experiments

- **Switch from workspace tests to one package without an edit.** In five paired ripgrep runs, narrowing compiler inputs reduced the median switch from 15.82 to 13.11 s. Cargo took 0.94 s. The first test from an empty cache went from 26.48 to 35.43 s. Cargo can change features or compiler environment when the package selection changes. The traces compare commands and dependency files across the two selections. [Five pairs](../bench/results/2026-12-03/cache-actions/selection-repeat/) · [Compared commands and files](../bench/results/2026-12-03/selection-trace/cache-comparison.json)
- **Build from an incremental snapshot of HEAD.** The snapshot helped a warmed ripgrep edit in all three pairs, at 4.00 s versus 5.11 s at the median. Counting preparation, the edit and the subsequent commit, the median total was 10.63 s with the snapshot and 6.79 s with clean compiler actions. One clean edit took 13.77 s. The compiler itself ran for 1.60 s. The module now uses the same immutable build for both artifact commands. [Paired timings and engine traces](../bench/results/2026-12-03/cache-actions/seed-versus-clean/)
- **Real commits and CI.** Two upstream ripgrep commits exercised all five commands. A separate CI simulation kept Dagger’s tested base and restored Cargo’s third-party dependencies. Earlier runs on fd, bat, Serde and Tokio show how much the project matters. [Upstream commits](../bench/results/2026-12-02/ripgrep-upstream/) · [CI runs](../bench/results/2026-12-02/ci-ripgrep/) · [Five-project history on one machine](benchmark-history.svg)

## Reproduce

Use the beta.31 CLI with Docker running. Each output directory must be
new. The benchmark checks the expected pass or failure and keeps the
logs, module hashes, project revisions and lockfile hashes. The first
command holds the project files fixed and asks what carries over from
one Cargo command to the next. The second also measures edits.

```sh
python3 bench/benchmark.py --cli "$(command -v dagger)" --checkouts /tmp/checkouts --output /tmp/fd-sequence --only fd --rounds 1 --command-sequence build test check clippy
python3 bench/benchmark.py --cli "$(command -v dagger)" --checkouts /tmp/checkouts --output /tmp/rust-edits --only ripgrep fd serde --rounds 3
python3 bench/benchmark.py --cli "$(command -v dagger)" --checkouts /tmp/checkouts --output /tmp/ripgrep-paired --only ripgrep --rounds 3 --feedback --focus commit --compare-module /path/to/checkout-of-0f2560b
python3 bench/trace_compare.py /tmp/fd-sequence --project fd --single --scenario '2 test'
```

Compare a change with `--compare-module /path/to/baseline`. Run paired
rounds on an idle host, keep the full range, and check which actions ran.
Use `--cold-action test` for tests on empty build caches or `--history
ripgrep --actions build test check clippy fmt` for consecutive commits.
The four-tool runner verifies the list of tests before timing the edits.
[globset fixture](../bench/results/2026-12-03/globset-four-tool/fixture.json) · [Serde fixture](../bench/results/2026-12-03/serde-four-tool/fixture.json)

To regenerate the charts for these results, run from the module root.

```sh
data=bench/results/2026-12-03/cache-actions
python3 bench/figure.py "$data/clean-baseline/edit-loop/summary.json" docs/benchmark.svg --project ripgrep --artifact-builds --first-commands --paired-switch "$data/selection-repeat/summary.json"
python3 bench/figures.py docs
```
