"""Read checksum-keyed crates.io archives from Cargo.lock."""
import json
import os
from pathlib import Path
import re
import tomllib

SOURCE = Path("/src")
CARGO_HOME = Path(os.environ.get("CARGO_HOME", "/usr/local/cargo"))


def locked_crates():
    """Archives eligible for checksum-keyed downloads from crates.io."""
    for directory in (SOURCE / ".cargo", CARGO_HOME, Path("/.cargo")):
        for name in ("config", "config.toml"):
            config = directory / name
            if config.is_file():
                settings = tomllib.loads(config.read_text())
                if settings.keys() & {"include", "source", "registries", "registry", "http", "net"}:
                    return []
    if any(key.startswith(("CARGO_REGISTRIES_", "CARGO_HTTP_", "CARGO_NET_", "CARGO_SOURCE_"))
           for key in os.environ):
        return []
    packages = tomllib.loads((SOURCE / "Cargo.lock").read_text()).get("package", [])
    crates = []
    for package in packages:
        if package.get("source") != "registry+https://github.com/rust-lang/crates.io-index":
            continue
        name, version, checksum = (package.get(key, "") for key in ("name", "version", "checksum"))
        if (re.fullmatch(r"[A-Za-z0-9_-]+", name) and re.fullmatch(r"[A-Za-z0-9.+-]+", version)
                and re.fullmatch(r"[0-9a-f]{64}", checksum)):
            crates.append(dict(name=name, version=version, checksum=checksum))
    return crates


if __name__ == "__main__":
    print(json.dumps(locked_crates()))
