package main

import (
	"encoding/json"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"
)

func makeUnit(name, kind string, external bool, argv []string, env map[string]string) unit {
	spec, _ := json.Marshal(struct {
		Argv []string          `json:"argv"`
		Env  map[string]string `json:"env"`
	}{Argv: argv, Env: env})
	return unit{
		Name:     name,
		Kind:     kind,
		External: external,
		Dir:      "/src/app",
		Out:      "/t/debug/deps",
		Command:  string(spec),
	}
}

func TestUnitIncrementalKeySkipsNonIncrementalUnits(t *testing.T) {
	baseArgv := []string{"rustc", "--crate-name", "app", "--crate-type", "bin", "-C", "opt-level=0"}
	cases := []struct {
		label string
		u     unit
	}{
		{"external crate", makeUnit("serde", "lib", true, baseArgv, nil)},
		{"doctest", makeUnit("app", "doctest", false, baseArgv, nil)},
		{"build script", makeUnit("build_script_build", "lib", false, baseArgv, nil)},
		{"lto flag", makeUnit("app", "lib", false, append(append([]string{}, baseArgv...), "-C", "lto"), nil)},
		{"lto=thin", makeUnit("app", "lib", false, append(append([]string{}, baseArgv...), "-C", "lto=thin"), nil)},
		{"lto=fat", makeUnit("app", "lib", false, append(append([]string{}, baseArgv...), "-Clto=fat"), nil)},
		{"opt-level=3", makeUnit("app", "lib", false, []string{"rustc", "-C", "opt-level=3"}, nil)},
		{"opt-level=s", makeUnit("app", "lib", false, []string{"rustc", "-Copt-level=s"}, nil)},
		{"opt-level=z", makeUnit("app", "lib", false, []string{"rustc", "-C", "opt-level=z"}, nil)},
		{"invalid json", unit{Name: "app", Kind: "lib", Command: "not json"}},
	}
	for _, tc := range cases {
		if got := unitIncrementalKey(tc.u, "rust:1.100.1"); got != "" {
			t.Errorf("%s: expected empty key, got %q", tc.label, got)
		}
	}
}

func TestUnitIncrementalKeyScopingAndStability(t *testing.T) {
	env1 := map[string]string{"CARGO_PKG_NAME": "app", "FOO": "1"}
	env2 := map[string]string{"FOO": "1", "CARGO_PKG_NAME": "app"}
	argvDev := []string{"rustc", "--crate-name", "app", "-C", "opt-level=0", "-C", "lto=off"}
	argvOpt2 := []string{"rustc", "--crate-name", "app", "-C", "opt-level=2", "-C", "lto=no"}
	argvTest := []string{"rustc", "--crate-name", "app", "--test", "-C", "opt-level=0"}

	k1 := unitIncrementalKey(makeUnit("app", "lib", false, argvDev, env1), "rust:1.100.1")
	k2 := unitIncrementalKey(makeUnit("app", "lib", false, argvDev, env2), "rust:1.100.1")
	if k1 == "" || !strings.HasPrefix(k1, "rust-inc:app:") {
		t.Fatalf("unexpected dev key: %q", k1)
	}
	if k1 != k2 {
		t.Fatalf("env map order changed key: %q vs %q", k1, k2)
	}

	// opt-level=2 with lto=no stays incremental and gets a distinct key from opt-level=0.
	kOpt2 := unitIncrementalKey(makeUnit("app", "lib", false, argvOpt2, env1), "rust:1.100.1")
	if kOpt2 == "" || kOpt2 == k1 {
		t.Fatalf("expected distinct non-empty key for opt-level=2: got %q (dev=%q)", kOpt2, k1)
	}

	// Differing CLI flags (--test) must not collide with non-test build.
	kTest := unitIncrementalKey(makeUnit("app", "test", false, argvTest, env1), "rust:1.100.1")
	if kTest == "" || kTest == k1 {
		t.Fatalf("expected distinct key for --test: got %q (dev=%q)", kTest, k1)
	}

	// Toolchain upgrade must get a distinct key.
	kNewTC := unitIncrementalKey(makeUnit("app", "lib", false, argvDev, env1), "rust:1.101.0")
	if kNewTC == "" || kNewTC == k1 {
		t.Fatalf("expected distinct key on toolchain change: got %q (old=%q)", kNewTC, k1)
	}
}

func TestCompileConcurrency(t *testing.T) {
	cases := []struct {
		cpus, memGiB, want int
	}{
		{1, 0, 1},
		{2, 0, 3},
		{4, 0, 6},
		{8, 0, 12},
		{16, 0, 12},
		{32, 0, 16},
		{48, 0, 24},
		{64, 0, 24},
		{128, 0, 24},
		// Memory-constrained hosts clamp safely to avoid OOMing heavy rustc units.
		{8, 4, 2},
		{8, 8, 4},
		{64, 16, 8},
		{64, 32, 16},
		{64, 128, 24},
	}
	for _, tc := range cases {
		if got := compileConcurrency(tc.cpus, tc.memGiB); got != tc.want {
			t.Errorf("compileConcurrency(%d, %d) = %d, want %d", tc.cpus, tc.memGiB, got, tc.want)
		}
	}
}

func TestTestConcurrency(t *testing.T) {
	cases := []struct {
		cpus, want int
	}{
		{1, 1},
		{2, 2},
		{4, 2},
		{8, 2},
		{16, 2},
		{32, 4},
		{64, 8},
		{128, 8},
	}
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

	// Park three waiters with distinct heights while the single slot is held.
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
	// Wait until all three goroutines are queued in g.waiting.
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

	var current atomic.Int32
	var peak atomic.Int32
	var wg sync.WaitGroup

	for i := range 12 {
		wg.Add(1)
		go func(id int) {
			defer wg.Done()
			g.acquire(int64(id))
			lease := g.startLease()
			n := current.Add(1)
			for {
				p := peak.Load()
				if n <= p || peak.CompareAndSwap(p, n) {
					break
				}
			}
			// Simulate cold compile exceeding hitThreshold.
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
	const base = 2
	const burst = 8
	g := newGate(base, burst, 0, 25*time.Millisecond)

	// Fast cache hits should ramp activeLimit all the way to burstLimit.
	for i := range 20 {
		g.acquire(int64(i))
		l := g.startLease()
		l.end()
		l.end() // idempotent double-end must not corrupt counters
	}
	g.mu.Lock()
	ramped := g.activeLimit
	g.mu.Unlock()
	if ramped != burst {
		t.Fatalf("after fast hits activeLimit = %d, want %d", ramped, burst)
	}

	// A slow cold exec crossing hitThreshold must immediately snap activeLimit back to baseLimit.
	g.acquire(1)
	slow := g.startLease()
	time.Sleep(50 * time.Millisecond)
	g.mu.Lock()
	clamped := g.activeLimit
	slowCount := g.slowInFlight
	g.mu.Unlock()
	if clamped != base {
		t.Fatalf("during slow exec activeLimit = %d, want %d", clamped, base)
	}
	if slowCount != 1 {
		t.Fatalf("during slow exec slowInFlight = %d, want 1", slowCount)
	}
	slow.end()

	g.mu.Lock()
	defer g.mu.Unlock()
	if g.inFlight != 0 || g.slowInFlight != 0 || g.activeLimit != base {
		t.Fatalf("after slow exec end: inFlight=%d slowInFlight=%d activeLimit=%d",
			g.inFlight, g.slowInFlight, g.activeLimit)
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
