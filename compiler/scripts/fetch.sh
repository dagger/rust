#!/bin/sh
# Download the sources Cargo.lock pins, and note what they alone decide for
# every command's plan (plan.py survey). What fails here is left to the first
# planning pass: it starts as it does without a lockfile, and reports it.
#   fetch.sh <cargo fetch arguments...>
cargo fetch --locked "$@" || exit 0
! command -v python3 >/dev/null || python3 -B /w/plan.py survey /boot || :
