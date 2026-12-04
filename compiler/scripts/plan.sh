#!/bin/bash
# Let Cargo tell us which commands it would run. Only build-script
# prerequisites need real compiler outputs during discovery.
set -eu
kind="$1" coverage="$2"
shift 2
export REC="/rec/actions"
mkdir -p "$REC" /t
unsupported() {
  printf '{"supported":false,"units":[],"crates":[]}\n' > "$REC/plan.json"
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
status=0
project project || status=$?
if [ "$status" = 2 ] && [ "$coverage" = partial ]; then
  touch "$REC/needs-source"
elif [ "$status" != 0 ]; then
  unsupported
fi
