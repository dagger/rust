package main

import "testing"

func recordedUnit(external bool, extraEnv string, rustcArgs string) unit {
	cmd := "# kind: rustc\ncd /src\nENVX=()\n" + extraEnv + `exec env "${ENVX[@]}" rustc ` + rustcArgs + ` "$@"` + "\n"
	return unit{
		Script:   "/rec/demo.sh",
		Command:  cmd,
		Dir:      "/src",
		Out:      "/t/release/build/demo/out",
		External: external,
	}
}

func TestClassifyFastcUnitGuardrails(t *testing.T) {
	cases := []struct {
		name        string
		u           unit
		fastRelease bool
		want        fastcMode
	}{
		{
			name:        "workspace release lib opt-level 3",
			u:           recordedUnit(false, "", "--crate-name grep_printer --crate-type lib --emit=dep-info,metadata,link -C opt-level=3 -C embed-bitcode=no src/lib.rs"),
			fastRelease: true,
			want:        fastcModeBLib,
		},
		{
			name:        "workspace release bin opt-level 3 lto=thin",
			u:           recordedUnit(false, "", "--crate-name rg --crate-type bin --emit=dep-info,link -C opt-level=3 -C lto=thin src/main.rs"),
			fastRelease: true,
			want:        fastcModeBBin,
		},
		{
			name:        "workspace release bin opt-level 2",
			u:           recordedUnit(false, "", "--crate-name rg --emit=dep-info,link -C opt-level=2 src/main.rs"),
			fastRelease: true,
			want:        fastcModeBBin,
		},
		{
			name:        "fastRelease disabled",
			u:           recordedUnit(false, "", "--crate-name rg --crate-type bin -C opt-level=3 src/main.rs"),
			fastRelease: false,
			want:        fastcOff,
		},
		{
			name:        "third-party external dep stays native O3",
			u:           recordedUnit(true, "", "--crate-name regex --crate-type lib --emit=dep-info,metadata,link -C opt-level=3 src/lib.rs"),
			fastRelease: true,
			want:        fastcOff,
		},
		{
			name:        "opt-level 0 excluded",
			u:           recordedUnit(false, "", "--crate-name rg --crate-type bin -C opt-level=0 src/main.rs"),
			fastRelease: true,
			want:        fastcOff,
		},
		{
			name:        "opt-level s excluded",
			u:           recordedUnit(false, "", "--crate-name rg --crate-type bin -C opt-level=s src/main.rs"),
			fastRelease: true,
			want:        fastcOff,
		},
		{
			name:        "opt-level z excluded",
			u:           recordedUnit(false, "", "--crate-name rg --crate-type bin -C opt-level=z src/main.rs"),
			fastRelease: true,
			want:        fastcOff,
		},
		{
			name:        "build script excluded",
			u:           recordedUnit(false, "", "--crate-name build_script_build --crate-type bin -C opt-level=3 build.rs"),
			fastRelease: true,
			want:        fastcOff,
		},
		{
			name:        "proc-macro excluded",
			u:           recordedUnit(false, "", "--crate-name my_macro --crate-type proc-macro -C opt-level=3 src/lib.rs"),
			fastRelease: true,
			want:        fastcOff,
		},
		{
			name:        "staticlib excluded",
			u:           recordedUnit(false, "", "--crate-name mystatic --crate-type staticlib -C opt-level=3 src/lib.rs"),
			fastRelease: true,
			want:        fastcOff,
		},
		{
			name:        "multi-crate-type excluded",
			u:           recordedUnit(false, "", "--crate-name dual --crate-type rlib --crate-type cdylib -C opt-level=3 src/lib.rs"),
			fastRelease: true,
			want:        fastcOff,
		},
		{
			name:        "test flag excluded",
			u:           recordedUnit(false, "", "--crate-name rg --test -C opt-level=3 src/main.rs"),
			fastRelease: true,
			want:        fastcOff,
		},
		{
			name:        "cfg test excluded",
			u:           recordedUnit(false, "", "--crate-name rg --cfg test -C opt-level=3 src/main.rs"),
			fastRelease: true,
			want:        fastcOff,
		},
		{
			name:        "metadata-only excluded",
			u:           recordedUnit(false, "", "--crate-name rg --crate-type lib --emit=dep-info,metadata -C opt-level=3 src/lib.rs"),
			fastRelease: true,
			want:        fastcOff,
		},
		{
			name:        "fat lto excluded",
			u:           recordedUnit(false, "", "--crate-name rg --crate-type bin -C opt-level=3 -C lto=fat src/main.rs"),
			fastRelease: true,
			want:        fastcOff,
		},
		{
			name:        "sanitizer excluded",
			u:           recordedUnit(false, "", "--crate-name rg --crate-type bin -C opt-level=3 -Z sanitizer=address src/main.rs"),
			fastRelease: true,
			want:        fastcOff,
		},
		{
			name:        "user passes excluded",
			u:           recordedUnit(false, "", "--crate-name rg --crate-type bin -C opt-level=3 -C 'passes=foo' src/main.rs"),
			fastRelease: true,
			want:        fastcOff,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if got := classifyFastcUnit(tc.u, tc.fastRelease); got != tc.want {
				t.Fatalf("classifyFastcUnit() = %q, want %q", got, tc.want)
			}
		})
	}
}
