package main

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"path"
	"strings"
	"sync"

	"dagger.io/dagger/core"
	"dagger/replay/internal/dagger"
)

type Replay struct{}

type WorkspaceBuild struct {
	Marks          *dagger.Directory
	Logs           *dagger.Directory
	Finals         *dagger.Directory
	HasFinals      bool
	Runners        []*dagger.Container
	RunnerCommands []string
}

type CompiledDependencies struct {
	Outputs     []string
	Directories []*dagger.Directory
	Paths       []string
	Files       []*dagger.File
	Marks       *dagger.Directory
	Outside     bool
}

type ResolvedBuildScripts struct {
	Pass     *dagger.Container
	Archives *dagger.Directory
	Answers  *dagger.Directory
	More     bool
	Built    *CompiledDependencies
}

type UnpackedSources struct {
	CrateDirs    []string
	Directories  []*dagger.Directory
	PrebuiltDirs []string
	Prebuilt     []*dagger.Directory
}

type artifact struct {
	Output string `json:"output"`
	Path   string `json:"path"`
	Name   string `json:"name"`
}

type finalFile struct {
	Path string `json:"path"`
	Name string `json:"name"`
}

type unit struct {
	Name            string      `json:"name"`
	Package         string      `json:"package"`
	Kind            string      `json:"kind"`
	Script          string      `json:"script"`
	Command         string      `json:"command"`
	CommandHash     string      `json:"commandHash"`
	OptLevel        string      `json:"optLevel"`
	LTO             bool        `json:"lto"`
	Dir             string      `json:"dir"`
	Root            string      `json:"root"`
	Files           []string    `json:"files"`
	Out             string      `json:"out"`
	Deps            []string    `json:"deps"`
	Inputs          []artifact  `json:"inputs"`
	Helpers         []artifact  `json:"helpers"`
	View            string      `json:"view"`
	Sources         []string    `json:"sources"`
	Prebuilt        []string    `json:"prebuilt"`
	Runner          string      `json:"runner"`
	Executable      string      `json:"executable"`
	Runtime         []artifact  `json:"runtime"`
	RuntimeView     string      `json:"runtimeView"`
	RuntimePrebuilt []string    `json:"runtimePrebuilt"`
	RuntimeTmp      string      `json:"runtimeTmp"`
	Finals          []finalFile `json:"finals"`
	External        bool        `json:"external"`
	Clippy          bool        `json:"clippy"`
}

func (u unit) name() string {
	return strings.TrimSuffix(strings.TrimSuffix(path.Base(u.Script), ".json"), ".sh")
}

type crate struct {
	Name     string `json:"name"`
	Version  string `json:"version"`
	Checksum string `json:"checksum"`
	Path     string `json:"path"`
}

type prebuiltOutput struct {
	Path    string `json:"path"`
	Archive string `json:"archive"`
}

type planBase struct {
	Units    []unit           `json:"units"`
	Crates   []crate          `json:"crates"`
	Prebuilt []prebuiltOutput `json:"prebuilt"`
}

type planFile struct {
	Supported bool `json:"supported"`
	planBase
}

type script struct {
	Name     string   `json:"name"`
	Package  string   `json:"package"`
	Key      string   `json:"key"`
	Command  string   `json:"command"`
	Out      string   `json:"out"`
	Dir      string   `json:"dir"`
	Root     string   `json:"root"`
	External bool     `json:"external"`
	Program  artifact `json:"program"`
	Sources  []string `json:"sources"`
	Prebuilt []string `json:"prebuilt"`
	View     string   `json:"view"`
}

type buildScriptPlan struct {
	Supported bool `json:"supported"`
	More      bool `json:"more"`
	planBase
	Reads   []artifact `json:"reads"`
	Scripts []script   `json:"scripts"`
}

type buildScriptWorkspace struct {
	Members       []string `json:"members"`
	Inheriting    []string `json:"inheriting"`
	ExtraInputs   []string `json:"extraInputs"`
	PackageEnv    []string `json:"packageEnv"`
	ActiveProfile string   `json:"activeProfile"`
	Incremental   bool     `json:"incremental"`
	Toolchain     string   `json:"toolchain"`
	RustDirs      []string `json:"rustDirs"`
}

type dependencyPlan struct {
	planBase
	Reads []artifact `json:"reads"`
}

type compileJob struct {
	Script          string `json:"script"`
	Listed          bool   `json:"listed"`
	SkipIncremental bool   `json:"skipIncremental,omitempty"`
}

type compileRequest struct {
	Jobs        []compileJob `json:"jobs"`
	Tests       []string     `json:"tests"`
	Tolerate    bool         `json:"tolerate"`
	Incremental bool         `json:"incremental"`
	Toolchain   string       `json:"toolchain"`
}

var (
	bare = dagger.ContainerWithExecOpts{DisableDaggerInDagger: true, NoInit: true}
	// TransparentHugePages reduces page-fault overhead for rustc/LLVM heaps on THP hosts.
	pkgExec  = dagger.ContainerWithExecOpts{DisableDaggerInDagger: true, NoInit: true, TransparentHugePages: true}
	roDir    = dagger.ContainerWithMountedDirectoryOpts{ReadOnly: true}
	roFile   = core.ContainerWithMountedFileOpts{ReadOnly: true}
	byDigest = core.FileSyncOpts{KeyByContent: true}
)

const (
	readsDir = "/reads"
	// rustc isolates sessions via private s-*-working/ dirs with FLOCK, so SHARED is race-free.
	stateDir = "/inc/state"
)

func (m *Replay) FetchCrates(crates string) (*dagger.Directory, error) {
	var list []crate
	if err := json.Unmarshal([]byte(crates), &list); err != nil {
		return nil, fmt.Errorf("crates: %w", err)
	}
	if len(list) == 0 {
		return dag.Directory(), nil
	}
	files := make([]*dagger.File, len(list))
	for i, c := range list {
		files[i] = archive(c)
	}
	return dag.Directory().WithFiles(".", files), nil
}

func (m *Replay) UnpackSources(
	ctx context.Context,
	toolchain *dagger.Container,
	crates string,
	// +optional
	archives *dagger.Directory,
	// +optional
	prebuilt string,
) (*UnpackedSources, error) {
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
	crateDirs := make([]string, len(list))
	for i, c := range list {
		crateDirs[i] = c.Path
	}
	prebuiltDirs := make([]string, len(built))
	for i, p := range built {
		prebuiltDirs[i] = p.Path
	}
	return &UnpackedSources{
		CrateDirs:    crateDirs,
		Directories:  unpackCrates(toolchain, list),
		PrebuiltDirs: prebuiltDirs,
		Prebuilt:     outs,
	}, nil
}

func readPlan(ctx context.Context, planner *dagger.Container) (*planFile, error) {
	body, err := planner.File("/rec/actions/plan.json").Contents(ctx)
	if err != nil {
		return nil, fmt.Errorf("plan.json: %w", err)
	}
	var p planFile
	if err := json.Unmarshal([]byte(body), &p); err != nil {
		return nil, fmt.Errorf("plan.json: %w", err)
	}
	return &p, nil
}

func archive(c crate) *dagger.File {
	file := c.Name + "-" + c.Version + ".crate"
	return dag.HTTP("https://static.crates.io/crates/"+c.Name+"/"+file, dagger.HTTPOpts{Checksum: "sha256:" + c.Checksum})
}

func unpackTar(toolchain *dagger.Container, file *dagger.File, pathInCtr, tarFlag, outSubdir string) *dagger.Directory {
	return toolchain.WithMountedFile(pathInCtr, file).
		WithExec([]string{"sh", "-c", "mkdir /unpacked && tar " + tarFlag + " " + pathInCtr + " -C /unpacked"}, bare).
		Directory("/unpacked" + outSubdir)
}

func unpackCrates(toolchain *dagger.Container, crates []crate) []*dagger.Directory {
	dirs := make([]*dagger.Directory, len(crates))
	for i, c := range crates {
		dirs[i] = unpackTar(toolchain, archive(c), "/tmp/crate.tar.gz", "-xzf", "/"+c.Name+"-"+c.Version)
	}
	return dirs
}

func unpackOutput(toolchain *dagger.Container, file *dagger.File, at string) *dagger.Directory {
	return unpackTar(toolchain, file, "/tmp/prebuilt.tar", "-xf", at)
}

func unpackOutputs(ctx context.Context, toolchain *dagger.Container, archives *dagger.Directory, built []prebuiltOutput) ([]*dagger.Directory, error) {
	if len(built) > 0 && archives == nil {
		return nil, errors.New("prebuilt outputs require an archives directory")
	}
	outs, errs := make([]*dagger.Directory, len(built)), make([]error, len(built))
	var wg sync.WaitGroup
	for i, p := range built {
		wg.Add(1)
		go func() {
			defer wg.Done()
			file, err := archives.File(p.Archive).Sync(ctx, byDigest)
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

func unpackAll(ctx context.Context, toolchain *dagger.Container, archives *dagger.Directory, crates []crate, prebuilt []prebuiltOutput, into map[string]*dagger.Directory) error {
	var needCrates []crate
	for _, c := range crates {
		if into[c.Path] == nil {
			needCrates = append(needCrates, c)
		}
	}
	for i, dir := range unpackCrates(toolchain, needCrates) {
		into[needCrates[i].Path] = dir
	}
	var needPrebuilt []prebuiltOutput
	for _, p := range prebuilt {
		if into[p.Path] == nil {
			needPrebuilt = append(needPrebuilt, p)
		}
	}
	outs, err := unpackOutputs(ctx, toolchain, archives, needPrebuilt)
	if err != nil {
		return err
	}
	for i, p := range needPrebuilt {
		into[p.Path] = outs[i]
	}
	return nil
}

func mapSources(sources *UnpackedSources) (map[string]*dagger.Directory, error) {
	if sources == nil {
		return map[string]*dagger.Directory{}, nil
	}
	if len(sources.CrateDirs) != len(sources.Directories) {
		return nil, fmt.Errorf("%d crate paths for %d directories", len(sources.CrateDirs), len(sources.Directories))
	}
	if len(sources.PrebuiltDirs) != len(sources.Prebuilt) {
		return nil, fmt.Errorf("%d prebuilt paths for %d directories", len(sources.PrebuiltDirs), len(sources.Prebuilt))
	}
	unpacked := make(map[string]*dagger.Directory, len(sources.CrateDirs)+len(sources.PrebuiltDirs))
	for i, dir := range sources.CrateDirs {
		unpacked[dir] = sources.Directories[i]
	}
	for i, dir := range sources.PrebuiltDirs {
		unpacked[dir] = sources.Prebuilt[i]
	}
	return unpacked, nil
}

func mountPlanInputs(ctr *dagger.Container, sources, prebuilt []string, unpacked map[string]*dagger.Directory, view *dagger.File) (*dagger.Container, error) {
	if view != nil {
		ctr = ctr.WithMountedFile("/view/inputs.tar", view, roFile)
	}
	for _, list := range [][]string{sources, prebuilt} {
		for _, at := range list {
			dir := unpacked[at]
			if dir == nil {
				return nil, fmt.Errorf("no archive for %s", at)
			}
			ctr = ctr.WithMountedDirectory(at, dir, roDir)
		}
	}
	return ctr, nil
}

func reads(u unit) []artifact { return append(append([]artifact{}, u.Inputs...), u.Helpers...) }

func isOptimizedBuild(u unit) bool {
	return u.OptLevel == "1" || u.OptLevel == "2" || u.OptLevel == "3" || u.OptLevel == "s" || u.OptLevel == "z"
}

// Key incremental cache volumes per workspace package and toolchain rather than
// per unit CommandHash: rustc isolates lib, bin, test, check, and clippy sessions
// under <crate>-<metadata>/ with FLOCK inside a shared incremental directory.
func unitIncrementalKey(u unit, toolchain string) string {
	if u.External || u.Kind == "doctest" || strings.HasPrefix(u.Name, "build_script_") ||
		u.CommandHash == "" || u.LTO || u.OptLevel == "3" || u.OptLevel == "s" || u.OptLevel == "z" {
		return ""
	}
	pkg := u.Package
	if pkg == "" {
		pkg = u.Name
	}
	sum := sha256.Sum256([]byte(toolchain + "\x00" + pkg + "\x00" + pkgDirFrom(u.Dir)))
	return "rust-inc:" + pkg + ":" + hex.EncodeToString(sum[:16])
}

func loadCompiledDependencies(d *CompiledDependencies) map[string]*result {
	built := map[string]*result{}
	if d == nil {
		return built
	}
	for i, out := range d.Outputs {
		built[out] = &result{dir: d.Directories[i], files: map[string]*dagger.File{}}
	}
	for i, at := range d.Paths {
		if r := built[path.Dir(at)]; r != nil {
			r.files[path.Base(at)] = d.Files[i]
		}
	}
	return built
}

func mapScopedBases(packages []string, containers []*dagger.Container) (map[string]*dagger.Container, error) {
	if len(packages) != len(containers) {
		return nil, fmt.Errorf("%d scoped packages for %d containers", len(packages), len(containers))
	}
	if len(packages) == 0 {
		return nil, nil
	}
	out := make(map[string]*dagger.Container, len(packages))
	for i, pkg := range packages {
		out[pkg] = containers[i]
	}
	return out, nil
}

func scopedBaseFor(scoped map[string]*dagger.Container, fallback *dagger.Container, pkgName, pkgDir string, external bool) *dagger.Container {
	if len(scoped) == 0 {
		return fallback
	}
	if ctr := scoped[pkgName]; ctr != nil {
		return ctr
	}
	if !external {
		if ctr := scoped[ownPackage(pkgDir)]; ctr != nil {
			return ctr
		}
	}
	return fallback
}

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
