#!/bin/sh
set -eu

jar=$1
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
cd "$(dirname "$0")"

# The green case must complete. Mutations must hit the named invariant, so a
# parser error, empty state space, JVM failure or timeout cannot pass the gate.
while read -r fault expected; do
  config="$scratch/$fault.cfg"
  log="$scratch/$fault.log"
  cat > "$config" <<CFG
SPECIFICATION Spec
CONSTANT Fault = "$fault"
INVARIANTS PlanComplete CacheSound ReuseUnchanged EmitsEveryUnit
CFG
  status=0
  java -Xmx512m -XX:+UseParallelGC -cp "$jar" tlc2.TLC -workers 1 \
    -metadir "$scratch/$fault" -config "$config" RustCache.tla > "$log" 2>&1 || status=$?
  if [ "$expected" = pass ]; then
    if [ "$status" != 0 ] || ! grep -q '^Model checking completed. No error has been found\.' "$log" ||
      ! grep -Eq '[1-9][0-9]* distinct states found, 0 states left on queue\.' "$log"; then
      cat "$log" >&2
      exit 1
    fi
    grep 'distinct states found, 0 states left on queue' "$log" | tail -1
  elif [ "$status" != 12 ] || ! grep -Eq "^Error: Invariant $expected is violated(\.| by the initial state:)$" "$log"; then
    cat "$log" >&2
    printf 'Expected %s to violate %s (TLC exit %s)\n' "$fault" "$expected" "$status" >&2
    exit 1
  fi
  printf 'PASS %s (%s)\n' "$fault" "$expected"
done <<'CASES'
none pass
missing-doctest PlanComplete
missing-binary-edge CacheSound
missing-primary CacheSound
missing-toolchain CacheSound
missing-command CacheSound
missing-source CacheSound
missing-generated CacheSound
missing-registry CacheSound
missing-fixture CacheSound
missing-runtime CacheSound
scope-in-key ReuseUnchanged
commit-in-key ReuseUnchanged
recipe-in-key ReuseUnchanged
link-in-metadata-key ReuseUnchanged
metadata-in-link-key CacheSound
CASES
