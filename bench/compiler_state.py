"""Compare rustc's saved work at HEAD and after the previous ripgrep edit.

Run with Python 3 and Cargo in the pinned Rust image. The argument is a
ripgrep clone. All builds and edits take place in a temporary checkout.
"""
import argparse
import json
import os
from pathlib import Path
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import time


def measure(clone, rounds):
    revision = "6892bc2b7efe5909cbbeec8f757ed2c4c76b1d30"
    edits = ["main", "run", "search", "search_parallel", "files", "files_parallel"]
    rows = []
    with tempfile.TemporaryDirectory() as temp:
        work = Path(temp)
        source, target = work / "src", work / "target"
        subprocess.run(["git", "clone", "-q", "--no-checkout", str(clone), str(source)], check=True)
        subprocess.run(["git", "-C", str(source), "checkout", "-q", "--detach", revision], check=True)
        env = dict(os.environ, CARGO_INCREMENTAL="1", CARGO_TARGET_DIR=str(target))
        cargo = ["cargo", "build", "--locked", "--bin", "rg"]
        build = subprocess.run([*cargo, "-vv"], env=env, cwd=source, capture_output=True, text=True, check=True)
        command = next(line for line in build.stderr.splitlines() if "--crate-name rg " in line and "incremental=" in line)
        inc = Path(re.search(r"-C incremental=([^ '\x60]+)", command)[1])
        slot, = inc.glob("rg-*")
        checkout = source / "crates/core/main.rs"
        original = checkout.read_text()
        head, previous = work / "head", work / "previous"
        shutil.copytree(slot, head)

        def check_binary():
            result = subprocess.check_output([target / "debug/rg", "--no-config", "-o", "fn main", checkout], cwd=source)
            if result != b"fn main\n":
                raise ValueError(f"edited binary printed {result!r}")

        check_binary()
        for run in range(rounds):
            content = original
            shutil.copytree(head, previous)
            for i, name in enumerate(edits):
                content, count = re.subn(rf"(?m)^(fn {name}\([^\n]*\{{)$",
                                         rf"\1\n    std::hint::black_box({i + 1}u32);", content)
                if count != 1:
                    raise ValueError(f"expected one function named {name}")
                checkout.write_text(content)
                seeds = [("HEAD", head), ("previous edit", previous)]
                for label, seed in (reversed(seeds) if (i + run) % 2 else seeds):
                    shutil.rmtree(slot)
                    shutil.copytree(seed, slot)
                    # Cargo must launch rustc for each half of the pair.
                    checkout.touch()
                    start = time.monotonic()
                    build = subprocess.run([*cargo, "--offline"], cwd=source, env=env,
                                           text=True, capture_output=True, check=True)
                    elapsed = time.monotonic() - start
                    compiled = re.findall(r"(?m)^\s*Compiling (\S+)", build.stderr)
                    if compiled != ["ripgrep"]:
                        raise ValueError(f"unexpected crates built: {compiled}")
                    check_binary()
                    rows.append(dict(round=run, edit=name, seed=label, seconds=elapsed))
                    if seed == previous:
                        shutil.rmtree(previous)
                        shutil.copytree(slot, previous)
            shutil.rmtree(previous)
    return {"revision": revision, "rustc": subprocess.check_output(["rustc", "-V"], text=True).strip(),
            "rounds": rounds, "observations": rows,
            "median_after_first_edit": {label: statistics.median(r["seconds"] for r in rows
                                                                  if r["seed"] == label and r["edit"] != edits[0])
                                        for label in ("HEAD", "previous edit")}}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("clone", type=Path)
    parser.add_argument("--rounds", type=int, default=3)
    args = parser.parse_args()
    if args.rounds < 1:
        parser.error("--rounds must be positive")
    try:
        result = measure(args.clone.resolve(), args.rounds)
    except subprocess.CalledProcessError as error:
        if error.stderr:
            print(error.stderr, file=sys.stderr)
        raise
    print(json.dumps(result, indent=2))
