package main

import (
	"encoding/json"
	"strings"
	"testing"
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
