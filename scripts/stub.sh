# Stand-in for a Rust file. With stubs in place of the sources, what Cargo
# plans depends on file names, manifests, build scripts and non-Rust files,
# but not on the code being edited.

printf '#![allow(warnings)]\nfn main() {}\n' > /w/stub.rs
while IFS= read -r f; do
  [ -n "$f" ] || continue
  mkdir -p "/src/$(dirname "$f")"
  cp /w/stub.rs "/src/$f"
done < /view/rust-files
