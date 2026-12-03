# Run one test target with the recorded Cargo environment.
#   run.sh <package> <test|doctest> <script> <out> <dependency-outputs...>

set -eu
package="$1" kind="$2" script="$3" out="$4"
shift 4
mkdir -p /res
for dep in "$out" "$@"; do
  # Wait for the next planning pass if a dependency needs another source mount.
  if [ -n "$dep" ] && [ -e "$dep/.outside" ]; then
    touch /res/ok
    exit 0
  fi
done

if [ "$kind" = doctest ]; then
  bash "$script"
else
  eval "$(grep -E '^(export |ENVX)' "$script")"
  cd "$CARGO_MANIFEST_DIR"
  # Cargo exposes the toolchain's and dependencies' dynamic libraries.
  LD_LIBRARY_PATH="$(rustc --print target-libdir):${LD_LIBRARY_PATH:-}"
  for dep in "$@"; do LD_LIBRARY_PATH="$dep:$LD_LIBRARY_PATH"; done
  export LD_LIBRARY_PATH
  found=false
  for exe in "$out"/*; do
    case "$exe" in *.d|*.rmeta|*.rlib|*.so|*.a) continue;; esac
    [ -f "$exe" ] && [ -s "$exe" ] && [ -x "$exe" ] || continue
    found=true
    env "${ENVX[@]}" "$exe"
  done
  if ! $found; then
    printf 'error: no runnable test binary for %s in %s\n' "$package" "$out" >&2
    exit 1
  fi
fi
touch /res/ok
