#!/bin/sh
# Probe the toolchain image once (cached by Dagger) for fastc Mode B support:
#   1. Resolve rustc commit hash, LLVM version, host triple, and bundled rust-lld.
#   2. Verify `-C no-prepopulate-passes -C passes=thinlto-pre-link<O1> -C linker-plugin-lto`.
# Writes shell-sourceable assignments to $1.

out="$1"
commit="unknown"
llvm=""
host=""

while IFS= read -r line; do
  case "$line" in
    "commit-hash:"*) commit=$(printf '%s' "${line#commit-hash:}" | tr -d ' \t\r') ;;
    "LLVM version:"*) llvm=$(printf '%s' "${line#LLVM version:}" | tr -d ' \t\r') ;;
    "host:"*) host=$(printf '%s' "${line#host:}" | tr -d ' \t\r') ;;
  esac
done <<EOF
$(rustc -vV 2>/dev/null)
EOF

sysroot=$(rustc --print sysroot 2>/dev/null || true)
rust_lld=""
if [ -n "$sysroot" ] && [ -n "$host" ]; then
  candidate="$sysroot/lib/rustlib/$host/bin/rust-lld"
  if [ -f "$candidate" ]; then
    rust_lld="$candidate"
  fi
fi

probe_ok=0
if [ -n "$rust_lld" ]; then
  if printf 'pub fn _fastc_probe() -> u32 { 1 }\n' | rustc \
      --crate-name _fastc_probe \
      --crate-type rlib \
      -C opt-level=2 \
      -C no-prepopulate-passes \
      -C 'passes=thinlto-pre-link<O1>' \
      -C linker-plugin-lto \
      - -o /tmp/_fastc_probe.rlib >/dev/null 2>&1; then
    probe_ok=1
  fi
  rm -f /tmp/_fastc_probe.rlib
fi

cat > "$out" <<EOF
FASTC_PROBE_OK=$probe_ok
FASTC_RUSTC_COMMIT='$commit'
FASTC_LLVM_VERSION='$llvm'
FASTC_HOST_TRIPLE='$host'
FASTC_RUST_LLD='$rust_lld'
EOF
