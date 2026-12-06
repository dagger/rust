#!/bin/bash
# Cargo runs this in place of a build script while it plans. It records how
# Cargo started the script (working directory, environment, arguments) as a
# replayable command, and prints what the script printed when it ran in a
# step of its own, if it has: Cargo then plans with the script's real answer.
program="$1"; shift
run="${OUT_DIR%/out}"
package="${run%/*}"
f="$REC/scripts/${package##*/}-${run##*/}.sh"
mkdir -p "$REC/scripts"
# A third-party script is given the launcher's variables only if its package
# names one: the same script then has one run under check and under Clippy.
launcher=""
case "$PWD/" in
  /src/*) ;;
  *) grep -q -F "$PWD/" /boot/launcher-readers 2> /dev/null || launcher="CLIPPY_ARGS|RUSTC_WORKSPACE_WRAPPER|RUSTUP_TOOLCHAIN_SOURCE|RUST_RECURSION_COUNT";;
esac
printf '%s\0' script "$PWD" "$program" "$@" > "$f.args"
: > "$f.env"
{ echo "# kind: script"
  echo "cd $(printf %q "$PWD")"
  echo 'ENVX=()'
  env -0 | LC_ALL=C sort -z | while IFS= read -r -d '' kv; do k=${kv%%=*}; case "$k" in
    # As for a compiler (record.sh), without the count of jobs, which is the
    # machine's and is set where the script runs.
    CARGO_MAKEFLAGS|MAKEFLAGS|MFLAGS|MAKELEVEL|RUSTC_WRAPPER|RUSTDOC|REC|PWD|OLDPWD|SHLVL|_|HOSTNAME|NUM_JOBS) ;;
    OTEL_*|TRACEPARENT|TRACESTATE|BAGGAGE|DAGGER_*|_DAGGER_*) ;;
    *)
      if [ -n "$launcher" ] && [[ "$k" =~ ^($launcher)$ ]]; then continue; fi
      # Cargo puts the directory it copies finished artifacts to, the one
      # above its build directory, on a script's library path when the
      # command produces artifacts: a build does, a check does not. No step
      # holds that directory, so the script has one run under both.
      if [ "$k" = LD_LIBRARY_PATH ]; then
        value=":${kv#*=}:"; value="${value//:${OUT_DIR%%/build/*}:/:}"
        value="${value#:}"; kv="$k=${value%:}"
        [ -n "${value%:}" ] || continue
      fi
      printf '%s\0' "$kv" >> "$f.env"
      if [[ "$k" =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]]; then printf 'export %s=%q\n' "$k" "${kv#*=}"; else printf 'ENVX+=(%q)\n' "$kv"; fi;;
  esac; done
  printf 'exec env "${ENVX[@]}" %q' "$program"; printf ' %q' "$@"; echo; } > "$f"
# The run is known by everything Cargo gave it.
key=$(sha256sum < "$f" | cut -c1-32)
printf '%s\n' "$key" > "$f.key"
if [ -f "/answers/$key" ]; then
  : > "$f.served"
  cat "/answers/$key"
else
  rm -f "$f.served"
fi
