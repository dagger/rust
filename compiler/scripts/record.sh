#!/bin/bash
# RUSTC_WRAPPER and RUSTDOC: Cargo runs this in place of the compiler. It
# writes the exact invocation (working directory, Cargo's environment,
# arguments) as a replayable script, then runs it. RECORD_AS=rustdoc says it
# stands for rustdoc; otherwise its first argument is the compiler.

case "${0##*/}" in
  record-rustdoc) kind=rustdoc; prog=rustdoc;;
  record-runner) kind=run; prog="$1"; shift;;
  *) kind=rustc; prog="$1"; shift;;
esac
if [ "$kind" = rustdoc ]; then
  # Cargo also passes the probe runner to rustdoc. Use the default runner
  # when replaying this command, just as Cargo would without discovery.
  args=()
  while [ "$#" -gt 0 ]; do
    if [ "$1" = --test-runtool ] && [ "${2:-}" = /tmp/record-runner ]; then
      shift 2
    else
      args+=("$1")
      shift
    fi
  done
  set -- "${args[@]}"
fi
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
if [ "$kind" = run ]; then
  f="$REC/run-${prog##*/}.sh"
elif [ "$kind" = rustdoc ] && [ -n "$crate" ]; then
  f="$REC/$crate-doctest.sh"
elif [ -n "$crate" ] && [ -n "$outdir" ]; then
  parent="${outdir%/*}"
  f="$REC/$crate-${parent##*/}.sh"
else
  # Cargo and build scripts run real compiler probes.
  exec "$prog" "$@"
fi
# NUL separators preserve arguments with spaces, quotes and newlines. The
# shell form is for replay, the recorded fields are for reading the plan.
printf '%s\0' "$kind" "$PWD" "$prog" "$@" > "$f.args"
: > "$f.env"
# A name the shell cannot export (CARGO_BIN_EXE_my-app) goes through env.
{ echo "# kind: $kind"
  echo "cd $(printf %q "$PWD")"
  echo 'ENVX=()'
  env -0 | LC_ALL=C sort -z | while IFS= read -r -d '' kv; do k=${kv%%=*}; case "$k" in
    # Everything Cargo passes is kept, including variables a build script
    # sets with cargo:rustc-env, except what belongs to this recording, to
    # the shell and the job server of the moment, or to the engine's
    # tracing of this one step.
    CARGO_MAKEFLAGS|MAKEFLAGS|MFLAGS|MAKELEVEL|RUSTC_WRAPPER|RUSTDOC|REC|PWD|OLDPWD|SHLVL|_|HOSTNAME) ;;
    OTEL_*|TRACEPARENT|TRACESTATE|BAGGAGE|DAGGER_*|_DAGGER_*) ;;
    *)
      printf '%s\0' "$kv" >> "$f.env"
      if [[ "$k" =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]]; then printf 'export %s=%q\n' "$k" "${kv#*=}"; else printf 'ENVX+=(%q)\n' "$kv"; fi;;
  esac; done
  printf 'exec env "${ENVX[@]}" %q' "$prog"; printf ' %q' "$@"; echo; } > "$f"
# Rustdoc and test execution are recorded for their own actions.
[ "$kind" = rustc ] || exit 0
# A unit that a step built from this very command is given to Cargo as
# built: what a build script of the workspace is compiled from.
built="/built/${f##*/}"; built="${built%.sh}"; given=false
if [ -f "$built.sum" ] && [ "$(sha256sum < "$f" | cut -d' ' -f1)" = "$(< "$built.sum")" ]; then given=true; fi
# Only what such a script still lacks is compiled during planning, in the
# passes that see the workspace.
if ! $given && [ -f /boot/required ]; then
  required=$(< /boot/required)
  if [[ $'\n'$required$'\n' == *$'\n'"$outdir"$'\n'* ]]; then
    : > "$f.real"
    # One that does not compile is named to the planner: over stubs, a
    # build script lacks the sources it includes.
    "$prog" "$@" && exit 0
    status=$?
    : > "$f.failed"
    exit "$status"
  fi
fi

extra=""; emit=""; types=""; harness=false; previous=""; root=""
for a in "$@"; do
  case "$a" in --emit=*) emit="${a#--emit=}";; --test) harness=true;; esac
  if [ -z "$root" ] && [ -f "$a" ] && [ "${a%.rs}" != "$a" ]; then
    case "$a" in /*) root="$a";; *) root="$PWD/$a";; esac
  fi
  case "$previous" in
    -C) case "$a" in extra-filename=*) extra="${a#extra-filename=}";; esac;;
    --crate-type) types="$types $a";;
  esac
  previous="$a"
done
# Probe output layouts may share a directory. The planner rejects those
# layouts before the placeholders can be used for any real compilation.
mkdir -p "$outdir"
printf '%s/%s%s.d: %s\n\n%s:\n' "$outdir" "$crate" "$extra" "$root" "$root" > "$outdir/$crate$extra.d"
if $given; then
  # Cargo checks before each pass the files a compiler said it read. The
  # step's own list names what only the step held: the placeholder's stays.
  for file in "$built"/*; do
    case "$file" in *.d) ;; *) ln -sf "$file" "$outdir"/;; esac
  done
  : > "$f.served"
  exit 0
fi
case ",$emit," in *,metadata,*) : > "$outdir/lib$crate$extra.rmeta";; esac
case ",$emit," in *,link,*)
  if $harness; then types=bin; fi
  for t in ${types:-bin}; do
    case "$t" in
      bin)
        # Cargo runs a build script: script.sh stands in for it.
        case "$crate" in
          build_script_*) printf '#!/bin/sh\nexec bash /w/script.sh "$0" "$@"\n' > "$outdir/$crate$extra";;
          *) printf '#!/bin/sh\nexit 0\n' > "$outdir/$crate$extra";;
        esac
        chmod +x "$outdir/$crate$extra";;
      lib|rlib) : > "$outdir/lib$crate$extra.rlib";;
      proc-macro|dylib|cdylib) : > "$outdir/lib$crate$extra.so";;
      staticlib) : > "$outdir/lib$crate$extra.a";;
    esac
  done;;
esac
