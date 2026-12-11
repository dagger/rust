#!/bin/sh
# Archive the trees of the commits a changed crate's incremental state may
# start from: HEAD, for an edit of the working tree, and HEAD's first
# parent, for a build of a commit just made or checked out. The state only
# speeds a compile up: what it starts from never keys it.
#   seed.sh <HEAD's archive> <its parent's archive> <the workspace's manifests>
# (run in the repository)
# A commit is archived only where its manifests, lockfile and Cargo and
# toolchain configuration are those of the workspace, file for file: it then
# plans the same dependencies, so a crate compiled there reads what it reads
# here, but for its own sources. An archive is empty otherwise, or without
# the commit, as in a repository with no commits.
head="$1" parent="$2" manifests="$3"
: > "$head"
: > "$parent"
git() { command git -c safe.directory='*' "$@"; }
(cd "$manifests" && find . -type f | sed 's|^\./||' | LC_ALL=C sort) > /tmp/here
# Files are archived with the modes the workspace's own checkout gave its
# files, which follow the umask of whoever checked it out: a file's mode is
# part of what keys a step that reads it. Dated by the commit, an archive is
# the same on every run.
mode=$(stat -c %a "$manifests/Cargo.toml") || exit 0
umask=$(printf '%03o' $(( 0666 & ~0$mode )))
archive() {
  rev=$(git rev-parse --verify -q "$1^{commit}") || return 0
  # Contents are compared, not modes: a tool may write the lockfile with
  # its own.
  git ls-tree -r --name-only "$rev" \
    | grep -E '^Cargo\.lock$|(^|/)(Cargo\.toml|rust-toolchain|rust-toolchain\.toml)$|(^|/)\.cargo/' \
    | LC_ALL=C sort > /tmp/there
  cmp -s /tmp/here /tmp/there || return 0
  while IFS= read -r file; do
    git cat-file blob "$rev:$file" | cmp -s - "$manifests/$file" || return 0
  done < /tmp/here
  git -c tar.umask="$umask" archive --format=tar "$rev" > "$2" || : > "$2"
}
archive HEAD "$head"
archive HEAD^ "$parent"
