"""Record real Cargo compiler runs and compare the test graph on the fixture."""

import json
import os
from pathlib import Path
import shlex
import shutil
import sys


def values(args, flag):
    return [value for key, value in zip(args, args[1:]) if key == flag]


def invocation(args, environment, doc):
    names = values(args, "--crate-name")
    outputs = values(args, "--out-dir")
    if not names or (not doc and not outputs):
        return None
    package = environment.get("CARGO_PKG_NAME")
    if not package or names[0].startswith("build_script_"):
        return None
    return {
        "target": (package, names[0], "doc" if doc else "test" if "--test" in args else "compile"),
        "features": sorted(v.removeprefix('feature="').removesuffix('"')
                           for v in values(args, "--cfg") if v.startswith('feature="')),
        "primary": environment.get("CARGO_PRIMARY_PACKAGE"),
        "platform": values(args, "--target"),
        "crate_types": sorted(values(args, "--crate-type")),
        "output": outputs[0] if outputs else None,
        "extern": [v.split("=", 1)[1] for v in values(args, "--extern") if "=" in v],
        "search": [v.split("=", 1)[1] for v in values(args, "-L") if v.startswith("dependency=")],
        "binaries": sorted(v for k, v in environment.items() if k.startswith("CARGO_BIN_EXE_")),
        "bin_name": environment.get("CARGO_BIN_NAME"),
    }


def native_env(directory):
    directory.mkdir()
    wrapper = Path(__file__)
    tools = {"RUSTC_WRAPPER": directory / "rustc-wrapper", "RUSTDOC": directory / "rustdoc-wrapper"}
    for destination in tools.values():
        destination.write_text("#!/usr/bin/env python3\n" + wrapper.read_text())
        destination.chmod(0o755)
    return {name: str(path) for name, path in tools.items()} | {
        "RUST_CONTRACT_RECORDS": str(directory), "RUST_CONTRACT_RUSTDOC": shutil.which("rustdoc"),
    }


def plan_inputs(directory):
    outputs = {}
    commands = []
    for unit in json.loads((directory / "plan.json").read_text())["units"]:
        lines = (directory / Path(unit["script"]).name).read_text().splitlines()
        environment = dict(shlex.split(line)[1].split("=", 1) for line in lines if line.startswith("export "))
        # The command ends with the arguments a replay adds ("$@").
        command = invocation(shlex.split(lines[-1])[4:-1], environment, unit["kind"] == "doctest")
        if command is None:
            raise ValueError(f"Incomplete planned command: {unit['script']}")
        if unit["out"]:
            outputs[unit["out"]] = tuple(command["target"])
        commands.append((command, unit["deps"]))
    return {tuple(command["target"]): signature(command, [outputs[path] for path in deps])
            for command, deps in commands}


def native_inputs(directory):
    commands = [json.loads(file.read_text()) for file in directory.glob("*.json")]
    outputs = {command["output"]: tuple(command["target"]) for command in commands if command["output"]}
    bins = {command["bin_name"]: tuple(command["target"]) for command in commands
            if command["bin_name"] and command["target"][2] == "compile"}
    result = {}
    for command in commands:
        deps = [outputs[path] for p in command["extern"] if (path := str(Path(p).parent)) in outputs]
        deps += [outputs[path] for path in command["search"] if path in outputs and path != command["output"]]
        deps += [bins[Path(p).name] for p in command["binaries"] if Path(p).name in bins]
        result[tuple(command["target"])] = signature(command, deps)
    return result


def signature(command, deps):
    return {k: command[k] for k in ("features", "primary", "platform", "crate_types")} | {"deps": sorted(set(deps))}


if __name__ == "__main__":
    doc = Path(sys.argv[0]).name == "rustdoc-wrapper"
    program, args = (os.environ["RUST_CONTRACT_RUSTDOC"], sys.argv[1:]) if doc else (sys.argv[1], sys.argv[2:])
    command = invocation(args, os.environ, doc)
    if command is not None:
        path = Path(os.environ["RUST_CONTRACT_RECORDS"]) / f"{os.getpid()}.json"
        path.write_text(json.dumps(command))
    os.execvp(program, [program, *args])
