# Stand-ins for the files Cargo plans from. With a stub in place of each
# Rust source, what Cargo plans depends on file names, manifests, build
# scripts and non-Rust files, but not on the code being edited. A readme is
# there for its name alone, which Cargo gives the package's compilers
# (CARGO_PKG_README): an empty file stands for it.

printf '#![allow(warnings)]\nfn main() {}\n' > /w/stub.rs
while IFS= read -r f; do
  [ -n "$f" ] || continue
  mkdir -p "/src/$(dirname "$f")"
  case "$f" in
    */) ;;
    *.rs) cp /w/stub.rs "/src/$f";;
    *) : > "/src/$f";;
  esac
done < /view/stub-names
