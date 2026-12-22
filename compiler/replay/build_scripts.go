package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"path"
	"regexp"
	"slices"
	"strings"
	"sync"

	"dagger.io/dagger/core"
	"dagger/replay/internal/dagger"
)

const (
	maxBuildScriptRounds = 64
	maxCompileRounds     = 6
	maxScriptRounds      = 6
)

type scriptRun struct {
	printed, stderr    string
	archive            *dagger.File
	workspaceEscalated bool
}

type workspaceState struct {
	cfg          buildScriptWorkspace
	source       *dagger.Directory
	clippy       *dagger.Container
	inheriting   map[string]bool
	rootManifest *dagger.Directory
	lintConfig   *dagger.Directory
}

func newWorkspaceState(wsJSON string, source, nonRust, manifests *dagger.Directory, clippy *dagger.Container) (*workspaceState, error) {
	st := &workspaceState{source: source, clippy: clippy, inheriting: map[string]bool{}}
	if wsJSON != "" {
		if err := json.Unmarshal([]byte(wsJSON), &st.cfg); err != nil {
			return nil, fmt.Errorf("workspace config: %w", err)
		}
	}
	for _, d := range st.cfg.Inheriting {
		st.inheriting[d] = true
	}
	if manifests != nil {
		st.rootManifest = manifests.Filter(core.DirectoryFilterOpts{Include: []string{"Cargo.toml"}})
	}
	if clippy != nil && nonRust != nil {
		st.lintConfig = nonRust.Filter(core.DirectoryFilterOpts{Include: []string{"**/clippy.toml", "**/.clippy.toml"}})
	}
	return st, nil
}

type buildScriptRunner struct {
	toolchain, planner   *dagger.Container
	scoped, scopedClippy map[string]*dagger.Container
	ws                   *workspaceState
	unpacked             map[string]*dagger.Directory
	built                map[string]*result
	unitFiles            map[string][]string
	plannerHit           sync.Once
	plannerBin           *dagger.File
	plannerErr           error
}

func (r *buildScriptRunner) getPlannerBin(ctx context.Context) (*dagger.File, error) {
	r.plannerHit.Do(func() { r.plannerBin, r.plannerErr = r.planner.File("/w/planner").Sync(ctx, byDigest) })
	return r.plannerBin, r.plannerErr
}

func (m *Replay) ResolveBuildScripts(
	ctx context.Context,
	toolchain *dagger.Container,
	planner *dagger.Container,
	command []string,
	// +optional
	answers *dagger.Directory,
	// +optional
	archives *dagger.Directory,
	// +optional
	prebuilt *CompiledDependencies,
	// +optional
	clippyToolchain *dagger.Container,
	// +optional
	source *dagger.Directory,
	// +optional
	nonRust *dagger.Directory,
	// +optional
	manifests *dagger.Directory,
	// +optional
	workspace string,
	// +optional
	scopedPackages []string,
	// +optional
	scopedContainers []*dagger.Container,
	// +optional
	scopedClippyContainers []*dagger.Container,
) (*ResolvedBuildScripts, error) {
	scoped, err := mapScopedBases(scopedPackages, scopedContainers)
	if err != nil {
		return nil, err
	}
	var scopedClippy map[string]*dagger.Container
	if len(scopedClippyContainers) > 0 {
		scopedClippy, err = mapScopedBases(scopedPackages, scopedClippyContainers)
		if err != nil {
			return nil, err
		}
	}
	if answers == nil {
		answers = dag.Directory()
	}
	if archives == nil {
		archives = dag.Directory()
	}
	ws, err := newWorkspaceState(workspace, source, nonRust, manifests, clippyToolchain)
	if err != nil {
		return nil, err
	}
	runner := &buildScriptRunner{
		toolchain: toolchain, planner: planner, scoped: scoped, scopedClippy: scopedClippy, ws: ws,
		unpacked: map[string]*dagger.Directory{}, built: loadCompiledDependencies(prebuilt), unitFiles: map[string][]string{},
	}

	pass := planner
	for range maxBuildScriptRounds {
		pass = pass.WithMountedDirectory("/answers", answers).WithExec(command, bare)
		body, err := pass.File("/rec/actions/wave.json").Contents(ctx)
		if err != nil {
			return nil, execFailure(err)
		}
		var p buildScriptPlan
		if err := json.Unmarshal([]byte(body), &p); err != nil {
			return nil, fmt.Errorf("planning pass: %w", err)
		}
		if !p.Supported || (len(p.Scripts) == 0 && !p.More) {
			return &ResolvedBuildScripts{Pass: pass, Archives: archives, Answers: answers}, nil
		}
		if err := unpackAll(ctx, toolchain, archives, p.Crates, p.Prebuilt, runner.unpacked); err != nil {
			return nil, err
		}
		members := ws.allMembers(p.Units, p.Scripts)
		var units []unit
		for _, u := range p.Units {
			if len(u.Files) > 0 {
				runner.unitFiles[u.Out] = u.Files
			}
			if runner.built[u.Out] == nil {
				units = append(units, u)
			}
		}
		reads := p.Reads
		if !p.More || len(p.Scripts) > 0 {
			reads = make([]artifact, len(p.Scripts))
			for i, s := range p.Scripts {
				reads[i] = s.Program
			}
		}
		if err := runner.compileUnits(ctx, pass, units, members, reads); err != nil {
			return nil, err
		}
		if p.More && len(p.Scripts) == 0 {
			packed, err := packBuiltUnits(ctx, p.Units, p.Reads, runner.built)
			if err != nil {
				return nil, err
			}
			return &ResolvedBuildScripts{Pass: pass, Archives: archives, Answers: answers, More: true, Built: packed}, nil
		}
		ran, err := runner.runScripts(ctx, pass, p.Scripts, members)
		if err != nil {
			return nil, err
		}
		for i, s := range p.Scripts {
			if ran[i].workspaceEscalated {
				answers = answers.WithNewFile(s.Key+".workspace", "1")
				continue
			}
			answers = answers.WithNewFile(s.Key, ran[i].printed)
			if ran[i].stderr != "" {
				answers = answers.WithNewFile(s.Key+".stderr", ran[i].stderr)
			}
			archives = archives.WithFile(s.Key+".tar", ran[i].archive)
			runner.unpacked[s.Out] = unpackOutput(toolchain, ran[i].archive, s.Out)
		}
	}
	return nil, errors.New("planning did not settle: a pass kept asking for build scripts")
}

func packBuiltUnits(ctx context.Context, units []unit, reads []artifact, built map[string]*result) (*CompiledDependencies, error) {
	if len(units) == 0 && len(reads) == 0 {
		return nil, nil
	}
	out, seen := &CompiledDependencies{}, map[string]bool{}
	addDir := func(output string, r *result) {
		if !seen[output] {
			seen[output] = true
			out.Outputs = append(out.Outputs, output)
			out.Directories = append(out.Directories, r.dir)
		}
	}
	for _, u := range units {
		if r := built[u.Out]; r != nil {
			addDir(u.Out, r)
		}
	}
	for _, a := range reads {
		if r := built[a.Output]; r != nil {
			f, err := r.file(ctx, a.Name)
			if err != nil {
				return nil, fmt.Errorf("built unit %s/%s: %w", a.Output, a.Name, err)
			}
			addDir(a.Output, r)
			out.Paths = append(out.Paths, a.Output+"/"+a.Name)
			out.Files = append(out.Files, f)
		}
	}
	return out, nil
}

func (r *buildScriptRunner) memberIncremental(ctx context.Context, pkgDir string, members []string, cache map[string]bool) (bool, error) {
	if val, ok := cache[pkgDir]; ok {
		return val, nil
	}
	plannerBin, err := r.getPlannerBin(ctx)
	if err != nil {
		return true, err
	}
	pkgRs := r.ws.memberDir(pkgDir, members).Filter(core.DirectoryFilterOpts{Include: []string{"**/*.rs"}})
	out, err := r.toolchain.
		WithMountedFile("/w/planner", plannerBin, roFile).
		WithMountedDirectory("/pkg", pkgRs, roDir).
		WithExec([]string{"/w/planner", "scan-member", "/pkg", ownPackage(pkgDir)}, bare).
		Stdout(ctx)
	if err != nil {
		return true, execFailure(err)
	}
	var scan struct {
		Incremental bool `json:"incremental"`
	}
	if err := json.Unmarshal([]byte(out), &scan); err != nil {
		return true, fmt.Errorf("scan-member %s: %w", ownPackage(pkgDir), err)
	}
	cache[pkgDir] = scan.Incremental
	return scan.Incremental, nil
}

func (r *buildScriptRunner) compileUnits(ctx context.Context, pass *dagger.Container, units []unit, members []string, reads []artifact) error {
	if len(units) == 0 {
		return nil
	}
	scriptExtras, scriptScanned, libExtras := map[string][]string{}, map[string][]string{}, map[string][]string{}
	scriptFull := map[string]bool{}
	memberInc := map[string]bool{}

	pending, tolerate := units, true
	for round := range maxCompileRounds {
		bases, listedFlags, skipIncFlags := make([]*dagger.Container, len(pending)), make([]bool, len(pending)), make([]bool, len(pending))
		for i, u := range pending {
			base := scopedBaseFor(r.scoped, r.toolchain, u.Package, pkgDirFrom(u.Dir), u.External)
			if u.Clippy && r.ws.clippy != nil {
				base = scopedBaseFor(r.scopedClippy, r.ws.clippy, u.Package, pkgDirFrom(u.Dir), u.External)
			}
			if !strings.HasPrefix(u.Name, "build_script_") {
				base = r.ws.withPackageEnv(base, u)
			}
			if u.External {
				bases[i] = base
				continue
			}
			if r.ws.source == nil {
				return fmt.Errorf("%s: workspace unit requires workspace source", u.name())
			}
			if strings.HasPrefix(u.Name, "build_script_") && !scriptFull[u.Out] {
				if _, done := scriptScanned[u.Out]; !done {
					var scanned []string
					if u.Root != "" && path.Dir(u.Root) == "." {
						if body, err := r.ws.source.File(cleanRel(pkgDirFrom(u.Dir), u.Root)).Contents(ctx); err == nil {
							scanned = scanScriptIncludes(body, pkgDirFrom(u.Dir), u.Root)
						}
					}
					scriptScanned[u.Out] = scanned
				}
				bases[i], listedFlags[i] = r.ws.buildScriptCompileBase(base, u, scriptScanned[u.Out], scriptExtras[u.Out]), true
			} else {
				pkgDir := pkgDirFrom(u.Dir)
				bases[i], listedFlags[i] = r.ws.workspaceUnitBase(base, u, libExtras[pkgDir], members)
				if r.ws.cfg.Incremental && unitIncrementalKey(u, r.ws.cfg.Toolchain) != "" {
					inc, err := r.memberIncremental(ctx, pkgDir, members, memberInc)
					if err != nil {
						return err
					}
					skipIncFlags[i] = !inc
				}
			}
		}

		w := &walk{
			units: pending, base: func(i int) *dagger.Container { return bases[i] },
			views: func(dir string) *dagger.Directory { return pass.Directory(dir) },
			unpacked: r.unpacked, tolerate: tolerate, incremental: r.ws.cfg.Incremental,
			toolchain: r.ws.cfg.Toolchain, listed: func(i int) bool { return listedFlags[i] },
			skipIncremental: func(i int) bool { return skipIncFlags[i] },
			built: r.built, reads: reads,
		}
		results, err := w.run(ctx)
		if err != nil {
			return err
		}

		var retry []unit
		grew := false
		for _, u := range pending {
			res := results[u.Out]
			if !res.outside {
				r.built[u.Out] = res
				continue
			}
			if u.External {
				return fmt.Errorf("%s: a third-party unit read the workspace", u.Out)
			}
			retry = append(retry, u)
			if res.status == nil {
				continue
			}
			statusText, err := res.status.Contents(ctx)
			if err != nil {
				return fmt.Errorf("%s: read status: %w", u.name(), err)
			}
			for _, line := range strings.Split(statusText, "\n") {
				ownKey, missing, ok := strings.Cut(line, "\t")
				if !ok || missing == "" {
					continue
				}
				if strings.HasPrefix(u.Name, "build_script_") && !scriptFull[u.Out] {
					if missing == "Cargo.toml" || strings.HasSuffix(missing, "/Cargo.toml") {
						scriptFull[u.Out], grew = true, true
					} else if appendMapUnique(scriptExtras, u.Out, missing) {
						grew = true
					}
				} else if appendMapUnique(libExtras, strings.TrimPrefix(ownKey, "/"), owner(missing, members)) {
					grew = true
				}
			}
		}
		if len(retry) == 0 {
			return nil
		}
		pending = retry
		if !grew || round == maxCompileRounds-2 {
			tolerate = false
		}
	}
	return fmt.Errorf("workspace build-script compile units did not settle after %d rounds", maxCompileRounds)
}

func finished(r *result, out string) (*result, error) {
	if r == nil {
		return nil, fmt.Errorf("the plan does not build %s", out)
	}
	if r.done != nil {
		<-r.done
	}
	if r.linkDone != nil {
		<-r.linkDone
	}
	if r.err != nil {
		return nil, r.err
	}
	if r.linkErr != nil {
		return nil, r.linkErr
	}
	if r.outside {
		return nil, fmt.Errorf("%s: a third-party unit read the workspace", out)
	}
	return r, nil
}

func (r *buildScriptRunner) runScripts(ctx context.Context, pass *dagger.Container, scripts []script, members []string) ([]scriptRun, error) {
	ran, errs := make([]scriptRun, len(scripts)), make([]error, len(scripts))
	var wg sync.WaitGroup
	for i, s := range scripts {
		wg.Add(1)
		go func() {
			defer wg.Done()
			res, err := r.runOneScript(ctx, pass, s, members)
			if err != nil {
				errs[i] = fmt.Errorf("build script %s: %w", s.Name, err)
				return
			}
			ran[i] = res
		}()
	}
	wg.Wait()
	return ran, errors.Join(errs...)
}

func (r *buildScriptRunner) runOneScript(ctx context.Context, pass *dagger.Container, s script, members []string) (scriptRun, error) {
	var view *dagger.File
	if s.View != "" {
		var err error
		if view, err = pass.Directory(path.Dir(s.View)).File(path.Base(s.View)).Sync(ctx, byDigest); err != nil {
			return scriptRun{}, err
		}
	}
	compiled, err := finished(r.built[s.Program.Output], s.Program.Output)
	if err != nil {
		return scriptRun{}, err
	}
	program, err := compiled.file(ctx, s.Program.Name)
	if err != nil {
		return scriptRun{}, err
	}
	if s.External {
		res, escalated, err := r.runExternalScript(ctx, s, program, view)
		if err != nil || !escalated {
			return res, err
		}
		if r.ws.source == nil {
			return scriptRun{workspaceEscalated: true}, nil
		}
	}
	if r.ws.source == nil {
		return scriptRun{}, errors.New("workspace build script requires workspace source")
	}
	plannerBin, err := r.getPlannerBin(ctx)
	if err != nil {
		return scriptRun{}, err
	}
	return r.runTracedScript(ctx, plannerBin, s, program, view, members)
}

func collectScriptResult(ctx context.Context, step *dagger.Container, key string, withStderr bool) (scriptRun, error) {
	printed, err := step.File("/res/stdout").Contents(ctx)
	if err != nil {
		return scriptRun{}, err
	}
	var stderrText string
	if withStderr {
		if stderrText, err = step.File("/res/stderr").Contents(ctx); err != nil {
			return scriptRun{}, err
		}
	}
	// KeyByContent hashes the path too; archive under key+".tar" so later plans share the key.
	archive, err := dag.Directory().WithFile(key+".tar", step.File("/res/out.tar")).File(key + ".tar").Sync(ctx, byDigest)
	if err != nil {
		return scriptRun{}, err
	}
	return scriptRun{printed: printed, stderr: stderrText, archive: archive}, nil
}

func (r *buildScriptRunner) runExternalScript(ctx context.Context, s script, program, view *dagger.File) (scriptRun, bool, error) {
	base := scopedBaseFor(r.scoped, r.toolchain, s.Package, "", true)
	ctr, err := mountPlanInputs(base.WithNewFile("/rec/"+s.Name+".json", s.Command), s.Sources, s.Prebuilt, r.unpacked, view)
	if err != nil {
		return scriptRun{}, false, err
	}
	step := ctr.WithMountedFile(s.Program.Path, program, roFile).
		WithExec([]string{"/w/unit", "script-run", "/rec/" + s.Name + ".json", s.Out, s.Dir}, bare)
	status, err := step.File("/res/status").Contents(ctx)
	if err != nil {
		return scriptRun{}, false, execFailure(err)
	}
	switch status = strings.TrimSpace(status); status {
	case "workspace":
		return scriptRun{}, true, nil
	case "0":
		res, err := collectScriptResult(ctx, step, s.Key, false)
		return res, false, err
	default:
		return scriptRun{}, false, fmt.Errorf("exited with status %s", status)
	}
}

func (r *buildScriptRunner) runTracedScript(ctx context.Context, plannerBin *dagger.File, s script, program, view *dagger.File, members []string) (scriptRun, error) {
	pkgDir := ""
	var includes []string
	if !s.External {
		pkgDir = pkgDirFrom(s.Dir)
		includes = r.ws.scriptBasePatterns(s.Package, pkgDir, s.Root)
		for _, pat := range packageIncludePatterns(pkgDir, r.unitFiles[s.Program.Output], members, r.ws.cfg.RustDirs) {
			appendUnique(&includes, pat)
		}
	}
	full := false
	for round := range maxScriptRounds {
		srcMount, namedBody, mode := r.ws.source, "", "full"
		if !full {
			excludes := scriptExcludes(includes, members, pkgDir)
			srcMount, namedBody, mode = filterSource(r.ws.source, includes, excludes), formatNamedFile(includes, excludes), "traced"
		}
		base := scopedBaseFor(r.scoped, r.toolchain, s.Package, pkgDir, s.External).
			WithMountedFile("/w/planner", plannerBin, roFile).
			WithMountedDirectory("/src", srcMount, roDir).
			WithNewFile("/rec/"+s.Name+".json", s.Command).
			WithNewFile("/view/named", namedBody)
		ctr, err := mountPlanInputs(base, s.Sources, s.Prebuilt, r.unpacked, view)
		if err != nil {
			return scriptRun{}, err
		}
		step := ctr.WithMountedFile(s.Program.Path, program, roFile).
			WithExec([]string{"/w/planner", "script-run", "/rec/" + s.Name + ".json", s.Out, s.Dir, "/view/named", mode}, bare)
		status, err := step.File("/res/status").Contents(ctx)
		if err != nil {
			return scriptRun{}, execFailure(err)
		}
		switch status = strings.TrimSpace(status); status {
		case "0":
			return collectScriptResult(ctx, step, s.Key, true)
		case "full":
			if full {
				return scriptRun{}, errors.New("full fallback still requested widening")
			}
			full = true
		case "widen":
			needsBody, err := step.File("/res/needs").Contents(ctx)
			if err != nil {
				return scriptRun{}, err
			}
			grew := false
			for _, line := range strings.Split(needsBody, "\n") {
				if pat := strings.TrimPrefix(strings.TrimSpace(line), "!"); pat != "" && appendUnique(&includes, pat) {
					grew = true
				}
			}
			if !grew || round == maxScriptRounds-2 {
				if full {
					return scriptRun{}, errors.New("script widening did not converge")
				}
				full = true
			}
		default:
			if msg, _ := step.File("/res/stderr").Contents(ctx); strings.TrimSpace(msg) != "" {
				return scriptRun{}, fmt.Errorf("exited with status %s:\n%s", status, strings.TrimSpace(msg))
			}
			return scriptRun{}, fmt.Errorf("exited with status %s", status)
		}
	}
	return scriptRun{}, fmt.Errorf("did not settle after %d rounds", maxScriptRounds)
}

func (ws *workspaceState) allMembers(units []unit, scripts []script) []string {
	var out []string
	for _, m := range ws.cfg.Members {
		appendUnique(&out, m)
	}
	for _, u := range units {
		if !u.External {
			appendUnique(&out, pkgDirFrom(u.Dir))
		}
	}
	for _, s := range scripts {
		if !s.External {
			appendUnique(&out, pkgDirFrom(s.Dir))
		}
	}
	return out
}

func (ws *workspaceState) memberDir(dir string, members []string) *dagger.Directory {
	if dir == "" {
		if len(members) == 0 {
			return ws.source
		}
		return ws.source.Filter(core.DirectoryFilterOpts{Exclude: members})
	}
	var nested []string
	for _, m := range members {
		if rest, ok := strings.CutPrefix(m, dir+"/"); ok {
			nested = append(nested, rest)
		}
	}
	raw := ws.source.Directory(dir)
	if len(nested) == 0 {
		return raw
	}
	return raw.Filter(core.DirectoryFilterOpts{Exclude: nested})
}

func (ws *workspaceState) above(u unit) *dagger.Directory {
	needManifest := !u.External && ws.inheriting[pkgDirFrom(u.Dir)] && ws.rootManifest != nil
	needLint := !u.External && u.Clippy && ws.lintConfig != nil
	switch {
	case needManifest && needLint:
		return ws.rootManifest.WithDirectory("/", ws.lintConfig)
	case needManifest:
		return ws.rootManifest
	case needLint:
		return ws.lintConfig
	default:
		return nil
	}
}

func (ws *workspaceState) workspaceUnitBase(base *dagger.Container, u unit, retryExtras, members []string) (*dagger.Container, bool) {
	own := pkgDirFrom(u.Dir)
	ownPkg := ownPackage(own)
	var extras []string
	for _, p := range ws.extraInputsFor(u.Package, own) {
		appendUnique(&extras, extraTarget(p, members))
	}
	for _, p := range retryExtras {
		appendUnique(&extras, p)
	}
	listed := len(u.Files) > 0 && !slices.Contains(extras, ownPkg)
	pkgSrc := ws.memberDir(own, members)
	if listed {
		kept := append([]string{}, u.Files...)
		if u.Clippy {
			kept = append(kept, "clippy.toml", ".clippy.toml")
		}
		pkgSrc = pkgSrc.Filter(core.DirectoryFilterOpts{Include: kept})
	}

	var mountDirs, rootPaths []string
	hasRoot := false
	if own != "" {
		mountDirs = append(mountDirs, own)
	}
	for _, dir := range extras {
		switch {
		case dir == ownPkg:
		case dir == ".":
			hasRoot = true
		case slices.Contains(members, dir):
			appendUnique(&mountDirs, dir)
		default:
			appendUnique(&rootPaths, dir)
		}
	}
	mountDirs = shallowFirst(mountDirs)

	ground := ws.above(u)
	if own == "" {
		ground = pkgSrc
	} else {
		var root *dagger.Directory
		if hasRoot {
			root = ws.memberDir("", members)
		} else if len(rootPaths) > 0 {
			var inc []string
			for _, p := range rootPaths {
				inc = append(inc, p, p+"/**")
			}
			root = filterSource(ws.source, inc, members)
		}
		if root != nil {
			if ground == nil {
				ground = root
			} else {
				ground = root.WithDirectory("/", ground)
			}
		}
	}

	ctr := base
	if ground != nil {
		ctr = ctr.WithMountedDirectory("/src", ground, dagger.ContainerWithMountedDirectoryOpts{ReadOnly: len(mountDirs) == 0})
	}
	for _, dir := range mountDirs {
		src := pkgSrc
		if dir != own {
			src = ws.memberDir(dir, members)
		}
		ctr = ctr.WithMountedDirectory("/src/"+dir, src, dagger.ContainerWithMountedDirectoryOpts{ReadOnly: !hasChildDir(dir, mountDirs)})
	}
	return ctr, listed
}

func (ws *workspaceState) withPackageEnv(ctr *dagger.Container, u unit) *dagger.Container {
	if len(ws.cfg.PackageEnv) == 0 {
		return ctr
	}
	own := ""
	if !u.External {
		own = ownPackage(pkgDirFrom(u.Dir))
	}
	var keys []string
	for _, entry := range ws.cfg.PackageEnv {
		target, assign, ok := strings.Cut(entry, ":")
		key, val, ok2 := strings.Cut(assign, "=")
		if !ok || !ok2 || key == "" {
			continue
		}
		if pkg, prof, hasProf := strings.Cut(target, "@"); (!hasProf || prof == ws.cfg.ActiveProfile) &&
			(pkg == u.Package || (!u.External && pkg == own)) {
			ctr = ctr.WithEnvVariable(key, val)
			appendUnique(&keys, key)
		}
	}
	if len(keys) == 0 {
		return ctr
	}
	return ctr.WithEnvVariable("DAGGER_RUST_PACKAGE_ENV_KEYS", strings.Join(keys, ","))
}

func (ws *workspaceState) scriptBasePatterns(pkgName, pkgDir, scriptRoot string) []string {
	var pats []string
	appendUnique(&pats, cleanRel(pkgDir, "Cargo.toml"))
	if pkgDir != "" && ws.inheriting[pkgDir] {
		appendUnique(&pats, "Cargo.toml")
	}
	if scriptRoot != "" {
		if parent := path.Dir(scriptRoot); parent != "." && parent != "" {
			appendUnique(&pats, cleanRel(pkgDir, parent)+"/**")
		} else {
			appendUnique(&pats, cleanRel(pkgDir, scriptRoot))
		}
	}
	for _, rel := range ws.extraInputsFor(pkgName, pkgDir) {
		appendUnique(&pats, rel)
		appendUnique(&pats, rel+"/**")
	}
	return pats
}

func (ws *workspaceState) extraInputsFor(pkgName, pkgDir string) []string {
	own := ownPackage(pkgDir)
	var out []string
	for _, entry := range ws.cfg.ExtraInputs {
		pkg, rawPath, ok := strings.Cut(entry, ":")
		if !ok || rawPath == "" {
			continue
		}
		trimmed := strings.TrimPrefix(strings.TrimPrefix(pkg, "./"), "/")
		if pkg != pkgName && pkg != own && (trimmed == "" || trimmed != pkgDir) {
			continue
		}
		base := pkgDir
		if strings.HasPrefix(rawPath, "/") {
			base = ""
		}
		appendUnique(&out, cleanRel(base, rawPath))
	}
	return out
}

func (ws *workspaceState) buildScriptCompileBase(base *dagger.Container, u unit, scanned, extra []string) *dagger.Container {
	pkgDir := pkgDirFrom(u.Dir)
	pats := ws.scriptBasePatterns(u.Package, pkgDir, u.Root)
	for _, list := range [][]string{scanned, extra} {
		for _, p := range list {
			appendUnique(&pats, p)
		}
	}
	if u.Clippy {
		for _, f := range []string{"clippy.toml", ".clippy.toml"} {
			appendUnique(&pats, f)
			appendUnique(&pats, cleanRel(pkgDir, f))
		}
	}
	return base.WithMountedDirectory("/src", filterSource(ws.source, pats, nil), roDir)
}

var (
	scriptIncludeRe = regexp.MustCompile(
		`(?:include(?:_str|_bytes)?!\s*\(\s*(?:concat!\s*\(\s*(?:std::)?env!\s*\(\s*"CARGO_MANIFEST_DIR"\s*\)\s*,\s*)?|#\[\s*path\s*=\s*)"([^"\\]+)"`,
	)
	scriptModRe = regexp.MustCompile(`^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)\s*;`)
)

func unescapedQuotes(s string) int {
	n := 0
	for i := 0; i < len(s); i++ {
		if s[i] == '\\' {
			i++
			continue
		}
		if s[i] == '"' {
			n++
		}
	}
	return n
}

func isValidIncludePattern(pat string) bool {
	if pat == "" || strings.Trim(pat, "/.") == "" || strings.ContainsAny(pat, " \t\r\n\\*?[](){},;=!\"") {
		return false
	}
	_, err := path.Match(pat, "")
	return err == nil
}

func scanScriptIncludes(body, pkgDir, scriptRoot string) []string {
	fileDir := path.Dir(cleanRel(pkgDir, scriptRoot))
	if fileDir == "." {
		fileDir = ""
	}
	var out []string
	var prevAttrPath bool
	for _, raw := range strings.Split(body, "\n") {
		line, _, _ := strings.Cut(raw, "//")
		matchedAttr := false
		for _, loc := range scriptIncludeRe.FindAllStringSubmatchIndex(line, -1) {
			// Skip matches appearing inside an enclosing string literal (e.g. format!("include_str!(...)")).
			if unescapedQuotes(line[:loc[0]])%2 != 0 {
				continue
			}
			piece := line[loc[2]:loc[3]]
			if !isValidIncludePattern(piece) {
				continue
			}
			if strings.HasPrefix(line[loc[0]:loc[1]], "#[") {
				matchedAttr = true
			}
			clean, hadManifest := strings.CutPrefix(piece, "$CARGO_MANIFEST_DIR")
			base := fileDir
			if hadManifest || strings.HasPrefix(clean, "/") || strings.Contains(line[loc[0]:loc[2]], "CARGO_MANIFEST_DIR") {
				base = pkgDir
			}
			if pat := cleanRel(base, clean); isValidIncludePattern(pat) {
				appendUnique(&out, pat)
			}
		}
		if m := scriptModRe.FindStringSubmatch(line); m != nil && !prevAttrPath && !matchedAttr {
			appendUnique(&out, cleanRel(fileDir, m[1]+".rs"))
			appendUnique(&out, cleanRel(fileDir, m[1]+"/mod.rs"))
		}
		if matchedAttr {
			prevAttrPath = true
		} else if trimmed := strings.TrimSpace(line); trimmed != "" && !strings.HasPrefix(trimmed, "#[") {
			prevAttrPath = false
		}
	}
	return out
}

func scriptExcludes(includes, members []string, pkgDir string) []string {
	if pkgDir == "" || !slices.Contains(includes, pkgDir+"/**") {
		return nil
	}
	var excludes []string
	for _, m := range members {
		if strings.HasPrefix(m, pkgDir+"/") && !slices.ContainsFunc(includes, func(inc string) bool {
			b := strings.TrimSuffix(inc, "/**")
			return b == m || strings.HasPrefix(b, m+"/")
		}) {
			appendUnique(&excludes, m+"/**")
		}
	}
	return excludes
}

func formatNamedFile(includes, excludes []string) string {
	var b strings.Builder
	for _, inc := range includes {
		b.WriteString("!" + inc + "\n")
	}
	for _, exc := range excludes {
		b.WriteString(exc + "\n")
	}
	return b.String()
}

func filterSource(source *dagger.Directory, includes, excludes []string) *dagger.Directory {
	if len(includes) == 0 {
		return dag.Directory()
	}
	return source.Filter(core.DirectoryFilterOpts{Include: includes, Exclude: excludes})
}

func appendUnique(dst *[]string, s string) bool {
	if s == "" || slices.Contains(*dst, s) {
		return false
	}
	*dst = append(*dst, s)
	return true
}

func appendMapUnique(m map[string][]string, k, v string) bool {
	cur := m[k]
	if !appendUnique(&cur, v) {
		return false
	}
	m[k] = cur
	return true
}

func pkgDirFrom(dir string) string { return strings.TrimPrefix(strings.TrimPrefix(dir, "/src"), "/") }

func ownPackage(pkgDir string) string {
	if pkgDir == "" {
		return "."
	}
	return pkgDir
}

func owner(rel string, members []string) string {
	best := "."
	for _, m := range members {
		if (rel == m || strings.HasPrefix(rel, m+"/")) && (best == "." || len(m) > len(best)) {
			best = m
		}
	}
	return best
}

func extraTarget(rel string, members []string) string {
	if own := owner(rel, members); own != "." {
		return own
	}
	return ownPackage(rel)
}

func hasChildDir(dir string, dirs []string) bool {
	return slices.ContainsFunc(dirs, func(other string) bool { return strings.HasPrefix(other, dir+"/") })
}

func shallowFirst(dirs []string) []string {
	out := append([]string{}, dirs...)
	slices.SortStableFunc(out, func(a, b string) int { return strings.Count(a, "/") - strings.Count(b, "/") })
	return out
}

func cleanRel(base, rel string) string {
	if cleaned := path.Clean("/" + path.Join(base, rel)); cleaned != "/" {
		return strings.TrimPrefix(cleaned, "/")
	}
	return ""
}

var (
	rustSourceDirs = map[string]bool{
		"src": true, "tests": true, "benches": true, "examples": true, "target": true,
	}
	docOrManifestFiles = map[string]bool{
		"cargo.toml": true, "cargo.lock": true,
		"readme": true, "license": true, "copying": true,
		"notice": true, "authors": true, "changelog": true,
		"contributing": true, "security": true,
	}
	docFilePrefixes = []string{
		"readme.", "license.", "license-", "changelog.", "copying.", "notice.", "contributing.", "security.",
	}
)

func isDocOrRustFile(base string) bool {
	low := strings.ToLower(base)
	if docOrManifestFiles[low] || strings.HasSuffix(low, ".md") || strings.HasSuffix(low, ".rs") {
		return true
	}
	for _, pref := range docFilePrefixes {
		if strings.HasPrefix(low, pref) {
			return true
		}
	}
	return false
}

func overlapsOtherMember(rel, pkgDir string, members []string) bool {
	for _, m := range members {
		if m == "" || m == pkgDir {
			continue
		}
		if rel == m || strings.HasPrefix(rel, m+"/") || strings.HasPrefix(m, rel+"/") {
			return true
		}
	}
	return false
}

func dirContainsRust(rel string, rustDirs []string) bool {
	for _, dir := range rustDirs {
		if dir == rel || strings.HasPrefix(dir, rel+"/") {
			return true
		}
	}
	return false
}

// Pre-seed traced build scripts with non-Rust package.include globs so asset-heavy
// scripts settle in one pass while keeping .rs files, docs, and sibling members out.
func packageIncludePatterns(pkgDir string, files, members, rustDirs []string) []string {
	var pats []string
	for _, raw := range files {
		p := strings.TrimSpace(raw)
		if p == "" {
			continue
		}
		p = strings.TrimPrefix(p, "**/")
		isDirGlob := false
		for _, suffix := range []string{"/**/*", "/**", "/*"} {
			if trimmed, ok := strings.CutSuffix(p, suffix); ok {
				p = trimmed
				isDirGlob = true
				break
			}
		}
		p = strings.Trim(p, "/")
		if p == "" || p == "." || strings.HasPrefix(p, "..") || strings.Contains(p, "/../") ||
			strings.ContainsAny(p, "*?[]{}\\ \t\r\n") {
			continue
		}
		top, _, _ := strings.Cut(p, "/")
		if rustSourceDirs[top] || isDocOrRustFile(path.Base(p)) {
			continue
		}
		rel := cleanRel(pkgDir, p)
		if rel == "" || overlapsOtherMember(rel, pkgDir, members) || dirContainsRust(rel, rustDirs) {
			continue
		}
		if isDirGlob {
			appendUnique(&pats, rel+"/**")
		} else {
			appendUnique(&pats, rel)
			appendUnique(&pats, rel+"/**")
		}
	}
	return pats
}
