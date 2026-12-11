package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"strings"
	"sync"

	"dagger.io/dagger/core"
	"dagger/replay/internal/dagger"
)

const (
	bucketCodegenUnits     = "256"
	bucketPreLinkPasses    = "thinlto-pre-link<O1>"
	bucketStatelessIncrDir = "/tmp/rb-inc"
	bucketCaptureCCPath    = "/tmp/rb-cap/capture-cc"
)

type bucketRole uint8

const (
	roleNone bucketRole = iota
	roleExternalNative
	roleWorkspaceLib
	roleWorkspaceBin
)

type actionSpec struct {
	Kind string            `json:"kind"`
	Cwd  string            `json:"cwd"`
	Env  map[string]string `json:"env"`
	Argv []string          `json:"argv"`
}

type bucketPlan struct {
	roles map[string]bucketRole // keyed by unit.Out
	bins  int
	libs  int
	exts  int
}

func (p *bucketPlan) roleOf(out string) bucketRole {
	if p == nil {
		return roleNone
	}
	return p.roles[out]
}

func (p *bucketPlan) hasWorkspaceWork() bool {
	return p != nil && (p.bins > 0 || p.libs > 0)
}

type bucketToolchain struct {
	base       *dagger.Container
	hostTriple string
}

type bucketManifest struct {
	Inline    bool   `json:"inline"`
	TotalCgus int    `json:"totalCgus"`
	RlibName  string `json:"rlibName"`
	Buckets   []struct {
		ID   string `json:"id"`
		Cgus int    `json:"cgus"`
	} `json:"buckets"`
}

type bucketObject struct {
	id   string
	file *dagger.File
}

func hasWorkspaceReleaseCandidate(units []unit) bool {
	for _, u := range units {
		if !u.External && !u.Clippy && u.Kind == "lib" &&
			!strings.HasPrefix(u.Name, "build_script_") &&
			(u.OptLevel == "2" || u.OptLevel == "3") {
			return true
		}
	}
	return false
}

// SupportsReleaseBuckets reports whether the given toolchain and compiled plan
// can safely use per-module release buckets for workspace crates and native
// object archives for external release dependencies.
func (m *Replay) SupportsReleaseBuckets(
	ctx context.Context,
	toolchain *dagger.Container,
	planner *dagger.Container,
) (bool, error) {
	if toolchain == nil || planner == nil {
		return false, nil
	}
	p, err := readPlan(ctx, planner)
	if err != nil {
		return false, err
	}
	if !hasWorkspaceReleaseCandidate(p.Units) {
		return false, nil
	}
	tc, err := probeReleaseBucketToolchain(ctx, toolchain)
	if err != nil || tc == nil {
		return false, err
	}
	bp := classifyReleaseBuckets(p.Units, tc.hostTriple)
	return bp.hasWorkspaceWork(), nil
}

// classifyReleaseBuckets assigns roles across the entire plan. If any unit
// falling back to stock rustc requests LTO (for example fat LTO, a cdylib,
// a release test binary, a cross-compilation target, or a disallowed codegen
// flag under thin LTO), release buckets are disabled for the whole plan so
// no dependency strips LLVM bitcode that a stock LTO link expects.
func classifyReleaseBuckets(units []unit, hostTriple string) *bucketPlan {
	plan := &bucketPlan{roles: make(map[string]bucketRole, len(units))}
	if len(units) == 0 || hostTriple == "" {
		return plan
	}
	for _, u := range units {
		role := classifySingleUnit(u, hostTriple)
		if role == roleNone {
			if unitRequestsLTOConsumer(u) {
				return &bucketPlan{roles: map[string]bucketRole{}}
			}
			continue
		}
		plan.roles[u.Out] = role
		switch role {
		case roleWorkspaceBin:
			plan.bins++
		case roleWorkspaceLib:
			plan.libs++
		case roleExternalNative:
			plan.exts++
		}
	}
	return plan
}

// classifyDetachedExternal selects external release dependencies that should
// compile as native object archives without embedded bitcode.
func classifyDetachedExternal(units []unit, hostTriple string) map[string]bucketRole {
	roles := make(map[string]bucketRole, len(units))
	if hostTriple == "" {
		return roles
	}
	for _, u := range units {
		if classifySingleUnit(u, hostTriple) == roleExternalNative {
			roles[u.Out] = roleExternalNative
		}
	}
	return roles
}

func unitRequestsLTOConsumer(u unit) bool {
	var spec actionSpec
	if err := json.Unmarshal([]byte(u.Command), &spec); err != nil || len(spec.Argv) < 2 {
		return false
	}
	if spec.Kind != "" && spec.Kind != "rustc" {
		return false
	}
	args := spec.Argv[1:]
	crateTypes := map[string]bool{}
	hasLinkerPluginLTO := false
	isTest := false
	for i := 0; i < len(args); i++ {
		arg := args[i]
		if arg == "--test" {
			isTest = true
			continue
		}
		if arg == "--crate-type" && i+1 < len(args) {
			addCommaValues(crateTypes, args[i+1])
			i++
			continue
		}
		if val, ok := strings.CutPrefix(arg, "--crate-type="); ok {
			addCommaValues(crateTypes, val)
			continue
		}
		if cg, consumed, ok := parseCodegenFlag(args, i); ok {
			i += consumed
			if isNonOffLTOOpt(cg) {
				return true
			}
			if isNonOffLinkerPluginLTO(cg) {
				hasLinkerPluginLTO = true
			}
		}
	}
	if hasLinkerPluginLTO {
		if isTest || len(crateTypes) == 0 {
			return true
		}
		for ct := range crateTypes {
			if ct != "lib" && ct != "rlib" {
				return true
			}
		}
	}
	return false
}

func classifySingleUnit(u unit, hostTriple string) bucketRole {
	if hostTriple == "" || u.Clippy || u.Kind != "lib" {
		return roleNone
	}
	if strings.HasPrefix(u.Name, "build_script_") {
		return roleNone
	}
	if u.OptLevel != "2" && u.OptLevel != "3" {
		return roleNone
	}
	var spec actionSpec
	if err := json.Unmarshal([]byte(u.Command), &spec); err != nil || len(spec.Argv) == 0 {
		return roleNone
	}
	if spec.Kind != "" && spec.Kind != "rustc" {
		return roleNone
	}

	args := spec.Argv[1:]
	crateTypes := map[string]bool{}
	hasEmitFlag := false
	emitsLink := false
	optLevel := u.OptLevel
	explicitTarget := ""

	for i := 0; i < len(args); i++ {
		arg := args[i]
		if arg == "--test" {
			return roleNone
		}
		if arg == "--target" && i+1 < len(args) {
			explicitTarget = args[i+1]
			i++
			continue
		}
		if val, ok := strings.CutPrefix(arg, "--target="); ok {
			explicitTarget = val
			continue
		}
		if arg == "--crate-type" && i+1 < len(args) {
			addCommaValues(crateTypes, args[i+1])
			i++
			continue
		}
		if val, ok := strings.CutPrefix(arg, "--crate-type="); ok {
			addCommaValues(crateTypes, val)
			continue
		}
		if arg == "--emit" && i+1 < len(args) {
			hasEmitFlag = true
			if commaContains(args[i+1], "link") {
				emitsLink = true
			}
			i++
			continue
		}
		if val, ok := strings.CutPrefix(arg, "--emit="); ok {
			hasEmitFlag = true
			if commaContains(val, "link") {
				emitsLink = true
			}
			continue
		}
		if arg == "-Z" && i+1 < len(args) {
			if isDisallowedZFlag(args[i+1]) {
				return roleNone
			}
			i++
			continue
		}
		if val, ok := strings.CutPrefix(arg, "-Z"); ok && val != "" {
			if isDisallowedZFlag(val) {
				return roleNone
			}
			continue
		}
		if cg, consumed, ok := parseCodegenFlag(args, i); ok {
			i += consumed
			if isDisallowedCodegenOpt(cg) {
				return roleNone
			}
			if val, ok := strings.CutPrefix(cg, "opt-level="); ok {
				optLevel = val
			}
		}
	}

	if optLevel != "2" && optLevel != "3" {
		return roleNone
	}
	if hasEmitFlag && !emitsLink {
		return roleNone
	}
	if explicitTarget != "" && explicitTarget != hostTriple {
		return roleNone
	}
	if len(crateTypes) > 1 {
		return roleNone
	}

	if u.External {
		for ct := range crateTypes {
			if ct == "lib" || ct == "rlib" {
				return roleExternalNative
			}
		}
		return roleNone
	}

	for ct := range crateTypes {
		switch ct {
		case "proc-macro", "staticlib", "cdylib", "dylib":
			return roleNone
		case "bin":
			if len(u.Finals) == 0 {
				return roleNone
			}
			return roleWorkspaceBin
		case "lib", "rlib":
			return roleWorkspaceLib
		default:
			return roleNone
		}
	}
	if len(u.Finals) == 0 {
		return roleNone
	}
	return roleWorkspaceBin
}

func addCommaValues(dst map[string]bool, raw string) {
	for _, part := range strings.Split(raw, ",") {
		if part != "" {
			dst[part] = true
		}
	}
}

func commaContains(raw, want string) bool {
	for _, part := range strings.Split(raw, ",") {
		if part == want || strings.HasPrefix(part, want+"=") {
			return true
		}
	}
	return false
}

func parseCodegenFlag(args []string, i int) (opt string, extraConsumed int, ok bool) {
	arg := args[i]
	if (arg == "-C" || arg == "--codegen") && i+1 < len(args) {
		return args[i+1], 1, true
	}
	if rest, cut := strings.CutPrefix(arg, "-C"); cut && rest != "" {
		return rest, 0, true
	}
	if rest, cut := strings.CutPrefix(arg, "--codegen="); cut {
		return rest, 0, true
	}
	return "", 0, false
}

func isFatLTOOpt(cg string) bool {
	if cg == "lto" {
		return true
	}
	if val, ok := strings.CutPrefix(cg, "lto="); ok {
		switch val {
		case "fat", "yes", "true", "y":
			return true
		}
	}
	return false
}

func isNonOffLTOOpt(cg string) bool {
	if cg == "lto" {
		return true
	}
	if val, ok := strings.CutPrefix(cg, "lto="); ok {
		switch val {
		case "off", "no", "n", "false":
			return false
		default:
			return true
		}
	}
	return false
}

func isNonOffLinkerPluginLTO(cg string) bool {
	if cg == "linker-plugin-lto" {
		return true
	}
	if val, ok := strings.CutPrefix(cg, "linker-plugin-lto="); ok {
		switch val {
		case "off", "no", "n", "false":
			return false
		default:
			return true
		}
	}
	return false
}

func isDisallowedZFlag(val string) bool {
	return strings.HasPrefix(val, "sanitizer") ||
		strings.HasPrefix(val, "cfi") ||
		strings.HasPrefix(val, "kcfi") ||
		strings.HasPrefix(val, "instrument-") ||
		strings.HasPrefix(val, "profile-")
}

func hasDisallowedLinkerArg(val string) bool {
	for _, tok := range strings.FieldsFunc(val, func(r rune) bool {
		return r == ' ' || r == '\t' || r == '\n' || r == ','
	}) {
		if ld, ok := strings.CutPrefix(tok, "-fuse-ld="); ok && ld != "lld" {
			return true
		}
	}
	return false
}

func isDisallowedCodegenOpt(cg string) bool {
	if isFatLTOOpt(cg) {
		return true
	}
	for _, prefix := range []string{
		"sanitizer",
		"profile-generate",
		"profile-use",
		"instrument-coverage",
		"control-flow-guard",
		"passes=",
		"no-prepopulate-passes",
		"linker=",
		"linker-flavor=",
		"save-temps",
		"relocation-model=",
		"code-model=",
		"force-frame-pointers=",
		"target-feature=",
		"split-debuginfo",
		"llvm-args=",
		"no-vectorize-loops",
		"no-vectorize-slp",
	} {
		if cg == prefix || strings.HasPrefix(cg, prefix) {
			return true
		}
	}
	if val, ok := strings.CutPrefix(cg, "link-arg="); ok && hasDisallowedLinkerArg(val) {
		return true
	}
	if val, ok := strings.CutPrefix(cg, "link-args="); ok && hasDisallowedLinkerArg(val) {
		return true
	}
	return false
}

func rewriteBucketCommand(rawCmd string, role bucketRole) (string, error) {
	if role == roleNone {
		return rawCmd, nil
	}
	var spec actionSpec
	if err := json.Unmarshal([]byte(rawCmd), &spec); err != nil {
		return "", fmt.Errorf("parse unit command: %w", err)
	}
	if len(spec.Argv) == 0 {
		return rawCmd, nil
	}

	next := make([]string, 0, len(spec.Argv)+12)
	next = append(next, spec.Argv[0])
	args := spec.Argv[1:]
	for i := 0; i < len(args); i++ {
		if cg, consumed, ok := parseCodegenFlag(args, i); ok {
			if shouldStripCodegenOpt(cg, role) {
				i += consumed
				continue
			}
		}
		next = append(next, args[i])
	}

	if role == roleExternalNative {
		next = append(next, "-C", "embed-bitcode=no")
	} else {
		next = append(next,
			"-C", "no-prepopulate-passes",
			"-C", "passes="+bucketPreLinkPasses,
			"-C", "linker-plugin-lto",
			"-C", "incremental="+bucketStatelessIncrDir,
			"-C", "codegen-units="+bucketCodegenUnits,
		)
		if role == roleWorkspaceBin {
			next = append(next,
				"-C", "linker-flavor=gcc",
				"-C", "linker="+bucketCaptureCCPath,
			)
		}
	}
	spec.Argv = next
	encoded, err := json.Marshal(spec)
	if err != nil {
		return "", fmt.Errorf("marshal rewritten command: %w", err)
	}
	return string(encoded), nil
}

func shouldStripCodegenOpt(cg string, role bucketRole) bool {
	if cg == "lto" || cg == "linker-plugin-lto" || cg == "embed-bitcode" {
		return true
	}
	if role == roleExternalNative {
		for _, prefix := range []string{"embed-bitcode=", "lto=", "linker-plugin-lto="} {
			if strings.HasPrefix(cg, prefix) {
				return true
			}
		}
		return false
	}
	for _, prefix := range []string{"embed-bitcode=", "lto=", "codegen-units=", "linker-plugin-lto=", "incremental="} {
		if strings.HasPrefix(cg, prefix) {
			return true
		}
	}
	if role == roleWorkspaceBin && (strings.HasPrefix(cg, "linker=") || strings.HasPrefix(cg, "linker-flavor=")) {
		return true
	}
	return false
}

// shouldRunBuckets requires a clean frontend compile status and short-circuits
// workspace libraries that were already optimized inline (<= 48 CGUs).
func shouldRunBuckets(role bucketRole, outside bool, statusContents string) bool {
	if (role != roleWorkspaceBin && role != roleWorkspaceLib) || outside {
		return false
	}
	trimmed := strings.TrimSpace(statusContents)
	if !strings.HasPrefix(trimmed, "warnings=") {
		return false
	}
	return !strings.Contains(trimmed, "\nbuckets=inline")
}

// probeReleaseBucketToolchain runs a single cached probe on the clean toolchain
// verifying bundled rust-lld -r, ar rcsD, cc -B... -fuse-ld=lld capture linking,
// and thinlto-pre-link<O1>. Fails open (returns nil, nil) if unsupported.
func probeReleaseBucketToolchain(ctx context.Context, toolchain *dagger.Container) (*bucketToolchain, error) {
	if toolchain == nil {
		return nil, nil
	}
	probeScript := strings.Join([]string{
		"set -eu",
		`host=$(rustc -vV | awk '/^host:/ {print $2}')`,
		`sysroot=$(rustc --print sysroot)`,
		`lld="${sysroot}/lib/rustlib/${host}/bin/rust-lld"`,
		`test -n "$host" && test -x "$lld" && command -v ar >/dev/null 2>&1 && command -v cc >/dev/null 2>&1`,
		`mkdir -p /tmp/rb-probe/inc /tmp/rb-probe/bc /tmp/rb-probe/ld`,
		`printf 'pub fn probe(x: u32) -> u32 { x.wrapping_add(1) }\n' > /tmp/rb-probe/lib.rs`,
		`rustc --edition=2021 --crate-type rlib -C opt-level=3 -C no-prepopulate-passes -C 'passes=` + bucketPreLinkPasses + `' -C linker-plugin-lto -C incremental=/tmp/rb-probe/inc -C codegen-units=` + bucketCodegenUnits + ` --out-dir /tmp/rb-probe /tmp/rb-probe/lib.rs`,
		`(cd /tmp/rb-probe/bc && ar x /tmp/rb-probe/liblib.rlib)`,
		`"$lld" -flavor gnu -r --lto-O3 --lto-CGO3 --thinlto-jobs=2 -mllvm -function-sections -mllvm -data-sections /tmp/rb-probe/bc/*.rcgu.o -o /tmp/rb-probe/b.o`,
		`ar rcsD /tmp/rb-probe/repacked.rlib /tmp/rb-probe/bc/lib.rmeta /tmp/rb-probe/b.o`,
		`printf '#!/bin/sh\nexec cc -B/tmp/rb-probe/ld -fuse-ld=lld "$@"\n' > /tmp/rb-probe/cap-cc`,
		`printf '#!/bin/sh\nout=""\nwhile [ "$#" -gt 0 ]; do if [ "$1" = "-o" ]; then out="$2"; shift 2; continue; fi; shift; done\n: > "$out"\n' > /tmp/rb-probe/ld/ld.lld`,
		`chmod +x /tmp/rb-probe/cap-cc /tmp/rb-probe/ld/ld.lld`,
		`printf 'fn main() {}\n' > /tmp/rb-probe/main.rs`,
		`rustc --edition=2021 --crate-type bin -C opt-level=3 -C linker-flavor=gcc -C linker=/tmp/rb-probe/cap-cc --out-dir /tmp/rb-probe /tmp/rb-probe/main.rs`,
		`test -f /tmp/rb-probe/main`,
		`printf '%s\n' "$host" > /tmp/rb-probe/host.txt`,
		`rm -rf /tmp/rb-probe/inc /tmp/rb-probe/bc /tmp/rb-probe/ld /tmp/rb-probe/lib.rs /tmp/rb-probe/main.rs /tmp/rb-probe/main /tmp/rb-probe/cap-cc /tmp/rb-probe/liblib.rlib /tmp/rb-probe/b.o /tmp/rb-probe/repacked.rlib`,
	}, "\n")

	probeOpts := dagger.ContainerWithExecOpts{
		DisableDaggerInDagger: true,
		NoInit:                true,
		Expect:                core.ReturnTypeAny,
	}
	probed := toolchain.WithExec([]string{"sh", "-c", probeScript}, probeOpts)
	exitCode, err := probed.ExitCode(ctx)
	if err != nil || exitCode != 0 {
		return nil, nil
	}
	hostRaw, err := probed.File("/tmp/rb-probe/host.txt").Contents(ctx)
	if err != nil {
		return nil, nil
	}
	host := strings.TrimSpace(hostRaw)
	if host == "" {
		return nil, nil
	}
	return &bucketToolchain{base: toolchain, hostTriple: host}, nil
}

// buildBuckets content-keys each bucket archive under a constant filename so
// the engine caches identical buckets across commits, then returns lazy bucket
// object handles mounted directly into pack or link steps without extra syncs.
func (w *walk) buildBuckets(
	ctx context.Context,
	id string,
	stage1Dir *dagger.Directory,
	manifest *bucketManifest,
) ([]bucketObject, error) {
	objs := make([]bucketObject, len(manifest.Buckets))
	errs := make([]error, len(manifest.Buckets))
	var wg sync.WaitGroup
	for idx, b := range manifest.Buckets {
		wg.Add(1)
		go func(i int, bucketID string) {
			defer wg.Done()
			bucketTar, err := dag.Directory().
				WithFile("bucket.tar", stage1Dir.File("buckets/"+bucketID+".tar")).
				File("bucket.tar").
				Sync(ctx, byDigest)
			if err != nil {
				errs[i] = fmt.Errorf("%s bucket-compile %s input: %w", id, bucketID, err)
				return
			}
			bCtr := w.bucketTC.base.
				WithMountedFile("/in/bucket.tar", bucketTar, roFile).
				WithExec([]string{"/w/unit", "bucket-compile", "/in/bucket.tar", "/out/bucket.o"}, pkgExec)
			objs[i] = bucketObject{id: bucketID, file: bCtr.File("/out/bucket.o")}
		}(idx, b.ID)
	}
	wg.Wait()
	return objs, errors.Join(errs...)
}

func (w *walk) finishWorkspaceLib(
	ctx context.Context,
	u unit,
	id string,
	stage1Dir *dagger.Directory,
	height int64,
	slots *gate,
) (*dagger.Directory, error) {
	manifestRaw, err := stage1Dir.File("bucket-manifest.json").Contents(ctx)
	if err != nil {
		return nil, fmt.Errorf("%s bucket-manifest: %w", id, err)
	}
	var manifest bucketManifest
	if err := json.Unmarshal([]byte(manifestRaw), &manifest); err != nil {
		return nil, fmt.Errorf("%s bucket-manifest parse: %w", id, err)
	}
	if manifest.Inline || len(manifest.Buckets) == 0 {
		return nil, nil
	}

	objs, err := w.buildBuckets(ctx, id, stage1Dir, &manifest)
	if err != nil {
		return nil, err
	}

	packCtr := w.bucketTC.base.WithMountedFile("/in/meta.tar", stage1Dir.File("bucket-meta.tar"), roFile)
	if len(objs) > 0 {
		for _, obj := range objs {
			packCtr = packCtr.WithMountedFile("/objs/"+obj.id+".o", obj.file, roFile)
		}
	} else {
		packCtr = packCtr.WithMountedDirectory("/objs", dag.Directory(), roDir)
	}

	slots.acquire(height + 400)
	lease := slots.startLease()
	packed := packCtr.WithExec([]string{
		"/w/unit", "bucket-pack", "/in/meta.tar", "/objs", manifest.RlibName, u.Out,
	}, pkgExec)
	outDir := packed.Directory(u.Out)
	_, err = outDir.Entries(ctx)
	lease.end()
	if err != nil {
		return nil, fmt.Errorf("%s bucket-pack: %w", id, execFailure(err))
	}
	return outDir, nil
}

func (w *walk) finishWorkspaceBin(
	ctx context.Context,
	baseCtr *dagger.Container,
	u unit,
	id string,
	stage1Dir *dagger.Directory,
	view *dagger.File,
	height int64,
	slots *gate,
	resultOf func(string) (*result, bool),
) (*dagger.Directory, error) {
	manifestRaw, err := stage1Dir.File("bucket-manifest.json").Contents(ctx)
	if err != nil {
		return nil, fmt.Errorf("%s bucket-manifest: %w", id, err)
	}
	var manifest bucketManifest
	if err := json.Unmarshal([]byte(manifestRaw), &manifest); err != nil {
		return nil, fmt.Errorf("%s bucket-manifest parse: %w", id, err)
	}

	objs, err := w.buildBuckets(ctx, id, stage1Dir, &manifest)
	if err != nil {
		return nil, err
	}

	// Build the final link container from the unit's scoped base + sources so
	// system packages (packageApt/packageTools), workspace linker scripts, and
	// prebuilt native libraries are available at link time.
	linkCtr, err := mountPlanInputs(baseCtr, u.Sources, u.Prebuilt, w.unpacked, view)
	if err != nil {
		return nil, fmt.Errorf("%s bucket-link inputs: %w", id, err)
	}
	linkCtr, _, err = mountDeps(ctx, linkCtr, u, "/bucket-link", id, resultOf)
	if err != nil {
		return nil, err
	}
	readsArg := "-"
	if len(reads(u)) > 0 {
		readsArg = "/bucket-link.reads"
	}
	linkCtr = linkCtr.
		WithMountedFile("/in/final-link.json", stage1Dir.File("bucket-link.json"), roFile).
		WithMountedFile("/in/native.tar", stage1Dir.File("bucket-native.tar"), roFile)
	if len(objs) > 0 {
		for _, obj := range objs {
			linkCtr = linkCtr.WithMountedFile("/objs/"+obj.id+".o", obj.file, roFile)
		}
	} else {
		linkCtr = linkCtr.WithMountedDirectory("/objs", dag.Directory(), roDir)
	}

	slots.acquire(height + 400)
	lease := slots.startLease()
	linked := linkCtr.WithExec([]string{
		"/w/unit", "bucket-link", "/in/final-link.json", "/in/native.tar", "/objs", readsArg, u.Out,
	}, pkgExec)
	finalDir := linked.Directory(u.Out)
	_, err = finalDir.Entries(ctx)
	lease.end()
	if err != nil {
		return nil, fmt.Errorf("%s bucket-link: %w", id, execFailure(err))
	}
	return finalDir, nil
}
