#!/bin/bash
# Let Cargo tell us which commands it would run. Nothing is compiled or run
# while it plans, except the build scripts that have to see the workspace.
#   plan.sh <kind> <wave|partial|full> <cargo arguments...>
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
  printf '{"supported":false,"units":[],"crates":[],"scripts":[],"serve":[]}\n' > "$REC/wave.json"
  exit 0
}
project() {
  local TIMEFORMAT="rust planner $1: %3R s"
  time python3 -B /w/plan.py "$1" "$REC" "$coverage" /tmp/pass-start
}

command -v python3 >/dev/null || unsupported
# A pass over stubs first has Cargo ask again for what came since the last
# one. Without a lockfile the first also checks the toolchain's configuration
# as the project set it, before the recorders below are, as the step that
# fetches the dependencies otherwise has.
if [ "$coverage" = wave ]; then project begin || unsupported; fi
# The recorder says by the name it is run under what it stands in for: the
# compiler under its own, a build script under this one.
ln -sf /w/record /tmp/record-script
if [ "$kind" = test ]; then
  # The runner captures Cargo's actual cwd, argv and environment. It
  # never starts the placeholder program. Rustdoc records its own action.
  ln -sf /w/record /tmp/record-runner
  ln -sf /w/record /tmp/record-rustdoc
  export RUSTDOC=/tmp/record-rustdoc
  shift 2
  set -- test --no-fail-fast "$@" --config 'target."cfg(all())".runner=["/tmp/record-runner"]'
fi

if [ "$coverage" = wave ]; then
  # A pass over stubs, where the recorder stands in for every build script
  # and prints the answers of those that have run, each in a step of its own.
  # The plan says which can run next (wave.json); with none left to run,
  # this pass is the plan, or the start of the passes that see the workspace.
  RUSTC_WRAPPER=/w/record cargo "$@" --message-format=json-render-diagnostics > "$REC/cargo.jsonl" || unsupported
  project wave || unsupported
  exit 0
fi

# The workspace's own build scripts, and those that read it, see its files:
# Cargo builds and runs them here, over this pass's view of the workspace.
[ -f /boot/required ] || unsupported
rm -f "$REC/needs-source" "$REC/script-reads"
if [ "$coverage" = partial ] && [ -f /view/named ]; then
  export TRACE_SCRIPTS_OUT="$REC/script-reads"
else
  unset TRACE_SCRIPTS_OUT
fi
# The passes over stubs hold one at each target's root. The other Rust files
# get theirs here, where a build script may name any of them.
sh /w/stub.sh /view/rust-files
if [ "$coverage" = partial ] && [ -f /boot/needs-source ]; then
  # A library of the workspace that a build script is compiled from may
  # read any of its own Rust sources. A view that lacks them is not planned
  # over: the pass names them.
  python3 -B /w/plan.py required "$REC" /boot/needs-source || : > "$REC/needs-source"
  [ ! -f "$REC/needs-source" ] || exit 0
fi
cp -a /view/files/. /src/
if ! RUSTC_WRAPPER=/w/record cargo "$@" --message-format=json-render-diagnostics > "$REC/cargo.jsonl"; then
  if [ "$coverage" = partial ]; then
    # The planner names the sources a unit that did not compile lacked.
    python3 -B /w/plan.py failed "$REC" /tmp/pass-start || : > "$REC/needs-source"
    exit 0
  fi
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
