package main

import (
	"encoding/json"
	"slices"
	"testing"
)

func makeUnitSpec(t *testing.T, argv ...string) string {
	t.Helper()
	raw, err := json.Marshal(actionSpec{
		Kind: "rustc",
		Cwd:  "/src",
		Argv: argv,
	})
	if err != nil {
		t.Fatal(err)
	}
	return string(raw)
}

func TestClassifyReleaseBucketsThinLTOAndPlainRelease(t *testing.T) {
	const host = "x86_64-unknown-linux-gnu"
	units := []unit{
		{
			Name:     "memchr",
			Kind:     "lib",
			Out:      "/t/release/build/memchr/1/out",
			OptLevel: "3",
			External: true,
			Command: makeUnitSpec(t, "rustc", "--crate-name", "memchr", "--crate-type", "lib",
				"--emit=dep-info,metadata,link", "-C", "opt-level=3", "-C", "linker-plugin-lto"),
		},
		{
			Name:     "grep_printer",
			Kind:     "lib",
			Out:      "/t/release/build/grep-printer/2/out",
			OptLevel: "3",
			External: false,
			Command: makeUnitSpec(t, "rustc", "--crate-name", "grep_printer", "--crate-type", "lib",
				"--emit=dep-info,metadata,link", "-C", "opt-level=3", "-C", "linker-plugin-lto"),
		},
		{
			Name:     "rg",
			Kind:     "lib",
			Out:      "/t/release/build/ripgrep/3/out",
			OptLevel: "3",
			External: false,
			Finals:   []finalFile{{Path: "release/rg", Name: "rg"}},
			Command: makeUnitSpec(t, "rustc", "--crate-name", "rg", "--crate-type", "bin",
				"--emit=dep-info,link", "-C", "opt-level=3", "-C", "lto=thin", "-C", "codegen-units=1"),
		},
	}

	plan := classifyReleaseBuckets(units, host)
	if plan.roleOf(units[0].Out) != roleExternalNative {
		t.Fatalf("memchr role = %v, want roleExternalNative", plan.roleOf(units[0].Out))
	}
	if plan.roleOf(units[1].Out) != roleWorkspaceLib {
		t.Fatalf("grep_printer role = %v, want roleWorkspaceLib", plan.roleOf(units[1].Out))
	}
	if plan.roleOf(units[2].Out) != roleWorkspaceBin {
		t.Fatalf("rg role = %v, want roleWorkspaceBin", plan.roleOf(units[2].Out))
	}
	if !plan.hasWorkspaceWork() {
		t.Fatal("expected workspace work")
	}

	// Plain --release (no lto flag) must also classify cleanly.
	units[2].Command = makeUnitSpec(t, "rustc", "--crate-name", "rg", "--crate-type", "bin",
		"--emit=dep-info,link", "-C", "opt-level=3")
	plainPlan := classifyReleaseBuckets(units, host)
	if plainPlan.roleOf(units[2].Out) != roleWorkspaceBin || plainPlan.roleOf(units[1].Out) != roleWorkspaceLib {
		t.Fatalf("plain release plan roles = %+v", plainPlan.roles)
	}
}

func TestClassifyReleaseBucketsWholePlanLTOSafety(t *testing.T) {
	const host = "x86_64-unknown-linux-gnu"
	baseExt := unit{
		Name:     "regex",
		Kind:     "lib",
		Out:      "/t/release/build/regex/1/out",
		OptLevel: "3",
		External: true,
		Command: makeUnitSpec(t, "rustc", "--crate-type", "lib",
			"-C", "opt-level=3", "-C", "linker-plugin-lto"),
	}
	baseLib := unit{
		Name:     "mylib",
		Kind:     "lib",
		Out:      "/t/release/build/mylib/2/out",
		OptLevel: "3",
		Command: makeUnitSpec(t, "rustc", "--crate-type", "lib",
			"-C", "opt-level=3", "-C", "linker-plugin-lto"),
	}
	baseBin := unit{
		Name:     "app",
		Kind:     "lib",
		Out:      "/t/release/build/app/3/out",
		OptLevel: "3",
		Finals:   []finalFile{{Path: "release/app", Name: "app"}},
		Command: makeUnitSpec(t, "rustc", "--crate-type", "bin",
			"-C", "opt-level=3", "-C", "lto=thin"),
	}

	cases := []struct {
		name  string
		extra unit
	}{
		{
			name: "fat lto",
			extra: unit{
				Name: "fd", Kind: "lib", Out: "/t/4", OptLevel: "3",
				Finals:  []finalFile{{Path: "release/fd", Name: "fd"}},
				Command: makeUnitSpec(t, "rustc", "--crate-type", "bin", "-C", "opt-level=3", "-C", "lto=fat"),
			},
		},
		{
			name: "two-arg --codegen lto",
			extra: unit{
				Name: "fd", Kind: "lib", Out: "/t/4", OptLevel: "3",
				Finals:  []finalFile{{Path: "release/fd", Name: "fd"}},
				Command: makeUnitSpec(t, "rustc", "--crate-type", "bin", "-C", "opt-level=3", "--codegen", "lto"),
			},
		},
		{
			name: "thin lto cdylib consumer",
			extra: unit{
				Name: "ffi", Kind: "lib", Out: "/t/4", OptLevel: "3",
				Finals:  []finalFile{{Path: "release/libffi.so", Name: "libffi.so"}},
				Command: makeUnitSpec(t, "rustc", "--crate-type", "cdylib", "-C", "opt-level=3", "-C", "lto=thin"),
			},
		},
		{
			name: "thin lto test consumer",
			extra: unit{
				Name: "mytest", Kind: "test", Out: "/t/4", OptLevel: "3",
				Command: makeUnitSpec(t, "rustc", "--test", "-C", "opt-level=3", "-C", "lto=thin"),
			},
		},
		{
			name: "thin lto cross-compile consumer",
			extra: unit{
				Name: "crossbin", Kind: "lib", Out: "/t/4", OptLevel: "3",
				Finals: []finalFile{{Path: "release/crossbin", Name: "crossbin"}},
				Command: makeUnitSpec(t, "rustc", "--target", "aarch64-unknown-linux-gnu",
					"--crate-type", "bin", "-C", "opt-level=3", "-C", "lto=thin"),
			},
		},
		{
			name: "thin lto helper bin without finals",
			extra: unit{
				Name: "helper", Kind: "lib", Out: "/t/4", OptLevel: "3",
				Command: makeUnitSpec(t, "rustc", "--crate-type", "bin", "-C", "opt-level=3", "-C", "lto=thin"),
			},
		},
		{
			name: "thin lto split-debuginfo=packed bin",
			extra: unit{
				Name: "dbgbin", Kind: "lib", Out: "/t/4", OptLevel: "3",
				Finals: []finalFile{{Path: "release/dbgbin", Name: "dbgbin"}},
				Command: makeUnitSpec(t, "rustc", "--crate-type", "bin",
					"-C", "opt-level=3", "-C", "lto=thin", "-C", "split-debuginfo=packed"),
			},
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			plan := classifyReleaseBuckets([]unit{baseExt, baseLib, baseBin, tc.extra}, host)
			if len(plan.roles) != 0 || plan.hasWorkspaceWork() {
				t.Fatalf("expected whole-plan fallback, got roles=%+v", plan.roles)
			}
		})
	}
}

func TestClassifyDetachedExternalRequiresHostTripleAndRejectsCrossCompile(t *testing.T) {
	ext := unit{
		Name:     "memchr",
		Kind:     "lib",
		Out:      "/t/1",
		OptLevel: "3",
		External: true,
		Command: makeUnitSpec(t, "rustc", "--target", "aarch64-unknown-linux-gnu",
			"--crate-type", "lib", "-C", "opt-level=3", "-C", "linker-plugin-lto"),
	}
	if roles := classifyDetachedExternal([]unit{ext}, ""); len(roles) != 0 {
		t.Fatalf("empty hostTriple should return no roles, got %+v", roles)
	}
	if roles := classifyDetachedExternal([]unit{ext}, "x86_64-unknown-linux-gnu"); len(roles) != 0 {
		t.Fatalf("cross-compile external dep must not strip bitcode, got %+v", roles)
	}
	if roles := classifyDetachedExternal([]unit{ext}, "aarch64-unknown-linux-gnu"); roles[ext.Out] != roleExternalNative {
		t.Fatalf("matching host triple should classify external dep, got %+v", roles)
	}
}

func TestClassifyReleaseBucketsRejectsDisallowedUnits(t *testing.T) {
	const host = "x86_64-unknown-linux-gnu"
	base := unit{
		Name: "app", Kind: "lib", Out: "/t/out", OptLevel: "3",
		Finals: []finalFile{{Path: "release/app", Name: "app"}},
	}
	cases := []struct {
		name string
		mod  func(u *unit)
		argv []string
	}{
		{"clippy", func(u *unit) { u.Clippy = true }, []string{"rustc", "--crate-type", "bin", "-C", "opt-level=3"}},
		{"test kind", func(u *unit) { u.Kind = "test" }, []string{"rustc", "--crate-type", "bin", "-C", "opt-level=3"}},
		{"build script", func(u *unit) { u.Name = "build_script_build" }, []string{"rustc", "--crate-type", "bin", "-C", "opt-level=3"}},
		{"opt-level=0", func(u *unit) { u.OptLevel = "0" }, []string{"rustc", "--crate-type", "bin", "-C", "opt-level=0"}},
		{"opt-level=s", nil, []string{"rustc", "--crate-type", "bin", "-C", "opt-level=s"}},
		{"opt-level=z", nil, []string{"rustc", "--crate-type", "bin", "-C", "opt-level=z"}},
		{"--test flag", nil, []string{"rustc", "--test", "-C", "opt-level=3"}},
		{"proc-macro", nil, []string{"rustc", "--crate-type", "proc-macro", "-C", "opt-level=3"}},
		{"cdylib", nil, []string{"rustc", "--crate-type", "cdylib", "-C", "opt-level=3"}},
		{"lto=fat", nil, []string{"rustc", "--crate-type", "bin", "-C", "opt-level=3", "-C", "lto=fat"}},
		{"bare -C lto", nil, []string{"rustc", "--crate-type", "bin", "-C", "opt-level=3", "-C", "lto"}},
		{"sanitizer", nil, []string{"rustc", "--crate-type", "bin", "-C", "opt-level=3", "-Z", "sanitizer=address"}},
		{"pgo", nil, []string{"rustc", "--crate-type", "bin", "-C", "opt-level=3", "-C", "profile-generate=/tmp/p"}},
		{"coverage", nil, []string{"rustc", "--crate-type", "bin", "-C", "opt-level=3", "-C", "instrument-coverage"}},
		{"relocation-model", nil, []string{"rustc", "--crate-type", "bin", "-C", "opt-level=3", "-C", "relocation-model=static"}},
		{"code-model", nil, []string{"rustc", "--crate-type", "bin", "-C", "opt-level=3", "-C", "code-model=large"}},
		{"force-frame-pointers", nil, []string{"rustc", "--crate-type", "bin", "-C", "opt-level=3", "-C", "force-frame-pointers=yes"}},
		{"target-feature", nil, []string{"rustc", "--crate-type", "bin", "-C", "opt-level=3", "-C", "target-feature=+crt-static"}},
		{"split-debuginfo=packed", nil, []string{"rustc", "--crate-type", "bin", "-C", "opt-level=3", "-C", "split-debuginfo=packed"}},
		{"split-debuginfo=unpacked", nil, []string{"rustc", "--crate-type", "bin", "-C", "opt-level=3", "-C", "split-debuginfo=unpacked"}},
		{"llvm-args", nil, []string{"rustc", "--crate-type", "bin", "-C", "opt-level=3", "-C", "llvm-args=-inline-threshold=1000"}},
		{"no-vectorize-loops", nil, []string{"rustc", "--crate-type", "bin", "-C", "opt-level=3", "-C", "no-vectorize-loops"}},
		{"no-vectorize-slp", nil, []string{"rustc", "--crate-type", "bin", "-C", "opt-level=3", "-C", "no-vectorize-slp"}},
		{"mold linker", nil, []string{"rustc", "--crate-type", "bin", "-C", "opt-level=3", "-C", "link-arg=-fuse-ld=mold"}},
		{"gnu ld linker", nil, []string{"rustc", "--crate-type", "bin", "-C", "opt-level=3", "-C", "link-arg=-fuse-ld=ld"}},
		{"custom path bfd linker", nil, []string{"rustc", "--crate-type", "bin", "-C", "opt-level=3", "-C", "link-arg=-fuse-ld=/usr/bin/ld.bfd"}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			u := base
			if tc.mod != nil {
				tc.mod(&u)
			}
			u.Command = makeUnitSpec(t, tc.argv...)
			if got := classifySingleUnit(u, host); got != roleNone {
				t.Fatalf("got role %v, want roleNone", got)
			}
		})
	}

	// Explicit -fuse-ld=lld remains allowed.
	u := base
	u.Command = makeUnitSpec(t, "rustc", "--crate-type", "bin", "-C", "opt-level=3", "-C", "link-arg=-fuse-ld=lld")
	if got := classifySingleUnit(u, host); got != roleWorkspaceBin {
		t.Fatalf("explicit -fuse-ld=lld got role %v, want roleWorkspaceBin", got)
	}
}

func TestRewriteBucketCommands(t *testing.T) {
	extRaw := makeUnitSpec(t, "rustc", "--crate-type", "lib", "-C", "opt-level=3", "-C", "linker-plugin-lto")
	extOut, err := rewriteBucketCommand(extRaw, roleExternalNative)
	if err != nil {
		t.Fatal(err)
	}
	var extSpec actionSpec
	if err := json.Unmarshal([]byte(extOut), &extSpec); err != nil {
		t.Fatal(err)
	}
	wantExt := []string{"rustc", "--crate-type", "lib", "-C", "opt-level=3", "-C", "embed-bitcode=no"}
	if !slices.Equal(extSpec.Argv, wantExt) {
		t.Fatalf("ext argv = %#v, want %#v", extSpec.Argv, wantExt)
	}

	binRaw := makeUnitSpec(t, "rustc", "--crate-type", "bin", "-C", "opt-level=3",
		"-C", "lto=thin", "-C", "codegen-units=1", "-C", "embed-bitcode=no")
	binOut, err := rewriteBucketCommand(binRaw, roleWorkspaceBin)
	if err != nil {
		t.Fatal(err)
	}
	var binSpec actionSpec
	if err := json.Unmarshal([]byte(binOut), &binSpec); err != nil {
		t.Fatal(err)
	}
	wantBin := []string{
		"rustc", "--crate-type", "bin", "-C", "opt-level=3",
		"-C", "no-prepopulate-passes",
		"-C", "passes=thinlto-pre-link<O1>",
		"-C", "linker-plugin-lto",
		"-C", "incremental=/tmp/rb-inc",
		"-C", "codegen-units=256",
		"-C", "linker-flavor=gcc",
		"-C", "linker=" + bucketCaptureCCPath,
	}
	if !slices.Equal(binSpec.Argv, wantBin) {
		t.Fatalf("bin argv = %#v, want %#v", binSpec.Argv, wantBin)
	}
}

func TestHasWorkspaceReleaseCandidate(t *testing.T) {
	devOnly := []unit{
		{Name: "memchr", Kind: "lib", OptLevel: "3", External: true},
		{Name: "build_script_build", Kind: "lib", OptLevel: "3"},
		{Name: "app", Kind: "lib", OptLevel: "0"},
		{Name: "lint", Kind: "lib", OptLevel: "3", Clippy: true},
	}
	if hasWorkspaceReleaseCandidate(devOnly) {
		t.Fatal("expected dev/external-only plan to short-circuit before probing")
	}
	withRelease := append(devOnly, unit{Name: "app", Kind: "lib", OptLevel: "3"})
	if !hasWorkspaceReleaseCandidate(withRelease) {
		t.Fatal("expected workspace opt-level=3 unit to require probing")
	}
}

func TestShouldRunBucketsGuard(t *testing.T) {
	if !shouldRunBuckets(roleWorkspaceBin, false, "warnings=0\n") || !shouldRunBuckets(roleWorkspaceLib, false, "warnings=2\n") {
		t.Fatal("expected clean frontend workspace bin/lib to proceed")
	}
	if shouldRunBuckets(roleWorkspaceLib, false, "warnings=0\nbuckets=inline\n") || shouldRunBuckets(roleWorkspaceLib, false, "warnings=3\nbuckets=inline\n") {
		t.Fatal("expected buckets=inline status to short-circuit Stage 2/3")
	}
	if shouldRunBuckets(roleWorkspaceBin, true, "warnings=0\n") || shouldRunBuckets(roleWorkspaceBin, false, "") || shouldRunBuckets(roleWorkspaceBin, false, "a\tb\n") || shouldRunBuckets(roleExternalNative, false, "warnings=0\n") {
		t.Fatal("guard failed to reject outside/empty/non-workspace status")
	}
}
