"""Turn Cargo's recorded invocations into the inputs of individual actions."""

from dataclasses import dataclass
from graphlib import CycleError, TopologicalSorter
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import tomllib

from plan_inputs import needs_source


TARGET = Path("/t")
SOURCE = Path("/src")
CARGO_HOME = Path(os.environ.get("CARGO_HOME", "/usr/local/cargo"))
BOOTSTRAP = Path("/boot")
# Written when a pass starts: what is newer, the pass made itself.
PASS_START = Path("/tmp/pass-start")


class Unsupported(ValueError):
    """The recorded action cannot be replayed with its inputs isolated."""


def fields(path):
    return os.fsdecode(path.read_bytes()).rstrip("\0").split("\0")


def values(args, flag):
    for index, arg in enumerate(args):
        if arg == flag and index + 1 < len(args):
            yield args[index + 1]
        elif arg.startswith(flag + "="):
            yield arg.removeprefix(flag + "=")


@dataclass
class Command:
    script: Path
    kind: str
    cwd: Path
    program: str
    args: list[str]
    env: dict[str, str]

    @classmethod
    def read(cls, path):
        script = path.with_suffix("")
        kind, cwd, program, *args = fields(path)
        env = dict(entry.split("=", 1) for entry in fields(script.with_suffix(".sh.env")) if entry)
        return cls(script, kind, Path(cwd), program, args, env)

    @property
    def out(self):
        return next(values(self.args, "--out-dir"), "")

    @property
    def package_dir(self):
        return Path(self.env["CARGO_MANIFEST_DIR"])

    @property
    def searches(self):
        return list(values(self.args, "-L"))

    @property
    def externs(self):
        return [p.split("=", 1)[1] for p in values(self.args, "--extern") if "=" in p]

    @property
    def links(self):
        return self.kind == "rustdoc" or any("link" in modes.split(",") for modes in values(self.args, "--emit"))


def command_outputs(commands):
    outputs = {}
    for command in commands:
        out = command.out
        if not out:
            continue
        if out in outputs or not Path(out).is_relative_to(TARGET) or not out.endswith("/out"):
            raise Unsupported(f"Cargo shares or owns the output directory {out}")
        outputs[out] = command
    return outputs


def paths(command):
    """Paths used as inputs by rustc. Paths from -L retain Cargo's order."""
    for file in command.externs:
        yield "file", Path(file)
    for search in command.searches:
        kind, sep, path = search.partition("=")
        yield kind if sep else "all", Path(os.path.normpath(command.cwd / (path if sep else kind)))
    if out := command.env.get("OUT_DIR"):
        yield "generated", Path(out)
    for arg in command.args:
        if arg.startswith("@"):
            raise Unsupported("a compiler argument response file hides the input paths")


def ancestors(command, outputs):
    for role, path in paths(command):
        out = str(path.parent if role == "file" else path)
        if out in outputs and out != command.out:
            yield out


def bootstrap(commands, messages):
    outputs = command_outputs(commands)
    build_scripts = [m for m in messages if m["reason"] == "compiler-artifact"
                     and "custom-build" in m["target"]["kind"]]
    required = set()
    pending = []
    for message in build_scripts:
        matches = {str(Path(p).parent) for p in message["filenames"]} & outputs.keys()
        if len(matches) != 1:
            raise Unsupported(f"unrecognized build script output for {message['package_id']}")
        pending.extend(matches)
    while pending:
        out = pending.pop()
        if out in required:
            continue
        required.add(out)
        pending.extend(ancestors(outputs[out], outputs))
    BOOTSTRAP.mkdir(exist_ok=True)
    (BOOTSTRAP / "required").write_text("".join(f"{p}\n" for p in sorted(required)))
    runs = sorted({m["out_dir"] for m in messages if m["reason"] == "build-script-executed"})
    (BOOTSTRAP / "script-runs").write_text("".join(f"{p}\n" for p in runs))
    if any(Path(message["manifest_path"]).is_relative_to(SOURCE) for message in build_scripts):
        (BOOTSTRAP / "workspace-scripts").touch()
    # A build-script dependency may read any of its own Rust sources.
    if any(outputs[out].package_dir.is_relative_to(SOURCE) and not
           next(values(outputs[out].args, "--crate-name"), "").startswith("build_script_") for out in required):
        (BOOTSTRAP / "needs-source").touch()
    find_launcher_readers()


def work(records, stamp):
    """Print what this pass did beyond asking Cargo for its commands: the
    units it compiled for build scripts and the build scripts it ran, each
    marked as the workspace's or a third party's. The tests hold every kind
    of change to this list: work done here is in no other count."""
    since = stamp.stat().st_mtime_ns
    compiled = []
    for marker in records.glob("*.sh.real"):
        if marker.stat().st_mtime_ns < since:
            continue
        command = Command.read(marker.with_suffix("").with_suffix(".sh.args"))
        origin = "workspace" if command.package_dir.is_relative_to(SOURCE) else "registry"
        script = ":script" if next(values(command.args, "--crate-name"), "").startswith("build_script_") else ""
        compiled.append(f"{origin}:{command.env.get('CARGO_PKG_NAME', '?')}{script}")
    ran = []
    messages = [json.loads(line) for line in (records / "cargo.jsonl").read_text().splitlines()]
    for message in messages:
        if message["reason"] != "build-script-executed":
            continue
        out = Path(message["out_dir"]).parent
        stdout = next((p for p in (out / "run/stdout", out / "output") if p.is_file()), None)
        if stdout is None or stdout.stat().st_mtime_ns < since:
            continue
        identity = message["package_id"]
        tail = identity.rsplit("#", 1)[-1]
        name = tail.split("@")[0] if "@" in tail else identity.rsplit("#", 1)[0].rstrip("/").rsplit("/", 1)[-1]
        ran.append(f"{'workspace' if identity.startswith('path+') else 'registry'}:{name}")
    print(f"rust planner work: compiled=[{','.join(sorted(set(compiled)))}] ran=[{','.join(sorted(set(ran)))}]",
          file=sys.stderr)


def check_config():
    for directory in (SOURCE / ".cargo", CARGO_HOME, Path("/.cargo")):
        config = next((directory / name for name in ("config", "config.toml") if (directory / name).is_file()), None)
        if config is None:
            continue
        data = tomllib.loads(config.read_text())
        build = data.get("build", {})
        if data.get("include") or any(key in build for key in ("rustc", "rustc-wrapper", "rustc-workspace-wrapper", "rustdoc")):
            raise Unsupported("Cargo config supplies a compiler or includes another config")
        if any("runner" in target for target in data.get("target", {}).values()):
            raise Unsupported("Cargo config supplies a target runner")
    if any(k in os.environ for k in ("RUSTC", "RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER", "RUSTDOC")) or any(
            k.startswith("CARGO_TARGET_") and k.endswith("_RUNNER") for k in os.environ):
        raise Unsupported("the toolchain supplies a custom compiler or runner")


def stable(info):
    """An archive entry without what differs from one run to the next."""
    info.uid = info.gid = info.mtime = 0
    info.uname = info.gname = ""
    return info


def archive(records, inputs):
    """One canonical archive per projected directory view, shared by its users."""
    if not inputs:
        return ""
    names = sorted(str(path) for path in inputs)
    tag = hashlib.sha256(os.fsencode("\0".join(names))).hexdigest()
    views = records / "views"
    views.mkdir(exist_ok=True)
    file = views / (tag + ".tar")
    if file.exists():
        return str(file)

    with tarfile.open(file, "w") as tar:
        for path in names:
            tar.add(path, arcname=path.lstrip("/"), filter=stable)
    return str(file)


def detach(records, ordered, crates, prebuilt):
    """Mark the third-party units that read nothing of the workspace, even
    through what they depend on, and write them as a plan of their own.

    The file holds those units, what they mount and the files the rest of
    the plan reads from them, and nothing that an edit to the workspace
    changes: the module builds them in one call keyed by its content, which
    every later command gets back without visiting a unit."""
    detached = {}
    for unit in ordered:
        # A view holds inputs this pass generated: they may follow the workspace.
        unit["detached"] = (unit["external"] and unit["kind"] == "lib" and not unit["clippy"] and not unit["view"]
                            and all(dep in detached for dep in unit["deps"]))
        if unit["detached"]:
            detached[unit["out"]] = unit
    # The order is the detached units' own: the workspace's units leave no
    # trace in it.
    order = TopologicalSorter({out: sorted(unit["deps"]) for out, unit in sorted(detached.items())}).static_order()
    units = [detached[out] for out in order]
    reads = sorted({(i["output"], i["name"]) for unit in ordered for i in unit["inputs"] if i["output"] in detached})
    plan = dict(units=units,
                crates=[crates[path] for path in sorted({path for unit in units for path in unit["sources"]})],
                prebuilt=[dict(path=path, archive=prebuilt[path])
                          for path in sorted({path for unit in units for path in unit["prebuilt"]})],
                reads=[dict(output=output, name=name) for output, name in reads])
    (records / "detached.json").write_text(json.dumps(plan, sort_keys=True))


def archive_name(key):
    """The archive of a unit's output directory, given the unit's place in the target."""
    return str(key).replace("/", "-") + ".tar"


def left_as_found(out, compiled, start=PASS_START):
    """Whether a pass left a unit it started with as it was: Cargo neither
    compiled it again (compiled is the mark of a real compile) nor ran its
    build script again."""
    if not start.is_file():
        return False
    since = start.stat().st_mtime_ns
    directory = Path(out).parent
    ran = next((p for p in (directory / "run/stdout", directory / "output") if p.is_file()), None)
    marks = [mark for mark in (ran, compiled) if mark is not None and mark.exists()]
    return bool(marks) and all(mark.stat().st_mtime_ns < since for mark in marks)


def prebuilt_outputs(commands, start=PASS_START, target=TARGET, boot=BOOTSTRAP):
    """Output directories the pass over the registry alone built and
    archived, and this pass left as they were, each with its archive's name.

    A compiler reads such a directory from the archive, unpacked once and
    mounted, so this pass does not pack it again; one that Cargo rebuilt
    here travels with the plan like any other generated input."""
    listed = boot / "archived"
    if not listed.is_file():
        return {}
    compiled = {command.out: command.script.with_suffix(".sh.real") for command in commands}
    found = {}
    for key in listed.read_text().split():
        out = str(target / key / "out")
        if left_as_found(out, compiled.get(out), start):
            found[out] = archive_name(key)
    return found


def compiler_inputs(command, outputs, files):
    edges = {}
    generated = set()
    for role, path in paths(command):
        parent = str(path.parent if role == "file" else path)
        if parent == command.out:
            continue
        if parent in outputs:
            available = files[parent]
            if role == "file":
                names = {path.name}
            else:
                names = {n for n in available if n.endswith((".so", ".a"))}
                suffix = ".rlib" if command.links else ".rmeta"
                names.update(n for n in available if n.endswith(suffix))
                names.update(n for n in available if n.endswith(".rlib")
                             and n.removesuffix(".rlib") + ".rmeta" not in available)
            if not names <= available:
                raise Unsupported(f"the plan does not own {path}")
            edges.setdefault(parent, set()).update(names)
        elif path.is_relative_to(TARGET):
            if not path.exists() and role in ("file", "generated"):
                raise Unsupported(f"missing planned input {path}")
            if path.is_dir() or path.is_file():
                generated.add(path)
    return edges, generated


def registry_root(directory):
    for base in (CARGO_HOME / "registry/src", CARGO_HOME / "git/checkouts"):
        if directory.is_relative_to(base):
            return base.joinpath(*directory.relative_to(base).parts[:2])
    raise Unsupported(f"source directory outside the workspace or Cargo home: {directory}")


# What rustup and Clippy's launcher add to a compiler's environment. Cargo
# passes them to every crate, and reuses a dependency's result across check
# and Clippy unless the crate reads one (env! and option_env! are tracked).
LAUNCHER = ("CLIPPY_ARGS", "RUSTC_WORKSPACE_WRAPPER", "RUSTUP_TOOLCHAIN_SOURCE", "RUST_RECURSION_COUNT")


def find_launcher_readers(boot=BOOTSTRAP):
    """Note the third-party package sources that name a launcher variable.

    Only the dependency sources decide the answer, so the pass that fetched
    them searches once, and every plan made over them reads the note.
    """
    roots = [str(p) for p in (CARGO_HOME / "registry/src", CARGO_HOME / "git/checkouts") if p.is_dir()]
    found = subprocess.run(["grep", "-rlE", "--include=*.rs", "|".join(LAUNCHER), *roots],
                           capture_output=True, text=True) if roots else None
    if found and found.returncode > 1:
        raise Unsupported("could not search dependency sources for launcher variables")
    (boot / "launcher-readers").write_text(found.stdout if found else "")


def launcher_readers(boot=BOOTSTRAP):
    return [Path(line) for line in (boot / "launcher-readers").read_text().splitlines()]


def without_launcher(command, readers):
    """Rewrite a dependency's recorded command without the launcher's variables.

    The same crate compiled by the same compiler then has one command under
    check and under Clippy, so the second reuses the first. A crate whose
    source names one of the variables keeps them all.
    """
    if any(reader.is_relative_to(command.package_dir) for reader in readers):
        return
    prefixes = tuple(f"export {name}=" for name in LAUNCHER)
    lines = command.script.read_text().splitlines(keepends=True)
    kept = [line for line in lines if not line.startswith(prefixes)]
    if kept != lines:
        command.script.write_text("".join(kept))


def locked_archives():
    """crates.io packages Cargo.lock pins by checksum, by unpacked directory name."""
    try:
        from registry import locked_crates
        return {f"{crate['name']}-{crate['version']}": crate for crate in locked_crates()}
    except (OSError, ValueError, KeyError):
        return {}


def crate_archive(root, locked):
    """The checksummed archive a registry source directory was unpacked from."""
    if root.parent.parent != CARGO_HOME / "registry/src" or not root.parent.name.startswith("index.crates.io-"):
        return None
    crate = locked.get(root.name)
    return dict(crate, path=str(root)) if crate else None


def artifact_input(output, name, path=None):
    return dict(output=output, name=name, path=path or str(Path(output) / name))


def final_plan(records, commands, messages):
    outputs = command_outputs(commands)
    artifacts = [m for m in messages if m["reason"] == "compiler-artifact"]
    scripts = [m for m in artifacts if "custom-build" in m["target"]["kind"]]
    script_outputs = set()
    for message in scripts:
        built = {str(Path(p).parent) for p in message["filenames"]} & outputs.keys()
        if len(built) != 1 or not outputs[next(iter(built))].script.with_suffix(".sh.real").exists():
            raise Unsupported(f"build script {message['package_id']} needed an unprepared compiler action")
        script_outputs.update(built)
    files = {out: {p.name for p in Path(out).iterdir()
                   if p.is_file() and not p.name.endswith(".d")} for out in outputs}
    tests = {str(Path(m["executable"]).parent): Path(m["executable"])
             for m in artifacts if m["executable"] and (m["profile"]["test"] or "test" in m["target"]["kind"])}
    runners = {str(Path(c.program).resolve()): c for c in commands if c.kind == "run"}
    bins = {}
    units = {}
    # A build script that names a launcher variable is compiled and run by
    # Cargo itself during planning; only the package's other sources decide.
    entry_points = {Path(m["target"]["src_path"]) for m in scripts}
    readers = [path for path in launcher_readers() if path not in entry_points]
    locked = locked_archives()
    crates = {}
    prebuilt = prebuilt_outputs(commands)
    mounted = set()
    for command in commands:
        if command.kind == "run" or command.out in script_outputs:
            continue
        external = not command.package_dir.is_relative_to(SOURCE)
        if external and command.script.with_suffix(".sh.real").exists():
            continue
        if external and command.kind == "rustc" and Path(command.program).name != "clippy-driver":
            without_launcher(command, readers)
        out = command.out
        package = command.env["CARGO_PKG_NAME"]
        name = next(values(command.args, "--crate-name"))
        kind = "doctest" if command.kind == "rustdoc" else "test" if out in tests else "lib"
        finals = []
        if kind == "lib" and not external:
            stamp = Path(out).parent.name
            for file in sorted(files[out]):
                if file.endswith(".rmeta"):
                    continue
                if f"-{stamp}" not in file and any(f"-{stamp}" in f for f in files[out]):
                    continue
                top = Path(out.split("/build/", 1)[0])
                published = top / file.replace("-" + stamp, "", 1)
                if "." not in file and not published.is_file():
                    published = top / command.env.get("CARGO_BIN_NAME", file)
                if published.is_file():
                    finals.append(dict(path=str(published), name=file))
                    bins[str(published)] = out, file
        units[out or command.script.name] = dict(name=name, package=package, script=str(command.script),
                                                 command=command.script.read_text(),
                                                 dir=str(command.package_dir), out=out, kind=kind,
                                                 finals=finals, external=external,
                                                 clippy=Path(command.program).name == "clippy-driver")
    for command in commands:
        key = command.out or command.script.name
        if key not in units:
            continue
        unit = units[key]
        edges, generated = compiler_inputs(command, outputs, files)
        compiled_edges = {p: n for p, n in edges.items() if p in units}
        for path, names in edges.items():
            if path not in units:
                generated.update(Path(path) / name for name in names)
        sources = []
        if unit["external"]:
            # A crates.io source is mounted from its own checksummed archive,
            # the same for every plan. Other sources travel with the plan.
            root = registry_root(command.package_dir)
            archived = crate_archive(root, locked) if command.kind == "rustc" else None
            if archived:
                crates[str(root)] = archived
                sources = [str(root)]
            else:
                generated.add(root)
        # What the registry pass archived is mounted whole from there.
        reads = set()
        for path in sorted(generated):
            if out := next((str(p) for p in (path, *path.parents) if str(p) in prebuilt), None):
                reads.add(out)
                generated.discard(path)
        mounted |= reads
        helpers = []
        for name, path in sorted(command.env.items()):
            if not name.startswith("CARGO_BIN_EXE_"):
                continue
            if path not in bins:
                raise Unsupported(f"unowned Cargo binary {path}")
            out, filename = bins[path]
            if out != key:
                helpers.append(artifact_input(out, filename, path))
        unit.update(deps=sorted(compiled_edges.keys() | {h["output"] for h in helpers}),
                    inputs=[artifact_input(p, f) for p, names in sorted(compiled_edges.items()) for f in sorted(names)],
                    helpers=helpers, sources=sources, prebuilt=sorted(reads),
                    view=archive(records, generated), runner="", executable="", runtime=[], runtimeView="", runtimeTmp="")
        if unit["kind"] == "test":
            executable = tests[command.out]
            runner = runners.pop(str(executable.resolve()), None)
            if runner is None:
                raise Unsupported(f"Cargo did not report running {executable}")
            tmp = command.env.get("CARGO_TARGET_TMPDIR", "")
            if tmp and not Path(os.path.normpath(tmp)).is_relative_to(TARGET):
                raise Unsupported("Cargo supplied a test temporary directory outside the target tree")
            dynamic = []
            runtime = set()
            if out_dir := command.env.get("OUT_DIR"):
                runtime.add(Path(out_dir))
            if unit["external"]:
                runtime.add(registry_root(command.package_dir))
            for search in runner.env.get("LD_LIBRARY_PATH", "").split(os.pathsep):
                path = Path(search)
                if search in compiled_edges:
                    dynamic.extend(artifact_input(search, f) for f in sorted(files[search]) if ".so" in f)
                elif search and path.is_relative_to(TARGET) and path.is_dir():
                    runtime.update(f for f in path.iterdir() if ".so" in f.name)
            unit.update(runner=str(runner.script), executable=executable.name,
                        runtime=dynamic, runtimeView=archive(records, runtime), runtimeTmp=tmp)
    if runners:
        raise Unsupported("Cargo ran targets that were absent from the recorded plan")

    graph = TopologicalSorter({key: unit["deps"] for key, unit in units.items()})
    try:
        ordered = [units[key] for key in graph.static_order()]
    except CycleError as error:
        raise Unsupported("a cycle in the recorded dependency graph") from error
    detach(records, ordered, crates, prebuilt)
    (records / "plan.json").write_text(json.dumps({
        "supported": True, "units": ordered, "crates": [crates[path] for path in sorted(crates)],
        "prebuilt": [dict(path=path, archive=prebuilt[path]) for path in sorted(mounted)]}))


if __name__ == "__main__":
    mode, root, *options = sys.argv[1:]
    records = Path(root)
    try:
        if mode == "config":
            check_config()
        elif mode == "work":
            work(records, Path(options[0]))
        else:
            commands = [Command.read(path) for path in sorted(records.glob("*.args"))]
            messages = [json.loads(line) for line in (records / "cargo.jsonl").read_text().splitlines()]
            if mode == "bootstrap":
                bootstrap(commands, messages)
            else:
                if options == ["partial"] and (wider := needs_source(messages)):
                    script, named = wider
                    print(f"Build script requires a wider view: {script}", file=sys.stderr)
                    (records / "needs-source").write_text("".join(f"{glob}\n" for glob in named or []))
                    sys.exit(2)
                final_plan(records, commands, messages)
    except (Unsupported, KeyError, OSError, ValueError) as error:
        sys.exit(f"Cargo replay: {error}")
