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

// ReplayOutput is what one unit's exec leaves for the rust module.
type ReplayOutput struct {
	// The unit's output directory.
	Directory *dagger.Directory
	// The unit's status: its warning count, or the outside paths it read.
	Status *dagger.File
	// The compiler's rendered diagnostics.
	Log *dagger.File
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
	// Prebuilt are the output directories of the registry pass the unit
	// reads, each mounted from its own archive.
	Prebuilt []string `json:"prebuilt"`
}

// crate is a crates.io package source, as Cargo.lock pins it.
type crate struct {
	Name     string `json:"name"`
	Version  string `json:"version"`
	Checksum string `json:"checksum"`
	Path     string `json:"path"`
}

// prebuiltOutput is an output directory the registry pass built and archived:
// what a third-party build script generated, or what it was compiled from.
type prebuiltOutput struct {
	// Where Cargo put the directory.
	Path string `json:"path"`
	// The archive's name among the pass's archives.
	Archive string `json:"archive"`
}

type job struct {
	Unit unit `json:"unit"`
}

type request struct {
	Jobs     []job            `json:"jobs"`
	Crates   []crate          `json:"crates"`
	Prebuilt []prebuiltOutput `json:"prebuilt"`
	Tolerate bool             `json:"tolerate"`
}

// bare runs an exec as its command alone: no unit calls Dagger or needs an
// init process, and a build of many units would pay for both in each one.
var bare = dagger.ContainerWithExecOpts{DisableDaggerInDagger: true, NoInit: true}

// concurrency is how many unit execs run at once, as gobuild measured it for
// package compiles: 12, or one and a half times the CPUs if that's fewer.
func concurrency() int {
	return min(12, max(1, runtime.GOMAXPROCS(0)*3/2))
}

type result struct {
	done chan struct{}
	err  error
	out  *ReplayOutput
	// outside is set when the unit, or one it reads, read a path outside
	// its inputs: its dependents pass the marker on without compiling.
	outside bool
	// files are the output files other units read, by name, each keyed by
	// its content; for an outside unit, its marker alone.
	files map[string]*dagger.File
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
// unpacked source of each crate in crates, and each output directory in
// prebuilt that the registry pass archived in archives, both JSON lists,
// in their order. Each is a step keyed by its archive's content, so every
// plan that reads it shares it, and no unit asks the plan for it.
func (m *Replay) Sources(
	ctx context.Context,
	// The toolchain, which unpacks the archives.
	toolchain *dagger.Container,
	crates string,
	// The registry pass's archives of what it built.
	// +optional
	archives *dagger.Directory,
	// +optional
	prebuilt string,
) (*ReplaySources, error) {
	var list []crate
	if err := json.Unmarshal([]byte(crates), &list); err != nil {
		return nil, fmt.Errorf("crates: %w", err)
	}
	dirs := make([]*dagger.Directory, len(list))
	for i, c := range list {
		dirs[i] = toolchain.
			WithMountedFile("/tmp/crate.tar.gz", archive(c)).
			WithExec([]string{"sh", "-c", "mkdir /unpacked && tar -xzf /tmp/crate.tar.gz -C /unpacked"}, bare).
			Directory("/unpacked/" + c.Name + "-" + c.Version)
	}
	var built []prebuiltOutput
	if prebuilt != "" {
		if err := json.Unmarshal([]byte(prebuilt), &built); err != nil {
			return nil, fmt.Errorf("prebuilt: %w", err)
		}
	}
	// The pass that made an archive runs again when a manifest changes, and
	// mostly leaves the same files: each is keyed by its content, so what
	// read it stays cached.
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
			outs[i] = toolchain.
				WithMountedFile("/tmp/prebuilt.tar", file).
				WithExec([]string{"sh", "-c", "mkdir /unpacked && tar -xf /tmp/prebuilt.tar -C /unpacked"}, bare).
				Directory("/unpacked" + p.Path)
		}()
	}
	wg.Wait()
	if err := errors.Join(errs...); err != nil {
		return nil, err
	}
	return &ReplaySources{Directories: dirs, Prebuilt: outs}, nil
}

// ReplaySources is what Sources returns, for Schedule.
type ReplaySources struct {
	// Each crate's source directory, in the order they were asked for.
	Directories []*dagger.Directory
	// Each prebuilt output directory, in the order they were asked for.
	Prebuilt []*dagger.Directory
}

// Schedule runs the units of request, each in the container of bases at its
// index, with its command and generated inputs read from planner, and
// returns their outputs in the same order.
func (m *Replay) Schedule(
	ctx context.Context,
	// The container Cargo planned in, which holds each unit's recorded
	// command and its archive of generated inputs.
	planner *dagger.Container,
	// Each unit's toolchain with its sources mounted, in request's order.
	bases []*dagger.Container,
	// What Sources returned for the request's crates, in their order.
	sources *ReplaySources,
	// The units and what they read, as JSON.
	request string,
) ([]*ReplayOutput, error) {
	var req requestBody
	if err := json.Unmarshal([]byte(request), &req); err != nil {
		return nil, fmt.Errorf("request: %w", err)
	}
	if len(req.Jobs) != len(bases) {
		return nil, fmt.Errorf("%d units for %d containers", len(req.Jobs), len(bases))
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
	results := map[string]*result{}
	consumers := map[string][]string{}
	publish := map[string]map[string]bool{}
	for _, j := range req.Jobs {
		u := j.Unit
		results[u.Out] = &result{done: make(chan struct{})}
		for _, d := range u.Deps {
			consumers[d] = append(consumers[d], u.Out)
		}
		for _, a := range reads(u) {
			if publish[a.Output] == nil {
				publish[a.Output] = map[string]bool{}
			}
			publish[a.Output][a.Name] = true
		}
	}
	// The generated-input archives live in one directory of the plan. It
	// is resolved once, so each archive is a lookup in a directory the
	// engine already holds, not a walk from the plan's container.
	views := map[string]*dagger.Directory{}
	for _, j := range req.Jobs {
		if v := j.Unit.View; v != "" && views[path.Dir(v)] == nil {
			dir, err := planner.Directory(path.Dir(v)).Sync(ctx)
			if err != nil {
				return nil, fmt.Errorf("generated inputs: %w", err)
			}
			views[path.Dir(v)] = dir
		}
	}
	heights := heightsOf(req.Jobs, consumers)
	limit := concurrency()
	first := firstSlots(req.Jobs, results, heights, limit)
	slots := newGate(limit - len(first))

	var wg sync.WaitGroup
	for i, j := range req.Jobs {
		wg.Add(1)
		go func() {
			defer wg.Done()
			u := j.Unit
			r := results[u.Out]
			defer close(r.done)
			id := strings.TrimSuffix(path.Base(u.Script), ".sh")
			dest := "/rec/" + id + ".sh"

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
				dr, ok := results[d]
				if !ok {
					r.err = fmt.Errorf("%s reads %s, which the plan does not build", id, d)
					return
				}
				<-dr.done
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
			ctr := bases[i].WithNewFile(dest, u.Command)
			if view != nil {
				ctr = ctr.WithMountedFile("/view/inputs.tar", view)
			}
			for _, src := range append(append([]string{}, u.Sources...), u.Prebuilt...) {
				dir := unpacked[src]
				if dir == nil {
					r.err = fmt.Errorf("%s: no archive for %s", id, src)
					return
				}
				ctr = ctr.WithMountedDirectory(src, dir, dagger.ContainerWithMountedDirectoryOpts{ReadOnly: true})
			}
			mounted := map[string]bool{}
			for _, a := range reads(u) {
				dr := results[a.Output]
				at, name := a.Path, a.Name
				if dr.outside {
					at, name = a.Output+"/.outside", ".outside"
				}
				if mounted[at] {
					continue
				}
				mounted[at] = true
				f := dr.files[name]
				if f == nil {
					r.err = fmt.Errorf("%s: %s did not publish %s", id, a.Output, name)
					return
				}
				ctr = ctr.WithMountedFile(at, f)
			}
			tolerate := "0"
			if req.Tolerate {
				tolerate = "1"
			}
			ran := ctr.WithExec(append([]string{"bash", "/w/unit.sh", dest, u.Out, tolerate, u.Dir}, u.Deps...), bare)

			if !first[u.Out] {
				slots.acquire(heights[u.Out])
			}
			defer slots.release()

			status := ran.File("/res/" + id + ".status")
			// The request that runs the exec reads its status.
			contents, err := status.Contents(ctx)
			if err != nil {
				r.err = execFailure(err)
				return
			}
			out := ran.Directory(u.Out)
			r.out = &ReplayOutput{Directory: out, Status: status, Log: ran.File("/res/log")}
			r.outside = skipped || strings.Contains(contents, "\t")
			names := []string{}
			if r.outside {
				if len(publish[u.Out]) > 0 {
					names = []string{".outside"}
				}
			} else {
				for name := range publish[u.Out] {
					names = append(names, name)
				}
			}
			// Each file other units read is keyed by its content, once,
			// here: a unit whose output came out unchanged leaves the units
			// that read it cached.
			files := make([]*dagger.File, len(names))
			errs := make([]error, len(names))
			var sync_ sync.WaitGroup
			for k, name := range names {
				sync_.Add(1)
				go func() {
					defer sync_.Done()
					files[k], errs[k] = out.File(name).Sync(ctx, core.FileSyncOpts{KeyByContent: true})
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
		}()
	}
	wg.Wait()

	var failures []string
	outputs := make([]*ReplayOutput, len(req.Jobs))
	for i, j := range req.Jobs {
		r := results[j.Unit.Out]
		if r.err != nil {
			failures = append(failures, r.err.Error())
			continue
		}
		outputs[i] = r.out
	}
	if len(failures) > 0 {
		// Report each failure once: the unit that failed, not every
		// dependent that waited on it.
		sort.Strings(failures)
		return nil, errors.New(shortest(failures))
	}
	return outputs, nil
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
func heightsOf(jobs []job, consumers map[string][]string) map[string]int64 {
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
	for _, j := range jobs {
		heightOf(j.Unit.Out)
	}
	return heights
}

// firstSlots are the units that start with a slot: the n highest of those
// that read nothing the walk builds. The gate ranks only the units waiting
// for a slot, and at the start only these can ask.
func firstSlots(jobs []job, results map[string]*result, heights map[string]int64, n int) map[string]bool {
	var leaves []string
	for _, j := range jobs {
		leaf := true
		for _, d := range j.Unit.Deps {
			if _, ok := results[d]; ok {
				leaf = false
				break
			}
		}
		if leaf {
			leaves = append(leaves, j.Unit.Out)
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
