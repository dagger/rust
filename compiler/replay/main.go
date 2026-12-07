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
	"encoding/json"
	"errors"
	"fmt"
	"path"
	"runtime"
	"sort"
	"strings"
	"sync"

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
	return strings.TrimSuffix(path.Base(u.Script), ".sh")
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
	// Incremental says the unit keeps incremental state. Changed says, for
	// each tree above the lowest of Schedule's seeds (the seed trees, then
	// the workspace), whether its sources there differ from the tree below.
	Incremental bool   `json:"incremental"`
	Changed     []bool `json:"changed"`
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
	Jobs     []job            `json:"jobs"`
	Tests    []target         `json:"tests"`
	Crates   []crate          `json:"crates"`
	Prebuilt []prebuiltOutput `json:"prebuilt"`
	Tolerate bool             `json:"tolerate"`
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

// readsDir is where a unit finds the files it reads of other units; unit.sh
// links each from the path Cargo's command names.
const readsDir = "/reads"

// concurrency is how many unit execs run at once, as gobuild measured it for
// package compiles: 12, or one and a half times the CPUs if that's fewer.
func concurrency() int {
	return min(12, max(1, runtime.GOMAXPROCS(0)*3/2))
}

type result struct {
	done chan struct{}
	err  error
	// dir, status and log are what the unit's exec left.
	dir    *dagger.Directory
	status *dagger.File
	log    *dagger.File
	// outside is set when the unit, or one it reads, read a path outside
	// its inputs: its dependents pass the marker on without compiling.
	outside bool
	// files are the output files other units read, by name, each keyed by
	// its content where that can be shared (keyedByContent); for an outside
	// unit, its marker alone.
	files map[string]*dagger.File
	// later guards files once the unit is done, for the walks after its own.
	later sync.Mutex
	// base is the unit's compile at the base, where it was compiled from its
	// state; moved says its output may differ from that compile's, and kept
	// names the files that do not, so that a unit reading only those is as
	// it was at the base.
	base  *result
	moved bool
	kept  map[string]bool
	// state is what the unit's compiler kept for its next compile, if any.
	state *dagger.Directory
}

// movedFor says whether a unit that reads names of r's output reads what
// differs from r's compile at the base. Reading none of its files, it reads
// the whole output.
func (r *result) movedFor(names []string) bool {
	if !r.moved {
		return false
	}
	if len(names) == 0 {
		return true
	}
	for _, name := range names {
		if !r.kept[name] {
			return true
		}
	}
	return false
}

// keyedByContent says whether a file of r's output is keyed by its content
// for the units that read it, so that one which comes out as it was leaves
// them cached. An archive the compiler wrote from incremental state names
// its objects anew in each compile: no other compile makes the same bytes,
// and hashing it would only delay the units that link it.
func (r *result) keyedByContent(name string) bool {
	return r.state == nil || !strings.HasSuffix(name, ".rlib")
}

// file is a file of a finished unit's output, as the units that read it
// see it. The unit's walk published what its own units read; a later walk
// that reads another file gets it here, once.
func (r *result) file(ctx context.Context, name string) (*dagger.File, error) {
	r.later.Lock()
	defer r.later.Unlock()
	if f := r.files[name]; f != nil {
		return f, nil
	}
	f := r.dir.File(name)
	if r.keyedByContent(name) {
		var err error
		if f, err = f.Sync(ctx, core.FileSyncOpts{KeyByContent: true}); err != nil {
			return nil, err
		}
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
			ctr := toolchain.WithNewFile("/rec/"+s.Name+".sh", s.Command)
			if s.View != "" {
				view, err := pass.Directory(path.Dir(s.View)).File(path.Base(s.View)).Sync(ctx, byContent)
				if err != nil {
					fail(err)
					return
				}
				ctr = ctr.WithMountedFile("/view/inputs.tar", view)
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
				WithExec([]string{"bash", "/w/script-run.sh", "/rec/" + s.Name + ".sh", s.Out, s.Dir}, bare)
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
	// Each unit's toolchain with its sources as they are at each tree its
	// incremental state starts from, lowest first: the base commit, then
	// HEAD where it differs. Every tree's units in request's order, one tree
	// after another; none without a base.
	// +optional
	seeds []*dagger.Container,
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
	if len(bases) > 0 && len(seeds)%len(bases) != 0 {
		return nil, fmt.Errorf("%d units for %d seed containers", len(req.Jobs), len(seeds))
	}
	for _, j := range req.Jobs {
		if len(bases) > 0 && len(j.Changed) != len(seeds)/len(bases) {
			return nil, fmt.Errorf("%s: changed at %d levels of %d", j.Unit.name(), len(j.Changed), len(seeds)/len(bases))
		}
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
		listed:      func(i int) bool { return req.Jobs[i].Listed },
		built:       built,
		incremental: func(i int) bool { return req.Jobs[i].Incremental },
	}
	if n := len(units); n > 0 {
		w.levels = len(seeds) / n
		w.seed = func(level, i int) *dagger.Container { return seeds[level*n+i] }
		w.changed = func(level, i int) bool { return req.Jobs[i].Changed[level-1] }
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
	// listed says the unit at an index compiles from the files its
	// package's manifest lists, not the whole directory. Nil for none.
	listed func(i int) bool
	// built are the results of units an earlier call built, by output
	// directory.
	built map[string]*result
	// reads are files to publish besides those the walk's own units read.
	reads []artifact
	// incremental says the unit at an index keeps incremental state, as
	// Cargo has the workspace's own crates do. Nil for none.
	incremental func(i int) bool
	// levels is how many trees below the workspace a unit's incremental
	// state starts from, each from the compile at the one below it: the
	// base commit, then HEAD. seed is the container of the unit at an index
	// with its sources as they are at a level, from 0, the lowest; changed
	// says they differ at a level, from 1, from the level below.
	levels  int
	seed    func(level, i int) *dagger.Container
	changed func(level, i int) bool

	// What start sets up for its units: who starts with a slot, the slots,
	// each unit's priority, the files each publishes, and every result.
	first    map[string]bool
	slots    *gate
	heights  map[string]int64
	publish  map[string]map[string]bool
	resultOf func(out string) (*result, bool)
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
		if r.err != nil {
			failures = append(failures, r.err.Error())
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
		results[u.Out] = &result{done: make(chan struct{})}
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
	w.first = firstSlots(w.units, results, heights, limit)
	w.slots = newGate(limit - len(w.first))
	w.heights, w.publish, w.resultOf = heights, publish, resultOf

	for i, u := range w.units {
		go func() {
			r := results[u.Out]
			defer close(r.done)
			id := u.name()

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

			skipped, moved := false, false
			deps := map[string]*result{}
			read := map[string][]string{}
			for _, a := range reads(u) {
				read[a.Output] = append(read[a.Output], a.Name)
			}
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
				moved = moved || dr.movedFor(read[d])
				deps[d] = dr
			}
			prep.Wait()
			if viewErr != nil {
				r.err = fmt.Errorf("%s: %w", id, viewErr)
				return
			}

			w.compile(ctx, w.levels, i, deps, view, skipped, moved, r)
		}()
	}
	return results, nil
}

// compile fills r with unit i compiled at a level, reading the results of
// that level in deps; moved says what it reads of them differs from the
// level below. A unit compiled with incremental state starts from its
// compile at the level below, the step an earlier build ran there, so it is
// cached: the unit is that compile itself where its own sources are as they
// were there and every unit it reads is as it was, and is compiled from
// that compile's state where they are not.
func (w *walk) compile(ctx context.Context, level, i int, deps map[string]*result, view *dagger.File, skipped, moved bool, r *result) {
	u := w.units[i]
	incremental := w.incremental != nil && w.incremental(i)
	if incremental && level > 0 && !skipped {
		changed := moved || w.changed(level, i)
		r.base = w.below(ctx, level, i, deps, view)
		// Unchanged, or changed only in files its compile below did not
		// read, with every unit it reads as it was there: the compiler
		// would make the same crate, and it is that one.
		if b := r.base; b != nil && !moved && (!changed || w.unread(ctx, level, i, b)) {
			r.dir, r.status, r.log, r.files, r.state = b.dir, b.status, b.log, b.files, b.state
			return
		}
	}
	ctr, state := w.at(level, i), "-"
	if incremental {
		state = stateDir
	}
	if r.base != nil {
		ctr = ctr.WithMountedDirectory(stateDir, r.base.state)
	}
	w.execute(ctx, i, ctr, deps, view, state, skipped, r)
	switch {
	case r.err != nil:
	case !incremental:
		// Compiled the same at every level, it differs from its compile
		// below where what it reads does.
		r.moved = moved
	case level == 0 || skipped:
	case r.base == nil:
		r.moved = true
	default:
		r.kept = w.kept(ctx, u, r, r.base)
		r.moved = len(r.kept) < len(w.publish[u.Out])
	}
}

// stateDir is where a unit compiled with incremental state keeps it: in its
// step, beside its output, where only a later compile of it reads it.
const stateDir = "/inc/state"

// execute runs unit i in ctr with the files it reads of the units in deps
// mounted, its compiler keeping incremental state in state ("-" for none),
// and fills r with what the exec left. skipped says a unit it reads read
// outside its inputs: the unit passes the marker on.
func (w *walk) execute(ctx context.Context, i int, ctr *dagger.Container, deps map[string]*result, view *dagger.File, state string, skipped bool, r *result) {
	u := w.units[i]
	id := u.name()
	dest := "/rec/" + id + ".sh"
	// The command is written in the step's own query: a file read from the
	// plan would cost a request of its own for its ID.
	ctr = ctr.WithNewFile(dest, u.Command)
	if view != nil {
		ctr = ctr.WithMountedFile("/view/inputs.tar", view)
	}
	for _, src := range append(append([]string{}, u.Sources...), u.Prebuilt...) {
		dir := w.unpacked[src]
		if dir == nil {
			r.err = fmt.Errorf("%s: no archive for %s", id, src)
			return
		}
		ctr = ctr.WithMountedDirectory(src, dir, dagger.ContainerWithMountedDirectoryOpts{ReadOnly: true})
	}
	// The files a unit reads of other units are mounted together, read-only,
	// in one directory: one mount and one request, however many crates it
	// depends on. Cargo's command names each file at its own path, where
	// unit.sh puts a link. A marker, and a file whose name another already
	// has there, are mounted in place.
	mounted := map[string]bool{}
	named := map[string]bool{}
	var together []*dagger.File
	var links []string
	for _, a := range reads(u) {
		dr := deps[a.Output]
		if dr == nil {
			dr, _ = w.resultOf(a.Output)
		}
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
	ran := ctr.WithExec(append([]string{"bash", "/w/unit.sh", dest, u.Out, tolerate, listed, u.Dir, state}, u.Deps...), bare)

	if !w.first[u.Out] {
		w.slots.acquire(w.heights[u.Out])
	}
	defer w.slots.release()

	r.status = ran.File("/res/" + id + ".status")
	// The request that runs the exec reads its status.
	contents, err := r.status.Contents(ctx)
	if err != nil {
		r.err = execFailure(err)
		return
	}
	r.dir = ran.Directory(u.Out)
	r.log = ran.File("/res/log")
	if state != "-" {
		r.state = ran.Directory(state)
	}
	r.outside = skipped || strings.Contains(contents, "\t")
	names := []string{}
	if r.outside {
		if len(w.publish[u.Out]) > 0 {
			names = []string{".outside"}
		}
	} else {
		for name := range w.publish[u.Out] {
			names = append(names, name)
		}
	}
	// Each file other units read is keyed by its content, once, here: a
	// unit whose output came out unchanged leaves the units that read it
	// cached. The step is the key of a file no other compile can make.
	files := make([]*dagger.File, len(names))
	errs := make([]error, len(names))
	var sync_ sync.WaitGroup
	for k, name := range names {
		sync_.Add(1)
		go func() {
			defer sync_.Done()
			files[k] = r.dir.File(name)
			if r.keyedByContent(name) {
				files[k], errs[k] = files[k].Sync(ctx, core.FileSyncOpts{KeyByContent: true})
			}
		}()
	}
	sync_.Wait()
	if err := errors.Join(errs...); err != nil {
		r.err = fmt.Errorf("%s: %w", id, err)
		return
	}
	r.files = map[string]*dagger.File{}
	for k, name := range names {
		r.files[name] = files[k]
	}
}

// at is the container of unit i at a level: a seed tree's, or the
// workspace's above them.
func (w *walk) at(level, i int) *dagger.Container {
	if level == w.levels {
		return w.base(i)
	}
	return w.seed(level, i)
}

// below is unit i compiled at the level below level, with incremental state:
// its sources there, and of each unit it reads, given at level, that one's
// compile there. Nil where there is none: a unit it reads differs there and
// has no compile there, or this one failed or read outside its inputs. It
// never fails the walk; a unit without one is compiled without a seed.
func (w *walk) below(ctx context.Context, level, i int, deps map[string]*result, view *dagger.File) *result {
	read := map[string][]string{}
	for _, a := range reads(w.units[i]) {
		read[a.Output] = append(read[a.Output], a.Name)
	}
	from := map[string]*result{}
	moved := false
	for out, dr := range deps {
		switch {
		case dr.base != nil:
			dr = dr.base
		case dr.moved:
			return nil
		}
		moved = moved || dr.movedFor(read[out])
		from[out] = dr
	}
	r := &result{}
	w.compile(ctx, level-1, i, from, view, false, moved, r)
	if r.err != nil || r.outside {
		return nil
	}
	return r
}

// unread says no file of the workspace that unit i's compile at the base
// read differs here: the files its dep-info lists, as Cargo takes them for
// the crate's fingerprint. A change to any other file of its package, such
// as its README, then leaves the crate as it was.
func (w *walk) unread(ctx context.Context, level, i int, base *result) bool {
	u := w.units[i]
	listings, err := base.dir.Glob(ctx, "*.d")
	if err != nil || len(listings) == 0 {
		return false
	}
	read := map[string]bool{}
	for _, name := range listings {
		text, err := base.dir.File(name).Contents(ctx)
		if err != nil {
			return false
		}
		for _, p := range depInfoPaths(text, commandDir(u.Command)) {
			if strings.HasPrefix(p, "/src/") {
				read[p] = true
			}
		}
	}
	if len(read) == 0 {
		return false
	}
	here, there := w.at(level, i), w.at(level-1, i)
	same := true
	var mu sync.Mutex
	var wg sync.WaitGroup
	for p := range read {
		wg.Add(1)
		go func() {
			defer wg.Done()
			a, errA := here.File(p).Digest(ctx, core.FileDigestOpts{ExcludeMetadata: true})
			b, errB := there.File(p).Digest(ctx, core.FileDigestOpts{ExcludeMetadata: true})
			if errA != nil || errB != nil || a != b {
				mu.Lock()
				same = false
				mu.Unlock()
			}
		}()
	}
	wg.Wait()
	return same
}

// commandDir is the directory a recorded command runs in: its "cd" line.
func commandDir(command string) string {
	for _, line := range strings.Split(command, "\n") {
		if rest, ok := strings.CutPrefix(line, "cd "); ok {
			return strings.Trim(rest, "'")
		}
	}
	return "/"
}

// depInfoPaths are the files a dep-info file lists as read, absolute from
// dir: the prerequisites of its rules, with "\ " for a space in a name.
func depInfoPaths(text, dir string) []string {
	var paths []string
	for _, line := range strings.Split(text, "\n") {
		if line == "" || strings.HasPrefix(line, "#") {
			continue
		}
		_, deps, ok := strings.Cut(line, ": ")
		if !ok {
			continue
		}
		deps = strings.ReplaceAll(deps, "\\ ", "\x00")
		for _, p := range strings.Fields(deps) {
			p = strings.ReplaceAll(p, "\x00", " ")
			if !path.IsAbs(p) {
				p = path.Join(dir, p)
			}
			paths = append(paths, path.Clean(p))
		}
	}
	return paths
}

// kept names the files of a unit's output, of those other units read, that
// came out as its compile at the base left them. A file not keyed by its
// content never does: no digest is taken of it.
func (w *walk) kept(ctx context.Context, u unit, r, base *result) map[string]bool {
	kept := map[string]bool{}
	var mu sync.Mutex
	var wg sync.WaitGroup
	for name := range w.publish[u.Out] {
		if !r.keyedByContent(name) {
			continue
		}
		wg.Add(1)
		go func() {
			defer wg.Done()
			var a, b string
			var errA, errB error
			var both sync.WaitGroup
			both.Add(2)
			go func() {
				defer both.Done()
				a, errA = r.files[name].Digest(ctx, core.FileDigestOpts{ExcludeMetadata: true})
			}()
			go func() {
				defer both.Done()
				b, errB = base.files[name].Digest(ctx, core.FileDigestOpts{ExcludeMetadata: true})
			}()
			both.Wait()
			if errA == nil && errB == nil && a == b {
				mu.Lock()
				kept[name] = true
				mu.Unlock()
			}
		}()
	}
	wg.Wait()
	return kept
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
			ctr = ctr.WithMountedFile(t.Path, script)
			if t.View != "" {
				view, err := planned(t.View)
				if err != nil {
					errs[i] = fmt.Errorf("%s: %w", t.Script, err)
					return
				}
				ctr = ctr.WithMountedFile("/view/inputs.tar", view)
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
				f := r.files[a.Name]
				if f == nil {
					// A file no unit reads: a test binary, or a library a
					// test loads when it runs.
					f, err = r.dir.File(a.Name).Sync(ctx, core.FileSyncOpts{KeyByContent: true})
					if err != nil {
						errs[i] = fmt.Errorf("%s: %w", t.Script, err)
						return
					}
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

// gate hands out n slots, each freed slot to the highest waiter.
type gate struct {
	mu      sync.Mutex
	free    int
	waiting []gateWaiter
}

type gateWaiter struct {
	height int64
	ready  chan struct{}
}

func newGate(n int) *gate { return &gate{free: n} }

func (g *gate) acquire(height int64) {
	g.mu.Lock()
	if g.free > 0 {
		g.free--
		g.mu.Unlock()
		return
	}
	ready := make(chan struct{})
	g.waiting = append(g.waiting, gateWaiter{height, ready})
	g.mu.Unlock()
	<-ready
}

func (g *gate) release() {
	g.mu.Lock()
	defer g.mu.Unlock()
	if len(g.waiting) == 0 {
		g.free++
		return
	}
	best := 0
	for i, w := range g.waiting {
		if w.height > g.waiting[best].height {
			best = i
		}
	}
	w := g.waiting[best]
	g.waiting = append(g.waiting[:best], g.waiting[best+1:]...)
	close(w.ready)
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
