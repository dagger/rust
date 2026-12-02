# Workspace crates: the same Cargo command, recorded over stub sources, then
# indexed as plan.json in the kind's record directory. Touching the sources makes Cargo run, and so
# record, every workspace unit while third-party crates stay fresh.

set -eu
kind="$1"; shift
cp -a /view/files/. /src/
find /src -type f \( -name '*.rs' -o -name Cargo.toml \) -exec touch {} +
export REC=/rec/$kind
mkdir -p "$REC"
# Whatever is written under the target directory from here on is the plan's
# own; what is older is the dependency layer's.
: > /tmp/plan-start
RUSTC_WRAPPER=/w/record.sh cargo "$@" --message-format=json-render-diagnostics > "$REC/cargo.jsonl"
if [ "$kind" = test ]; then
  shift 2
  # A workspace without a library has no doctests; Cargo calls that an error.
  RECORD_AS=rustdoc RUSTDOC=/w/record.sh cargo test --doc "$@" > "$REC/doctest.log" 2>&1 \
    || grep -q "no library targets found" "$REC/doctest.log" \
    || { cat "$REC/doctest.log" >&2; exit 1; }
fi
# Which executables are tests is Cargo's to say: a test target built
# without the harness is compiled like any binary. Its build messages name
# each test executable; the directory it is in identifies the unit.
grep '"reason":"compiler-artifact"' "$REC/cargo.jsonl" | grep '"executable":"/' \
  | grep -E '"test":true|"kind":\["test"\]' | grep -o '"executable":"[^"]*"' | cut -d'"' -f4 \
  | while IFS= read -r exe; do dirname "$exe"; done | sort -u > /tmp/test-outs || true
# What follows reads each recorded command once and uses the shell's own
# string handling: a workspace of a few hundred crates has that many commands,
# and a process started per pair of them would take minutes.

# One recorded command's fields, into variables.
read_unit() {
  content=$(< "$1")
  last=${content##*$'\n'}
  out=""; name=""; dir=""; bin=""; package=""; doc=false
  [[ $last =~ --out-dir\ ([^ ]+) ]] && out=${BASH_REMATCH[1]}
  [[ $last =~ --crate-name\ ([A-Za-z_0-9]+) ]] && name=${BASH_REMATCH[1]}
  [[ $content =~ export\ CARGO_MANIFEST_DIR=([^$'\n']*) ]] && dir=${BASH_REMATCH[1]}
  [[ $content =~ export\ CARGO_BIN_NAME=([^$'\n']*) ]] && bin=${BASH_REMATCH[1]}
  [[ $content =~ export\ CARGO_PKG_NAME=([^$'\n']*) ]] && package=${BASH_REMATCH[1]}
  [[ $content == "# kind: rustdoc"* ]] && doc=true
  return 0
}

# Units: the workspace's crates, and the registry crates whose command reads
# a unit's output, in turn.
units=""; registry=""
: > /tmp/unit-outs
for f in "$REC"/*.sh; do
  # Not Cargo's own commands (see record.sh).
  case "$f" in */probe-*) continue;; esac
  read_unit "$f"
  [ -n "$name" ] || continue
  case "$name" in build_script_*|___) continue;; esac
  case "$last" in
    *"/registry/src/"*|*"/cargo/git/checkouts/"*) registry="$registry $f";;
    *) units="$units $f"; [ -z "$out" ] || echo "$out" >> /tmp/unit-outs;;
  esac
done
external=" "; grew=true
while $grew && [ -s /tmp/unit-outs ] && [ -n "$registry" ]; do
  grew=false
  for f in $(grep -l -F -f /tmp/unit-outs $registry || true); do
    case "$external" in *" $f "*) continue;; esac
    external="$external$f "; grew=true
    read_unit "$f"
    [ -z "$out" ] || echo "$out" >> /tmp/unit-outs
  done
done
units="$units$external"

declare -A unit_out unit_name unit_dir unit_package unit_kind unit_text unit_deps unit_json published
declare -A test_out
while IFS= read -r o; do test_out[$o]=1; done < /tmp/test-outs
supported=true
declare -A seen
for f in $units; do
  read_unit "$f"
  unit_out[$f]=$out; unit_name[$f]=$name; unit_dir[$f]=$dir; unit_package[$f]=$package; unit_text[$f]=$content
  if $doc; then
    unit_kind[$f]=doctest
  elif [ -n "$out" ] && [ -n "${test_out[$out]:-}" ]; then
    unit_kind[$f]=test
  else
    case "$last" in *" --test "*) unit_kind[$f]=test;; *) unit_kind[$f]=lib;; esac
  fi
  if [ -n "$out" ]; then
    # Every unit needs an output directory of its own (Cargo 1.91+).
    case "$out" in */build/*/out) ;; *) supported=false; echo "no output directory of its own: $f ($out)" >&2;; esac
    [ -z "${seen[$out]:-}" ] || { supported=false; echo "shares its output directory: $f ($out)" >&2; }
    seen[$out]=1
    # Where Cargo publishes a binary: integration tests reach it by that
    # path, through CARGO_BIN_EXE_*.
    if [ -n "$bin" ] && [ "${unit_kind[$f]}" = lib ]; then published["${out%%/build/*}/$bin"]=$out; fi
  fi
done
# Without an output directory per unit there is nothing to plan; the
# module then runs one Cargo command per action.
if ! $supported; then printf '{"supported":false,"units":[]}' > "$REC/plan.json"; tar -cf /plan.tar -T /dev/null; exit 0; fi

for f in $units; do
  out=${unit_out[$f]}; content=${unit_text[$f]}
  # A unit depends on the units whose output directory its command names,
  # and on the binaries it reaches through CARGO_BIN_EXE_*.
  deps=""; dsep=""; list=""
  for g in $units; do
    o=${unit_out[$g]}
    [ -n "$o" ] && [ "$g" != "$f" ] || continue
    if [[ $content == *"$o"* ]]; then deps="$deps$dsep\"$o\""; dsep=","; list="$list $o"; fi
  done
  while IFS= read -r line; do
    case "$line" in *CARGO_BIN_EXE_*=*) ;; *) continue;; esac
    path=${line##*=}; path=${path%)}
    o=${published[$path]:-}
    if [ -n "$o" ] && [ "$o" != "$out" ]; then
      case " $list " in *" $o "*) ;; *) deps="$deps$dsep\"$o\""; dsep=","; list="$list $o";; esac
    fi
  done <<< "$content"
  finals=""; fsep=""
  if [ "${unit_kind[$f]}" = lib ] && [ -n "$out" ]; then
    hash=${out%/out}; hash=${hash##*/}
    bin=""; [[ $content =~ export\ CARGO_BIN_NAME=([^$'\n']*) ]] && bin=${BASH_REMATCH[1]}
    for p in "$out"/*; do
      [ -f "$p" ] || continue
      b=${p##*/}
      case "$b" in *.d|*.rmeta) continue;; esac
      # Where the compiler wrote hashed names, an unhashed file is
      # Cargo's own link to one of them, which a replay does not remake.
      case "$b" in *"-$hash"*) ;; *) if compgen -G "$out/*-$hash*" > /dev/null; then continue; fi;; esac
      final="${out%%/build/*}/${b/-$hash/}"
      # A binary is published under its target name, which may hold
      # dashes where the crate name has underscores.
      case "$b" in *.*) ;; *) if [ -n "$bin" ] && [ ! -f "$final" ]; then final="${out%%/build/*}/$bin"; fi;; esac
      if [ -f "$final" ]; then finals="$finals$fsep[\"$final\",\"$b\"]"; fsep=","; fi
    done
  fi
  unit_deps[$f]=$list
  case "$external" in *" $f "*) outside=true;; *) outside=false;; esac
  printf -v "unit_json[$f]" '{"name":"%s","package":"%s","script":"%s","dir":"%s","out":"%s","kind":"%s","deps":[%s],"finals":[%s],"external":%s}' \
    "${unit_name[$f]}" "${unit_package[$f]}" "$f" "${unit_dir[$f]}" "$out" "${unit_kind[$f]}" "$deps" "$finals" "$outside"
done
# Units in dependency order. Cargo's start order is not one: it may start
# an integration test before the binary that test runs.
sep=""; printf '{"supported":%s,"units":[' "$supported" > "$REC/plan.json"
pending="$units"; emitted=" "
while [ -n "$pending" ]; do
  later=""; progressed=false
  for f in $pending; do
    ready=true
    for d in ${unit_deps[$f]}; do case "$emitted" in *" $d "*) ;; *) ready=false;; esac; done
    if $ready; then
      printf '%s%s' "$sep" "${unit_json[$f]}" >> "$REC/plan.json"; sep=","
      emitted="$emitted${unit_out[$f]} "; progressed=true
    else
      later="$later $f"
    fi
  done
  if ! $progressed; then echo "dependency cycle among recorded units:$later" >&2; exit 1; fi
  pending="$later"
done
printf ']}' >> "$REC/plan.json"
# What the plan adds to the dependency layer, as one archive that depends
# only on names and contents: the units' recorded commands and their
# index, and the files written under the target directory since the
# dependency layer (build-script output above all).
for f in "$REC"/*.sh; do case " $units " in *" $f "*) ;; *) rm -f "$f";; esac; done
# Symlinks of the workspace and where they lead, known before anything is
# compiled: a package that holds one reads from wherever it points.
(cd /view/files && find . -type l) | while IFS= read -r link; do
  target=$(realpath -m -- "/src/${link#./}")
  case "$target" in /src/*) printf '%s\t%s\n' "${link#./}" "${target#/src/}";; esac
done | LC_ALL=C sort > "$REC/links"
find "$REC" -maxdepth 1 -type f ! -name '*.sh' ! -name plan.json ! -name links -delete
rm -f "$REC"/probe-*.sh
{ find "$REC" -type f
  find /t -type f -newer /tmp/plan-start ! -path '*/.fingerprint/*' ! -path '*/fingerprint/*' ! -path '*/incremental/*' \
    ! -name '*.d' ! -name .rustc_info.json ! -name .cargo-lock ! -name CACHEDIR.TAG
} | LC_ALL=C sort > /tmp/plan-files
tar --no-recursion --mtime=@0 --owner=0 --group=0 --numeric-owner -cf /plan.tar -T /tmp/plan-files
