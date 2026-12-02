# Print what the compiler said about every unit, whether it was compiled now
# or its result came from the cache, and fail if a unit failed. With
# deny=1, also fail if a unit has warnings.
#   report.sh <deny>

deny="$1"; rc=0; warned=0
for d in /report/*/; do
  [ -s "$d/log" ] && cat "$d/log" >&2
  [ "$(cat "$d/status" 2> /dev/null || echo 1)" = 0 ] || rc=1
  [ "$(cat "$d/warnings" 2> /dev/null || echo 0)" = 0 ] || warned=1
done
[ $rc = 0 ] || exit $rc
if [ "$deny" = 1 ] && [ $warned = 1 ]; then
  echo "error: warnings are denied (denyWarnings)" >&2
  exit 1
fi
mkdir -p /res
: > /res/done
