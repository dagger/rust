"""Shared harness for Rust module end-to-end tests."""
import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess

DEFAULT_IMAGE = "rust:1.100.1-bookworm@sha256:49b7b30d7c9511319995d1d5f6ad7a1859588064d6d8cb67dac487c548d71d86"
MODULE_ROOT = Path(__file__).resolve().parents[1]

_STRIP_KEYS = frozenset({"SSH_AUTH_SOCK", "TRACEPARENT", "TRACESTATE", "BAGGAGE"})
_STRIP_PREFIXES = ("DAGGER_", "OTEL_", "_EXPERIMENTAL_DAGGER")
_ANSI_RE = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")
_UNSET = object()


def strip_ansi(text):
    return _ANSI_RE.sub("", text)


def clean_env(engine, output, *, base=None, extra=None):
    """Return a subprocess environment isolated from outer Dagger/OTEL/SSH state."""
    source = os.environ if base is None else base
    env = {k: v for k, v in source.items() if k not in _STRIP_KEYS and not k.startswith(_STRIP_PREFIXES)}
    env.update(DAGGER_ENGINE=engine, DAGGER_NO_NAG="1", XDG_CONFIG_HOME=str(Path(output) / "config"))
    if extra:
        env.update(extra)
    return env


def common_parser(description, *, raw_description=False):
    kwargs = {"formatter_class": argparse.RawDescriptionHelpFormatter} if raw_description else {}
    parser = argparse.ArgumentParser(description=description, **kwargs)
    parser.add_argument("--cli", type=Path, required=True)
    parser.add_argument("--engine", required=True, help="engine address, e.g. tcp://127.0.0.1:1234")
    parser.add_argument("--output", type=Path, required=True)
    return parser


def git_run(project, *args, identity="test", capture=False):
    cmd = ["git", "-C", str(project), "-c", f"user.name={identity}",
           "-c", f"user.email={identity}@example.com", "-c", "commit.gpgsign=false", *args]
    if capture:
        return subprocess.run(cmd, check=True, capture_output=True, text=True).stdout
    subprocess.run(cmd, check=True, stdout=subprocess.DEVNULL)
    return None


def write_dagger_toml(project, *settings, source=MODULE_ROOT, image=DEFAULT_IMAGE):
    lines = ["[modules.rust]", f"source = {json.dumps(str(source))}"]
    if image is not None or settings:
        lines.append("[modules.rust.settings]")
        if image is not None:
            lines.append(f"image = {json.dumps(image)}")
        lines.extend(settings)
    (Path(project) / "dagger.toml").write_text("\n".join(lines) + "\n")


def copy_module(source, destination, *, inject_main=None):
    source, destination = Path(source), Path(destination)
    destination.mkdir(parents=True, exist_ok=True)
    shutil.copy2(source / "dagger-module.toml", destination / "dagger-module.toml")
    for dang in source.glob("*.dang"):
        shutil.copy2(dang, destination / dang.name)
    shutil.copytree(source / "compiler", destination / "compiler")
    if inject_main:
        main_file = destination / "main.dang"
        text = main_file.read_text()
        assert "type Rust {" in text, f"missing type Rust in {main_file}"
        main_file.write_text(text.replace("type Rust {", "type Rust {" + inject_main, 1))


class TestWorkspace:
    """Fixture directory and Dagger CLI runner for one test suite."""

    def __init__(self, root, cli, engine, output, *, module=MODULE_ROOT, image=DEFAULT_IMAGE,
                 identity="test", env_extra=None, timeout=1800):
        self.root, self.cli, self.output = Path(root), Path(cli).resolve(), Path(output).resolve()
        self.module, self.image, self.identity, self.timeout = Path(module), image, identity, timeout
        self.env = clean_env(engine, self.output, extra=env_extra)
        self.calls = 0

    def init_git(self):
        subprocess.run(["git", "init", "--quiet", str(self.root)], check=True)

    def git(self, *args, capture=False):
        return git_run(self.root, *args, identity=self.identity, capture=capture)

    def commit(self, message, *, exclude_dagger=True, allow_empty=False):
        self.git("add", "-A", *((":!dagger.toml",) if exclude_dagger else ()))
        self.git("commit", "--quiet", *(("--allow-empty",) if allow_empty else ()), "-m", message)

    def reset(self, *clean_args):
        self.git("checkout", "--quiet", ".")
        if clean_args:
            self.git("clean", "--quiet", "-fd", *clean_args)

    def write(self, rel, content):
        path = self.root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content)

    def write_files(self, files):
        for rel, content in files.items():
            self.write(rel, content)

    def append(self, rel, content):
        path = self.root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        with path.open("a") as stream:
            stream.write(content)

    def read(self, rel):
        return (self.root / rel).read_text()

    def unlink(self, rel):
        (self.root / rel).unlink()

    def configure(self, *settings, source=None, image=_UNSET):
        write_dagger_toml(self.root, *settings, source=self.module if source is None else source,
                          image=self.image if image is _UNSET else image)

    def run_cmd(self, cmd, log_path, *, timeout=None, extra_env=None):
        log_path = Path(log_path)
        log_path.parent.mkdir(parents=True, exist_ok=True)
        env = self.env if not extra_env else self.env | extra_env
        with log_path.open("w") as out:
            return subprocess.run(cmd, cwd=self.root, env=env, stdout=out, stderr=subprocess.STDOUT,
                                  timeout=self.timeout if timeout is None else timeout).returncode

    def dagger(self, label, *command, expect=True, timeout=None, log_path=None, extra_env=None, tail=40):
        self.calls += 1
        log = Path(log_path) if log_path else self.output / f"{label}.log"
        code = self.run_cmd([str(self.cli), *command], log, timeout=timeout, extra_env=extra_env)
        if expect is not None and (code == 0) != expect:
            print("\n".join(log.read_text(errors="replace").splitlines()[-tail:]), flush=True)
            raise AssertionError(f"{label}: exit code {code}; full log: {log}")
        return code, log
