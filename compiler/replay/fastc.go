package main

import (
	"path"
	"strings"
)

// fastcMode describes how a unit is compiled under fastRelease.
type fastcMode string

const (
	fastcOff      fastcMode = "-"
	fastcModeBLib fastcMode = "lib"
	fastcModeBBin fastcMode = "bin"
)

// classifyFastcUnit applies the strict fastc Mode B allowlist to a recorded
// unit command (mirroring crates/fastc/crates/fastc-wrapper/src/classify.rs):
//   - Only workspace (non-external) crates with fastRelease enabled.
//   - Only rustc invocations (never clippy-driver, rustdoc, etc.).
//   - Only opt-level ∈ {"2", "3"} (never "0", "1", "s", "z").
//   - Never build scripts, tests (--test / --cfg test / CARGO_CFG_TEST),
//     proc-macros, staticlib/cdylib/dylib, multi-crate-type, metadata-only,
//     fat LTO, sanitizers, PGO, coverage, CFI, user passes, or exotic codegen.
func classifyFastcUnit(u unit, fastRelease bool) fastcMode {
	if !fastRelease || u.External {
		return fastcOff
	}
	if strings.Contains(u.Command, "export CARGO_CFG_TEST=") {
		return fastcOff
	}
	program, args, ok := parseRecordedExec(u.Command)
	if !ok {
		return fastcOff
	}
	base := path.Base(program)
	if base != "rustc" && base != "rustc.exe" {
		return fastcOff
	}

	var (
		crateName  string
		crateTypes []string
		emits      []string
		optLevel   string
		target     string
		hasTest    bool
		hasFatLTO  bool
		forbidden  bool
	)

	inspectCodegen := func(val string) {
		switch {
		case strings.HasPrefix(val, "opt-level="):
			optLevel = strings.TrimPrefix(val, "opt-level=")
		case val == "lto" || val == "lto=fat" || val == "lto=true" || val == "lto=yes" || val == "lto=y":
			hasFatLTO = true
		case strings.HasPrefix(val, "passes=") || val == "no-prepopulate-passes":
			forbidden = true
		case val == "profile-generate" || strings.HasPrefix(val, "profile-generate=") || strings.HasPrefix(val, "profile-use="):
			forbidden = true
		case val == "instrument-coverage" || strings.HasPrefix(val, "instrument-coverage="):
			forbidden = true
		case val == "control-flow-guard" || strings.HasPrefix(val, "control-flow-guard="):
			forbidden = true
		case strings.HasPrefix(val, "relocation-model=") || strings.HasPrefix(val, "code-model=") ||
			strings.HasPrefix(val, "force-frame-pointers=") || strings.HasPrefix(val, "frame-pointer="):
			forbidden = true
		case strings.HasPrefix(val, "link-arg="):
			la := strings.TrimPrefix(val, "link-arg=")
			if strings.Contains(la, "fsanitize") || strings.Contains(la, "cs-profile") ||
				strings.Contains(la, "basic-block-sections") || strings.Contains(la, "bb-sections") {
				forbidden = true
			}
		case strings.HasPrefix(val, "llvm-args="):
			la := strings.TrimPrefix(val, "llvm-args=")
			if strings.Contains(la, "cs-profile") || strings.Contains(la, "pgo") || strings.Contains(la, "basic-block-sections") {
				forbidden = true
			}
		}
	}

	inspectZ := func(val string) {
		switch {
		case strings.HasPrefix(val, "sanitizer="):
			forbidden = true
		case val == "profile" || strings.HasPrefix(val, "profile=") ||
			val == "instrument-coverage" || strings.HasPrefix(val, "instrument-coverage="):
			forbidden = true
		case strings.HasPrefix(val, "cf-protection=") || strings.HasPrefix(val, "cfi-"):
			forbidden = true
		}
	}

	for i := 0; i < len(args); {
		arg := args[i]
		switch {
		case arg == "--test":
			hasTest = true
			i++
		case arg == "-O":
			optLevel = "2"
			i++
		case arg == "--cfg" && i+1 < len(args):
			if args[i+1] == "test" {
				hasTest = true
			}
			i += 2
		case strings.HasPrefix(arg, "--cfg="):
			if strings.TrimPrefix(arg, "--cfg=") == "test" {
				hasTest = true
			}
			i++
		case arg == "--crate-name" && i+1 < len(args):
			crateName = args[i+1]
			i += 2
		case strings.HasPrefix(arg, "--crate-name="):
			crateName = strings.TrimPrefix(arg, "--crate-name=")
			i++
		case arg == "--crate-type" && i+1 < len(args):
			for _, ct := range strings.Split(args[i+1], ",") {
				if ct != "" {
					crateTypes = append(crateTypes, ct)
				}
			}
			i += 2
		case strings.HasPrefix(arg, "--crate-type="):
			for _, ct := range strings.Split(strings.TrimPrefix(arg, "--crate-type="), ",") {
				if ct != "" {
					crateTypes = append(crateTypes, ct)
				}
			}
			i++
		case arg == "--emit" && i+1 < len(args):
			for _, em := range strings.Split(args[i+1], ",") {
				if em != "" {
					emits = append(emits, em)
				}
			}
			i += 2
		case strings.HasPrefix(arg, "--emit="):
			for _, em := range strings.Split(strings.TrimPrefix(arg, "--emit="), ",") {
				if em != "" {
					emits = append(emits, em)
				}
			}
			i++
		case arg == "--target" && i+1 < len(args):
			target = args[i+1]
			i += 2
		case strings.HasPrefix(arg, "--target="):
			target = strings.TrimPrefix(arg, "--target=")
			i++
		case arg == "-C" && i+1 < len(args):
			inspectCodegen(args[i+1])
			i += 2
		case strings.HasPrefix(arg, "-C") && len(arg) > 2:
			inspectCodegen(strings.TrimPrefix(arg, "-C"))
			i++
		case arg == "-Z" && i+1 < len(args):
			inspectZ(args[i+1])
			i += 2
		case strings.HasPrefix(arg, "-Z") && len(arg) > 2:
			inspectZ(strings.TrimPrefix(arg, "-Z"))
			i++
		case arg == "-L" || arg == "-l" || arg == "--extern" || arg == "--edition" ||
			arg == "--error-format" || arg == "--json" || arg == "--cap-lints" ||
			arg == "--check-cfg" || arg == "--remap-path-prefix" || arg == "--out-dir" ||
			arg == "-o" || arg == "-A" || arg == "-W" || arg == "-D" || arg == "-F" ||
			arg == "--allow" || arg == "--warn" || arg == "--deny" || arg == "--forbid":
			i += 2
		default:
			i++
		}
	}

	if hasTest || hasFatLTO || forbidden {
		return fastcOff
	}
	if isBuildScriptName(crateName) {
		return fastcOff
	}
	if optLevel != "2" && optLevel != "3" {
		return fastcOff
	}
	if len(emits) > 0 {
		emitsLink := false
		for _, em := range emits {
			if em == "link" || strings.HasPrefix(em, "link=") {
				emitsLink = true
				break
			}
		}
		if !emitsLink {
			return fastcOff
		}
	}
	if target != "" && !strings.Contains(target, "linux") && !strings.Contains(target, "apple-darwin") && !strings.Contains(target, "windows") {
		return fastcOff
	}
	if len(crateTypes) > 1 {
		return fastcOff
	}
	if len(crateTypes) == 0 || crateTypes[0] == "bin" {
		return fastcModeBBin
	}
	if crateTypes[0] == "lib" || crateTypes[0] == "rlib" {
		return fastcModeBLib
	}
	return fastcOff
}

func isBuildScriptName(name string) bool {
	return name == "build_script_build" ||
		name == "build-script-build" ||
		strings.HasPrefix(name, "build_script_") ||
		strings.HasPrefix(name, "build-script-")
}

// parseRecordedExec extracts the program and arguments from the final
// `exec env "${ENVX[@]}" <program> <args...> "$@"` line written by record.rs.
func parseRecordedExec(script string) (string, []string, bool) {
	const prefix = `exec env "${ENVX[@]}" `
	lines := strings.Split(strings.TrimRight(script, "\r\n"), "\n")
	if len(lines) == 0 {
		return "", nil, false
	}
	last := lines[len(lines)-1]
	if !strings.HasPrefix(last, prefix) {
		return "", nil, false
	}
	tail := strings.TrimPrefix(last, prefix)
	tail = strings.TrimSuffix(tail, ` "$@"`)
	tokens, ok := splitShellWords(tail)
	if !ok || len(tokens) == 0 {
		return "", nil, false
	}
	return tokens[0], tokens[1:], true
}

// splitShellWords splits words quoted by record.rs's `quoted()` function
// (plain unquoted words or single-quoted words with '\'' escapes).
func splitShellWords(s string) ([]string, bool) {
	var words []string
	var cur strings.Builder
	inWord := false
	inSingle := false

	for i := 0; i < len(s); i++ {
		c := s[i]
		if inSingle {
			if c == '\'' {
				inSingle = false
			} else {
				cur.WriteByte(c)
			}
			continue
		}
		switch c {
		case ' ', '\t':
			if inWord {
				words = append(words, cur.String())
				cur.Reset()
				inWord = false
			}
		case '\'':
			inSingle = true
			inWord = true
		case '\\':
			if i+1 < len(s) {
				i++
				cur.WriteByte(s[i])
				inWord = true
			}
		default:
			cur.WriteByte(c)
			inWord = true
		}
	}
	if inSingle {
		return nil, false
	}
	if inWord {
		words = append(words, cur.String())
	}
	return words, true
}
