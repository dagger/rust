#!/bin/bash
# Run a build script as Cargo started it, in a step of its own.
#   script-run.sh <recorded command> <OUT_DIR> <package directory>
# The step leaves what the script printed, which Cargo reads in its place
# while planning, and an archive of its output directory, which the
# compilers that read it mount. A script that failed here, or that watches
# a path of the workspace, is left to the planning passes that see it.
script="$1"; out="$2"; directory="$3"
mkdir -p /res "$out"
if [ -f /view/inputs.tar ]; then tar -xf /view/inputs.tar -C / || exit 1; fi
export NUM_JOBS="$(nproc)"
bash "$script" > /res/stdout
code=$?
if [ "$code" = 0 ]; then
  while IFS= read -r watched; do
    case "$(cd "$directory" && realpath -m -- "$watched")/" in /src/*) code=workspace;; esac
  done < <(sed -n -E 's/^cargo::?rerun-if-changed=//p' /res/stdout)
fi
if [ "$code" = 0 ]; then
  tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner -cf /res/out.tar -C / "${out#/}" || exit 1
fi
printf '%s\n' "$code" > /res/status
