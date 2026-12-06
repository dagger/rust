#!/bin/bash
# Let Cargo tell us which commands it would run. Only build-script
# prerequisites need real compiler outputs during discovery.
set -eu
kind="$1" coverage="$2"
shift 2
export REC="/rec/actions"
mkdir -p "$REC" /t
# What a pass compiles and runs itself is reported against this moment.
: > /tmp/pass-start
report() { python3 -B /w/plan.py work "$REC" /tmp/pass-start || true; }
unsupported() {
  printf '{"supported":false,"units":[],"crates":[],"prebuilt":[]}\n' > "$REC/plan.json"
  exit 0
}
project() {
  local TIMEFORMAT="rust planner $1: %3R s"
  time python3 -B /w/plan.py "$1" "$REC" "$coverage"
}

command -v python3 >/dev/null || unsupported
if [ "$coverage" = bootstrap ]; then
  project config || unsupported
  RUSTC_WRAPPER=/w/record.sh cargo "$@" --message-format=json-render-diagnostics > "$REC/cargo.jsonl" || unsupported
  project bootstrap || unsupported
  rm -rf /t "$REC"
  mkdir -p "$REC" /t
  exit 0
fi

if [ "$coverage" = scripts ]; then
  # Third-party build scripts read nothing of the workspace. Cargo compiles
  # and runs them here over the stubs, so that a pass which sees the sources
  # finds them done: they are not built again when a source changes. What
  # they leave is archived here, once, for the compilers that read it.
  mkdir -p /prebuilt
  [ -f /boot/required ] || exit 0
  RUSTC_WRAPPER=/w/record.sh cargo "$@" --message-format=json-render-diagnostics > "$REC/cargo.jsonl" || exit 0
  touch "$REC/cargo-complete" "$REC/registry-only"
  report
  python3 -B /w/script_cache.py archive "$REC" /prebuilt
  exit 0
fi
[ -f /boot/required ] || unsupported
if [ "$coverage" = partial ] && [ -f /boot/needs-source ]; then
  touch "$REC/needs-source"
  exit 0
fi
cp -a /view/files/. /src/
if [ "$kind" = test ]; then
  # The runner captures Cargo's actual cwd, argv and environment. It
  # never starts the placeholder program. Rustdoc records its own action.
  ln -s /w/record.sh /tmp/record-runner
  ln -s /w/record.sh /tmp/record-rustdoc
  export RUSTDOC=/tmp/record-rustdoc
  shift 2
  set -- test --no-fail-fast "$@" --config 'target."cfg(all())".runner=["/tmp/record-runner"]'
fi

if ! RUSTC_WRAPPER=/w/record.sh cargo "$@" --message-format=json-render-diagnostics > "$REC/cargo.jsonl"; then
  if [ "$coverage" = partial ]; then touch "$REC/needs-source"; exit 0; fi
  unsupported
fi
touch "$REC/cargo-complete"
report
status=0
project project || status=$?
if [ "$status" = 2 ] && [ "$coverage" = partial ]; then
  touch "$REC/needs-source"
elif [ "$status" != 0 ]; then
  unsupported
fi
