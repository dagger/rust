"""Carry genuine build-script units between Cargo invocations on an immutable target."""

import json
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tomllib

from plan import BOOTSTRAP, SOURCE, TARGET, Command, archive_name, stable, values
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
    build script's run. Empty when the pass gives nothing usable."""
    if not (records / "cargo-complete").is_file():
        return {}
    messages = [json.loads(line) for line in (records / "cargo.jsonl").read_text().splitlines()]
    scripts = [m for m in messages if m["reason"] == "compiler-artifact" and "custom-build" in m["target"]["kind"]]
    manifests = {m["package_id"]: Path(m["manifest_path"]) for m in scripts}
    runs = [m for m in messages if m["reason"] == "build-script-executed" and m["package_id"] in manifests]
    # A pass that did not see the workspace as it is gives only the units of
    # third-party packages: one that needs a wider view, or one over stubs.
    widening = (records / "needs-source").exists() or (records / "registry-only").exists()
    if widening and registry_needs_workspace(manifests, runs):
        return {}
    selected = {}
    real = set()
    for marker in records.glob("*.sh.real"):
        script = marker.with_suffix("")
        cmd = Command.read(script.with_suffix(".sh.args"))
        real.add(cmd.out)
        if not widening or not cmd.package_dir.is_relative_to(SOURCE):
            selected[cmd.out] = script
    # A successful Cargo invocation can still have run a recording stub if
    # its graph changed after discovery. Such a run is never a usable result.
    if any(not any(str(Path(p).parent) in real for p in m["filenames"]) for m in scripts):
        return {}
    for m in runs:
        if not widening or not manifests[m["package_id"]].is_relative_to(SOURCE):
            selected[m["out_dir"]] = None
    return {out: script for out, script in selected.items()
            if (key := unit(out, target)) is not None and (target / key / "fingerprint").is_dir()}


def index(records, cache, target=TARGET):
    cache.mkdir(parents=True)
    selected = genuine(records, target)
    if selected and (records / "registry-only").exists():
        # What the pass over the registry alone gives is archived too
        # (archive): a unit restored from here can be read from there.
        (cache / ".archived").touch()
    for out, script in selected.items():
        # The target itself stays in the producer's immutable filesystem.
        destination = cache / unit(out, target)
        destination.mkdir(parents=True)
        if script is not None:
            for suffix in ("", ".args", ".env", ".real"):
                src = Path(str(script) + suffix)
                shutil.copyfile(src, destination / src.name)


def archive(records, archives, target=TARGET):
    """Pack each output directory the pass over the registry alone built:
    what third-party build scripts generated and what they were compiled
    from. A compiler that reads one mounts it unpacked, the way it mounts a
    crate's source, so no later pass packs these files again."""
    archives.mkdir(parents=True, exist_ok=True)
    for out, script in genuine(records, target).items():
        if script is not None:
            name = next(values(Command.read(script.with_suffix(".sh.args")).args, "--crate-name"), "")
            if name.startswith("build_script_"):
                # Only Cargo runs a build script's executable.
                continue
        with tarfile.open(archives / archive_name(unit(out, target)), "w") as tar:
            tar.add(out, arcname=out.lstrip("/"), filter=stable)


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
            if (cache / ".archived").is_file():
                with (boot / "archived").open("a") as archived:
                    archived.write(f"{key}\n")


if __name__ == "__main__":
    mode, records, cache = sys.argv[1:]
    if mode == "index":
        index(Path(records), Path(cache))
    elif mode == "archive":
        archive(Path(records), Path(cache))
    else:
        restore(Path(cache), Path(records), Path("/view/script-target"))
