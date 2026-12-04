# Replay a test invocation recorded by Cargo's runner or rustdoc.
#   run.sh <package> <script> <cargo-tmpdir> <dependency-outputs...>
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
bash "$script"
: > "$outcome"
