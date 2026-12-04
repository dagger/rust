# Replay one recorded compiler command against the mounted sources.
#   unit.sh <script> <out> <mode> <incremental> <tolerate-outside> <base-dir> <package-dir> <dependency-outputs...>
#   mode strict:   fail with the compiler's own output.
#   mode tolerant: always succeed. Used for the base tree.
# The diagnostics and the status file belong to the cached result, so
# warning policy can be applied without recompiling.
#   incremental=1 adds rustc's incremental directory at /incr.
#   base-dir, when not empty, is filled from /view/base.tar first.
#
# A crate may read files outside its own package (include!, #[path], a
# symlink). Only its package is mounted, and no stub stands in for anything
# else, so such a read fails by name. With tolerate-outside=1 the step then
# succeeds, records the missing paths in /res/<unit>.status and leaves
# a marker in its output directory; dependents pass the marker on without
# compiling. The module adds the packages that own those paths to this
# package's inputs and builds again (settle in main.dang).

script="$1"; out="$2"; mode="$3"; incremental="$4"; tolerate="$5"; base="$6"; own="$7"
shift 7
id=${script##*/}
status="/res/${id%.sh}.status"
mkdir -p /res "$out"
passed_on=false
for dep in "$@"; do [ -e "$dep/.outside" ] && passed_on=true; done
if $passed_on; then
  : > "$out/.outside"; : > "$status"
  printf '0\n' > /res/exit
  exit 0
fi
if [ -n "$base" ]; then mkdir -p "$base"; tar -xf /view/base.tar -C "$base"; fi
if [ -f /view/inputs.tar ]; then tar -xf /view/inputs.tar -C / || exit 1; fi
# The command is replayed exactly as Cargo issued it: even its message
# format is part of what rustc builds a crate's identity from. Cargo asks
# for JSON messages; their rendered text is printed here instead.
if [ "$incremental" = 1 ]; then
  mkdir -p /incr
  sed '$ s#$# -C incremental=/incr#' "$script" > /tmp/unit.sh
  script=/tmp/unit.sh
fi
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
bash "$script" 2> /tmp/unit.err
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
    cp /tmp/outside "$status"
    : > "$out/.outside"
    printf '0\n' > /res/exit
    exit 0
  fi
fi
render < /tmp/unit.err > /res/log 2>&1
printf '%s\n' "$code" > /res/exit
if [ -s /res/log ]; then cat /res/log >&2; fi
case "$own" in
  /src|/src/*)
    warnings=$(grep -c '^{"$message_type":"diagnostic".*"level":"warning"' /tmp/unit.err)
    printf 'warnings=%s\n' "$warnings" > "$status";;
  *) : > "$status";;
esac
if [ "$mode" = strict ] && [ $code != 0 ]; then exit "$code"; fi
