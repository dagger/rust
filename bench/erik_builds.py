#!/usr/bin/env python3
"""Fresh-engine binary build sequences modeled on dagger/go PR #74."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import socket
import statistics
import subprocess
import threading
import time

parser = argparse.ArgumentParser()
parser.add_argument("--cli", type=Path, required=True)
parser.add_argument("--source", type=Path, required=True)
parser.add_argument("--module", type=Path, default=Path(__file__).resolve().parents[1])
parser.add_argument("--image", default="rust:1.99.1-bookworm@sha256:48b7f435b8fc6378ce43b44f15e3a47fd8919b2825f835c39bd4bd3da50af5b8")
parser.add_argument("--engine-image", default="registry.dagger.io/engine:v1.0.0-beta.21")
parser.add_argument("--output", type=Path, required=True)
parser.add_argument("--rounds", type=int, default=4)
parser.add_argument("--round-offset", type=int, default=0)
parser.add_argument("--only", nargs="+", choices=["artifacts", "cargo", "dev-artifacts", "cargo-dev"])
args = parser.parse_args()
args.output.mkdir(parents=True, exist_ok=False)
base_env = {k: v for k, v in os.environ.items() if k not in {
    "SSH_AUTH_SOCK", "DAGGER_SESSION_PORT", "DAGGER_SESSION_TOKEN", "DAGGER_CLOUD_TOKEN",
    "DAGGER_CLOUD_URL", "DAGGER_ENGINE", "DAGGER_CLOUD_ENGINE", "_EXPERIMENTAL_DAGGER_RUNNER_HOST",
} and not k.startswith("OTEL_EXPORTER_")}
base_env.update(DAGGER_NO_NAG="1")
rows, setup_rows = [], []
prime = args.output / "prime"
prime.mkdir()
(prime / "dagger.toml").write_text("")
subprocess.run(["git", "init", "--quiet", str(prime)], check=True)
(prime / "prime.graphql").write_text('{container {from(address:' + json.dumps(args.image) + '){sync}}}\n')
variants = args.only or ["artifacts", "cargo", "dev-artifacts", "cargo-dev"]
(args.output / "module-main.dang").write_bytes((args.module / "main.dang").read_bytes())
(args.output / "module-config.toml").write_bytes((args.module / "dagger-module.toml").read_bytes())
metadata = {
    "reference": "https://github.com/dagger/go/pull/74",
    "module_main_sha256": hashlib.sha256((args.module / "main.dang").read_bytes()).hexdigest(),
    "module_config_sha256": hashlib.sha256((args.module / "dagger-module.toml").read_bytes()).hexdigest(),
    "benchmark_sha256": hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
    "cli_sha256": hashlib.sha256(args.cli.read_bytes()).hexdigest(),
    "engine_image": args.engine_image,
    "rust_image": args.image,
    "source_revision": subprocess.check_output(["git", "-C", str(args.source), "rev-parse", "HEAD"], text=True).strip(),
    "backend": "Normal Cargo module; no package collections or experimental compiler dependency",
}
(args.output / "metadata.json").write_text(json.dumps(metadata, indent=2) + "\n")


def docker(*command, **kw):
    return subprocess.check_output(["docker", *command], text=True, **kw).strip()


def run(command, logfile, cwd=None, env=None, timeout=600, check=True):
    started = time.monotonic()
    with logfile.open("w") as log:
        process = subprocess.Popen(command, cwd=cwd, env=env, stdout=log, stderr=subprocess.STDOUT)
        timer = threading.Timer(timeout, process.kill)
        timer.start()
        try:
            process.wait()
        finally:
            timer.cancel()
    value = {"command": command, "seconds": time.monotonic() - started, "exit_code": process.returncode}
    if check and process.returncode:
        raise RuntimeError(f"{logfile}: {value}")
    return value


def save():
    (args.output / "observations.json").write_text(json.dumps(rows, indent=2) + "\n")
    (args.output / "setup.json").write_text(json.dumps(setup_rows, indent=2) + "\n")


def verify(binary, stage, run_dir, probe):
    binary.chmod(binary.stat().st_mode | 0o111)
    env = {"PATH": "/usr/bin:/bin", "LC_ALL": "C", "RUST_CACHE_BENCH_PROBE": "1"}
    version = subprocess.run([str(binary), "--no-config", "--version"], env=env, text=True, capture_output=True, check=True)
    corpus = run_dir / "corpus.txt"
    corpus.write_text("hay\nneedle\nhay\nneedle\n")
    search = subprocess.run([str(binary), "--no-config", "--color", "never", "-n", "needle", str(corpus)], env=env, text=True, capture_output=True, check=True)
    assert search.stdout == "2:needle\n4:needle\n", (stage, search)
    if stage != "first":
        assert f"rust-cache-internal-{probe}" in search.stderr, (stage, search.stderr)
    if stage in ["top-level", "no-change"]:
        assert f"rust-cache-top-{probe}" in version.stderr, (stage, version.stderr)
    return {"sha256": hashlib.sha256(binary.read_bytes()).hexdigest(), "size": binary.stat().st_size,
            "version": version.stdout, "search_stdout": search.stdout,
            "version_stderr": version.stderr, "search_stderr": search.stderr}


for round_no in range(args.round_offset, args.round_offset + args.rounds):
    order = variants if round_no % 2 == 0 else list(reversed(variants))
    for variant in order:
        tag = f"{round_no}-{variant}"
        run_dir = args.output / tag
        run_dir.mkdir()
        source = run_dir / "source"
        shutil.copytree(args.source, source, ignore=shutil.ignore_patterns(".git", "target", "dagger.toml", "dagger.lock"))
        subprocess.run(["git", "init", "--quiet", str(source)], check=True)
        (source / "dagger.toml").write_text("")
        internal = source / "crates/matcher/src/lib.rs"
        top = source / "crates/core/main.rs"
        original_internal, original_top = internal.read_text(), top.read_text()
        probe = 900000 + round_no
        name = "rust-erik-" + str(os.getpid()) + "-" + tag
        is_cargo = variant.startswith("cargo")
        incremental = variant in ["dev-artifacts", "cargo-dev"]
        env = dict(base_env, XDG_CONFIG_HOME=str(run_dir / "client-config"))
        created = False
        try:
            setup_start = time.monotonic()
            if is_cargo:
                docker("run", "--detach", "--name", name, "--mount", f"type=bind,src={source},dst=/src,readonly",
                       "--workdir", "/src", "--env", "GIT_DIR=/nonexistent", "--env", f"CARGO_INCREMENTAL={int(incremental)}",
                       "--env", "CARGO_BUILD_BUILD_DIR=/build", "--env", "CARGO_TARGET_DIR=/out", args.image, "sleep", "infinity")
                created = True
                docker("exec", name, "mkdir", "-p", "/bench")
                image_id = docker("inspect", "--format", "{{.Image}}", name)
            else:
                docker("run", "--detach", "--privileged", "--name", name, "--publish", "127.0.0.1::1234",
                       "--mount", f"type=volume,src={name},dst=/var/lib/dagger", args.engine_image,
                       "--addr", "tcp://0.0.0.0:1234")
                created = True
                info = json.loads(docker("inspect", name))[0]
                port = int(info["NetworkSettings"]["Ports"]["1234/tcp"][0]["HostPort"])
                env["_EXPERIMENTAL_DAGGER_RUNNER_HOST"] = f"tcp://127.0.0.1:{port}"
                image_id = info["Image"]
                for _ in range(150):
                    try:
                        with socket.create_connection(("127.0.0.1", port), timeout=1):
                            break
                    except OSError:
                        time.sleep(.2)
                # Only fetch the toolchain image: no module or Cargo compilation.
                run([str(args.cli), "api", "query", "--doc", str(prime / "prime.graphql")], run_dir / "prime.log", cwd=prime, env=env)
            setup_rows.append({"tag": tag, "container": name, "image_id": image_id,
                               "engine_volume": None if is_cargo else name,
                               "setup_seconds": time.monotonic() - setup_start})
            save()
            if not is_cargo:
                module = args.module
                entry = "dev-artifacts" if incremental else "artifacts"
                base = [str(args.cli), "api", "call", "-m", str(module), "--image", args.image, "--locked",
                        "--cache-key", "rust-erik-builds", entry, "--source", str(source), "file", "--path", "debug/rg"]
            previous = None
            for stage in ["first", "internal", "top-level", "no-change"]:
                if stage == "internal":
                    needle = "pub fn new(start: usize, end: usize) -> Match {"
                    edit = needle + '\n        if std::env::var_os("RUST_CACHE_BENCH_PROBE").is_some() { eprintln!("rust-cache-internal-' + str(probe) + '"); }'
                    assert needle in original_internal
                    internal.write_text(original_internal.replace(needle, edit, 1))
                if stage == "top-level":
                    needle = "fn main() -> ExitCode {"
                    edit = needle + '\n    if std::env::var_os("RUST_CACHE_BENCH_PROBE").is_some() { eprintln!("rust-cache-top-' + str(probe) + '"); }'
                    assert needle in original_top
                    top.write_text(original_top.replace(needle, edit, 1))
                pressure = {kind: Path(f"/proc/pressure/{kind}").read_text() for kind in ["cpu", "io", "memory"]}
                if is_cargo:
                    script = """set +e
start_ns=$(date +%s%N)
cargo build --workspace --locked --message-format=json-render-diagnostics > /bench/cargo.jsonl 2> /bench/cargo.stderr
code=$?
end_ns=$(date +%s%N)
printf '%s %s %s\n' "$start_ns" "$end_ns" "$code" > /bench/timing
exit "$code"
"""
                    measured = run(["docker", "exec", name, "sh", "-c", script], run_dir / (stage + ".log"))
                    docker("cp", name + ":/bench/timing", str(run_dir / (stage + "-timing.txt")))
                    start_ns, end_ns, status = map(int, (run_dir / (stage + "-timing.txt")).read_text().split())
                    seconds = (end_ns - start_ns) / 1e9
                    assert status == 0
                    docker("cp", name + ":/bench/cargo.jsonl", str(run_dir / (stage + "-cargo.jsonl")))
                    docker("cp", name + ":/bench/cargo.stderr", str(run_dir / (stage + "-cargo.stderr")))
                    compiled = []
                    for line in (run_dir / (stage + "-cargo.jsonl")).read_text().splitlines():
                        try:
                            message = json.loads(line)
                        except ValueError:
                            continue
                        if message.get("reason") == "compiler-artifact" and not message.get("fresh"):
                            compiled.append(message["package_id"])
                    if stage == "no-change":
                        assert not compiled, compiled
                    else:
                        assert compiled, (tag, stage)
                    binary = run_dir / (stage + "-rg")
                    docker("cp", name + ":/out/debug/rg", str(binary))
                else:
                    measured = run(base + ["sync"], run_dir / (stage + ".log"), cwd=source, env=env)
                    seconds = measured["seconds"]
                    binary = run_dir / (stage + "-rg")
                    run(base + ["export", "--path", str(binary)], run_dir / (stage + "-export.log"), cwd=source, env=env)
                    compiled = None
                check = verify(binary, stage, run_dir, probe)
                if stage == "no-change":
                    assert check["sha256"] == previous["sha256"], (tag, previous, check)
                previous = check
                row = {"round": round_no, "variant": variant, "stage": stage, "seconds": seconds,
                       "outer_process": measured, "incremental": incremental, "compiled_packages": compiled,
                       "binary": check, "pressure_before": pressure,
                       "pressure_after": {kind: Path(f"/proc/pressure/{kind}").read_text() for kind in pressure}}
                rows.append(row)
                save()
                print(tag, stage, f"{seconds:.3f}s", flush=True)
            if incremental:
                root = "/build" if is_cargo else "/var/lib/dagger"
                state = docker("exec", name, "find", root, "-type", "f", "-name", "dep-graph.bin")
                (run_dir / "incremental-state.txt").write_text(state + "\n")
                assert state, f"{tag} did not retain rustc incremental state"
        finally:
            if created:
                subprocess.run(["docker", "stop", "--timeout", "30", name], stdout=subprocess.DEVNULL, check=True)
                subprocess.run(["docker", "rm", name], stdout=subprocess.DEVNULL, check=True)
                if not is_cargo:
                    subprocess.run(["docker", "volume", "rm", name], stdout=subprocess.DEVNULL, check=True)

summary = {**metadata, "protocol": "Independent first/internal/top-level/no-change build sequences, alternating variant order; fresh engine or native container per sequence.",
           "target": "cargo build --workspace; debug/rg binary demanded and behavior verified after every sample",
           "toolchain_image_primed_outside_timing": True, "compiled_caches_initially_empty": True,
           "registry_downloads_in_first_build": True, "rust_stdlib": "Prebuilt in the pinned toolchain image",
           "native_cargo_timing": "Inside the same Rust container image; excludes Docker exec startup",
           "dagger_timing": "Complete CLI command through binary sync; binary export and verification outside timing",
           "rounds": args.rounds, "round_offset": args.round_offset, "results": {}}
for variant in variants:
    summary["results"][variant] = {}
    for stage in ["first", "internal", "top-level", "no-change"]:
        values = [r["seconds"] for r in rows if r["variant"] == variant and r["stage"] == stage]
        summary["results"][variant][stage] = {"median": statistics.median(values), "min": min(values), "max": max(values), "samples": values}
summary["nonincremental_binary_equivalence"] = {}
for stage in ["first", "internal", "top-level", "no-change"]:
    for round_no in range(args.round_offset, args.round_offset + args.rounds):
        hashes = {r["variant"]: r["binary"]["sha256"] for r in rows if r["stage"] == stage and r["round"] == round_no and not r["incremental"]}
        summary["nonincremental_binary_equivalence"][f"{round_no}-{stage}"] = {"hashes": hashes, "compared": len(hashes) > 1,
                                                                               "identical": len(set(hashes.values())) == 1 if len(hashes) > 1 else None}
(args.output / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
print(json.dumps(summary, indent=2))

for key, comparison in summary["nonincremental_binary_equivalence"].items():
    if comparison["compared"]:
        assert comparison["identical"], (key, comparison)
