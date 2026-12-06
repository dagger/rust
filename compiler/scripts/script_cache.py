"""Carry the build-script units Cargo built itself from one command's planning to another's."""

import json
from pathlib import Path
import shutil
import subprocess
import sys
import tomllib

from plan import BOOTSTRAP, SOURCE, TARGET, Command
from plan_inputs import rerun_directives


def unit(out, target):
    """Cargo's split layout puts one unit's outputs and fingerprints side by side."""
    path = Path(out)
    if path.name != "out" or not path.is_relative_to(target) or ".." in path.parts:
        return None
    return path.parent.relative_to(target)


def registry_needs_workspace(manifests, runs):
    # Cargo can pass a workspace links crate's metadata to a registry build
    # script through DEP_*. A registry script can also watch a workspace path.
    for manifest in manifests.values():
        if manifest.is_relative_to(SOURCE) and tomllib.loads(manifest.read_text())["package"].get("links"):
            return True
    for message in runs:
        manifest = manifests[message["package_id"]]
        if not manifest.is_relative_to(SOURCE):
            for key, value in rerun_directives(message):
                if key == "rerun-if-changed" and (manifest.parent / value).resolve().is_relative_to(SOURCE):
                    return True
    return False


def genuine(records, target=TARGET):
    """The units a pass built for real that another may start from: each
    output directory, with the recorded command of a compile and None for a
    build script's run. Empty when the pass gives nothing usable.

    Cargo builds for real only the build scripts that see the workspace, and
    what they are compiled from that no step built. A script that ran in a
    step of its own is no unit here: every pass has its answer."""
    if not (records / "cargo-complete").is_file():
        return {}
    messages = [json.loads(line) for line in (records / "cargo.jsonl").read_text().splitlines()]
    scripts = [m for m in messages if m["reason"] == "compiler-artifact" and "custom-build" in m["target"]["kind"]]
    selected = {}
    real = set()
    commands = {}
    for marker in records.glob("*.sh.real"):
        script = marker.with_suffix("")
        commands[script] = Command.read(script.with_suffix(".sh.args"))
        real.add(commands[script].out)
    manifests = {m["package_id"]: Path(m["manifest_path"]) for m in scripts
                 if any(str(Path(p).parent) in real for p in m["filenames"])}
    runs = [m for m in messages if m["reason"] == "build-script-executed" and m["package_id"] in manifests]
    # A pass that needs a wider view did not see the workspace as it is: it
    # gives only the units of third-party packages.
    widening = (records / "needs-source").exists()
    if widening and registry_needs_workspace(manifests, runs):
        return {}
    for script, command in commands.items():
        if not widening or command.external:
            selected[command.out] = script
    for m in runs:
        if not widening or not manifests[m["package_id"]].is_relative_to(SOURCE):
            selected[m["out_dir"]] = None
    return {out: script for out, script in selected.items()
            if (key := unit(out, target)) is not None and (target / key / "fingerprint").is_dir()}


def index(records, cache, target=TARGET):
    cache.mkdir(parents=True)
    for out, script in genuine(records, target).items():
        # The target itself stays in the producer's immutable filesystem.
        destination = cache / unit(out, target)
        destination.mkdir(parents=True)
        if script is not None:
            for suffix in ("", ".args", ".env", ".real"):
                src = Path(str(script) + suffix)
                shutil.copyfile(src, destination / src.name)



def restore(cache, records, previous, target=TARGET, boot=BOOTSTRAP):
    # The receiving invocation's discovery decides which unit IDs to request.
    # Cargo validates freshness and executes any missing or dirty unit itself.
    for name in ("required", "script-runs"):
        for out in (boot / name).read_text().splitlines():
            key = unit(out, target)
            if key is None:
                continue
            saved = cache / key
            if not saved.is_dir():
                continue
            dest = target / key
            if dest.exists():
                # An earlier restore already gave this unit.
                continue
            dest.parent.mkdir(parents=True, exist_ok=True)
            subprocess.run(["cp", "-a", "--reflink=auto", previous / key, dest], check=True)
            for file in saved.glob("*.sh*"):
                shutil.copyfile(file, records / file.name)


if __name__ == "__main__":
    mode, records, cache = (sys.argv[1:] + [""])[:3]
    if mode == "index":
        index(Path(records), Path(cache))
    else:
        restore(Path(cache), Path(records), Path("/view/script-target"))
