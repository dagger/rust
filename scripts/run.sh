# Run a package's test binaries and doctests as Cargo would.
#   run.sh <package> -- test <script> <out> <dependency-outputs...> -- doctest <script> "" <dependency-outputs...> ...
# A test binary runs from the package directory, with the environment Cargo
# gave its compilation. A doctest is its recorded rustdoc command. Nothing
# runs for a unit that was not compiled because of a read outside its package
# (see unit.sh). Every run is attempted; the step fails if any of them did.

set -u
package="$1"; shift
mkdir -p /res
libdir=$(rustc --print target-libdir)
failed=0

run_one() {
  local kind="$1" script="$2" out="$3"; shift 3
  local dep
  for dep in "$out" "$@"; do
    if [ -n "$dep" ] && [ -e "$dep/.outside" ]; then return 0; fi
  done
  if [ "$kind" = doctest ]; then bash "$script"; return $?; fi
  (
    eval "$(grep -E '^(export |ENVX)' "$script")"
    cd "$CARGO_MANIFEST_DIR" || exit 1
    # Cargo lets a test load the toolchain's and its dependencies' dynamic
    # libraries (a proc-macro crate's tests need the standard library's).
    LD_LIBRARY_PATH="$libdir:${LD_LIBRARY_PATH:-}"
    for dep in "$@"; do LD_LIBRARY_PATH="$dep:$LD_LIBRARY_PATH"; done
    export LD_LIBRARY_PATH
    code=0
    for exe in "$out"/*; do
      case "$exe" in *.d|*.rmeta|*.rlib|*.so|*.a) continue;; esac
      [ -f "$exe" ] && [ -x "$exe" ] || continue
      env "${ENVX[@]}" "$exe" || code=1
    done
    exit $code
  )
}

# The runs start together and their output is printed in order afterwards,
# each whole, as separate steps would have shown it.
group=(); count=0
flush() {
  if [ ${#group[@]} -ge 3 ]; then
    count=$((count + 1))
    ( run_one "${group[@]}" > "/tmp/run-$count.log" 2>&1; echo $? > "/tmp/run-$count.status" ) &
  fi
  group=()
}
for arg in "$@"; do
  if [ "$arg" = "--" ]; then flush; else group+=("$arg"); fi
done
flush
wait
for n in $(seq 1 $count); do
  cat "/tmp/run-$n.log"
  [ "$(cat "/tmp/run-$n.status" 2> /dev/null || echo 1)" = 0 ] || failed=1
done
[ $failed = 0 ] || exit 1
touch /res/ok
