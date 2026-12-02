# Replay one recorded compiler command against the mounted sources.
#   unit.sh <script> <mode> <incremental> <tolerate-outside> <base-dir> <package-dir> <dependency-outputs...>
#   mode strict:   fail with the compiler's own output.
#   mode tolerant: always succeed. Used for the base tree.
# Either way the diagnostics, their number of warnings and the exit status
# are kept in /res, as part of the step's result: report.sh prints them for
# every unit, so a cached unit's warnings are reported like any other's.
#   incremental=1 adds rustc's incremental directory at /incr.
#   base-dir, when not empty, is filled from /view/base.tar first.
#
# A crate may read files outside its own package (include!, #[path], a
# symlink). Only its package is mounted, and no stub stands in for anything
# else, so such a read fails by name. With tolerate-outside=1 the step then
# succeeds, records the missing paths in /res/out/outside-<unit> and leaves
# a marker in its output directory; dependents pass the marker on without
# compiling. The module adds the packages that own those paths to this
# package's inputs and builds again (settle in main.dang).

script="$1"; mode="$2"; incremental="$3"; tolerate="$4"; base="$5"; own="$6"
shift 6
id=$(basename "$script" .sh)
out=$(tail -n 1 "$script" | grep -o -- '--out-dir [^ ]*' | cut -d' ' -f2)
mkdir -p /res/out "$out"
passed_on=false
for dep in "$@"; do [ -e "$dep/.outside" ] && passed_on=true; done
if $passed_on; then
  : > "$out/.outside"; : > /res/log; echo 0 > /res/warnings; echo 0 > /res/status; : > /res/done
  exit 0
fi
if [ -n "$base" ]; then mkdir -p "$base"; tar -xf /view/base.tar -C "$base"; fi
# The command is replayed exactly as Cargo issued it: even its message
# format is part of what rustc builds a crate's identity from. Cargo asks
# for JSON messages; their rendered text is printed here instead.
cp "$script" /tmp/unit.sh
if [ "$incremental" = 1 ]; then mkdir -p /incr; sed -i '$ s#$# -C incremental=/incr#' /tmp/unit.sh; fi
render() {
  while IFS= read -r line; do
    case "$line" in
      '{"$message_type":"diagnostic"'*)
        text=$(printf '%s' "$line" | sed -n 's/.*"rendered":"\(.*\)"}$/\1/p')
        [ -n "$text" ] && printf '%b' "$text";;
      '{"$message_type"'*) ;;
      *) printf '%s\n' "$line";;
    esac
  done
}
bash /tmp/unit.sh 2> /tmp/unit.err
code=$?
if [ $code != 0 ] && [ "$tolerate" = 1 ]; then
  # Files the compiler could not read or find: paths inside the workspace
  # but outside this package. If it named none, symlinks of the package
  # that lead nowhere are the candidates.
  outside() {
    sort -u | while IFS= read -r abs; do
      case "$abs" in "$own"/*) continue;; /src/*) ;; *) continue;; esac
      [ -e "$abs" ] && continue
      printf '%s\t%s\n' "${own#/src}" "${abs#/src/}"
    done
  }
  grep -o -E 'couldn.t (read|find file) `[^`]*`' /tmp/unit.err | sed 's/^[^`]*`//; s/`$//' \
    | while IFS= read -r p; do (cd /src && realpath -m -- "$p"); done | outside > /tmp/outside
  if [ ! -s /tmp/outside ]; then
    find "$own" -xtype l 2> /dev/null | while IFS= read -r l; do realpath -m -- "$l"; done | outside > /tmp/outside
  fi
  if [ -s /tmp/outside ]; then
    cp /tmp/outside "/res/out/outside-$id"
    : > "$out/.outside"; : > /res/log; echo 0 > /res/warnings; echo 0 > /res/status; : > /res/done
    exit 0
  fi
fi
render < /tmp/unit.err > /res/log 2>&1
grep -c '^{"$message_type":"diagnostic".*"level":"warning"' /tmp/unit.err > /res/warnings
echo $code > /res/status
if [ "$mode" = strict ] && [ $code != 0 ]; then cat /res/log >&2; exit $code; fi
: > /res/done
