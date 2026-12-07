#!/bin/sh
# Archive the trees of the commits the workspace's incremental state starts
# from. The base is the last commit on HEAD's first-parent line that changed
# what decides the third-party crates (Cargo manifests, the lockfile, Cargo
# and toolchain configuration). Every commit since plans the same
# dependencies, so a crate compiled there reads what it reads here, but for
# its own sources. HEAD, where it is not the base, is one of those commits:
# the one an edit in the working tree starts from. Each archive is empty
# without its commit, as in a repository with no commits.
#   base.sh <archive> <HEAD's archive> <the workspace's manifests>
# (run in the repository)
# The manifests are those of the workspace as it is now; a base must have
# the same, file for file, or there is none.
archive="$1" head="$2" manifests="$3"
: > "$archive"
: > "$head"
base=$(git -c safe.directory='*' log -1 --first-parent --format=%H HEAD -- \
  Cargo.lock '*Cargo.toml' '*rust-toolchain' '*rust-toolchain.toml' '*.cargo/*' 2> /dev/null) || exit 0
[ -n "$base" ] || exit 0
# Uncommitted changes to them plan other dependencies than the base did.
# Contents are compared, not modes: a tool may write the lockfile with its
# own.
(cd "$manifests" && find . -type f | sed 's|^\./||' | LC_ALL=C sort) > /tmp/here
git -c safe.directory='*' ls-tree -r --name-only "$base" \
  | grep -E '(^|/)(Cargo\.toml|Cargo\.lock|rust-toolchain|rust-toolchain\.toml)$|(^|/)\.cargo/' \
  | LC_ALL=C sort > /tmp/there
cmp -s /tmp/here /tmp/there || exit 0
while IFS= read -r file; do
  git -c safe.directory='*' cat-file blob "$base:$file" | cmp -s - "$manifests/$file" || exit 0
done < /tmp/here
# Files are archived with the modes the workspace's own checkout gave its
# files, which follow the umask of whoever checked it out: a file's mode is
# part of what keys a step that reads it. Dated by the commit, the archive
# is the same on every run.
mode=$(stat -c %a "$manifests/Cargo.toml") || exit 0
umask=$(printf '%03o' $(( 0666 & ~0$mode )))
git -c safe.directory='*' -c tar.umask="$umask" archive --format=tar "$base" > "$archive" || { : > "$archive"; exit 0; }
[ "$(git -c safe.directory='*' rev-parse HEAD)" = "$base" ] && exit 0
git -c safe.directory='*' -c tar.umask="$umask" archive --format=tar HEAD > "$head" || : > "$head"
