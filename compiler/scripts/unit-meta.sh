# Use the compiled /w/unit helper in --meta (quit-on-rmeta) mode when present.
if [ -x /w/unit ]; then exec /w/unit --meta "$@"; fi
exec bash /w/unit.sh "$@"
