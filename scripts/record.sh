#!/bin/bash
# RUSTC_WRAPPER and RUSTDOC: Cargo runs this in place of the compiler. It
# writes the exact invocation (working directory, Cargo's environment,
# arguments) as a replayable script, then runs it. RECORD_AS=rustdoc says it
# stands for rustdoc; otherwise its first argument is the compiler.

kind="${RECORD_AS:-rustc}"
if [ "$kind" = rustdoc ]; then prog=rustdoc; else prog="$1"; shift; fi
mkdir -p "$REC"
# A unit's file is named after what it builds, so that the same plan
# names the same files on every engine. Other invocations (version and
# configuration probes) are not replayed and get a running number.
crate=""; outdir=""; previous=""; cargo=false
for a in "$@"; do
  case "$previous" in --crate-name) crate="$a";; --out-dir) outdir="$a";; esac
  case "$a" in --json=*) cargo=true;; esac
  previous="$a"
done
# Only Cargo's own commands are units. A build script may run the compiler
# too, through this same wrapper, to probe what it supports (the autocfg crate
# does): those commands are neither named after a unit nor replaced by
# placeholders. Cargo's are known by the JSON messages it always asks for.
if [ "$kind" = rustc ] && ! $cargo; then crate=""; fi
if [ "$kind" = rustdoc ] && [ -n "$crate" ]; then
  f="$REC/$crate-doctest.sh"
elif [ -n "$crate" ] && [ -n "$outdir" ]; then
  f="$REC/$crate-$(basename "$(dirname "$outdir")").sh"
else
  f="$REC/probe-$(printf %05d "$(ls "$REC" | wc -l)")-$$.sh"
fi
# A name the shell cannot export (CARGO_BIN_EXE_my-app) goes through env.
{ echo "# kind: $kind"
  echo "cd $(printf %q "$PWD")"
  echo 'ENVX=()'
  env -0 | while IFS= read -r -d '' kv; do k=${kv%%=*}; case "$k" in
    # Everything Cargo passes is kept, including variables a build script
    # sets with cargo:rustc-env, except what belongs to this recording, to
    # the shell and the job server of the moment, or to the engine's
    # tracing of this one step.
    CARGO_MAKEFLAGS|MAKEFLAGS|MFLAGS|MAKELEVEL|RUSTC_WRAPPER|RUSTDOC|REC|RECORD_AS|PWD|OLDPWD|SHLVL|_|HOSTNAME) ;;
    OTEL_*|TRACEPARENT|TRACESTATE|BAGGAGE|DAGGER_*|_DAGGER_*) ;;
    *)
      if [[ "$k" =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]]; then printf 'export %s=%q\n' "$k" "${kv#*=}"; else printf 'ENVX+=(%q)\n' "$kv"; fi;;
  esac; done
  printf 'exec env "${ENVX[@]}" %q' "$prog"; printf ' %q' "$@"; echo; } > "$f"
# A doctest command is only recorded: running it is a step of its own.
if [ "$kind" = rustdoc ]; then exit 0; fi
# Outputs that come from workspace code, directly or through a crate
# compiled against it, are listed as they are produced.
case "$PWD" in /src|/src/*) [ -n "$outdir" ] && echo "$outdir" >> "$REC/.from-workspace";; esac
# A workspace crate is not compiled here at all: its source is a stub and
# its command is all that is wanted. Empty files stand where its outputs
# would be, so that Cargo goes on. Build scripts are the exception: they
# are real, and their output shapes the commands that follow.
case "$PWD" in /src|/src/*)
  case "$crate" in build_script_*|"") ;; *)
    if [ -n "$outdir" ]; then
      extra=""; emit=""; types=""; harness=false; previous=""; root=""
      for a in "$@"; do
        case "$a" in --emit=*) emit="${a#--emit=}";; --test) harness=true;; esac
        if [ -z "$root" ] && [ -f "$a" ] && [ "${a%.rs}" != "$a" ]; then root="$PWD/$a"; fi
        case "$previous" in -C) case "$a" in extra-filename=*) extra="${a#extra-filename=}";; esac;; --crate-type) types="$types $a";; esac
        previous="$a"
      done
      mkdir -p "$outdir"
      # The dependency file names the crate's root, as rustc's would, so
      # that Cargo issues the command again when the sources are touched.
      printf '%s/%s%s.d: %s\n\n%s:\n' "$outdir" "$crate" "$extra" "$root" "$root" > "$outdir/$crate$extra.d"
      case ",$emit," in *,metadata,*) : > "$outdir/lib$crate$extra.rmeta";; esac
      case ",$emit," in *,link,*)
        if $harness; then
          : > "$outdir/$crate$extra"; chmod +x "$outdir/$crate$extra"
        else
          for t in ${types:- bin}; do
            case "$t" in
              bin) : > "$outdir/$crate$extra"; chmod +x "$outdir/$crate$extra";;
              lib|rlib) : > "$outdir/lib$crate$extra.rlib";;
              proc-macro|dylib|cdylib) : > "$outdir/lib$crate$extra.so";;
              staticlib) : > "$outdir/lib$crate$extra.a";;
            esac
          done
        fi;;
      esac
      exit 0
    fi;;
  esac;;
esac
"$prog" "$@"
code=$?
[ $code = 0 ] && exit 0
# A registry crate that depends on a workspace crate cannot compile
# against a stub. Its command is recorded all the same, and a stub of the
# crate is compiled in its place so that Cargo goes on to the crates that
# depend on it. The real compile is a step of its own, like a workspace
# crate's. Any other failure is the project's, and is reported.
case "$PWD" in /src|/src/*) exit $code;; esac
[ -s "$REC/.from-workspace" ] || exit $code
printf '%s\n' "$@" | grep -q -F -f "$REC/.from-workspace" || exit $code
[ -n "$outdir" ] && echo "$outdir" >> "$REC/.from-workspace"
stubbed=(); replaced=false
for a in "$@"; do
  if ! $replaced && [ -f "$a" ] && [ "${a%.rs}" != "$a" ]; then stubbed+=(/w/stub.rs); replaced=true; else stubbed+=("$a"); fi
done
exec "$prog" "${stubbed[@]}" 2> /dev/null
