// A private helper of the rust module: it runs the compiler invocations
// Cargo recorded, one exec each, from a single client.
//
// The rust module plans with Cargo and describes each invocation as a unit:
// its recorded command, the files of other units it reads, and the container
// that already holds its sources. This helper runs them the way the go
// module's gobuild walks packages: a unit starts when the units it reads are
// done and a slot is free, the slot going to the unit the longest chain waits
// for; each unit's output files are read once, keyed by their content, and
// handed to every unit that reads them.
package main

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path"
	"runtime"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"

	"dagger.io/dagger/core"
	"dagger/replay/internal/dagger"
)

type Replay struct{}

// ReplayBuild is what Schedule leaves for the rust module.
type ReplayBuild struct {
	// Each scheduled unit's output directory, in the request's order.
	Directories []*dagger.Directory
	// Every unit's status file, by the unit's name: its warning count, or
	// the outside paths it read. The detached units' are included.
	Marks *dagger.Directory
	// The compiler's rendered diagnostics for each of the workspace's
	// units, as <unit>.log.
	Logs *dagger.Directory
	// Each test target's container, ready to run, in the request's order.
	Runners []*dagger.Container
}

// ReplayDetached is what Detached leaves: the results of the third-party
// units that read nothing of the workspace.
type ReplayDetached struct {
	// Each unit's output directory path, in the order of its plan.
	Outputs []string
	// Each unit's output directory, in the same order.
	Directories []*dagger.Directory
	// The path of each file the rest of the plan reads from these units.
	Paths []string
	// Those files, each keyed by its content, in the same order.
	Files []*dagger.File
	// Every unit's status file, by the unit's name.
	Marks *dagger.Directory
	// A unit read a path of the workspace after all. Nothing else is set:
	// the units are then scheduled with the workspace's own.
	Outside bool
}

// ReplayWaves is what Waves leaves for the rust module.
type ReplayWaves struct {
	// Cargo's last planning pass: the plan itself, or the start of the
	// passes that see the workspace.
	Pass *dagger.Container
	// The output directory of each build script that ran in a step of its
	// own, archived under the name the plan gives it.
	Archives *dagger.Directory
	// What each of those scripts printed, by the key of its run.
	Answers *dagger.Directory
}

// artifact is a file of another unit's output that a unit reads.
type artifact struct {
	Output string `json:"output"`
	Path   string `json:"path"`
	Name   string `json:"name"`
}

// unit is one recorded compiler invocation, as the plan indexes it.
type unit struct {
	Name    string     `json:"name"`
	Kind    string     `json:"kind"`
	Script  string     `json:"script"`
	Command string     `json:"command"`
	Dir     string     `json:"dir"`
	Out     string     `json:"out"`
	Deps    []string   `json:"deps"`
	Inputs  []artifact `json:"inputs"`
	Helpers []artifact `json:"helpers"`
	View    string     `json:"view"`
	// Sources are the registry source directories the unit reads, each
	// mounted from its own archive.
	Sources []string `json:"sources"`
	// Prebuilt are the build script output directories the unit reads, each
	// mounted from its own archive.
	Prebuilt []string `json:"prebuilt"`
	// External is set for a registry or Git crate.
	External bool `json:"external"`
}

// name is what a unit's files are called: its recorded command's.
func (u unit) name() string {
	base := path.Base(u.Script)
	base = strings.TrimSuffix(base, ".json")
	return strings.TrimSuffix(base, ".sh")
}

// crate is a crates.io package source, as Cargo.lock pins it.
type crate struct {
	Name     string `json:"name"`
	Version  string `json:"version"`
	Checksum string `json:"checksum"`
	Path     string `json:"path"`
}

// prebuiltOutput is the output directory of a build script that ran in a
// step of its own: what the script generated.
type prebuiltOutput struct {
	// Where Cargo put the directory.
	Path string `json:"path"`
	// The archive's name among the scripts' archives.
	Archive string `json:"archive"`
}

// script is one run of a build script, as Cargo started it while planning.
type script struct {
	// Name is what the run's files are called, and Key what tells this run
	// from any other: Cargo's command for it, environment included.
	Name string `json:"name"`
	Key  string `json:"key"`
	// Command is that command, Out the script's output directory and Dir
	// its package's.
	Command string `json:"command"`
	Out     string `json:"out"`
	Dir     string `json:"dir"`
	// Program is the script's executable: a file of the unit that compiles it.
	Program artifact `json:"program"`
	// Sources are the registry source directories the run reads, Prebuilt
	// the output directories of other scripts, and View the plan's archive
	// of the sources no crates.io archive holds.
	Sources  []string `json:"sources"`
	Prebuilt []string `json:"prebuilt"`
	View     string   `json:"view"`
}

// given is a unit a planning pass takes as built: its output directory, the
// name of its files, and the checksum of the command Cargo recorded for it.
type given struct {
	Out      string `json:"out"`
	Name     string `json:"name"`
	Recorded string `json:"recorded"`
}

// wavePlan is what one planning pass leaves to do before the next, as
// plan.py writes it: the build scripts that can run now, the units a later
// pass takes as built, and the units both are compiled from, with the
// output directories they read of the scripts that have answered.
type wavePlan struct {
	Supported bool             `json:"supported"`
	Units     []unit           `json:"units"`
	Crates    []crate          `json:"crates"`
	Prebuilt  []prebuiltOutput `json:"prebuilt"`
	Scripts   []script         `json:"scripts"`
	Serve     []given          `json:"serve"`
}

type job struct {
	Unit unit `json:"unit"`
	// Listed says the unit's package is mounted as its manifest lists its
	// files: a failure may be for a file the list leaves out (unit.sh).
	Listed bool `json:"listed"`
}

// target is a test binary or a doctest: what its container mounts to run.
type target struct {
	// Script is the target's recorded command in the plan, and Path where
	// its container reads it.
	Script string `json:"script"`
	Path   string `json:"path"`
	// View is the plan's archive of the target's generated inputs, if any.
	View string `json:"view"`
	// Reads are the files of the build's units the target reads.
	Reads []artifact `json:"reads"`
	// Prebuilt are the build script output directories it reads.
	Prebuilt []string `json:"prebuilt"`
	// Executable is the path of the test binary among Reads, if any.
	Executable string `json:"executable"`
}

type request struct {
	Jobs        []job            `json:"jobs"`
	Tests       []target         `json:"tests"`
	Crates      []crate          `json:"crates"`
	Prebuilt    []prebuiltOutput `json:"prebuilt"`
	Tolerate    bool             `json:"tolerate"`
	Incremental bool             `json:"incremental"`
	Toolchain   string           `json:"toolchain"`
}

// detachedPlan is the plan of the third-party units that read nothing of
// the workspace, as plan.py writes it.
type detachedPlan struct {
	Units    []unit           `json:"units"`
	Crates   []crate          `json:"crates"`
	Prebuilt []prebuiltOutput `json:"prebuilt"`
	// Reads are the files the rest of the whole plan reads from these units.
	Reads []artifact `json:"reads"`
}

// bare runs an exec as its command alone: no unit calls Dagger or needs an
// init process, and a build of many units would pay for both in each one.
var bare = dagger.ContainerWithExecOpts{DisableDaggerInDagger: true, NoInit: true}

// pkgExec is bare for a crate's compile, which also opts into transparent huge
// pages: rustc and LLVM grow large heaps and save page-fault overhead on hosts
// with THP enabled (Linux 6.18+), matching dagger/go's gobuild.
var pkgExec = dagger.ContainerWithExecOpts{DisableDaggerInDagger: true, NoInit: true, TransparentHugePages: true}

// readsDir is where a unit finds the files it reads of other units; unit.sh
// links each from the path Cargo's command names.
const readsDir = "/reads"

// stateDir is where a workspace unit's shared rustc -C incremental cache
// volume is mounted. rustc isolates each compile in a private s-*-working/
// session directory (FLOCK WRITE) while taking a shared FLOCK READ lock on
// the prior finalized session and auto-GC'ing stale sessions after 10s, so
// CacheSharingMode.SHARED is safe across concurrent containers.
const stateDir = "/inc/state"

// unitIncrementalKey returns a stable, toolchain- and flag-scoped CacheVolume
// key for a workspace crate's rustc -C incremental directory, or "" for units
// that should remain non-incremental (external crates, doctests, build scripts,
// or LTO / release-level optimization builds).
//
// Hashing the full normalized argv, sorted env, and toolchain identity ensures
// two builds with different rustc CLI flags or compiler versions never share a
// crate directory and trigger rustc's invalidate_old_session_dir path, while
// remaining stable across .rs source edits.
func unitIncrementalKey(u unit, toolchain string) string {
	if u.External || u.Kind == "doctest" || strings.HasPrefix(u.Name, "build_script_") {
		return ""
	}
	var spec struct {
		Argv []string          `json:"argv"`
		Env  map[string]string `json:"env"`
	}
	if err := json.Unmarshal([]byte(u.Command), &spec); err != nil || len(spec.Argv) == 0 {
		return ""
	}
	for i := 1; i < len(spec.Argv); i++ {
		opt := ""
		if spec.Argv[i] == "-C" && i+1 < len(spec.Argv) {
			opt = spec.Argv[i+1]
		} else if after, ok := strings.CutPrefix(spec.Argv[i], "-C"); ok && after != "" {
			opt = after
		}
		if opt == "lto" || (strings.HasPrefix(opt, "lto=") && opt != "lto=off" && opt != "lto=no") {
			return ""
		}
		if opt == "opt-level=3" || opt == "opt-level=s" || opt == "opt-level=z" {
			return ""
		}
	}
	keys := make([]string, 0, len(spec.Env))
	for k := range spec.Env {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	h := sha256.New()
	h.Write([]byte(toolchain + "\x00" + u.Dir + "\x00" + u.Out + "\x00"))
	for _, arg := range spec.Argv {
		h.Write([]byte(arg + "\x00"))
	}
	h.Write([]byte("\x01"))
	for _, k := range keys {
		h.Write([]byte(k + "=" + spec.Env[k] + "\n"))
	}
	sum := h.Sum(nil)
	return "rust-inc:" + u.Name + ":" + hex.EncodeToString(sum[:16])
}

// cacheHitThreshold separates fast cached lookups from cold container execs
// when adapting concurrency: fast completions let cache-hit DAG walks burst
// past the cold-exec bound, while any exec still running past this threshold
// snaps concurrency back down to the cold-exec bound.
const cacheHitThreshold = 200 * time.Millisecond

// availableMemoryGiB returns the container/host memory limit in GiB (0 if unknown).
func availableMemoryGiB() int {
	const giB = 1024 * 1024 * 1024
	const maxFinite = int64(1) << 50
	var limit int64
	update := func(bytes int64) {
		if bytes <= 0 || bytes >= maxFinite {
			return
		}
		if limit == 0 || bytes < limit {
			limit = bytes
		}
	}
	for _, p := range []string{"/sys/fs/cgroup/memory.max", "/sys/fs/cgroup/memory/memory.limit_in_bytes"} {
		if data, err := os.ReadFile(p); err == nil {
			s := strings.TrimSpace(string(data))
			if s != "" && s != "max" {
				if n, err := strconv.ParseInt(s, 10, 64); err == nil {
					update(n)
				}
			}
		}
	}
	if data, err := os.ReadFile("/proc/meminfo"); err == nil {
		for _, line := range strings.Split(string(data), "\n") {
			if rest, ok := strings.CutPrefix(line, "MemTotal:"); ok {
				fields := strings.Fields(rest)
				if len(fields) > 0 {
					if kb, err := strconv.ParseInt(fields[0], 10, 64); err == nil {
						update(kb * 1024)
					}
				}
				break
			}
		}
	}
	if limit <= 0 {
		return 0
	}
	return max(1, int(limit/giB))
}

// compileConcurrency bounds concurrent cold rustc execs without OOMing or
// thrashing internal LLVM codegen-unit thread pools:
//   - 1-8 CPUs: min(12, max(1, cpus*3/2)) (matches gobuild)
//   - >8 CPUs:  min(24, max(12, cpus/2))
//   - Memory cap when known: max(2, memGiB/2) (~2 GiB budget per heavy rustc).
func compileConcurrency(cpus, memGiB int) int {
	var limit int
	if cpus <= 8 {
		limit = min(12, max(1, cpus*3/2))
	} else {
		limit = min(24, max(12, cpus/2))
	}
	if memGiB > 0 {
		limit = min(limit, max(2, memGiB/2))
	}
	return max(1, limit)
}

// concurrency is how many cold unit execs run at once.
func concurrency() int {
	return compileConcurrency(runtime.GOMAXPROCS(0), availableMemoryGiB())
}

// cacheBurstLimit is the upper bound for fast cache-hit lookups.
func cacheBurstLimit(base int) int {
	return min(96, max(base*4, 64))
}

// testConcurrency bounds concurrent cold test containers. Paired with the
// per-container worker cap in /w/unit (16 default), total active test
// processes stay within ~1-2x host cores instead of N_targets * N_cores.
func testConcurrency(cpus int) int {
	return max(1, min(cpus, max(2, min(8, cpus/8))))
}

// isOptimizedBuild reports whether a recorded rustc command runs heavy LLVM
// optimization (opt-level=2/3/s/z), where LLVM dominates compile time and
// quit-on-rmeta pipelining pays off strongly.
func isOptimizedBuild(command string) bool {
	for _, flag := range []string{"opt-level=2", "opt-level=3", "opt-level=s", "opt-level=z"} {
		if strings.Contains(command, flag) {
			return true
		}
	}
	return false
}

type result struct {
	done     chan struct{}
	err      error
	linkDone chan struct{}
	linkErr  error
	// dir, status and log are what the unit's exec left.
	dir    *dagger.Directory
	status *dagger.File
	log    *dagger.File
	// outside is set when the unit, or one it reads, read a path outside
	// its inputs: its dependents pass the marker on without compiling.
	outside bool
	// files are the output files other units read, by name, each keyed by
	// its content; for an outside unit, its marker alone.
	files map[string]*dagger.File
	// later guards files once the unit is done, for async .rlib hashing and
	// walks after its own.
	later sync.Mutex
}

// file is a file of a finished unit's output, keyed by its content. The
// unit's walk published what its own units read; a later walk that reads
// another file gets it here, once.
func (r *result) file(ctx context.Context, name string) (*dagger.File, error) {
	if !strings.HasSuffix(name, ".rmeta") && r.linkDone != nil {
		<-r.linkDone
		if r.linkErr != nil {
			return nil, r.linkErr
		}
	}
	r.later.Lock()
	defer r.later.Unlock()
	if f := r.files[name]; f != nil {
		return f, nil
	}
	f, err := r.dir.File(name).Sync(ctx, core.FileSyncOpts{KeyByContent: true})
	if err != nil {
		return nil, err
	}
	if r.files == nil {
		r.files = map[string]*dagger.File{}
	}
	r.files[name] = f
	return f, nil
}

// Ready answers once the helper is built: an engine that has built it
// keeps it, so a caller can pay for the build ahead of the first compile.
func (m *Replay) Ready() bool { return true }

// archive is a crate's archive on crates.io, named by its checksum, so the
// engine holds one copy for every plan and project that locks the version.
func archive(c crate) *dagger.File {
	file := c.Name + "-" + c.Version + ".crate"
	return dag.HTTP("https://static.crates.io/crates/"+c.Name+"/"+file,
		dagger.HTTPOpts{Checksum: "sha256:" + c.Checksum})
}

// Archives is the crates.io archive of each crate in crates, a JSON list,
// under the name Cargo gives it. A command asks once for the whole list:
// asking per crate would have the engine look each one up on every command.
func (m *Replay) Archives(crates string) (*dagger.Directory, error) {
	var list []crate
	if err := json.Unmarshal([]byte(crates), &list); err != nil {
		return nil, fmt.Errorf("crates: %w", err)
	}
	dir := dag.Directory()
	for _, c := range list {
		dir = dir.WithFile(c.Name+"-"+c.Version+".crate", archive(c))
	}
	return dir, nil
}

// Sources is what units read that neither they nor the workspace made: the
// unpacked source of each crate in crates, and each build script output
// directory in prebuilt, archived in archives, both JSON lists, in their
// order. Each is a step keyed by its archive's content, so every plan that
// reads it shares it, and no unit asks the plan for it.
func (m *Replay) Sources(
	ctx context.Context,
	// The toolchain, which unpacks the archives.
	toolchain *dagger.Container,
	crates string,
	// The archives of what build scripts generated.
	// +optional
	archives *dagger.Directory,
	// +optional
	prebuilt string,
) (*ReplaySources, error) {
	var list []crate
	if err := json.Unmarshal([]byte(crates), &list); err != nil {
		return nil, fmt.Errorf("crates: %w", err)
	}
	var built []prebuiltOutput
	if prebuilt != "" {
		if err := json.Unmarshal([]byte(prebuilt), &built); err != nil {
			return nil, fmt.Errorf("prebuilt: %w", err)
		}
	}
	outs, err := unpackOutputs(ctx, toolchain, archives, built)
	if err != nil {
		return nil, err
	}
	return &ReplaySources{Directories: unpackCrates(toolchain, list), Prebuilt: outs}, nil
}

// unpackCrates is each crate's source directory, in their order.
func unpackCrates(toolchain *dagger.Container, crates []crate) []*dagger.Directory {
	dirs := make([]*dagger.Directory, len(crates))
	for i, c := range crates {
		dirs[i] = toolchain.
			WithMountedFile("/tmp/crate.tar.gz", archive(c)).
			WithExec([]string{"sh", "-c", "mkdir /unpacked && tar -xzf /tmp/crate.tar.gz -C /unpacked"}, bare).
			Directory("/unpacked/" + c.Name + "-" + c.Version)
	}
	return dirs
}

// unpackOutput is a build script's output directory, from its archive keyed
// by content: a script that ran again and left the same files leaves what
// read them cached.
func unpackOutput(toolchain *dagger.Container, file *dagger.File, at string) *dagger.Directory {
	return toolchain.
		WithMountedFile("/tmp/prebuilt.tar", file).
		WithExec([]string{"sh", "-c", "mkdir /unpacked && tar -xf /tmp/prebuilt.tar -C /unpacked"}, bare).
		Directory("/unpacked" + at)
}

// unpackOutputs is each prebuilt output directory, in their order.
func unpackOutputs(ctx context.Context, toolchain *dagger.Container, archives *dagger.Directory, built []prebuiltOutput) ([]*dagger.Directory, error) {
	outs := make([]*dagger.Directory, len(built))
	errs := make([]error, len(built))
	var wg sync.WaitGroup
	for i, p := range built {
		wg.Add(1)
		go func() {
			defer wg.Done()
			file, err := archives.File(p.Archive).Sync(ctx, core.FileSyncOpts{KeyByContent: true})
			if err != nil {
				errs[i] = fmt.Errorf("%s: %w", p.Path, err)
				return
			}
			outs[i] = unpackOutput(toolchain, file, p.Path)
		}()
	}
	wg.Wait()
	return outs, errors.Join(errs...)
}

// ReplaySources is what Sources returns, for Schedule.
type ReplaySources struct {
	// Each crate's source directory, in the order they were asked for.
	Directories []*dagger.Directory
	// Each prebuilt output directory, in the order they were asked for.
	Prebuilt []*dagger.Directory
}

// maxWaves bounds the planning passes of one command: each but the last two
// answers at least one build script, and no dependency graph has chains of
// build scripts that long.
const maxWaves = 64

// Waves plans a command with Cargo, running each third-party build script
// in a step of its own. Cargo plans over stubs and runs no script: a
// stand-in records how Cargo starts each one, and prints the script's
// answer once it has run. A pass says which scripts can run next (plan.py);
// they run here, each keyed by what it reads, with the units their binaries
// are compiled from, and the next pass gives Cargo what they printed. A
// change to the lockfile therefore runs the passes again, and only the
// scripts and units it reaches.
//
// The build scripts of the workspace, and those that read it, are left to
// the passes that see the workspace: the last pass here has Cargo take as
// built the third-party units they are compiled from.
//
// Cargo starts a dependency's build script the same way under a build, a
// check and Clippy, and a run is known by everything Cargo gave it. A
// command given what another's passes found has Cargo take those answers
// in its first pass, and runs only the scripts it starts another way.
func (m *Replay) Waves(
	ctx context.Context,
	// The toolchain: each unit's and each script's container before its
	// inputs are mounted.
	toolchain *dagger.Container,
	// The container Cargo plans in: the workspace's manifests over stubs,
	// with the sources of its dependencies.
	planner *dagger.Container,
	// The command of a planning pass.
	command []string,
	// What the build scripts printed in another command's passes over the
	// same dependencies, by the key of each run.
	// +optional
	answers *dagger.Directory,
	// The archives of what those scripts generated.
	// +optional
	archives *dagger.Directory,
) (*ReplayWaves, error) {
	if answers == nil || archives == nil {
		answers, archives = dag.Directory(), dag.Directory()
	}
	unpacked := map[string]*dagger.Directory{}
	built := map[string]*result{}
	// The units given to a pass as built, each with the checksum of the
	// command it was built from.
	var given []string
	pass := planner
	for range maxWaves {
		pass = pass.WithMountedDirectory("/answers", answers).WithExec(command, bare)
		body, err := pass.File("/rec/actions/wave.json").Contents(ctx)
		if err != nil {
			return nil, execFailure(err)
		}
		var p wavePlan
		if err := json.Unmarshal([]byte(body), &p); err != nil {
			return nil, fmt.Errorf("planning pass: %w", err)
		}
		if !p.Supported || len(p.Scripts)+len(p.Serve) == 0 {
			return &ReplayWaves{Pass: pass, Archives: archives, Answers: answers}, nil
		}
		for i, dir := range unpackCrates(toolchain, p.Crates) {
			if unpacked[p.Crates[i].Path] == nil {
				unpacked[p.Crates[i].Path] = dir
			}
		}
		// The output of a script that answered before these passes began.
		var found []prebuiltOutput
		for _, o := range p.Prebuilt {
			if unpacked[o.Path] == nil {
				found = append(found, o)
			}
		}
		outputs, err := unpackOutputs(ctx, toolchain, archives, found)
		if err != nil {
			return nil, err
		}
		for i, o := range found {
			unpacked[o.Path] = outputs[i]
		}
		// The units the scripts are compiled from, less those a wave before
		// built. Each script runs as soon as its own executable is built.
		var units []unit
		for _, u := range p.Units {
			if built[u.Out] == nil {
				units = append(units, u)
			}
		}
		planned := pass
		w := &walk{
			units:    units,
			base:     func(int) *dagger.Container { return toolchain },
			views:    func(dir string) *dagger.Directory { return planned.Directory(dir) },
			unpacked: unpacked,
			tolerate: true,
			built:    built,
		}
		for _, s := range p.Scripts {
			w.reads = append(w.reads, s.Program)
		}
		results, err := w.start(ctx)
		if err != nil {
			return nil, err
		}
		ran, err := runScripts(ctx, toolchain, pass, p.Scripts, unpacked, func(out string) (*result, error) {
			if r, ok := results[out]; ok {
				return finished(r, out)
			}
			return finished(built[out], out)
		})
		if err != nil {
			return nil, err
		}
		if err := failure(units, results); err != nil {
			return nil, err
		}
		for out, r := range results {
			built[out] = r
		}
		for i, s := range p.Scripts {
			if ran[i].archive == nil {
				// Left to the passes that see the workspace.
				answers = answers.WithNewFile(s.Key+".pass", ran[i].status)
				continue
			}
			answers = answers.WithNewFile(s.Key, ran[i].printed)
			archives = archives.WithFile(s.Key+".tar", ran[i].archive)
			unpacked[s.Out] = unpackOutput(toolchain, ran[i].archive, s.Out)
		}
		for _, g := range p.Serve {
			r, err := finished(built[g.Out], g.Out)
			if err != nil {
				return nil, err
			}
			pass = pass.WithMountedDirectory("/built/"+g.Name, r.dir, dagger.ContainerWithMountedDirectoryOpts{ReadOnly: true})
			given = append(given, g.Name+" "+g.Recorded+"\n")
		}
		if len(p.Serve) > 0 {
			// One file names them all: a file for each would be a layer for
			// each on the planner, which the engine flattens once they are
			// too many, copying all of it.
			pass = pass.WithNewFile("/built/sums", strings.Join(given, ""))
		}
	}
	return nil, errors.New("planning did not settle: a pass kept asking for build scripts")
}

// finished waits for a unit that a build script or a planning pass needs,
// and returns its result. Such a unit reads nothing of the workspace.
func finished(r *result, out string) (*result, error) {
	if r == nil {
		return nil, fmt.Errorf("the plan does not build %s", out)
	}
	<-r.done
	if r.err != nil {
		return nil, r.err
	}
	if r.outside {
		return nil, fmt.Errorf("%s: a third-party unit read the workspace", out)
	}
	return r, nil
}

// scriptRun is what a build script's step left: what the script printed and
// the archive of its output directory, or with no archive the status that
// leaves it to the passes that see the workspace.
type scriptRun struct {
	printed string
	archive *dagger.File
	status  string
}

// runScripts runs each build script in a step of its own, once its
// executable is built: the toolchain with the executable, its package's
// source and what it reads of other scripts mounted read-only, keyed by
// their content.
func runScripts(
	ctx context.Context,
	toolchain *dagger.Container,
	pass *dagger.Container,
	scripts []script,
	unpacked map[string]*dagger.Directory,
	// built waits for a unit and returns its result.
	built func(out string) (*result, error),
) ([]scriptRun, error) {
	readOnly := dagger.ContainerWithMountedDirectoryOpts{ReadOnly: true}
	byContent := core.FileSyncOpts{KeyByContent: true}
	ran := make([]scriptRun, len(scripts))
	errs := make([]error, len(scripts))
	var wg sync.WaitGroup
	for i, s := range scripts {
		wg.Add(1)
		go func() {
			defer wg.Done()
			fail := func(err error) { errs[i] = fmt.Errorf("build script %s: %w", s.Name, err) }
			ctr := toolchain.WithNewFile("/rec/"+s.Name+".json", s.Command)
			if s.View != "" {
				view, err := pass.Directory(path.Dir(s.View)).File(path.Base(s.View)).Sync(ctx, byContent)
				if err != nil {
					fail(err)
					return
				}
				ctr = ctr.WithMountedFile("/view/inputs.tar", view, core.ContainerWithMountedFileOpts{ReadOnly: true})
			}
			for _, at := range append(append([]string{}, s.Sources...), s.Prebuilt...) {
				dir := unpacked[at]
				if dir == nil {
					fail(fmt.Errorf("no archive for %s", at))
					return
				}
				ctr = ctr.WithMountedDirectory(at, dir, readOnly)
			}
			compiled, err := built(s.Program.Output)
			if err != nil {
				fail(err)
				return
			}
			program, err := compiled.file(ctx, s.Program.Name)
			if err != nil {
				fail(err)
				return
			}
			step := ctr.
				WithMountedFile(s.Program.Path, program, core.ContainerWithMountedFileOpts{ReadOnly: true}).
				WithExec([]string{"/w/unit", "script-run", "/rec/" + s.Name + ".json", s.Out, s.Dir}, bare)
			status, err := step.File("/res/status").Contents(ctx)
			if err != nil {
				fail(execFailure(err))
				return
			}
			if status = strings.TrimSpace(status); status != "0" {
				ran[i].status = status
				return
			}
			if ran[i].printed, err = step.File("/res/stdout").Contents(ctx); err != nil {
				fail(err)
				return
			}
			// A file's content key covers its path. The archive is keyed under
			// the name the plan gives it, as each later call reads it: what
			// mounts the script's output is then the same step in all of them.
			named := dag.Directory().WithFile(s.Key+".tar", step.File("/res/out.tar"))
			if ran[i].archive, err = named.File(s.Key+".tar").Sync(ctx, byContent); err != nil {
				fail(err)
			}
		}()
	}
	wg.Wait()
	return ran, errors.Join(errs...)
}

// Detached builds the third-party units that read nothing of the workspace:
// those of plan, the file plan.py writes them in. The call is keyed by the
// content of that file, which no edit to the workspace changes, so a
// command after the first gets these results from the engine's cache
// without visiting a unit.
func (m *Replay) Detached(
	ctx context.Context,
	// The toolchain: each unit's container before its inputs are mounted.
	toolchain *dagger.Container,
	// The archives of what build scripts generated.
	archives *dagger.Directory,
	// The units, what they mount and the files read from them.
	plan *dagger.File,
) (*ReplayDetached, error) {
	body, err := plan.Contents(ctx)
	if err != nil {
		return nil, fmt.Errorf("detached plan: %w", err)
	}
	var p detachedPlan
	if err := json.Unmarshal([]byte(body), &p); err != nil {
		return nil, fmt.Errorf("detached plan: %w", err)
	}
	for _, u := range p.Units {
		if u.View != "" {
			return nil, fmt.Errorf("%s: a detached unit has inputs the plan generated", u.name())
		}
	}
	outputs, err := unpackOutputs(ctx, toolchain, archives, p.Prebuilt)
	if err != nil {
		return nil, err
	}
	unpacked := map[string]*dagger.Directory{}
	for i, dir := range unpackCrates(toolchain, p.Crates) {
		unpacked[p.Crates[i].Path] = dir
	}
	for i, dir := range outputs {
		unpacked[p.Prebuilt[i].Path] = dir
	}
	w := &walk{
		units:    p.Units,
		base:     func(int) *dagger.Container { return toolchain },
		unpacked: unpacked,
		// An outside read is reported, never an error here: the units are
		// then scheduled with the workspace's, which settles it.
		tolerate: true,
		built:    map[string]*result{},
		reads:    p.Reads,
	}
	results, err := w.run(ctx)
	if err != nil {
		return nil, err
	}
	out := &ReplayDetached{}
	statuses := make([]*dagger.File, len(p.Units))
	for i, u := range p.Units {
		r := results[u.Out]
		if r.outside {
			return &ReplayDetached{Outside: true}, nil
		}
		out.Outputs = append(out.Outputs, u.Out)
		out.Directories = append(out.Directories, r.dir)
		statuses[i] = r.status
	}
	for _, a := range p.Reads {
		out.Paths = append(out.Paths, a.Output+"/"+a.Name)
		out.Files = append(out.Files, results[a.Output].files[a.Name])
	}
	out.Marks = dag.Directory().WithFiles(".", statuses)
	return out, nil
}

// Schedule runs the units of request, each in the container of bases at its
// index, with its command and generated inputs read from planner, and
// returns their outputs in the same order. It gives each test target of
// request its container, in runners at its index, with what the target
// reads of those outputs.
func (m *Replay) Schedule(
	ctx context.Context,
	// The container Cargo planned in, which holds each unit's recorded
	// command and its archive of generated inputs.
	planner *dagger.Container,
	// Each unit's toolchain with its sources mounted, in request's order.
	bases []*dagger.Container,
	// What Sources returned for the request's crates, in their order.
	sources *ReplaySources,
	// What Detached returned for the plan's detached units, which the
	// request then leaves out.
	// +optional
	detached *ReplayDetached,
	// Each test target's toolchain with its sources mounted, in request's
	// order.
	// +optional
	runners []*dagger.Container,
	// The units, the test targets and what they read, as JSON.
	request string,
) (*ReplayBuild, error) {
	var req requestBody
	if err := json.Unmarshal([]byte(request), &req); err != nil {
		return nil, fmt.Errorf("request: %w", err)
	}
	if len(req.Jobs) != len(bases) {
		return nil, fmt.Errorf("%d units for %d containers", len(req.Jobs), len(bases))
	}
	if len(req.Tests) != len(runners) {
		return nil, fmt.Errorf("%d test targets for %d containers", len(req.Tests), len(runners))
	}
	if len(req.Crates) != len(sources.Directories) {
		return nil, fmt.Errorf("%d crates for %d sources", len(req.Crates), len(sources.Directories))
	}
	if len(req.Prebuilt) != len(sources.Prebuilt) {
		return nil, fmt.Errorf("%d prebuilt outputs for %d sources", len(req.Prebuilt), len(sources.Prebuilt))
	}
	// What a unit mounts read-only, by the path Cargo gives it: crate
	// sources and prebuilt outputs.
	unpacked := map[string]*dagger.Directory{}
	for i, c := range req.Crates {
		unpacked[c.Path] = sources.Directories[i]
	}
	for i, p := range req.Prebuilt {
		unpacked[p.Path] = sources.Prebuilt[i]
	}
	units := make([]unit, len(req.Jobs))
	for i, j := range req.Jobs {
		units[i] = j.Unit
	}
	// A detached unit is a result already: the files the plan's units read
	// from it are there, each under the path it was published at.
	built := map[string]*result{}
	marks := dag.Directory()
	if detached != nil {
		marks = detached.Marks
		for i, out := range detached.Outputs {
			built[out] = &result{dir: detached.Directories[i], files: map[string]*dagger.File{}}
		}
		for i, at := range detached.Paths {
			built[path.Dir(at)].files[path.Base(at)] = detached.Files[i]
		}
	}
	w := &walk{
		units:       units,
		base:        func(i int) *dagger.Container { return bases[i] },
		views:       func(dir string) *dagger.Directory { return planner.Directory(dir) },
		unpacked:    unpacked,
		tolerate:    req.Tolerate,
		incremental: req.Incremental,
		toolchain:   req.Toolchain,
		listed:      func(i int) bool { return req.Jobs[i].Listed },
		built:       built,
	}
	for _, t := range req.Tests {
		w.reads = append(w.reads, t.Reads...)
	}
	results, err := w.run(ctx)
	if err != nil {
		return nil, err
	}
	for out, r := range built {
		results[out] = r
	}
	prepared, err := prepare(ctx, planner, runners, req.Tests, unpacked, results)
	if err != nil {
		return nil, err
	}
	out := &ReplayBuild{Directories: make([]*dagger.Directory, len(units)), Logs: dag.Directory(), Runners: prepared}
	statuses := make([]*dagger.File, len(units))
	for i, u := range units {
		r := results[u.Out]
		out.Directories[i] = r.dir
		statuses[i] = r.status
		if !u.External {
			out.Logs = out.Logs.WithFile(u.name()+".log", r.log)
		}
	}
	out.Marks = marks.WithFiles(".", statuses)
	return out, nil
}

// RunTests executes prepared test containers with bounded concurrency and
// returns a directory containing each target's outcome file (<id>.test) and,
// when a pass-1 target fails and records per-case failures, <id>.failed.
func (m *Replay) RunTests(
	ctx context.Context,
	// Each target's container with its test command already attached via WithExec.
	containers []*dagger.Container,
	// Each target's ID, matching /res/<id>.test in containers' order.
	ids []string,
	// Fail the call if any container fails (used for pass-2 retries).
	// +optional
	expectSuccess bool,
) (*dagger.Directory, error) {
	if len(containers) != len(ids) {
		return nil, fmt.Errorf("%d test containers for %d ids", len(containers), len(ids))
	}
	if len(containers) == 0 {
		return dag.Directory(), nil
	}
	baseLimit := testConcurrency(runtime.GOMAXPROCS(0))
	slots := newGate(baseLimit, cacheBurstLimit(baseLimit), 0, cacheHitThreshold)

	statuses := make([]string, len(containers))
	failedLists := make([]string, len(containers))
	errs := make([]error, len(containers))

	var wg sync.WaitGroup
	for i := range containers {
		wg.Add(1)
		go func() {
			defer wg.Done()
			slots.acquire(int64(len(containers) - i))
			lease := slots.startLease()
			status, err := containers[i].File("/res/" + ids[i] + ".test").Contents(ctx)
			lease.end()
			if err != nil {
				errs[i] = execFailure(err)
				return
			}
			statuses[i] = status
			if !expectSuccess && strings.TrimSpace(status) != "" {
				if raw, err := containers[i].File("/res/failed").Contents(ctx); err == nil {
					if trimmed := strings.TrimSpace(raw); trimmed != "" {
						failedLists[i] = trimmed + "\n"
					}
				}
			}
		}()
	}
	wg.Wait()
	if err := errors.Join(errs...); err != nil {
		return nil, err
	}
	dir := dag.Directory()
	for i, id := range ids {
		dir = dir.WithNewFile(id+".test", statuses[i])
		if failedLists[i] != "" {
			dir = dir.WithNewFile(id+".failed", failedLists[i])
		}
	}
	return dir, nil
}

// walk runs units the way the go module's gobuild walks packages: a unit
// starts when the units it reads are done and a slot is free, the slot
// going to the unit the longest chain waits for.
type walk struct {
	units []unit
	// base is the container of the unit at an index, its sources mounted.
	base func(i int) *dagger.Container
	// views is the directory that holds a generated-input archive, given
	// the directory part of its path in the plan.
	views func(dir string) *dagger.Directory
	// unpacked is what a unit mounts read-only, by the path Cargo gives it:
	// crate sources and prebuilt outputs.
	unpacked map[string]*dagger.Directory
	// tolerate lets a unit report a read outside its inputs in its status
	// in place of failing.
	tolerate bool
	// incremental mounts a shared CacheVolume for workspace rustc -C incremental.
	incremental bool
	// toolchain scopes incremental CacheVolume keys across rustc upgrades.
	toolchain string
	// listed says the unit at an index compiles from the files its
	// package's manifest lists, not the whole directory. Nil for none.
	listed func(i int) bool
	// built are the results of units an earlier call built, by output
	// directory.
	built map[string]*result
	// reads are files to publish besides those the walk's own units read.
	reads []artifact
}

// run builds every unit and returns their results by output directory, or
// the failure at the bottom of the first failed chain.
func (w *walk) run(ctx context.Context) (map[string]*result, error) {
	results, err := w.start(ctx)
	if err != nil {
		return nil, err
	}
	if err := failure(w.units, results); err != nil {
		return nil, err
	}
	return results, nil
}

// failure waits for the units and returns the failure at the bottom of the
// first failed chain, if one failed.
func failure(units []unit, results map[string]*result) error {
	var failures []string
	for _, u := range units {
		r := results[u.Out]
		<-r.done
		if r.linkDone != nil {
			<-r.linkDone
		}
		if r.err != nil {
			failures = append(failures, r.err.Error())
		} else if r.linkErr != nil {
			failures = append(failures, r.linkErr.Error())
		}
	}
	if len(failures) == 0 {
		return nil
	}
	// Report each failure once: the unit that failed, not every dependent
	// that waited on it.
	sort.Strings(failures)
	return errors.New(shortest(failures))
}

// start starts every unit and returns their results by output directory,
// each done when its unit is.
func (w *walk) start(ctx context.Context) (map[string]*result, error) {
	results := map[string]*result{}
	consumers := map[string][]string{}
	publish := map[string]map[string]bool{}
	published := func(a artifact) {
		if publish[a.Output] == nil {
			publish[a.Output] = map[string]bool{}
		}
		publish[a.Output][a.Name] = true
	}
	for _, u := range w.units {
		results[u.Out] = &result{done: make(chan struct{}), linkDone: make(chan struct{}), files: map[string]*dagger.File{}}
		for _, d := range u.Deps {
			consumers[d] = append(consumers[d], u.Out)
		}
		for _, a := range reads(u) {
			published(a)
		}
	}
	for _, a := range w.reads {
		published(a)
	}
	// resultOf is a unit's result, built here or by an earlier call.
	resultOf := func(out string) (*result, bool) {
		if r, ok := results[out]; ok {
			return r, true
		}
		r, ok := w.built[out]
		return r, ok
	}
	// The generated-input archives live in one directory of the plan. It
	// is resolved once, so each archive is a lookup in a directory the
	// engine already holds, not a walk from the plan's container.
	views := map[string]*dagger.Directory{}
	for _, u := range w.units {
		if v := u.View; v != "" && views[path.Dir(v)] == nil {
			dir, err := w.views(path.Dir(v)).Sync(ctx)
			if err != nil {
				return nil, fmt.Errorf("generated inputs: %w", err)
			}
			views[path.Dir(v)] = dir
		}
	}
	heights := heightsOf(w.units, consumers)
	limit := concurrency()
	first := firstSlots(w.units, results, heights, limit)
	slots := newGate(limit, cacheBurstLimit(limit), len(first), cacheHitThreshold)

	for i, u := range w.units {
		go func() {
			r := results[u.Out]
			asyncLink := false
			hasPreAcquired := first[u.Out]
			defer func() {
				if hasPreAcquired {
					slots.releasePreAcquired()
				}
				if !asyncLink {
					close(r.linkDone)
				}
			}()
			defer close(r.done)
			id := u.name()
			dest := "/rec/" + id + ".json"

			// The generated inputs depend only on the plan: they are read
			// while the unit's dependencies build.
			var view *dagger.File
			var viewErr error
			var prep sync.WaitGroup
			if u.View != "" {
				prep.Add(1)
				go func() {
					defer prep.Done()
					view, viewErr = views[path.Dir(u.View)].File(path.Base(u.View)).Sync(ctx, core.FileSyncOpts{KeyByContent: true})
				}()
			}

			skipped := false
			for _, d := range u.Deps {
				dr, ok := resultOf(d)
				if !ok {
					r.err = fmt.Errorf("%s reads %s, which the plan does not build", id, d)
					return
				}
				if dr.done != nil {
					<-dr.done
				}
				if dr.err != nil {
					r.err = fmt.Errorf("%s: %w", id, dr.err)
					return
				}
				skipped = skipped || dr.outside
			}
			prep.Wait()
			if viewErr != nil {
				r.err = fmt.Errorf("%s: %w", id, viewErr)
				return
			}

			// The command is written in the step's own query: a file read
			// from the plan would cost a request of its own for its ID.
			ctr := w.base(i).WithNewFile(dest, u.Command)
			if view != nil {
				ctr = ctr.WithMountedFile("/view/inputs.tar", view, core.ContainerWithMountedFileOpts{ReadOnly: true})
			}
			for _, src := range append(append([]string{}, u.Sources...), u.Prebuilt...) {
				dir := w.unpacked[src]
				if dir == nil {
					r.err = fmt.Errorf("%s: no archive for %s", id, src)
					return
				}
				ctr = ctr.WithMountedDirectory(src, dir, dagger.ContainerWithMountedDirectoryOpts{ReadOnly: true})
			}
			// The files a unit reads of other units are mounted together,
			// read-only, in one directory: one mount and one request, however
			// many crates it depends on. Cargo's command names each file at
			// its own path, where unit.sh puts a link. A marker, and a file
			// whose name another already has there, are mounted in place.
			mounted := map[string]bool{}
			named := map[string]bool{}
			var together []*dagger.File
			var links []string
			for _, a := range reads(u) {
				dr, _ := resultOf(a.Output)
				at, name := a.Path, a.Name
				if dr.outside {
					at, name = a.Output+"/.outside", ".outside"
				}
				if mounted[at] {
					continue
				}
				mounted[at] = true
				f, err := dr.file(ctx, name)
				if err != nil {
					r.err = fmt.Errorf("%s: %w", id, err)
					return
				}
				if dr.outside || named[name] {
					ctr = ctr.WithMountedFile(at, f, core.ContainerWithMountedFileOpts{ReadOnly: true})
					continue
				}
				named[name] = true
				together = append(together, f)
				links = append(links, at+"\t"+name+"\n")
			}
			if len(together) > 0 {
				ctr = ctr.WithMountedFiles(readsDir, together).WithNewFile(dest+".reads", strings.Join(links, ""))
			}
			tolerate, listed := "0", "0"
			if w.tolerate {
				tolerate = "1"
			}
			if w.listed != nil && w.listed(i) {
				listed = "1"
			}
			state := "-"
			incKey := ""
			if w.incremental {
				if key := unitIncrementalKey(u, w.toolchain); key != "" {
					state = stateDir
					incKey = key
					ctr = ctr.WithMountedCache(stateDir, dag.CacheVolume(incKey), core.ContainerWithMountedCacheOpts{
						Sharing: core.CacheSharingModeShared,
					})
				}
			}

			var metaNames, linkNames []string
			for name := range publish[u.Out] {
				if strings.HasSuffix(name, ".rmeta") {
					metaNames = append(metaNames, name)
				} else {
					linkNames = append(linkNames, name)
				}
			}

			syncDirFiles := func(dir *dagger.Directory, list []string) error {
				if len(list) == 0 {
					return nil
				}
				files := make([]*dagger.File, len(list))
				errs := make([]error, len(list))
				var wg sync.WaitGroup
				for k, name := range list {
					wg.Add(1)
					go func() {
						defer wg.Done()
						files[k], errs[k] = dir.File(name).Sync(ctx, core.FileSyncOpts{KeyByContent: true})
					}()
				}
				wg.Wait()
				if err := errors.Join(errs...); err != nil {
					return fmt.Errorf("%s: %w", id, err)
				}
				r.later.Lock()
				for k, name := range list {
					r.files[name] = files[k]
				}
				r.later.Unlock()
				return nil
			}

			// Buck2/Bazel-style .rmeta/.rlib pipelining for optimized workspace
			// library units (-C opt-level=2|3|s|z) that emit both metadata and
			// link and unblock downstream library crates: in optimized builds
			// LLVM codegen is 85-95% of compile time, so running a fast
			// quit-on-rmeta step unblocks downstream crates immediately while
			// heavy LLVM optimization runs in parallel. In debug builds
			// (opt-level=0) frontend is ~50-65% of compile time, so duplicating
			// the frontend hurts on CPU-bound hosts.
			pipeline := incKey == "" && !u.External && !skipped && len(metaNames) > 0 &&
				isOptimizedBuild(u.Command) &&
				strings.Contains(u.Command, "--emit=") &&
				strings.Contains(u.Command, "link") &&
				strings.Contains(u.Command, "--json=")

			if pipeline {
				metaRan := ctr.WithExec(append([]string{"/w/unit", "meta", dest, u.Out, tolerate, listed, u.Dir, "-"}, u.Deps...), pkgExec)
				if !hasPreAcquired {
					slots.acquire(heights[u.Out] + 1000)
				} else {
					hasPreAcquired = false
				}
				lease := slots.startLease()
				metaStatus := metaRan.File("/res/" + id + ".status")
				contents, err := metaStatus.Contents(ctx)
				lease.end()
				if err != nil {
					r.err = execFailure(err)
					return
				}
				metaDir := metaRan.Directory(u.Out)
				r.outside = skipped || strings.Contains(contents, "\t")
				if r.outside {
					r.dir = metaDir
					r.status = metaStatus
					r.log = metaRan.File("/res/log")
					if len(publish[u.Out]) > 0 {
						if err := syncDirFiles(metaDir, []string{".outside"}); err != nil {
							r.err = err
							return
						}
					}
					return
				}
				if err := syncDirFiles(metaDir, metaNames); err != nil {
					r.err = err
					return
				}
				asyncLink = true
				go func() {
					defer close(r.linkDone)
					slots.acquire(heights[u.Out])
					linkLease := slots.startLease()
					ran := ctr.WithExec(append([]string{"/w/unit", "compile", dest, u.Out, tolerate, listed, u.Dir, state}, u.Deps...), pkgExec)
					status := ran.File("/res/" + id + ".status")
					_, err := status.Contents(ctx)
					linkLease.end()
					if err != nil {
						r.linkErr = execFailure(err)
						return
					}
					dir := ran.Directory(u.Out)
					r.status = status
					r.dir = dir
					r.log = ran.File("/res/log")
					if err := syncDirFiles(dir, linkNames); err != nil {
						r.linkErr = err
						return
					}
				}()
				return
			}

			ran := ctr.WithExec(append([]string{"/w/unit", "compile", dest, u.Out, tolerate, listed, u.Dir, state}, u.Deps...), pkgExec)

			if !hasPreAcquired {
				slots.acquire(heights[u.Out])
			} else {
				hasPreAcquired = false
			}
			lease := slots.startLease()

			r.status = ran.File("/res/" + id + ".status")
			// The request that runs the exec reads its status.
			contents, err := r.status.Contents(ctx)
			lease.end()
			if err != nil {
				r.err = execFailure(err)
				return
			}
			r.dir = ran.Directory(u.Out)
			r.log = ran.File("/res/log")
			r.outside = skipped || strings.Contains(contents, "\t")
			if r.outside {
				if len(publish[u.Out]) > 0 {
					metaNames = []string{".outside"}
				} else {
					metaNames = nil
				}
				linkNames = nil
			}
			// Metadata (.rmeta) and macros (.so) are keyed before closing r.done
			// so downstream libraries start immediately; .rlib archives hash in
			// parallel behind r.linkDone so only linking units wait for them.
			if err := syncDirFiles(r.dir, metaNames); err != nil {
				r.err = err
				return
			}
			if len(linkNames) > 0 {
				asyncLink = true
				go func() {
					defer close(r.linkDone)
					r.linkErr = syncDirFiles(r.dir, linkNames)
				}()
			}
		}()
	}
	return results, nil
}

// prepare gives each test target its container: its base with its command,
// its generated inputs and what it reads of the build mounted, the build's
// files read-only. Each file is keyed by its content, so a target whose
// inputs came out unchanged has run already.
func prepare(
	ctx context.Context,
	planner *dagger.Container,
	bases []*dagger.Container,
	tests []target,
	unpacked map[string]*dagger.Directory,
	results map[string]*result,
) ([]*dagger.Container, error) {
	// The commands and archives live in a few directories of the plan,
	// each resolved once.
	held := map[string]*dagger.Directory{}
	for _, t := range tests {
		for _, at := range []string{t.Script, t.View} {
			if dir := path.Dir(at); at != "" && held[dir] == nil {
				synced, err := planner.Directory(dir).Sync(ctx)
				if err != nil {
					return nil, fmt.Errorf("test inputs: %w", err)
				}
				held[dir] = synced
			}
		}
	}
	planned := func(at string) (*dagger.File, error) {
		return held[path.Dir(at)].File(path.Base(at)).Sync(ctx, core.FileSyncOpts{KeyByContent: true})
	}
	prepared := make([]*dagger.Container, len(tests))
	errs := make([]error, len(tests))
	var wg sync.WaitGroup
	for i, t := range tests {
		wg.Add(1)
		go func() {
			defer wg.Done()
			ctr := bases[i]
			// A unit that read outside its inputs leaves the round to be
			// built again: its targets are not run from this one.
			for _, a := range t.Reads {
				if r := results[a.Output]; r == nil {
					errs[i] = fmt.Errorf("%s reads %s, which the plan does not build", t.Script, a.Output)
					return
				} else if r.outside {
					prepared[i] = ctr
					return
				}
			}
			script, err := planned(t.Script)
			if err != nil {
				errs[i] = fmt.Errorf("%s: %w", t.Script, err)
				return
			}
			ctr = ctr.WithMountedFile(t.Path, script, core.ContainerWithMountedFileOpts{ReadOnly: true})
			if t.View != "" {
				view, err := planned(t.View)
				if err != nil {
					errs[i] = fmt.Errorf("%s: %w", t.Script, err)
					return
				}
				ctr = ctr.WithMountedFile("/view/inputs.tar", view, core.ContainerWithMountedFileOpts{ReadOnly: true})
			}
			for _, at := range t.Prebuilt {
				dir := unpacked[at]
				if dir == nil {
					errs[i] = fmt.Errorf("%s: no archive for %s", t.Script, at)
					return
				}
				ctr = ctr.WithMountedDirectory(at, dir, dagger.ContainerWithMountedDirectoryOpts{ReadOnly: true})
			}
			mounted := map[string]bool{}
			for _, a := range t.Reads {
				if mounted[a.Path] {
					continue
				}
				mounted[a.Path] = true
				r := results[a.Output]
				f, err := r.file(ctx, a.Name)
				if err != nil {
					errs[i] = fmt.Errorf("%s: %w", t.Script, err)
					return
				}
				if a.Path == t.Executable {
					// A file of the container, on the file system of the
					// directory it is in, as Cargo leaves it.
					ctr = ctr.WithFile(a.Path, f)
					continue
				}
				ctr = ctr.WithMountedFile(a.Path, f, core.ContainerWithMountedFileOpts{ReadOnly: true})
			}
			prepared[i] = ctr
		}()
	}
	wg.Wait()
	return prepared, errors.Join(errs...)
}

type requestBody = request

// reads are the files of other units a unit's compile reads: what the
// compiler links or loads, and helper binaries at the path Cargo names.
func reads(u unit) []artifact {
	return append(append([]artifact{}, u.Inputs...), u.Helpers...)
}

// shortest is the failure at the bottom of a chain: a dependent's error
// wraps its dependency's, so the shortest message is the original.
func shortest(errs []string) string {
	s := errs[0]
	for _, e := range errs[1:] {
		if len(e) < len(s) {
			s = e
		}
	}
	return s
}

// heightsOf is each unit's priority for a slot: the longest chain of units
// that read it, so the walk starts first what a long chain waits for.
func heightsOf(units []unit, consumers map[string][]string) map[string]int64 {
	heights := map[string]int64{}
	var heightOf func(out string) int64
	heightOf = func(out string) int64 {
		if v, ok := heights[out]; ok {
			return v
		}
		heights[out] = 1
		var above int64
		for _, up := range consumers[out] {
			above = max(above, heightOf(up))
		}
		heights[out] = 1 + above
		return heights[out]
	}
	for _, u := range units {
		heightOf(u.Out)
	}
	return heights
}

// firstSlots are the units that start with a slot: the n highest of those
// that read nothing the walk builds. The gate ranks only the units waiting
// for a slot, and at the start only these can ask.
func firstSlots(units []unit, results map[string]*result, heights map[string]int64, n int) map[string]bool {
	var leaves []string
	for _, u := range units {
		leaf := true
		for _, d := range u.Deps {
			if _, ok := results[d]; ok {
				leaf = false
				break
			}
		}
		if leaf {
			leaves = append(leaves, u.Out)
		}
	}
	sort.SliceStable(leaves, func(a, b int) bool { return heights[leaves[a]] > heights[leaves[b]] })
	first := map[string]bool{}
	for _, out := range leaves {
		if len(first) == n {
			break
		}
		first[out] = true
	}
	return first
}

// gate hands out slots in descending priority order. It starts at baseLimit
// (safe cold-exec concurrency), ramps gradually toward burstLimit while all
// completions return faster than hitThreshold (cache hits), and immediately
// clamps back to baseLimit whenever any in-flight exec crosses hitThreshold.
type gate struct {
	mu           sync.Mutex
	inFlight     int
	baseLimit    int
	activeLimit  int
	burstLimit   int
	slowInFlight int
	fastStreak   int
	hitThreshold time.Duration
	waiting      []gateWaiter
}

type gateWaiter struct {
	height int64
	ready  chan struct{}
}

type slotLease struct {
	gate   *gate
	timer  *time.Timer
	marked bool // guarded by gate.mu
	ended  bool // guarded by gate.mu
}

func newGate(baseLimit, burstLimit, preAcquired int, hitThreshold time.Duration) *gate {
	baseLimit = max(1, baseLimit)
	burstLimit = max(baseLimit, burstLimit)
	return &gate{
		inFlight:     preAcquired,
		baseLimit:    baseLimit,
		activeLimit:  baseLimit,
		burstLimit:   burstLimit,
		hitThreshold: hitThreshold,
	}
}

func (g *gate) acquire(height int64) {
	g.mu.Lock()
	if g.inFlight < g.activeLimit {
		g.inFlight++
		g.mu.Unlock()
		return
	}
	ready := make(chan struct{})
	g.waiting = append(g.waiting, gateWaiter{height, ready})
	g.mu.Unlock()
	<-ready
}

func (g *gate) startLease() *slotLease {
	l := &slotLease{gate: g}
	if g.hitThreshold > 0 && g.burstLimit > g.baseLimit {
		l.timer = time.AfterFunc(g.hitThreshold, func() {
			g.mu.Lock()
			if !l.ended {
				l.marked = true
				g.slowInFlight++
				g.fastStreak = 0
				g.activeLimit = g.baseLimit
			}
			g.mu.Unlock()
		})
	}
	return l
}

func (l *slotLease) end() {
	if l == nil {
		return
	}
	if l.timer != nil {
		l.timer.Stop()
	}
	g := l.gate
	g.mu.Lock()
	if l.ended {
		g.mu.Unlock()
		return
	}
	l.ended = true
	wasSlow := l.marked
	g.releaseLocked(wasSlow, !wasSlow)
	g.mu.Unlock()
}

func (g *gate) releasePreAcquired() {
	g.mu.Lock()
	g.releaseLocked(false, false)
	g.mu.Unlock()
}

func (g *gate) releaseLocked(wasSlow, fastHit bool) {
	g.inFlight--
	if wasSlow {
		g.slowInFlight--
		g.fastStreak = 0
		g.activeLimit = g.baseLimit
	} else if fastHit && g.slowInFlight == 0 && g.activeLimit < g.burstLimit {
		g.fastStreak++
		if g.fastStreak >= 2 {
			g.fastStreak = 0
			g.activeLimit++
		}
	}
	for g.inFlight < g.activeLimit && len(g.waiting) > 0 {
		best := 0
		for i, w := range g.waiting {
			if w.height > g.waiting[best].height {
				best = i
			}
		}
		w := g.waiting[best]
		g.waiting = append(g.waiting[:best], g.waiting[best+1:]...)
		g.inFlight++
		close(w.ready)
	}
}

// execFailure is a unit exec's failure with what the exec printed: the
// compiler's own messages. The SDK's error says only the exit code.
func execFailure(err error) error {
	var execErr *dagger.ExecError
	if !errors.As(err, &execErr) {
		return err
	}
	var out []string
	for _, o := range []string{execErr.Stdout, execErr.Stderr} {
		if o = strings.TrimSpace(o); o != "" {
			out = append(out, o)
		}
	}
	if len(out) == 0 {
		return err
	}
	return fmt.Errorf("%s: %s", strings.Join(out, "\n"), err.Error())
}
