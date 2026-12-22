# compiler/replay

Private Go Dagger module that schedules recorded Cargo units (`plan.json`, `wave.json`, `detached.json`) as concurrent, content-addressed Dagger execs from a single client.

## Why Go

Dang describes declarative Dagger graphs cleanly, but executing a workspace of hundreds of crates needs stateful in-memory coordination across concurrent RPCs.

`schedule.go` exposes `CompileDependencies` and `CompileWorkspace`. It computes each unit's dependency-weighted critical-path height (`heightsOf`, with `weight(u) = 1 + len(u.Deps)` so heavy fan-in crates and their direct dependencies start ahead of micro-crates while preserving strict monotonicity) and pre-assigns initial slots to the highest-priority leaves (`firstSlots`). Cold `rustc`/LLVM execs are bounded by `compileConcurrency` using both `GOMAXPROCS` and container/host memory limits (`/sys/fs/cgroup/memory.max`, cgroup v1, `/proc/meminfo`, clamping sub-1 GiB limits to at least 1 GiB) so parallel LLVM codegen pools do not OOM. The concurrency `gate` starts at `baseLimit`, ramps toward `burstLimit` (up to 96) when completions finish inside `cacheHitThreshold` (200 ms) so warm DAG walks run at RPC speed, and snaps back to `baseLimit` immediately if any in-flight exec crosses 200 ms.

## Two-barrier pipelining and memoized mounts

Each unit's `result` separates metadata availability from final link artifacts with two channels. `done` closes once `err`, `rootErr`, `outside`, and pre-synced `.rmeta`/`.outside` entries in `files` are published. `linkDone` closes once `linkErr`, `dir`, `status`, `log`, and non-`.rmeta` entries (`.rlib`, executables) in `files` are published. Downstream libraries read upstream `.rmeta` from `files` without touching `dir` or waiting on `linkDone`, while linking units block on `linkDone`.

For non-incremental optimized libraries (`optLevel` in `1|2|3|s|z`, where LLVM dominates compile time) that emit link artifacts, `shouldPipeline` enables `/w/unit meta` (`quit-on-rmeta`) at elevated priority (`height + 1000`) to unblock downstream crates immediately while `/w/unit compile` finishes codegen in the background across both third-party and workspace libraries. Debug (`opt-level=0`) and incremental builds skip pipelining because duplicating the frontend slows down CPU-bound hosts.

Every published artifact is synced once with `KeyByContent: true` and memoized in `r.files`. Dependency artifacts are mounted together in one `WithMountedFiles("/reads", ...)` call plus a `<id>.reads` manifest that `/w/unit` symlinks into Cargo's paths, keeping mount count O(1) regardless of fan-in.

## Build scripts, sources, incremental keys, and tests

`build_scripts.go` (`ResolveBuildScripts`) resolves third-party and workspace build scripts in one unified loop (up to `maxBuildScriptRounds = 64`). Newly needed build-script binaries and workspace `[build-dependency]` libraries compile with package-sliced mounts (and `.outside` widening on retry) so workspace build-dependencies share exact cache keys with `CompileWorkspace`. Third-party scripts run under `/w/unit script-run` (promoting to traced execution if `rerun-if-changed` resolves under `/src`), while workspace scripts run under `/w/planner script-run` with narrow `ptrace`-guided widening per script, archiving `OUT_DIR` under `<key>.tar` (`KeyByContent`) and feeding stdout and stderr back into `/answers`.

`schema.go` exposes `FetchCrates` and `UnpackSources`, reads `/rec/actions/plan.json` directly from the `planner` container so Dang never round-trips the full unit schema, and keeps `UnpackedSources` self-describing via `CrateDirs` and `PrebuiltDirs` so callers unpack only crates and prebuilt outputs referenced by scheduled workspace and test units. `assembleFinals` returns published artifacts directly without GraphQL ID bounces. `unitIncrementalKey` hashes `toolchain + "\0" + package + "\0" + pkgDir` so a workspace package's `lib`, `bin`, `test`, `check`, and `clippy` units share one `CacheSharingMode.SHARED` (`mergeable: false`) volume at `/inc/state`; `rustc` isolates each session under `<crate>-<metadata>/s-*-working/` with `FLOCK WRITE` while taking `FLOCK READ` on finalized sessions and GC'ing stale directories. External crates, doctests, build scripts, LTO, `opt-level=3|s|z`, and small workspace packages under 32 KiB of `.rs` source (`skipIncremental`) opt out.

`failure` prefers explicit `rootErr` failures over dependent propagation errors. `tests.go` derives test runner commands from `plan.json`, prepares runner containers in parallel, and gates `RunTests` with `testConcurrency` while collecting `/res/failed` for pass-2 retries.

## Regeneration and checks

Any change to exported types, signatures, or line numbers in `compiler/replay/*.go` requires regenerating SDK bindings and source maps:

```sh
dagger generate -y "dag://?generator=go-sdk/generate"
dagger check "dag://?check=go-sdk/generate/stale"
go -C compiler/replay test -count=1 -race -v ./... && go -C compiler/replay vet ./...
```
