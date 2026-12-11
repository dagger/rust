package main

import (
	"context"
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

const cacheHitThreshold = 200 * time.Millisecond

type result struct {
	// Two-barrier lifecycle: done publishes err/rootErr/outside and pre-synced .rmeta/.outside
	// entries in files; linkDone publishes linkErr/dir/status/log and remaining files.
	done, linkDone chan struct{}
	err, linkErr   error
	rootErr        bool
	dir            *dagger.Directory
	status, log    *dagger.File
	outside        bool
	files          map[string]*dagger.File
	later          sync.Mutex
}

func (r *result) file(ctx context.Context, name string) (*dagger.File, error) {
	if strings.HasSuffix(name, ".rmeta") {
		r.later.Lock()
		f := r.files[name]
		r.later.Unlock()
		if f != nil {
			return f, nil
		}
	}
	if r.linkDone != nil {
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
	f, err := r.dir.File(name).Sync(ctx, byDigest)
	if err != nil {
		return nil, err
	}
	if r.files == nil {
		r.files = map[string]*dagger.File{}
	}
	r.files[name] = f
	return f, nil
}

func (m *Replay) CompileDependencies(
	ctx context.Context,
	toolchain *dagger.Container,
	archives *dagger.Directory,
	plan *dagger.File,
	// +optional
	scopedPackages []string,
	// +optional
	scopedContainers []*dagger.Container,
	// +optional
	nativeReleaseDeps bool,
) (*CompiledDependencies, error) {
	scoped, err := mapScopedBases(scopedPackages, scopedContainers)
	if err != nil {
		return nil, err
	}
	body, err := plan.Contents(ctx)
	if err != nil {
		return nil, fmt.Errorf("dependency plan: %w", err)
	}
	var p dependencyPlan
	if err := json.Unmarshal([]byte(body), &p); err != nil {
		return nil, fmt.Errorf("dependency plan: %w", err)
	}
	for _, u := range p.Units {
		if u.View != "" {
			return nil, fmt.Errorf("%s: a dependency unit has inputs the plan generated", u.name())
		}
	}
	unpacked := map[string]*dagger.Directory{}
	if err := unpackAll(ctx, toolchain, archives, p.Crates, p.Prebuilt, unpacked); err != nil {
		return nil, err
	}
	var bp *bucketPlan
	if nativeReleaseDeps {
		tc, err := probeReleaseBucketToolchain(ctx, toolchain)
		if err != nil {
			return nil, err
		}
		if tc != nil {
			if roles := classifyDetachedExternal(p.Units, tc.hostTriple); len(roles) > 0 {
				bp = &bucketPlan{roles: roles, exts: len(roles)}
			}
		}
	}
	w := &walk{
		units: p.Units,
		base: func(i int) *dagger.Container {
			return scopedBaseFor(scoped, toolchain, p.Units[i].Package, "", true)
		},
		unpacked: unpacked, tolerate: true, built: map[string]*result{}, reads: p.Reads,
		buckets: bp,
	}
	results, err := w.run(ctx)
	if err != nil {
		return nil, err
	}
	out := &CompiledDependencies{}
	statuses := make([]*dagger.File, len(p.Units))
	for i, u := range p.Units {
		r := results[u.Out]
		if r.outside {
			return &CompiledDependencies{Outside: true}, nil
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

func (m *Replay) CompileWorkspace(
	ctx context.Context,
	planner *dagger.Container,
	bases []*dagger.Container,
	sources *UnpackedSources,
	// +optional
	dependencies *CompiledDependencies,
	// +optional
	runners []*dagger.Container,
	request string,
	// +optional
	toolchain *dagger.Container,
) (*WorkspaceBuild, error) {
	var req compileRequest
	if err := json.Unmarshal([]byte(request), &req); err != nil {
		return nil, fmt.Errorf("request: %w", err)
	}
	if len(req.Jobs) != len(bases) {
		return nil, fmt.Errorf("%d units for %d containers", len(req.Jobs), len(bases))
	}
	if len(req.Tests) != len(runners) {
		return nil, fmt.Errorf("%d test targets for %d containers", len(req.Tests), len(runners))
	}
	p, err := readPlan(ctx, planner)
	if err != nil {
		return nil, err
	}
	byScript := make(map[string]unit, len(p.Units))
	for _, u := range p.Units {
		byScript[u.Script] = u
	}
	units := make([]unit, len(req.Jobs))
	for i, j := range req.Jobs {
		u, ok := byScript[j.Script]
		if !ok {
			return nil, fmt.Errorf("plan.json has no unit for %s", j.Script)
		}
		units[i] = u
	}
	targets, runnerCmds := make([]target, len(req.Tests)), make([]string, len(req.Tests))
	for i, scriptPath := range req.Tests {
		u, ok := byScript[scriptPath]
		if !ok {
			return nil, fmt.Errorf("plan.json has no test target for %s", scriptPath)
		}
		var cmd []string
		targets[i], cmd = targetFromUnit(u)
		raw, err := json.Marshal(cmd)
		if err != nil {
			return nil, err
		}
		runnerCmds[i] = string(raw)
	}
	unpacked, err := mapSources(sources)
	if err != nil {
		return nil, err
	}
	built, marks := loadCompiledDependencies(dependencies), dag.Directory()
	if dependencies != nil {
		marks = dependencies.Marks
	}
	var bp *bucketPlan
	var bucketTC *bucketToolchain
	if req.FastRelease && toolchain != nil && hasWorkspaceReleaseCandidate(p.Units) {
		tc, err := probeReleaseBucketToolchain(ctx, toolchain)
		if err != nil {
			return nil, err
		}
		if tc != nil {
			cand := classifyReleaseBuckets(p.Units, tc.hostTriple)
			if cand.hasWorkspaceWork() {
				bp = cand
				bucketTC = tc
			}
		}
	}
	w := &walk{
		units: units, base: func(i int) *dagger.Container { return bases[i] },
		views:    func(dir string) *dagger.Directory { return planner.Directory(dir) },
		unpacked: unpacked, tolerate: req.Tolerate, incremental: req.Incremental,
		toolchain: req.Toolchain, listed: func(i int) bool { return req.Jobs[i].Listed }, built: built,
		buckets: bp, bucketTC: bucketTC,
	}
	for _, t := range targets {
		w.reads = append(w.reads, t.Reads...)
	}
	results, err := w.run(ctx)
	if err != nil {
		return nil, err
	}
	for out, r := range built {
		results[out] = r
	}
	prepared, err := prepareTests(ctx, planner, runners, targets, unpacked, results)
	if err != nil {
		return nil, err
	}
	finals, hasFinals := assembleFinals(p.Units, results)
	out := &WorkspaceBuild{Logs: dag.Directory(), Finals: finals, HasFinals: hasFinals, Runners: prepared, RunnerCommands: runnerCmds}
	statuses := make([]*dagger.File, len(units))
	for i, u := range units {
		r := results[u.Out]
		statuses[i] = r.status
		if !u.External {
			out.Logs = out.Logs.WithFile(u.name()+".log", r.log)
		}
	}
	out.Marks = marks.WithFiles(".", statuses)
	return out, nil
}

func assembleFinals(units []unit, results map[string]*result) (*dagger.Directory, bool) {
	finals, found := dag.Directory(), false
	for _, u := range units {
		r := results[u.Out]
		for _, f := range u.Finals {
			found = true
			if r != nil && !r.outside && r.dir != nil {
				finals = finals.WithFile(strings.TrimPrefix(f.Path, "/t/"), r.dir.File(f.Name))
			}
		}
	}
	return finals, found
}

type walk struct {
	units       []unit
	base        func(int) *dagger.Container
	views       func(string) *dagger.Directory
	unpacked    map[string]*dagger.Directory
	tolerate    bool
	incremental bool
	toolchain   string
	listed      func(int) bool
	built       map[string]*result
	reads       []artifact
	buckets     *bucketPlan
	bucketTC    *bucketToolchain
}

func (w *walk) run(ctx context.Context) (map[string]*result, error) {
	results, err := w.start(ctx)
	if err != nil {
		return nil, err
	}
	return results, failure(w.units, results)
}

func failure(units []unit, results map[string]*result) error {
	var roots, anyErrs []string
	for _, u := range units {
		r := results[u.Out]
		<-r.done
		if r.linkDone != nil {
			<-r.linkDone
		}
		err := r.err
		if err == nil {
			err = r.linkErr
		}
		if err == nil {
			continue
		}
		anyErrs = append(anyErrs, err.Error())
		if r.rootErr {
			roots = append(roots, err.Error())
		}
	}
	if len(roots) > 0 {
		sort.Strings(roots)
		return errors.New(roots[0])
	}
	if len(anyErrs) > 0 {
		sort.Strings(anyErrs)
		return errors.New(anyErrs[0])
	}
	return nil
}

func (w *walk) start(ctx context.Context) (map[string]*result, error) {
	results := make(map[string]*result, len(w.units))
	consumers := map[string][]string{}
	publish := map[string]map[string]bool{}
	mark := func(a artifact) {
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
			mark(a)
		}
	}
	for _, a := range w.reads {
		mark(a)
	}
	resultOf := func(out string) (*result, bool) {
		if r, ok := results[out]; ok {
			return r, true
		}
		r, ok := w.built[out]
		return r, ok
	}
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
		go w.runUnit(ctx, i, u, results[u.Out], views, heights[u.Out], slots, first[u.Out], publish[u.Out], resultOf)
	}
	return results, nil
}

func bstr(v bool) string {
	if v {
		return "1"
	}
	return "0"
}

func execStep(ctx context.Context, ctr *dagger.Container, mode, dest, id string, u unit, tolerate, listed, state string, priority int64, slots *gate, preAcquired *bool) (*dagger.Container, *dagger.File, string, error) {
	ran := ctr.WithExec(append([]string{"/w/unit", mode, dest, u.Out, tolerate, listed, u.Dir, state}, u.Deps...), pkgExec)
	if preAcquired != nil && *preAcquired {
		*preAcquired = false
	} else {
		slots.acquire(priority)
	}
	lease := slots.startLease()
	status := ran.File("/res/" + id + ".status")
	contents, err := status.Contents(ctx)
	lease.end()
	if err != nil {
		return nil, nil, "", execFailure(err)
	}
	return ran, status, contents, nil
}

func mountDeps(ctx context.Context, ctr *dagger.Container, u unit, dest, id string, resultOf func(string) (*result, bool)) (*dagger.Container, bool, error) {
	// Batch dependency artifacts into a single /reads mount; /w/unit symlinks each to Cargo's path.
	mounted, named := map[string]bool{}, map[string]bool{}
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
			if dr.linkErr != nil {
				return nil, false, dr.linkErr
			}
			return nil, true, fmt.Errorf("%s: %w", id, err)
		}
		if dr.outside || named[name] {
			ctr = ctr.WithMountedFile(at, f, roFile)
			continue
		}
		named[name] = true
		together = append(together, f)
		links = append(links, at+"\t"+name+"\n")
	}
	if len(together) > 0 {
		ctr = ctr.WithMountedFiles(readsDir, together).WithNewFile(dest+".reads", strings.Join(links, ""))
	}
	return ctr, false, nil
}

func (w *walk) runUnit(ctx context.Context, i int, u unit, r *result, views map[string]*dagger.Directory, height int64, slots *gate, hasPreAcquired bool, published map[string]bool, resultOf func(string) (*result, bool)) {
	asyncLink := false
	defer func() {
		if hasPreAcquired {
			slots.releasePreAcquired()
		}
		if !asyncLink {
			close(r.linkDone)
		}
	}()
	defer close(r.done)

	id, dest := u.name(), "/rec/"+u.name()+".json"
	var view *dagger.File
	var viewErr error
	var prep sync.WaitGroup
	if u.View != "" {
		prep.Add(1)
		go func() {
			defer prep.Done()
			view, viewErr = views[path.Dir(u.View)].File(path.Base(u.View)).Sync(ctx, byDigest)
		}()
	}

	skipped := false
	for _, d := range u.Deps {
		dr, ok := resultOf(d)
		if !ok {
			r.err, r.rootErr = fmt.Errorf("%s reads %s, which the plan does not build", id, d), true
			return
		}
		if dr.done != nil {
			<-dr.done
		}
		if dr.err != nil {
			r.err = dr.err
			return
		}
		skipped = skipped || dr.outside
	}
	prep.Wait()
	if viewErr != nil {
		r.err, r.rootErr = fmt.Errorf("%s: %w", id, viewErr), true
		return
	}

	role := roleNone
	if w.buckets != nil {
		cand := w.buckets.roleOf(u.Out)
		if cand == roleExternalNative || (w.bucketTC != nil && (cand == roleWorkspaceLib || cand == roleWorkspaceBin)) {
			role = cand
		}
	}
	cmdJSON := u.Command
	if role != roleNone {
		var rwErr error
		cmdJSON, rwErr = rewriteBucketCommand(u.Command, role)
		if rwErr != nil {
			r.err, r.rootErr = fmt.Errorf("%s: %w", id, rwErr), true
			return
		}
	}

	ctr, err := mountPlanInputs(w.base(i).WithNewFile(dest, cmdJSON), u.Sources, u.Prebuilt, w.unpacked, view)
	if err != nil {
		r.err, r.rootErr = fmt.Errorf("%s: %w", id, err), true
		return
	}
	ctr, isRoot, err := mountDeps(ctx, ctr, u, dest, id, resultOf)
	if err != nil {
		r.err, r.rootErr = err, isRoot
		return
	}

	tolerate, listed := bstr(w.tolerate), bstr(w.listed != nil && w.listed(i))
	state, incKey := "-", ""
	if w.incremental && role != roleWorkspaceLib && role != roleWorkspaceBin {
		if key := unitIncrementalKey(u, w.toolchain); key != "" {
			state, incKey = stateDir, key
			ctr = ctr.WithMountedCache(stateDir, dag.CacheVolume(incKey), core.ContainerWithMountedCacheOpts{Sharing: core.CacheSharingModeShared})
		}
	}

	var metaNames, linkNames []string
	for name := range published {
		if strings.HasSuffix(name, ".rmeta") {
			metaNames = append(metaNames, name)
		} else {
			linkNames = append(linkNames, name)
		}
	}

	// Pipeline quit-on-rmeta for non-incremental optimized libraries emitting link artifacts.
	pipeline := role != roleWorkspaceBin && shouldPipeline(u, incKey, skipped, len(metaNames), len(linkNames))
	compileMode := "compile"
	switch role {
	case roleWorkspaceLib:
		compileMode = "compile-bucket-lib"
	case roleWorkspaceBin:
		compileMode = "compile-bucket-bin"
	}
	mode, priority, stepState := compileMode, height, state
	if pipeline {
		mode, priority, stepState = "meta", height+1000, "-"
	}
	ran, status, contents, err := execStep(ctx, ctr, mode, dest, id, u, tolerate, listed, stepState, priority, slots, &hasPreAcquired)
	if err != nil {
		r.err, r.rootErr = err, true
		return
	}
	dir := ran.Directory(u.Out)
	r.outside = skipped || strings.Contains(contents, "\t")
	if r.outside || !pipeline {
		r.status, r.dir, r.log = status, dir, ran.File("/res/log")
	}
	if r.outside {
		if len(published) > 0 {
			if err := syncDirFiles(ctx, r, id, dir, []string{".outside"}); err != nil {
				r.err, r.rootErr = err, true
			}
		}
		return
	}
	if !pipeline && shouldRunBuckets(role, r.outside, contents) {
		var finalDir *dagger.Directory
		var bucketErr error
		if role == roleWorkspaceBin {
			finalDir, bucketErr = w.finishWorkspaceBin(ctx, w.base(i), u, id, dir, view, height, slots, resultOf)
		} else if role == roleWorkspaceLib {
			finalDir, bucketErr = w.finishWorkspaceLib(ctx, u, id, dir, height, slots)
		}
		if bucketErr != nil {
			r.err, r.rootErr = bucketErr, true
			return
		}
		if finalDir != nil {
			dir = finalDir
			r.dir = finalDir
		}
	}
	if err := syncDirFiles(ctx, r, id, dir, metaNames); err != nil {
		r.err, r.rootErr = err, true
		return
	}
	if pipeline {
		asyncLink = true
		go func() {
			defer close(r.linkDone)
			// Keep tolerate so pipelined and non-pipelined compiles share the same cache key;
			// if post-metadata codegen/link triggers .outside, re-run with tolerate="0" to surface the real error.
			full, st, fullContents, err := execStep(ctx, ctr, compileMode, dest, id, u, tolerate, listed, state, height, slots, nil)
			if err == nil && tolerate != "0" && strings.Contains(fullContents, "\t") {
				full, st, fullContents, err = execStep(ctx, ctr, compileMode, dest, id, u, "0", listed, state, height, slots, nil)
			}
			if err != nil {
				r.linkErr, r.rootErr = err, true
				return
			}
			fullDir := full.Directory(u.Out)
			if shouldRunBuckets(role, false, fullContents) && role == roleWorkspaceLib {
				packedDir, bucketErr := w.finishWorkspaceLib(ctx, u, id, fullDir, height, slots)
				if bucketErr != nil {
					r.linkErr, r.rootErr = bucketErr, true
					return
				}
				if packedDir != nil {
					fullDir = packedDir
				}
			}
			r.status, r.dir, r.log = st, fullDir, full.File("/res/log")
			if err := syncDirFiles(ctx, r, id, fullDir, linkNames); err != nil {
				r.linkErr, r.rootErr = err, true
			}
		}()
	} else if len(linkNames) > 0 {
		asyncLink = true
		go func() {
			defer close(r.linkDone)
			if err := syncDirFiles(ctx, r, id, dir, linkNames); err != nil {
				r.linkErr, r.rootErr = err, true
			}
		}()
	}
}

func syncDirFiles(ctx context.Context, r *result, id string, dir *dagger.Directory, list []string) error {
	if len(list) == 0 {
		return nil
	}
	files, errs := make([]*dagger.File, len(list)), make([]error, len(list))
	var wg sync.WaitGroup
	for k, name := range list {
		wg.Add(1)
		go func() {
			defer wg.Done()
			files[k], errs[k] = dir.File(name).Sync(ctx, byDigest)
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

func shouldPipeline(u unit, incKey string, skipped bool, metaCount, linkCount int) bool {
	return incKey == "" && !skipped && u.Kind == "lib" && isOptimizedBuild(u) &&
		metaCount > 0 && (linkCount > 0 || len(u.Finals) > 0)
}

func heightsOf(units []unit, consumers map[string][]string) map[string]int64 {
	weights := make(map[string]int64, len(units))
	for _, u := range units {
		weights[u.Out] = 1 + int64(len(u.Deps))
	}
	heights := make(map[string]int64, len(units))
	var of func(string) int64
	of = func(out string) int64 {
		if v, ok := heights[out]; ok {
			return v
		}
		w := weights[out]
		if w == 0 {
			w = 1
		}
		heights[out] = w
		var above int64
		for _, up := range consumers[out] {
			above = max(above, of(up))
		}
		heights[out] = w + above
		return heights[out]
	}
	for _, u := range units {
		of(u.Out)
	}
	return heights
}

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

func availableMemoryGiB() int {
	const giB, maxFinite = 1024 * 1024 * 1024, int64(1) << 50
	var limit int64
	clamp := func(bytes int64) {
		if bytes > 0 && bytes < maxFinite && (limit == 0 || bytes < limit) {
			limit = bytes
		}
	}
	for _, p := range []string{"/sys/fs/cgroup/memory.max", "/sys/fs/cgroup/memory/memory.limit_in_bytes"} {
		if data, err := os.ReadFile(p); err == nil {
			if n, err := strconv.ParseInt(strings.TrimSpace(string(data)), 10, 64); err == nil {
				clamp(n)
			}
		}
	}
	if data, err := os.ReadFile("/proc/meminfo"); err == nil {
		for _, line := range strings.Split(string(data), "\n") {
			if rest, ok := strings.CutPrefix(line, "MemTotal:"); ok {
				if fields := strings.Fields(rest); len(fields) > 0 {
					if kb, err := strconv.ParseInt(fields[0], 10, 64); err == nil {
						clamp(kb * 1024)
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

func compileConcurrency(cpus, memGiB int) int {
	limit := min(12, max(1, cpus*3/2))
	if cpus > 8 {
		limit = min(24, max(12, cpus/2))
	}
	if memGiB > 0 {
		limit = min(limit, max(2, memGiB/2))
	}
	return max(1, limit)
}

func concurrency() int             { return compileConcurrency(runtime.GOMAXPROCS(0), availableMemoryGiB()) }
func cacheBurstLimit(base int) int { return min(96, max(base*4, 64)) }

type gateWaiter struct {
	height int64
	ready  chan struct{}
}

type gate struct {
	mu                                           sync.Mutex
	inFlight, baseLimit, activeLimit, burstLimit int
	slowInFlight, fastStreak                     int
	hitThreshold                                 time.Duration
	waiting                                      []gateWaiter
}

type slotLease struct {
	gate          *gate
	timer         *time.Timer
	marked, ended bool // guarded by gate.mu
}

func newGate(baseLimit, burstLimit, preAcquired int, hitThreshold time.Duration) *gate {
	baseLimit = max(1, baseLimit)
	return &gate{inFlight: preAcquired, baseLimit: baseLimit, activeLimit: baseLimit, burstLimit: max(baseLimit, burstLimit), hitThreshold: hitThreshold}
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
				l.marked, g.fastStreak, g.activeLimit = true, 0, g.baseLimit
				g.slowInFlight++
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
	if !l.ended {
		l.ended = true
		g.releaseLocked(l.marked, !l.marked)
	}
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
		g.fastStreak, g.activeLimit = 0, g.baseLimit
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
