"""Read Cargo's build messages. Exit 1 if a build script needs a wider source view."""
import json
from pathlib import Path
import sys

SOURCE = Path("/src")
VIEW = Path("/view/files")


def supplied(path):
    path = path.resolve()
    if not path.is_relative_to(SOURCE):
        return False
    if path.is_dir():
        return all(not p.is_symlink() and (p.suffix != ".rs" or supplied(p)) for p in path.rglob("*"))
    return path.suffix != ".rs" or (VIEW / path.relative_to(SOURCE)).is_file()


def compiler_inputs(artifact):
    """rustc writes an empty Make rule for each source it used, including include!."""
    script = Path(artifact["target"]["src_path"])
    for output in artifact["filenames"]:
        for depfile in Path(output).parent.glob("*.d"):
            lines = depfile.read_text().splitlines()
            inputs = [line[:-1] for line in lines if line.endswith(":") and not line.startswith("#")]
            if any("\\" in name for name in inputs):
                return False
            for cwd in (SOURCE, Path(artifact["manifest_path"]).parent):
                paths = [(cwd / name).resolve() for name in inputs]
                if script in paths and all(supplied(p) for p in paths if p.is_relative_to(SOURCE)):
                    return True
    return False


def runtime_inputs(message, manifest):
    out = Path(message["out_dir"]).parent
    # Cargo saves build-script stdout beside OUT_DIR. Support both layouts.
    stdout = next((p for p in (out / "run/stdout", out / "output") if p.is_file()), None)
    if stdout is None:
        return False
    declared = False
    for line in stdout.read_text().splitlines():
        directive = line.removeprefix("cargo::") if line.startswith("cargo::") else line.removeprefix("cargo:")
        if directive == line:
            continue
        key, _, value = directive.partition("=")
        if key == "rerun-if-changed":
            if not value or not supplied(manifest.parent / value):
                return False
            declared = True
        elif key == "rerun-if-env-changed":
            declared = True
    # With no rerun directives, Cargo watches the package by default.
    return declared


def main(messages, full):
    scripts = {}
    for msg in messages:
        if msg["reason"] != "compiler-artifact":
            continue
        target = msg["target"]
        manifest = Path(msg["manifest_path"])
        if "custom-build" in target["kind"] and manifest.is_relative_to(SOURCE):
            if not full and not compiler_inputs(msg):
                return 1
            scripts[msg["package_id"]] = manifest
        if msg["executable"] and (msg["profile"]["test"] or "test" in target["kind"]):
            print(Path(msg["executable"]).parent)
    if not full:
        for msg in messages:
            if msg["reason"] == "build-script-executed" and msg["package_id"] in scripts:
                if not runtime_inputs(msg, scripts[msg["package_id"]]):
                    return 1
    return 0


if __name__ == "__main__":
    with open(sys.argv[1]) as stream:
        messages = [json.loads(line) for line in stream]
    sys.exit(main(messages, sys.argv[2] == "full"))
