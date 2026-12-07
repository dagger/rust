"""Check whether the planning source view covers the inputs of build scripts."""
import os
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


def _norm_under_source(path):
    """Normalize a path lexically without requiring it to exist.
    Returns None if the path escapes SOURCE, or the relative POSIX path
    ("" for SOURCE itself)."""
    norm = Path(os.path.normpath(str(path)))
    if not norm.is_relative_to(SOURCE):
        return None
    rel = norm.relative_to(SOURCE)
    return "" if str(rel) == "." else rel.as_posix()


def _nested_packages(directory):
    """Relative POSIX paths of workspace packages nested strictly inside directory."""
    found = []
    if not directory.is_dir():
        return found
    pending = [directory]
    while pending:
        cur = pending.pop()
        for entry in sorted(cur.iterdir()):
            if entry.is_symlink() or not entry.is_dir():
                continue
            if (entry / "Cargo.toml").is_file():
                found.append(entry.relative_to(SOURCE).as_posix())
            else:
                pending.append(entry)
    return sorted(found)


def _read_directives_file(path):
    if not path.is_file():
        return
    for line in path.read_text(errors="replace").splitlines():
        directive = line.removeprefix("cargo::") if line.startswith("cargo::") else line.removeprefix("cargo:")
        if directive == line:
            continue
        key, _, value = directive.partition("=")
        yield key, value


def narrow_needed(messages, trace_file, named_file, failed=False):
    """Patterns for workspace files (Rust or non-Rust) that a narrow planning
    pass lacked, or None when only the full source tree will do.

    Returns [] once every path watched or probed by workspace build scripts is
    covered by VIEW or already requested in named_file.
    """
    already_lines = [
        line.strip()
        for line in (named_file.read_text().splitlines() if named_file.is_file() else [])
        if line.strip()
    ]
    already_set = set(already_lines)
    inc_files = set()
    inc_dirs = set()
    inc_rs_dirs = set()
    exc_dirs = set()
    for pat in already_lines:
        if pat.startswith("!"):
            body = pat[1:]
            if body.endswith("/**/*.rs"):
                inc_rs_dirs.add(body.removesuffix("/**/*.rs"))
            elif body == "**/*.rs":
                inc_rs_dirs.add("")
            elif body.endswith("/**"):
                inc_dirs.add(body.removesuffix("/**"))
            elif body == "**":
                inc_dirs.add("")
            else:
                inc_files.add(body)
        else:
            if pat.endswith("/**"):
                exc_dirs.add(pat.removesuffix("/**"))

    def is_excluded(rel):
        return any(rel == d or rel.startswith(d + "/") for d in exc_dirs)

    def is_covered(rel, is_dir=False):
        if is_excluded(rel):
            return False
        if is_dir:
            return "" in inc_dirs or any(rel == d or rel.startswith(d + "/") for d in inc_dirs)
        if rel in inc_files:
            return True
        if "" in inc_dirs or any(rel == d or rel.startswith(d + "/") for d in inc_dirs):
            return True
        if rel.endswith(".rs") and ("" in inc_rs_dirs or any(rel.startswith(d + "/") for d in inc_rs_dirs)):
            return True
        return False

    dir_patterns = []
    file_patterns = []
    seen_out = set()

    def emit(pat, is_dir_pat=False):
        if pat in already_set or pat in seen_out:
            return
        seen_out.add(pat)
        (dir_patterns if is_dir_pat else file_patterns).append(pat)

    def require_dir(rel, package=False):
        if rel == "":
            return False
        if not is_covered(rel, is_dir=True):
            emit(f"!{rel}/**", is_dir_pat=True)
            if package:
                for nested in _nested_packages(SOURCE / rel):
                    emit(f"{nested}/**", is_dir_pat=True)
        return True

    def require_path(rel, depth=0):
        if depth > 8:
            return False
        if rel == "":
            return True
        view_p = VIEW / rel
        src_p = SOURCE / rel
        # Follow symlinks that exist in the mounted view so their targets are
        # also checked and included.
        if view_p.is_symlink() or src_p.is_symlink():
            link_src = view_p if view_p.is_symlink() else src_p
            try:
                raw_target = os.readlink(link_src)
            except OSError:
                return False
            target_abs = Path(raw_target) if os.path.isabs(raw_target) else (src_p.parent / raw_target)
            target_rel = _norm_under_source(target_abs)
            if target_rel is None:
                return False
            if not is_covered(rel, is_dir=False) and not view_p.is_symlink():
                emit(f"!{rel}")
            return require_path(target_rel, depth + 1)
        if view_p.is_file():
            return True
        if src_p.is_file():
            # Stub .rs or stub README present in /src but not in /view/files.
            if not is_covered(rel, is_dir=False):
                emit(f"!{rel}")
            return True
        if src_p.is_dir():
            # Existing directory (e.g. ancestor traversed by canonicalize);
            # pure stat does not list its contents.
            return True
        # Nonexistent path (ENOENT): could be a missing file OR a missing
        # directory in source, or an optional file to watch for future creation.
        if not is_covered(rel, is_dir=False):
            emit(f"!{rel}")
        if not is_covered(rel, is_dir=True):
            emit(f"!{rel}/**", is_dir_pat=True)
        return True

    def require_rerun_value(manifest_dir, value):
        if not value:
            return False
        rel = _norm_under_source(Path(manifest_dir) / value)
        if rel is None or rel == "":
            return False
        src_p = SOURCE / rel
        view_p = VIEW / rel
        if src_p.is_dir() or value.endswith("/"):
            return require_dir(rel, package=False)
        if view_p.is_file() and not view_p.is_symlink():
            return True
        return require_path(rel)

    traced_scripts = []
    if trace_file is not None and trace_file.is_file():
        for line in trace_file.read_text(errors="replace").splitlines():
            if not line:
                continue
            if line == "UNSUPPORTED":
                return None
            parts = line.split("\t")
            tag = parts[0]
            if tag == "SCRIPT" and len(parts) == 3:
                traced_scripts.append((parts[1], parts[2]))
            elif tag == "DIR" and len(parts) == 2:
                rel = _norm_under_source(parts[1])
                if rel is None or not require_dir(rel, package=False):
                    return None
            elif tag == "PATH" and len(parts) == 2:
                rel = _norm_under_source(parts[1])
                if rel is None:
                    continue
                if not require_path(rel):
                    return None

    if failed:
        # Collect any rerun-if-changed directives printed by build scripts
        # before failing (e.g. hk/build/mod.rs prints all watched paths first).
        for manifest_dir, out_dir in traced_scripts:
            if not Path(manifest_dir).is_relative_to(SOURCE):
                continue
            out = Path(out_dir).parent
            stdout = next((p for p in (out / "run/stdout", out / "output") if p.is_file()), None)
            if stdout is None:
                continue
            for key, value in _read_directives_file(stdout):
                if key == "rerun-if-changed":
                    if not require_rerun_value(manifest_dir, value):
                        return None
        return dir_patterns + file_patterns

    # Succeeded pass: verify compile-time inputs (.d) and runtime rerun
    # directives for every workspace build script.
    scripts = {}
    for msg in messages:
        if msg.get("reason") != "compiler-artifact":
            continue
        target = msg["target"]
        manifest = Path(msg["manifest_path"])
        if "custom-build" in target["kind"]:
            if manifest.is_relative_to(SOURCE):
                script = Path(target["src_path"])
                found_dep = False
                for output in msg["filenames"]:
                    for depfile in Path(output).parent.glob("*.d"):
                        inputs = dep_inputs(depfile)
                        if inputs is None:
                            return None
                        for cwd in (SOURCE, manifest.parent):
                            paths = [Path(os.path.normpath(str(cwd / name))) for name in inputs]
                            if script in paths:
                                found_dep = True
                                for p in paths:
                                    rel = _norm_under_source(p)
                                    if rel is not None and not require_path(rel):
                                        return None
                                break
                        if found_dep:
                            break
                    if found_dep:
                        break
                if not found_dep:
                    return None
            scripts[msg["package_id"]] = manifest

    for msg in messages:
        if msg.get("reason") != "build-script-executed" or msg["package_id"] not in scripts:
            continue
        manifest = scripts[msg["package_id"]]
        if manifest.is_relative_to(SOURCE):
            declared = False
            for key, value in rerun_directives(msg):
                if key == "rerun-if-changed":
                    if not require_rerun_value(manifest.parent, value):
                        return None
                    declared = True
                elif key == "rerun-if-env-changed":
                    declared = True
            if not declared:
                pkg_rel = _norm_under_source(manifest.parent)
                if pkg_rel is None or not require_dir(pkg_rel, package=True):
                    return None
        else:
            for key, value in rerun_directives(msg):
                if key == "rerun-if-changed" and value:
                    if (manifest.parent / value).resolve().is_relative_to(SOURCE):
                        return None

    return dir_patterns + file_patterns
