# One archive per package directory of the base tree, at /packs/<dir>/pack.tar.
# The root package's archive leaves the other members out. Like the views,
# each archive depends only on names, modes and contents, so it is keyed by
# content: the same package in two commits is the same input.

set -eu
cd /in
excludes=""
for m in "$@"; do excludes="$excludes --exclude=./$m"; done
mkdir -p /packs
tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner $excludes -cf /packs/pack.tar .
for m in "$@"; do
  mkdir -p "/packs/$m"
  if [ -d "$m" ]; then
    tar -C "$m" --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner -cf "/packs/$m/pack.tar" .
  else
    tar -cf "/packs/$m/pack.tar" -T /dev/null
  fi
done
