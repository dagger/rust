# Report workspace symlinks independently of the Cargo plan.
set -eu
cd /src
find . -type l -print0 | while IFS= read -r -d '' file; do
  linked=$(realpath -m -- "$file")
  case "$linked" in /src/*) printf '%s\t%s\n' "${file#./}" "${linked#/src/}";; esac
done | LC_ALL=C sort
