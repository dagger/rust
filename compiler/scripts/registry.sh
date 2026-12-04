set -eu
# Ask this Cargo version where it puts an exact crate archive. Sources
# with mirrors or other registry settings use Cargo's normal downloads.
name="$1" version="$2"
cargo info --registry crates-io "$name@$version" >/dev/null
archives=("${CARGO_HOME:-/usr/local/cargo}"/registry/cache/*/"$name-$version.crate")
if [ "${#archives[@]}" != 1 ] || [ ! -f "${archives[0]}" ]; then exit 1; fi
printf '%s\n' "${archives[0]%/*}"
