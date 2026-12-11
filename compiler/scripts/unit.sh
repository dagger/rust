# Replay one recorded compiler command against the mounted sources.
#   unit.sh <script> <out> <tolerate-outside> <listed> <package-dir> <state> <fast-mode> <lto-dir> <dependency-outputs...>
# The diagnostics and the status file belong to the cached result, so
# warning policy can be applied without recompiling.
#
# With a state directory other than "-", the compiler keeps its incremental
# state there, as Cargo has it do for the workspace's own crates. The state
# may hold an earlier compile's: the compiler checks all of it and reuses
# what still holds, so the crate is the one a compile without it makes,
# though not byte for byte: where a query comes out as it did, the compiler
# writes what it wrote then.
#
# A crate may read files outside its own package (include!, #[path], a
# symlink). Only its package is mounted, and no stub stands in for anything
# else, so such a read fails by name. The root package is mounted without
# the directories of the others, which its own holds: a file there is
# outside it as well. With tolerate-outside=1 the step then succeeds,
# records the missing paths in /res/<unit>.status and leaves a marker in its
# output directory; dependents pass the marker on without compiling. The
# module adds the packages that own those paths to this package's inputs and
# builds again (settle in main.dang).
#
# With listed=1 the package is mounted as its manifest lists its files
# (package.include). The list is the published crate's, and may leave out a
# file that a build in place reads. Nothing tells a failure for such a file
# from another, so a unit that fails then names its own package, and is
# built again with the whole directory.

script="$1"; out="$2"; tolerate="$3"; listed="$4"; own="$5"; state="$6"; fast_mode="$7"; lto="$8"
shift 8
id=${script##*/}
status="/res/${id%.sh}.status"
mkdir -p /res "$out"
passed_on=false
for dep in "$@"; do [ -e "$dep/.outside" ] && passed_on=true; done
if $passed_on; then
  : > "$out/.outside"; : > "$status"
  exit 0
fi
if [ -f /view/inputs.tar ]; then tar -xf /view/inputs.tar -C / || exit 1; fi
# The files this unit reads of other units are mounted together in /reads.
# The command names each at the path Cargo gave it: a link stands there.
if [ -f "$script.reads" ]; then
  python3 - "$script.reads" <<'LINKS' || exit 1
import os, sys
for line in open(sys.argv[1]).read().splitlines():
    at, name = line.split("\t")
    os.makedirs(os.path.dirname(at), exist_ok=True)
    os.symlink("/reads/" + name, at)
LINKS
fi
# The command is replayed exactly as Cargo issued it: even its message
# format is part of what rustc builds a crate's identity from. Cargo asks
# for JSON messages; their rendered text is printed here instead.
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
if [ "$fast_mode" = lib ] || [ "$fast_mode" = bin ]; then
  python3 -B /w/fastc-run.py "$script" "$fast_mode" "$state" "$lto" /tmp/unit.err
  code=$?
else
  incremental=()
  [ "$state" = - ] || incremental=(-C "incremental=$state")
  bash "$script" "${incremental[@]}" 2> /tmp/unit.err
  code=$?
fi
# With incremental state the compiler names a library's objects with a
# token of its own session, the only part of the library that differs from
# one compile of the same sources to the next. The names are in the
# archive's name table and in the link metadata, each a length-prefixed
# string: the token is rewritten as zeros of its own length, so that every
# offset and length holds, and the library is the same whatever state the
# compile started from, and the units that read it stay cached.
if [ $code = 0 ] && [ "$state" != - ]; then
  for lib in "$out"/*.rlib; do
    [ -f "$lib" ] || continue
    perl -0777 -pi -e 's/\.([a-z0-9]+)\.rcgu\.o/".".("0" x length($1)).".rcgu.o"/ge' "$lib"
  done
fi
if [ $code != 0 ] && [ "$tolerate" = 1 ]; then
  # Files the compiler could not read or find: paths inside the workspace
  # that this unit was not given. The module knows whose they are. If the
  # compiler named none, symlinks of the package that lead nowhere are the
  # candidates.
  outside() {
    sort -u | while IFS= read -r abs; do
      case "$abs" in /src/*) ;; *) continue;; esac
      [ -e "$abs" ] && continue
      printf '%s\t%s\n' "${own#/src}" "${abs#/src/}"
    done
  }
  grep -o -E 'couldn.t (read|find file) `[^`]*`' /tmp/unit.err | sed 's/^[^`]*`//; s/`$//' \
    | while IFS= read -r p; do (cd /src && realpath -m -- "$p"); done | outside > /tmp/outside
  if [ ! -s /tmp/outside ]; then
    find "$own" -xtype l 2> /dev/null | while IFS= read -r l; do realpath -m -- "$l"; done | outside > /tmp/outside
  fi
  if [ ! -s /tmp/outside ] && [ "$listed" = 1 ]; then
    manifest="${own#/src}/Cargo.toml"
    printf '%s\t%s\n' "${own#/src}" "${manifest#/}" > /tmp/outside
  fi
  if [ -s /tmp/outside ]; then
    cp /tmp/outside "$status"
    : > "$out/.outside"
    exit 0
  fi
fi
render < /tmp/unit.err > /res/log 2>&1
if [ -s /res/log ]; then cat /res/log >&2; fi
case "$own" in
  /src|/src/*)
    warnings=$(grep -c '^{"$message_type":"diagnostic".*"level":"warning"' /tmp/unit.err)
    printf 'warnings=%s\n' "$warnings" > "$status";;
  *) : > "$status";;
esac
exit "$code"
