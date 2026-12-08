"""Turn Cargo's recorded invocations into the inputs of individual actions."""

from dataclasses import dataclass
from functools import cached_property
from graphlib import CycleError, TopologicalSorter
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tomllib

from package_files import keeps, listed
from plan_inputs import dep_inputs, narrow_needed, needs_source, required_sources, stubs_read


TARGET = Path("/t")
SOURCE = Path("/src")
CARGO_HOME = Path(os.environ.get("CARGO_HOME", "/usr/local/cargo"))
BOOTSTRAP = Path("/boot")
# What each build script printed when it ran in a step of its own, by the
# key of the run (record.rs).
ANSWERS = Path("/answers")
# The output directories of units that steps built, for a pass to give Cargo
# in place of compiling them (record.rs), each beside the recorded command
# it was built from.
BUILT = Path("/built")


class Unsupported(ValueError):
    """The recorded action cannot be replayed with its inputs isolated."""


def fields(path):
    return os.fsdecode(path.read_bytes()).rstrip("\0").split("\0")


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

    @cached_property
    def flags(self):
        """Each flag's values, in order, from one pass over the arguments:
        a command names hundreds of search paths, and each is asked for."""
        index = {}
        for position, arg in enumerate(self.args):
            if position + 1 < len(self.args):
                index.setdefault(arg, []).append(self.args[position + 1])
            flag, sep, value = arg.partition("=")
            if sep:
                index.setdefault(flag, []).append(value)
        return index

    def values(self, flag):
        return self.flags.get(flag, [])

    @property
    def out(self):
        return next(iter(self.values("--out-dir")), "")

    @cached_property
    def package_dir(self):
        return Path(self.env["CARGO_MANIFEST_DIR"])

    @property
    def compiled_from(self):
        """The files rustc says this compile read, or None where it listed
        none: its dep-info, which it writes for a compile that fails too."""
        name = next(iter(self.values("--crate-name")), "")
        extra = next((value.removeprefix("extra-filename=") for value in self.values("-C")
                      if value.startswith("extra-filename=")), "")
        depfile = Path(self.out) / f"{name}{extra}.d"
        inputs = dep_inputs(depfile) if depfile.is_file() else None
        return None if inputs is None else [(self.cwd / path).resolve() for path in inputs]

    @property
    def searches(self):
        return list(self.values("-L"))

    @property
    def externs(self):
        return [p.split("=", 1)[1] for p in self.values("--extern") if "=" in p]

    @property
    def links(self):
        if self.kind == "rustdoc":
            return True
        if not any("link" in modes.split(",") for modes in self.values("--emit")):
            return False
        if "--test" in self.args:
            return True
        types = [ct for raw in self.values("--crate-type") for ct in raw.split(",") if ct]
        # Default rustc crate type (when omitted) is bin, which links.
        # lib/rlib only emits metadata + its own object archive and never links
        # dependency .rlib files; transitive deps only need .rmeta (plus .so/.a).
        return not types or any(ct not in ("lib", "rlib") for ct in types)

    @cached_property
    def external(self):
        """A registry or Git crate's."""
        return not self.package_dir.is_relative_to(SOURCE)


@dataclass
class Run:
    """One run of a build script, as record.rs recorded Cargo starting it."""
    command: Command
    key: str

    @classmethod
    def read(cls, path):
        return cls(Command.read(path), path.with_suffix(".key").read_text().strip())

    @property
    def name(self):
        return self.command.script.stem

    @property
    def out(self):
        return self.command.env["OUT_DIR"]

    @property
    def compiled(self):
        """The output directory of the unit that compiles the script."""
        return str(Path(self.command.program).parent)

    @property
    def served(self):
        """Cargo's last start of it got the answer."""
        return self.command.script.with_suffix(".sh.served").exists()

    def answered(self, answers=ANSWERS):
        return (answers / self.key).is_file()


def script_runs(records):
    return [Run.read(path) for path in sorted((records / "scripts").glob("*.args"))]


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
    """Paths used as inputs by rustc, normalized, as strings: a command names
    hundreds, and most are only looked up. Paths from -L retain Cargo's
    order."""
    for file in command.externs:
        yield "file", os.path.normpath(file)
    # Cargo names a dependency's directory once for each crate that leads
    # to it; the compiler searches it once.
    for search in dict.fromkeys(command.searches):
        kind, sep, path = search.partition("=")
        yield kind if sep else "all", os.path.normpath(os.path.join(command.cwd, path if sep else kind))
    if out := command.env.get("OUT_DIR"):
        yield "generated", os.path.normpath(out)
    for arg in command.args:
        if arg.startswith("@"):
            raise Unsupported("a compiler argument response file hides the input paths")


def ancestors(command, outputs):
    for role, path in paths(command):
        out = os.path.dirname(path) if role == "file" else path
        if out in outputs and out != command.out:
            yield out


def survey(boot=BOOTSTRAP):
    """Check the configuration and search the dependency sources, once.

    The toolchain, the project's Cargo configuration and the dependency
    sources decide both, and every command plans over the same ones. The step
    that fetches the sources therefore does this for all of them (fetch.sh);
    without a lockfile none does, and a command's first pass has to."""
    if not (boot / "launcher-readers").exists():
        check_config()
        boot.mkdir(exist_ok=True)
        find_launcher_readers(boot)


def begin(records, boot=BOOTSTRAP, answers=ANSWERS, built=BUILT):
    """Before Cargo runs in a pass that only plans. The first one surveys
    what the step that fetched the dependencies did not; a later one has
    Cargo ask again for what came since: a build script's answer, a unit a
    step built."""
    survey(boot)
    for run in script_runs(records):
        if run.answered(answers) and not run.served:
            shutil.rmtree(Path(run.out).parent, ignore_errors=True)
    sums = built / "sums"
    for given in sums.read_text().splitlines() if sums.is_file() else ():
        script = records / (given.split()[0] + ".sh")
        if not script.with_suffix(".sh.served").exists():
            shutil.rmtree(Path(Command.read(script.with_suffix(".sh.args")).out).parent, ignore_errors=True)


def closure(outs, outputs):
    """Those output directories with every one their units read, directly or
    through another."""
    seen, pending = set(), list(outs)
    while pending:
        out = pending.pop()
        if out not in seen:
            seen.add(out)
            pending.extend(ancestors(outputs[out], outputs))
    return seen


def holding(outputs, own):
    """The output directories of the units for which own holds, as it does
    for every unit they read, directly or through another."""
    reads = {out: set(ancestors(command, outputs)) for out, command in outputs.items()}
    held = set()
    try:
        for out in TopologicalSorter(reads).static_order():
            if own(outputs[out]) and reads[out] <= held:
                held.add(out)
    except CycleError as error:
        raise Unsupported("a cycle in the recorded dependency graph") from error
    return held


def wave(records, commands, messages, boot=BOOTSTRAP, answers=ANSWERS):
    """Say what a pass that only plans leaves to do before the next one.

    Cargo ran no build script: record.rs stood in for each, recorded how
    Cargo started it, and printed the script's answer where it had one. A
    script whose inputs are final can run now, in a step of its own keyed by
    what it reads: the third-party ones do, each with the units its binary
    is compiled from, and the next pass gives Cargo what they printed.

    The workspace's scripts, and those that read it, are not run that way:
    Cargo builds and runs them itself in the passes that see the workspace.
    The third-party crates they are compiled from are built in steps too,
    as soon as no waiting script can change them, and the next pass has
    Cargo take them as built: what depends on them is settled before the
    workspace is seen. When no script is left to run in a step, the ones
    still waiting are listed for the passes that see the workspace. With no
    script waiting at all, this pass is the plan."""
    outputs = command_outputs(commands)
    runs = script_runs(records)
    for run in runs:
        if run.compiled not in outputs:
            raise Unsupported(f"unrecognized build script {run.command.program}")
    waiting = {run.out: run for run in runs if not run.answered(answers)}
    # The units whose command Cargo will not change: no script still waiting
    # feeds the unit or one it reads. Cargo passes what a script prints to
    # its package's compiles, and its link paths to all that depend on them.
    final = holding(outputs, lambda command: command.env.get("OUT_DIR") not in waiting)
    # The units that read nothing of the workspace.
    alone = holding(outputs, lambda command: command.external)
    settled = final & alone
    ready = []
    for run in waiting.values():
        fed = [command for command in outputs.values() if command.env.get("OUT_DIR") == run.out]
        # A script is told what its package's direct dependencies' scripts
        # declared (DEP_*): those have answered first.
        told = all(outputs[dep].env.get("OUT_DIR") not in waiting
                   for command in fed for dep in ancestors(command, outputs))
        kept = (answers / (run.key + ".pass")).exists()
        if run.command.external and run.compiled in settled and told and not kept:
            ready.append(run)
    if not waiting:
        final_plan(records, commands, messages, answers)
        (records / "wave.json").write_text(json.dumps(dict(supported=True, scripts=[], serve=[], units=[], crates=[])))
        return
    # The scripts left to the passes that see the workspace: its own and
    # those a step gave up on, and with nothing to run in a step, all that
    # still wait, which are told what those declare.
    left = [run for run in waiting.values() if not ready or not run.command.external
            or (answers / (run.key + ".pass")).exists()]
    required = closure([run.compiled for run in left], outputs)
    # Cargo runs a script as soon as it has its executable: a waiting one
    # is compiled where it runs, in a pass that sees the workspace.
    served = (required & settled) - {run.compiled for run in waiting.values()}
    asked = {out for out in served if not outputs[out].script.with_suffix(".sh.served").exists()}
    if not ready and not asked:
        note_required(required - served, outputs, runs, boot)
        # Cargo holds a placeholder for each of these as built: without
        # it, the passes that see the workspace build them.
        for out in required - served:
            shutil.rmtree(Path(out).parent, ignore_errors=True)
        # A script that still waits has not run: its stand-in did. Without
        # what that left, Cargo runs the script, or takes a run of it that
        # another command's passes give.
        for run in waiting.values():
            shutil.rmtree(Path(run.out).parent, ignore_errors=True)
    prebuilt = {run.out: run.key + ".tar" for run in runs if run.out not in waiting}
    selected = closure([run.compiled for run in ready] + sorted(asked), outputs)
    units, crates, mounted = describe(records, commands, messages, prebuilt, selected)
    ordered = in_order(units)
    scripts = []
    for run in ready:
        sources, reads, view = script_reads(records, run, outputs, crates)
        mounted |= set(reads)
        scripts.append(dict(
            name=run.name, key=run.key, command=run.command.script.read_text(), out=run.out,
            dir=str(run.command.package_dir),
            program=artifact_input(run.compiled, Path(run.command.program).name, run.command.program),
            sources=sources, prebuilt=reads, view=view))
    serve = [dict(out=out, name=outputs[out].script.stem, recorded=recorded(outputs[out].script.read_text()))
             for out in sorted(asked)]
    (records / "wave.json").write_text(json.dumps(dict(
        supported=True, scripts=scripts, serve=serve, units=ordered,
        crates=[crates[path] for path in sorted(crates)],
        prebuilt=[dict(path=path, archive=prebuilt[path]) for path in sorted(mounted)])))


def note_required(required, outputs, runs, boot=BOOTSTRAP):
    """Tell the passes that see the workspace what Cargo builds for real in
    them: the units the waiting build scripts are compiled from."""
    boot.mkdir(exist_ok=True)
    (boot / "required").write_text("".join(f"{out}\n" for out in sorted(required)))
    (boot / "script-runs").write_text("".join(f"{out}\n" for out in sorted(run.out for run in runs)))
    scripts = {run.compiled for run in runs}
    if any(not outputs[out].external for out in scripts & required):
        (boot / "workspace-scripts").touch()
    # A library of the workspace that a build script is compiled from may
    # read any of its own Rust sources: the passes are given its package's.
    linked = sorted({str(outputs[out].package_dir) for out in required if not outputs[out].external and out not in scripts})
    if linked:
        (boot / "needs-source").write_text("".join(f"{package}\n" for package in linked))


def script_reads(records, run, outputs, crates):
    """What a build script's step mounts to run: its package's source, and
    for each direct dependency of the package that has a build script, that
    script's output directory and the dependency's source, where what the
    script declared (DEP_*) may lead."""
    locked = locked_archives()
    roots, reads = {registry_root(run.command.package_dir)}, set()
    for command in outputs.values():
        if command.env.get("OUT_DIR") != run.out:
            continue
        for dep in ancestors(command, outputs):
            if fed := outputs[dep].env.get("OUT_DIR"):
                reads.add(fed)
                roots.add(registry_root(outputs[dep].package_dir))
    sources, unpinned = [], set()
    for root in sorted(roots):
        if archived := crate_archive(root, locked):
            crates[str(root)] = archived
            sources.append(str(root))
        else:
            unpinned.add(root)
    return sources, sorted(reads), archive(records, unpinned)


def compiled(records, stamp):
    """The units a pass compiled itself, for build scripts: each with its
    package, the files rustc says it read, and whether it failed."""
    since = stamp.stat().st_mtime_ns
    for marker in sorted(records.glob("*.sh.real")):
        if marker.stat().st_mtime_ns >= since:
            command = Command.read(marker.with_suffix(".args"))
            yield command.package_dir, command.compiled_from, marker.with_suffix(".failed").exists()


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
        script = ":script" if next(iter(command.values("--crate-name")), "").startswith("build_script_") else ""
        compiled.append(f"{origin}:{command.env.get('CARGO_PKG_NAME', '?')}{script}")
    ran = []
    messages = [json.loads(line) for line in (records / "cargo.jsonl").read_text().splitlines()]
    # A script that ran in a step of its own did not run here: the recorder
    # printed its answer.
    answered = {run.out for run in script_runs(records) if run.served}
    for message in messages:
        if message["reason"] != "build-script-executed" or message["out_dir"] in answered:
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


def compiler_inputs(command, outputs, files, prebuilt=()):
    """What a compiler reads of the target directory: the files of other
    units, by output directory; the paths this pass generated; and the build
    script output directories that steps of their own left (prebuilt), which
    hold nothing while Cargo plans."""
    edges = {}
    generated = set()
    reads = set()
    for role, name in paths(command):
        parent = os.path.dirname(name) if role == "file" else name
        if parent == command.out:
            continue
        if parent in outputs:
            available = files[parent]
            if role == "file":
                names = {os.path.basename(name)}
            else:
                names = {n for n in available if n.endswith((".so", ".a"))}
                suffix = ".rlib" if command.links else ".rmeta"
                names.update(n for n in available if n.endswith(suffix))
                names.update(n for n in available if n.endswith(".rlib")
                             and n.removesuffix(".rlib") + ".rmeta" not in available)
            if not names <= available:
                raise Unsupported(f"the plan does not own {name}")
            edges.setdefault(parent, set()).update(names)
            continue
        path = Path(name)
        if path.is_relative_to(TARGET):
            if out := next((str(p) for p in (path, *path.parents) if str(p) in prebuilt), None):
                reads.add(out)
                continue
            if not path.exists() and role in ("file", "generated"):
                raise Unsupported(f"missing planned input {path}")
            if path.is_dir() or path.is_file():
                generated.add(path)
    return edges, generated, reads

def crate_root(command):
    """A workspace unit's crate root relative to its package directory, or empty
    when the unit is external, not a rustc compile, or its root lies outside."""
    if command.external or command.kind != "rustc":
        return ""
    directory = command.package_dir
    for arg in command.args:
        root = Path(os.path.normpath(command.cwd / arg))
        if arg.endswith(".rs") and root.is_file() and root.is_relative_to(directory):
            return str(root.relative_to(directory))
    return ""


def package_files(command, known):
    """The files a workspace unit's package consists of, as patterns from
    its directory, when its manifest lists them and the unit's crate root is
    one. No pattern otherwise: the unit is given the whole directory, as a
    test target is where the list is the published crate's."""
    root = crate_root(command)
    if not root:
        return []
    directory = command.package_dir
    if directory not in known:
        known[directory] = listed(directory / "Cargo.toml")
    return known[directory] if keeps(known[directory], root) else []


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

    Only the dependency sources decide the answer, so they are searched
    once (survey), and every plan made over them reads the note.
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
    """A dependency's recorded command without the launcher's variables.

    The same crate compiled by the same compiler then has one command under
    check and under Clippy, so the second reuses the first. A crate whose
    source names one of the variables keeps them all.
    """
    text = command.script.read_text()
    if any(reader.is_relative_to(command.package_dir) for reader in readers):
        return text
    prefixes = tuple(f"export {name}=" for name in LAUNCHER)
    return "".join(line for line in text.splitlines(keepends=True) if not line.startswith(prefixes))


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
    return dict(output=output, name=name, path=path or os.path.join(output, name))


def describe(records, commands, messages, prebuilt, selected=None):
    """Each recorded compiler command as a unit: its command, the files of
    other units it reads and what it mounts. All of the plan's units, tests
    included, or with selected the units of those output directories alone,
    which are then build scripts and what they are compiled from.

    Returns the units by output directory, the crates.io sources they mount
    by path, and the build script output directories they read."""
    outputs = command_outputs(commands)
    artifacts = [m for m in messages if m["reason"] == "compiler-artifact"]
    # The plan runs no build script: each has run by the time it is made.
    scripts = {str(Path(p).parent) for m in artifacts if "custom-build" in m["target"]["kind"] for p in m["filenames"]}
    chosen = [command for command in commands if command.kind != "run" and
              (command.out not in scripts if selected is None else command.out in selected)]
    files = {out: {p.name for p in Path(out).iterdir()
                   if p.is_file() and not p.name.endswith(".d")} for out in outputs if Path(out).is_dir()}
    tests = {} if selected is not None else {
        str(Path(m["executable"]).parent): Path(m["executable"])
        for m in artifacts if m["executable"] and (m["profile"]["test"] or "test" in m["target"]["kind"])}
    runners = {str(Path(c.program).resolve()): c for c in commands if c.kind == "run"}
    bins = {}
    units = {}
    readers = launcher_readers()
    locked = locked_archives()
    crates = {}
    mounted = set()
    manifests = {}
    for command in chosen:
        external = command.external
        text = command.script.read_text()
        out = command.out
        package = command.env["CARGO_PKG_NAME"]
        name = next(iter(command.values("--crate-name")))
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
        plain = external and command.kind == "rustc" and Path(command.program).name != "clippy-driver"
        units[out or command.script.name] = dict(
            name=name, package=package, script=str(command.script),
            command=without_launcher(command, readers) if plain else text,
            recorded=recorded(text),
            dir=str(command.package_dir), root=crate_root(command),
            files=package_files(command, manifests),
            out=out, kind=kind, finals=finals, external=external,
            clippy=Path(command.program).name == "clippy-driver")
    for command in chosen:
        key = command.out or command.script.name
        unit = units[key]
        edges, generated, reads = compiler_inputs(command, outputs, files, prebuilt)
        if missing := sorted(edges.keys() - units.keys()):
            raise Unsupported(f"{unit['name']} reads {missing[0]}, which the plan does not build")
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
        unit.update(deps=sorted(edges.keys() | {h["output"] for h in helpers}),
                    inputs=[artifact_input(p, f) for p, names in sorted(edges.items()) for f in sorted(names)],
                    helpers=helpers, sources=sources, prebuilt=sorted(reads),
                    view=archive(records, generated), runner="", executable="", runtime=[], runtimeView="",
                    runtimePrebuilt=[], runtimeTmp="")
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
            loaded = set()
            if out_dir := command.env.get("OUT_DIR"):
                (loaded if out_dir in prebuilt else runtime).add(out_dir if out_dir in prebuilt else Path(out_dir))
            if unit["external"]:
                runtime.add(registry_root(command.package_dir))
            for search in runner.env.get("LD_LIBRARY_PATH", "").split(os.pathsep):
                path = Path(search)
                if search in edges:
                    dynamic.extend(artifact_input(search, f) for f in sorted(files[search]) if ".so" in f)
                elif out := next((str(p) for p in (path, *path.parents) if str(p) in prebuilt), None):
                    loaded.add(out)
                elif search and path.is_relative_to(TARGET) and path.is_dir():
                    runtime.update(f for f in path.iterdir() if ".so" in f.name)
            mounted |= loaded
            unit.update(runner=str(runner.script), executable=executable.name, runtime=dynamic,
                        runtimeView=archive(records, runtime), runtimePrebuilt=sorted(loaded), runtimeTmp=tmp)
    if selected is None and runners:
        raise Unsupported("Cargo ran targets that were absent from the recorded plan")
    return units, crates, mounted


def recorded(text):
    """What names a compiler command as Cargo recorded it: a pass knows by
    it the unit a step built."""
    return hashlib.sha256(text.encode()).hexdigest()


def in_order(units):
    """The units, each after the units it reads."""
    graph = TopologicalSorter({key: unit["deps"] for key, unit in units.items()})
    try:
        return [units[key] for key in graph.static_order()]
    except CycleError as error:
        raise Unsupported("a cycle in the recorded dependency graph") from error


def final_plan(records, commands, messages, answers=ANSWERS):
    """Write the plan: every unit, once each build script has run. A script
    ran in a step of its own, and Cargo got its answer, or Cargo built and
    ran it in this pass."""
    outputs = command_outputs(commands)
    runs = script_runs(records)
    for run in runs:
        if not run.answered(answers) and not outputs[run.compiled].script.with_suffix(".sh.real").exists():
            raise Unsupported(f"the build script of {run.command.env.get('CARGO_PKG_NAME')} did not run")
    prebuilt = {run.out: run.key + ".tar" for run in runs if run.answered(answers)}
    units, crates, mounted = describe(records, commands, messages, prebuilt)
    ordered = in_order(units)
    detach(records, ordered, crates, prebuilt)
    (records / "plan.json").write_text(json.dumps({
        "supported": True, "units": ordered, "crates": [crates[path] for path in sorted(crates)],
        "prebuilt": [dict(path=path, archive=prebuilt[path]) for path in sorted(mounted)]}))


if __name__ == "__main__":
    mode, root, *options = sys.argv[1:]
    records = Path(root)
    try:
        if mode == "survey":
            survey(Path(root))
        elif mode == "begin":
            begin(records)
        elif mode == "work":
            work(records, Path(options[0]))
        elif mode == "required":
            named = required_sources([Path(line) for line in Path(options[0]).read_text().splitlines()])
            if named or named is None:
                (records / "needs-source").write_text("".join(f"{glob}\n" for glob in named or []))
        elif mode == "failed":
            named = stubs_read(compiled(records, Path(options[0])))
            named_file = Path("/view/named")
            if named_file.is_file():
                traced = narrow_needed([], records / "script-reads", named_file, failed=True)
                if traced is None:
                    named = []
                else:
                    named = list(dict.fromkeys(named + traced))
            (records / "needs-source").write_text("".join(f"{glob}\n" for glob in named))
        else:
            commands = [Command.read(path) for path in sorted(records.glob("*.args"))]
            messages = [json.loads(line) for line in (records / "cargo.jsonl").read_text().splitlines()]
            if mode == "wave":
                wave(records, commands, messages)
            else:
                coverage, stamp = options
                # A unit compiled from a stub is not the project's: the pass
                # names the stubs before it asks what the scripts read.
                stubs = stubs_read(compiled(records, Path(stamp))) if coverage == "partial" else []
                named_file = Path("/view/named")
                if coverage == "partial" and named_file.is_file():
                    traced = narrow_needed(messages, records / "script-reads", named_file, failed=False)
                    if traced is None:
                        wider = ("build script requires full source view", None)
                    elif stubs or traced:
                        combined = list(dict.fromkeys(stubs + traced))
                        wider = ("build script requires a wider view", combined)
                    else:
                        wider = None
                elif coverage == "partial":
                    wider = ("a unit compiled over a stub", stubs) if stubs else needs_source(messages)
                else:
                    wider = None
                if wider is not None:
                    script, named = wider
                    print(f"Build script requires a wider view: {script}", file=sys.stderr)
                    (records / "needs-source").write_text("".join(f"{glob}\n" for glob in named or []))
                    sys.exit(2)
                final_plan(records, commands, messages)
    except (Unsupported, KeyError, OSError, ValueError) as error:
        sys.exit(f"Cargo replay: {error}")
