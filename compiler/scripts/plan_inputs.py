"""Check whether the planning source view covers the inputs of build scripts."""
from pathlib import Path

SOURCE = Path("/src")
VIEW = Path("/view/files")


def viewed(path):
    return (VIEW / path.relative_to(SOURCE)).is_file()


def lacking(path, package=False):
    """Patterns for the Rust files under a path that the view lacks.

    Cargo follows links, so what a link leads to is read as well. A package
    is its directory without the packages nested in it. None where the path,
    or a link under it, leads out of the workspace: no pattern supplies that.
    """
    patterns, missing, seen = [], False, set()
    roots = [path]
    while roots:
        root = roots.pop(0).resolve()
        if not root.is_relative_to(SOURCE):
            return None
        if root in seen:
            continue
        name = root.relative_to(SOURCE)
        if not root.is_dir():
            if root.suffix == ".rs" and not viewed(root):
                missing = True
                patterns.append(f"!{name}")
            continue
        patterns.append("!**/*.rs" if root == SOURCE else f"!{name}/**/*.rs")
        pending = [root]
        while pending:
            directory = pending.pop()
            seen.add(directory)
            for entry in sorted(directory.iterdir()):
                if entry.is_symlink():
                    roots.append(entry)
                elif not entry.is_dir():
                    missing = missing or (entry.suffix == ".rs" and not viewed(entry))
                elif package and (entry / "Cargo.toml").is_file():
                    patterns.append(f"{entry.relative_to(SOURCE)}/**/*.rs")
                else:
                    pending.append(entry)
    return patterns if missing else []


def dep_inputs(depfile):
    """The sources rustc says a compile read: an empty Make rule for each,
    including what include! names. None where a name is escaped."""
    lines = depfile.read_text().splitlines()
    inputs = [line[:-1] for line in lines if line.endswith(":") and not line.startswith("#")]
    return None if any("\\" in name for name in inputs) else inputs


def stubs_read(units):
    """Patterns for the Rust files that units a pass compiled read as stubs,
    or none where that is not what the ones that failed lacked.

    A unit is its package, the files rustc says its compile read, which it
    lists for a compile that fails as well (None where it listed none), and
    whether it failed. A build script that includes a source of its package,
    or declares one as a module, does not compile over a stub. The stubs a
    unit read are named, so that an edit to another file of the package
    leaves the pass cached. A unit that failed without reading one takes its
    package's sources, and whatever else fails takes all of the sources. A
    package comes after the one it is nested in, whose patterns leave it
    out, and a file after them all.
    """
    packages, files = [], set()
    for package, read, failed in sorted(units, key=lambda unit: len(unit[0].parts)):
        stubs = {f"!{path.relative_to(SOURCE)}" for path in read or []
                 if path.suffix == ".rs" and path.is_relative_to(SOURCE) and path.is_file() and not viewed(path)}
        files |= stubs
        if failed and not stubs:
            lack = lacking(package, package=True) if package.is_relative_to(SOURCE) else None
            if not lack:
                return []
            packages += lack
    return packages + sorted(files)


def required_sources(packages):
    """Patterns for the Rust files of packages, where the view lacks some.

    A library of the workspace that a build script is compiled from may read
    any of its own sources. None where one leads out of the workspace.
    """
    named = []
    for package in sorted(packages, key=lambda package: len(package.parts)):
        lack = lacking(package, package=True)
        if lack is None:
            return None
        named += lack
    return named


def supplied(path):
    return lacking(path) == []


def compiler_inputs(artifact):
    """Whether the view supplied every source a build script was compiled from."""
    script = Path(artifact["target"]["src_path"])
    for output in artifact["filenames"]:
        for depfile in Path(output).parent.glob("*.d"):
            inputs = dep_inputs(depfile)
            if inputs is None:
                return False
            for cwd in (SOURCE, Path(artifact["manifest_path"]).parent):
                paths = [(cwd / name).resolve() for name in inputs]
                if script in paths and all(supplied(p) for p in paths if p.is_relative_to(SOURCE)):
                    return True
    return False


def rerun_directives(message):
    out = Path(message["out_dir"]).parent
    # Cargo saves build-script stdout beside OUT_DIR. Support both layouts.
    stdout = next((p for p in (out / "run/stdout", out / "output") if p.is_file()), None)
    if stdout is None:
        return
    for line in stdout.read_text().splitlines():
        directive = line.removeprefix("cargo::") if line.startswith("cargo::") else line.removeprefix("cargo:")
        if directive == line:
            continue
        key, _, value = directive.partition("=")
        yield key, value


def runtime_lacking(message, manifest):
    declared = False
    named = []
    for key, value in rerun_directives(message):
        if key == "rerun-if-changed":
            lack = lacking(manifest.parent / value) if value else None
            if lack is None:
                return None
            named += lack
            declared = True
        elif key == "rerun-if-env-changed":
            declared = True
    # With no rerun directives, Cargo watches the package by default.
    return named if declared else lacking(manifest.parent, package=True)


def needs_source(messages):
    """What the build scripts read that the view lacks, or None.

    A pair: the script it was found for, and the Rust files as patterns that
    put them back among the files a view excludes, in the order to add them.
    The patterns are None where only all of the sources will do.
    """
    scripts = {}
    for msg in messages:
        if msg["reason"] != "compiler-artifact":
            continue
        target = msg["target"]
        manifest = Path(msg["manifest_path"])
        if "custom-build" in target["kind"]:
            if manifest.is_relative_to(SOURCE) and not compiler_inputs(msg):
                return target["src_path"], None
            scripts[msg["package_id"]] = manifest
    found, named = None, []
    for msg in messages:
        if msg["reason"] != "build-script-executed" or msg["package_id"] not in scripts:
            continue
        manifest = scripts[msg["package_id"]]
        if manifest.is_relative_to(SOURCE):
            lack = runtime_lacking(msg, manifest)
            if lack is None:
                return str(manifest), None
            if lack:
                found = found or str(manifest)
                named += lack
        elif any(key == "rerun-if-changed" and (manifest.parent / value).resolve().is_relative_to(SOURCE)
                 for key, value in rerun_directives(msg)):
            return str(manifest), None
    return (found, named) if named else None
