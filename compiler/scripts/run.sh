# Replay a test invocation recorded by Cargo's runner or rustdoc.
#   run.sh <package> <script> <cargo-tmpdir> <dependency-outputs...>
# The outcome file is empty for a target that passed, and holds the status
# of one that failed: the module runs that one again with the whole
# workspace, which a test may read (tests.dang).
set -eu
script="$2"
temporary="$3"
shift 3
mkdir -p /res
name=${script##*/}
outcome="/res/${name%.sh}.test"
for dep in "$@"; do
  if [ -e "$dep/.outside" ]; then
    : > "$outcome"
    exit 0
  fi
done
if [ -f /view/inputs.tar ]; then tar -xf /view/inputs.tar -C /; fi
if [ -n "$temporary" ]; then mkdir -p "$temporary"; fi
status=0
bash "$script" || status=$?
if [ "$status" = 0 ]; then : > "$outcome"; else printf '%s\n' "$status" > "$outcome"; fi
exit "$status"
