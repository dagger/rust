# Stand-ins for the files Cargo plans from.
#   stub.sh [names]
# With a stub in place of each Rust source, what Cargo plans depends on file
# names, manifests, build scripts and non-Rust files, but not on the code
# being edited. A readme is there for its name alone, which Cargo gives the
# package's compilers (CARGO_PKG_README): an empty file stands for it. A
# file that is already there is left as it is, and as old as it was.

stub='#![allow(warnings)]
fn main() {}'
while IFS= read -r f; do
  [ -n "$f" ] || continue
  [ ! -e "/src/$f" ] || continue
  case "$f" in
    */) continue;;
    */*) [ -d "/src/${f%/*}" ] || mkdir -p "/src/${f%/*}";;
  esac
  case "$f" in
    *.rs) printf '%s\n' "$stub" > "/src/$f";;
    *) : > "/src/$f";;
  esac
done < "${1:-/view/stub-names}"
