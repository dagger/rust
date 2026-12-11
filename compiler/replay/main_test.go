package main

import (
	"errors"
	"path"
	"slices"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"dagger/replay/internal/dagger"
)

func TestUnitIncrementalKeySkipsNonIncrementalUnits(t *testing.T) {
	cases := []struct {
		label string
		u     unit
	}{
		{"external crate", unit{Name: "serde", Kind: "lib", External: true, CommandHash: "aaa", OptLevel: "0"}},
		{"doctest", unit{Name: "app", Kind: "doctest", CommandHash: "aaa", OptLevel: "0"}},
		{"build script", unit{Name: "build_script_build", Kind: "lib", CommandHash: "aaa", OptLevel: "0"}},
		{"missing hash", unit{Name: "app", Kind: "lib", OptLevel: "0"}},
		{"lto enabled", unit{Name: "app", Kind: "lib", CommandHash: "aaa", OptLevel: "2", LTO: true}},
		{"opt-level=3", unit{Name: "app", Kind: "lib", CommandHash: "aaa", OptLevel: "3"}},
		{"opt-level=s", unit{Name: "app", Kind: "lib", CommandHash: "aaa", OptLevel: "s"}},
		{"opt-level=z", unit{Name: "app", Kind: "lib", CommandHash: "aaa", OptLevel: "z"}},
	}
	for _, tc := range cases {
		if got := unitIncrementalKey(tc.u, "rust:1.100.1"); got != "" {
			t.Errorf("%s: expected empty key, got %q", tc.label, got)
		}
	}
}

func TestUnitIncrementalKeyScopingAndOptimizedFlag(t *testing.T) {
	dev := unit{Name: "app", Kind: "lib", CommandHash: "hash-dev", OptLevel: "0"}
	opt2 := unit{Name: "app", Kind: "lib", CommandHash: "hash-opt2", OptLevel: "2"}
	testBin := unit{Name: "app", Kind: "test", CommandHash: "hash-test", OptLevel: "0"}

	k1 := unitIncrementalKey(dev, "rust:1.100.1")
	if k1 == "" || !strings.HasPrefix(k1, "rust-inc:app:") {
		t.Fatalf("unexpected dev key: %q", k1)
	}
	if kOpt2 := unitIncrementalKey(opt2, "rust:1.100.1"); kOpt2 == "" || kOpt2 == k1 {
		t.Fatalf("expected distinct key for opt-level=2: got %q (dev=%q)", kOpt2, k1)
	}
	if kTest := unitIncrementalKey(testBin, "rust:1.100.1"); kTest == "" || kTest == k1 {
		t.Fatalf("expected distinct key for test binary: got %q (dev=%q)", kTest, k1)
	}
	if kNewTC := unitIncrementalKey(dev, "rust:1.101.0"); kNewTC == "" || kNewTC == k1 {
		t.Fatalf("expected distinct key on toolchain change: got %q (old=%q)", kNewTC, k1)
	}
	if isOptimizedBuild(dev) || !isOptimizedBuild(opt2) {
		t.Fatalf("unexpected isOptimizedBuild: dev=%v opt2=%v", isOptimizedBuild(dev), isOptimizedBuild(opt2))
	}
}

func TestFailurePrefersRootErrorOverShorterPropagated(t *testing.T) {
	closed := make(chan struct{})
	close(closed)
	units := []unit{
		{Out: "/t/root", Script: "/rec/root.json"},
		{Out: "/t/dep", Script: "/rec/dep.json"},
	}
	longRoot := errors.New("error[E0425]: cannot find value `missing_symbol` in this scope\n  --> src/lib.rs:42:9\n")
	results := map[string]*result{
		"/t/root": {done: closed, linkDone: closed, err: longRoot, rootErr: true},
		"/t/dep":  {done: closed, linkDone: closed, err: errors.New("short"), rootErr: false},
	}
	got := failure(units, results)
	if got == nil || got.Error() != longRoot.Error() {
		t.Fatalf("failure() = %v, want %q", got, longRoot.Error())
	}
}

func TestCompileConcurrency(t *testing.T) {
	cases := []struct {
		cpus, memGiB, want int
	}{
		{1, 0, 1}, {2, 0, 3}, {4, 0, 6}, {8, 0, 12},
		{16, 0, 12}, {32, 0, 16}, {48, 0, 24}, {64, 0, 24}, {128, 0, 24},
		{8, 4, 2}, {8, 8, 4}, {64, 16, 8}, {64, 32, 16}, {64, 128, 24},
	}
	for _, tc := range cases {
		if got := compileConcurrency(tc.cpus, tc.memGiB); got != tc.want {
			t.Errorf("compileConcurrency(%d, %d) = %d, want %d", tc.cpus, tc.memGiB, got, tc.want)
		}
	}
}

func TestTestConcurrency(t *testing.T) {
	cases := []struct{ cpus, want int }{{1, 1}, {2, 2}, {4, 2}, {8, 2}, {16, 2}, {32, 4}, {64, 8}, {128, 8}}
	for _, tc := range cases {
		if got := testConcurrency(tc.cpus); got != tc.want {
			t.Errorf("testConcurrency(%d) = %d, want %d", tc.cpus, got, tc.want)
		}
	}
}

func TestGatePriorityOrder(t *testing.T) {
	g := newGate(1, 1, 0, 0)
	g.acquire(1)
	holder := g.startLease()

	var order []int64
	var mu sync.Mutex
	var wg sync.WaitGroup
	for _, h := range []int64{10, 50, 30} {
		wg.Add(1)
		go func(height int64) {
			defer wg.Done()
			g.acquire(height)
			l := g.startLease()
			mu.Lock()
			order = append(order, height)
			mu.Unlock()
			l.end()
		}(h)
	}
	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		g.mu.Lock()
		n := len(g.waiting)
		g.mu.Unlock()
		if n == 3 {
			break
		}
		time.Sleep(time.Millisecond)
	}
	holder.end()
	wg.Wait()

	want := []int64{50, 30, 10}
	if len(order) != len(want) {
		t.Fatalf("got order %v, want %v", order, want)
	}
	for i := range want {
		if order[i] != want[i] {
			t.Fatalf("got order %v, want %v", order, want)
		}
	}
}

func TestGateColdExecsNeverExceedBaseLimit(t *testing.T) {
	const base = 3
	g := newGate(base, 12, 0, 10*time.Millisecond)
	var current, peak atomic.Int32
	var wg sync.WaitGroup
	for i := range 12 {
		wg.Add(1)
		go func(id int) {
			defer wg.Done()
			g.acquire(int64(id))
			lease := g.startLease()
			n := current.Add(1)
			for p := peak.Load(); n > p && !peak.CompareAndSwap(p, n); p = peak.Load() {
			}
			time.Sleep(35 * time.Millisecond)
			current.Add(-1)
			lease.end()
		}(i)
	}
	wg.Wait()
	if got := peak.Load(); got > base {
		t.Fatalf("cold execs peaked at %d, exceeding baseLimit %d", got, base)
	}
	g.mu.Lock()
	defer g.mu.Unlock()
	if g.inFlight != 0 || g.slowInFlight != 0 {
		t.Fatalf("gate leaked state: inFlight=%d slowInFlight=%d", g.inFlight, g.slowInFlight)
	}
}

func TestGateFastCacheHitsBurstAndSlowClampsBack(t *testing.T) {
	const base, burst = 2, 8
	g := newGate(base, burst, 0, 25*time.Millisecond)
	for i := range 20 {
		g.acquire(int64(i))
		l := g.startLease()
		l.end()
		l.end()
	}
	g.mu.Lock()
	ramped := g.activeLimit
	g.mu.Unlock()
	if ramped != burst {
		t.Fatalf("after fast hits activeLimit = %d, want %d", ramped, burst)
	}
	g.acquire(1)
	slow := g.startLease()
	time.Sleep(50 * time.Millisecond)
	g.mu.Lock()
	clamped, slowCount := g.activeLimit, g.slowInFlight
	g.mu.Unlock()
	if clamped != base || slowCount != 1 {
		t.Fatalf("during slow exec activeLimit=%d slowInFlight=%d, want %d/1", clamped, slowCount, base)
	}
	slow.end()
	g.mu.Lock()
	defer g.mu.Unlock()
	if g.inFlight != 0 || g.slowInFlight != 0 || g.activeLimit != base {
		t.Fatalf("after slow exec end: inFlight=%d slowInFlight=%d activeLimit=%d", g.inFlight, g.slowInFlight, g.activeLimit)
	}
}

func TestGatePreAcquiredRelease(t *testing.T) {
	g := newGate(2, 6, 1, 50*time.Millisecond)
	g.releasePreAcquired()
	g.mu.Lock()
	defer g.mu.Unlock()
	if g.inFlight != 0 || g.fastStreak != 0 || g.activeLimit != 2 {
		t.Fatalf("unexpected state after releasePreAcquired: inFlight=%d fastStreak=%d activeLimit=%d",
			g.inFlight, g.fastStreak, g.activeLimit)
	}
}

func TestWaveHelpers(t *testing.T) {
	body := `
mod schema {
    include!("src/schema.rs");
}
const NOTE: &str = include_str!("../NOTE.txt");
fn main() { println!("ignored string"); }
`
	got := scanScriptIncludes(body, "d", "build.rs")
	want := []string{"d/src/schema.rs", "NOTE.txt"}
	if strings.Join(got, ",") != strings.Join(want, ",") {
		t.Fatalf("scanScriptIncludes = %v, want %v", got, want)
	}

	inc := []string{"app/Cargo.toml", "app/build.rs", "app/**"}
	exc := scriptExcludes(inc, []string{"app", "app/sub", "lib"}, "app")
	if strings.Join(exc, ",") != "app/sub/**" {
		t.Fatalf("excludes = %v, want [app/sub/**]", exc)
	}
	named := formatNamedFile(inc, exc)
	if named != "!app/Cargo.toml\n!app/build.rs\n!app/**\napp/sub/**\n" {
		t.Fatalf("formatNamedFile = %q", named)
	}

	// An explicit include inside a nested member drops the conflicting exclude.
	exc2 := scriptExcludes([]string{"app/Cargo.toml", "app/**", "app/sub/data.txt"}, []string{"app", "app/sub"}, "app")
	if len(exc2) != 0 {
		t.Fatalf("expected nested exclude to drop when explicitly included, got %v", exc2)
	}

	// Detached/prebuilt results have done == nil and must not deadlock in finished().
	loaded := loadDetached(&ReplayDetached{
		Outputs:     []string{"/t/a/out"},
		Directories: []*dagger.Directory{nil},
		Paths:       []string{"/t/a/out/liba.rlib", "/t/missing/out/libx.rlib"},
		Files:       []*dagger.File{nil, nil},
	})
	if r, err := finished(loaded["/t/a/out"], "/t/a/out"); err != nil || r == nil {
		t.Fatalf("finished(prebuilt) = (%v, %v), want non-nil, nil", r, err)
	}

	// Owner / extraTarget / shallowFirst handle nested members and root paths.
	members := []string{"a", "a/sub", "b"}
	if got := owner("a/sub/src/lib.rs", members); got != "a/sub" {
		t.Fatalf("owner(nested) = %q, want a/sub", got)
	}
	if got := owner("Cargo.toml", members); got != "." {
		t.Fatalf("owner(root) = %q, want .", got)
	}
	if got := extraTarget("shared/data.txt", members); got != "shared/data.txt" {
		t.Fatalf("extraTarget(root file) = %q, want shared/data.txt", got)
	}
	if got := shallowFirst([]string{"a/sub/deep", "a", "a/sub"}); strings.Join(got, ",") != "a,a/sub,a/sub/deep" {
		t.Fatalf("shallowFirst = %v", got)
	}
}

func TestScopedBases(t *testing.T) {
	if m, err := mapScopedBases(nil, nil); err != nil || m != nil {
		t.Fatalf("empty mapScopedBases = (%v, %v), want nil, nil", m, err)
	}
	if _, err := mapScopedBases([]string{"a"}, nil); err == nil {
		t.Fatalf("expected error on mismatched scoped slices")
	}
	base := &dagger.Container{}
	ctrA := &dagger.Container{}
	ctrDir := &dagger.Container{}
	scoped, err := mapScopedBases([]string{"pkg-a", "crates/dir-b"}, []*dagger.Container{ctrA, ctrDir})
	if err != nil {
		t.Fatalf("mapScopedBases: %v", err)
	}
	if got := scopedBaseFor(scoped, base, "pkg-a", "crates/a", false); got != ctrA {
		t.Fatalf("expected ctrA for package match")
	}
	if got := scopedBaseFor(scoped, base, "pkg-b", "crates/dir-b", false); got != ctrDir {
		t.Fatalf("expected ctrDir for workspace dir match")
	}
	if got := scopedBaseFor(scoped, base, "pkg-b", "crates/dir-b", true); got != base {
		t.Fatalf("external crate must not match workspace dir key")
	}
	if got := scopedBaseFor(scoped, base, "unrelated", "crates/other", false); got != base {
		t.Fatalf("unrelated crate must receive untouched fallback toolchain")
	}
}

func TestScanScriptIncludes(t *testing.T) {
	cases := []struct {
		name       string
		pkgDir     string
		scriptRoot string
		body       string
		want       []string
	}{
		{
			name:       "codegen format! and string literals emit nothing",
			pkgDir:     "crates/vfox",
			scriptRoot: "build.rs",
			body: `
fn main() {
    let relative = "node/metadata.lua";
    let line = format!("include_str!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/embedded-plugins/{relative}\"))");
    let tpl = "include_bytes!({:?}).as_slice()";
    let raw = r#"include_str!("fake.txt"); #[path = "fake.rs"] mod fake;"#;
    // include_str!("commented.txt")
    // mod commented_mod;
    println!("{line}{tpl}{raw}");
}
`,
			want: nil,
		},
		{
			name:       "real include macros, CARGO_MANIFEST_DIR, path attr, and mod",
			pkgDir:     "crates/app",
			scriptRoot: "build.rs",
			body: `
#[path = "sub/helper.rs"]
#[cfg(unix)]
pub(crate) mod helper;

mod util;

const DATA: &str = include_str!("data.txt");
const BLOB: &[u8] = include_bytes!("../shared/blob.bin");
include!(concat!(env!("CARGO_MANIFEST_DIR"), "/gen.rs"));
const ENV_PATH: &str = include_str!("$CARGO_MANIFEST_DIR/root.txt");
`,
			want: []string{
				"crates/app/sub/helper.rs",
				"crates/app/util.rs",
				"crates/app/util/mod.rs",
				"crates/app/data.txt",
				"crates/shared/blob.bin",
				"crates/app/gen.rs",
				"crates/app/root.txt",
			},
		},
		{
			name:       "invalid paths, globs, escapes, and punctuation are rejected",
			pkgDir:     "d",
			scriptRoot: "build.rs",
			body: `
include_str!("");
include_str!(".");
include_str!("..");
include_str!("/");
include_str!("has space.txt");
include_str!("trailing\\");
include_str!("glob/*.txt");
include_str!("wild?.txt");
include_str!("class[a-z].txt");
include_str!("unclosed[bracket");
include_str!("brace/{relative}");
include_str!("paren/(foo)");
include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/bad[glob.rs"));
include!(concat!(env!("OUT_DIR"), "/generated.rs"));
`,
			want: nil,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			got := scanScriptIncludes(tc.body, tc.pkgDir, tc.scriptRoot)
			if !slices.Equal(got, tc.want) {
				t.Fatalf("scanScriptIncludes() = %#v, want %#v", got, tc.want)
			}
			for _, p := range got {
				if _, err := path.Match(p, ""); err != nil {
					t.Errorf("emitted pattern %q failed path.Match: %v", p, err)
				}
			}
		})
	}
}

func TestPackageIncludePatterns(t *testing.T) {
	files := []string{
		"Cargo.toml",
		"Cargo.lock",
		"src/**/*",
		"tests/**",
		"benches/**",
		"examples/**",
		"registry/**/*",
		"assets/**",
		"**/settings.toml",
		"**/build.rs",
		"crates/**/*",
		"gen/**/*",
		"README.md",
		"README",
		"LICENSE-MIT",
		"CHANGELOG.md",
		"docs/guide.md",
		"templates/*.html",
	}
	members := []string{"crates/vfox", "crates/aqua"}
	rustDirs := []string{".", "src", "src/cli", "gen/rust", "crates/vfox/src"}

	got := packageIncludePatterns("", files, members, rustDirs)
	want := []string{"registry/**", "assets/**", "settings.toml", "settings.toml/**"}
	if !slices.Equal(got, want) {
		t.Fatalf("packageIncludePatterns(root) = %#v, want %#v", got, want)
	}

	subGot := packageIncludePatterns("crates/app", []string{"Cargo.toml", "data/**", "**/schema.json", "src/**"}, []string{"crates/app", "crates/app/sub"}, []string{"crates/app/src"})
	subWant := []string{"crates/app/data/**", "crates/app/schema.json", "crates/app/schema.json/**"}
	if !slices.Equal(subGot, subWant) {
		t.Fatalf("packageIncludePatterns(sub) = %#v, want %#v", subGot, subWant)
	}
}
