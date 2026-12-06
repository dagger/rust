"""The files a package consists of, as its manifest lists them."""
import os
from pathlib import Path
import re
import tomllib

# What Cargo keeps whatever the list says. A manifest that names no readme
# has the one found under these names.
ALWAYS = ["Cargo.toml", "Cargo.lock"]
READMES = ["README.md", "README.txt", "README"]


def listed(manifest):
    """Patterns, from the package's directory, for the files its manifest
    lists (package.include). None when it lists none: the package is then
    its whole directory.

    Cargo reads the list as the lines of a .gitignore at the package's root,
    and keeps a file when a rule matches it or a directory above it. A
    directory filter keeps the same files given each rule from the root: a
    rule with no separator before its end matches at any depth. A list with
    a rule that takes files back out, or that escapes a character, is not
    read: the whole directory holds what such a list keeps.
    """
    try:
        package = tomllib.loads(manifest.read_text())["package"]
    except (OSError, ValueError, KeyError):
        return []
    directory = manifest.parent
    inherited = {}
    if any(isinstance(package.get(key), dict) for key in ("include", "readme", "license-file")):
        inherited = workspace_package(directory)
        if inherited is None:
            return []

    def setting(key):
        value = package.get(key)
        if isinstance(value, dict):
            return (inherited[1].get(key), inherited[0]) if value.get("workspace") else (None, directory)
        return value, directory

    rules, _ = setting("include")
    if not isinstance(rules, list) or not rules or not all(isinstance(rule, str) for rule in rules):
        return []
    patterns = list(ALWAYS)
    for rule in rules:
        rule = rule.rstrip(" ").rstrip("/")
        if rule.startswith("!") or "\\" in rule:
            return []
        if rule and not rule.startswith("#"):
            patterns.append(rule.lstrip("/") if "/" in rule else "**/" + rule)
    # The readme and the license file belong to the package wherever the
    # list leaves them, when they lie in its directory.
    readme, base = setting("readme")
    named = READMES if readme in (None, True) else [readme] if isinstance(readme, str) else []
    license_file, license_base = setting("license-file")
    for name, base in [(name, base) for name in named] + [(license_file, license_base)]:
        if isinstance(name, str):
            path = Path(os.path.normpath(base / name))
            if path.is_relative_to(directory):
                patterns.append(str(path.relative_to(directory)))
    return list(dict.fromkeys(patterns))


def workspace_package(directory):
    """The directory of the workspace a package inherits from, and what its
    manifest gives every member (workspace.package)."""
    for above in (directory, *directory.parents):
        try:
            workspace = tomllib.loads((above / "Cargo.toml").read_text()).get("workspace")
        except (OSError, ValueError):
            continue
        if isinstance(workspace, dict):
            return above, workspace.get("package", {})
    return None


def keeps(patterns, path):
    """Whether a directory filter of these patterns keeps the file at path:
    one matches it or a directory above it. A pattern this does not read
    (a character class) keeps nothing here, and the caller gives the whole
    directory."""
    return any(re.fullmatch(expression(pattern) + "(/.*)?", path) for pattern in patterns)


def expression(pattern):
    out, at = "", 0
    while at < len(pattern):
        if pattern.startswith("**/", at):
            out, at = out + "(.*/)?", at + 3
        elif pattern.startswith("**", at):
            out, at = out + ".*", at + 2
        elif pattern[at] == "*":
            out, at = out + "[^/]*", at + 1
        elif pattern[at] == "?":
            out, at = out + "[^/]", at + 1
        else:
            out, at = out + re.escape(pattern[at]), at + 1
    return out
