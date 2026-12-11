#!/usr/bin/env python3
"""Disk/GC-guarded, repeatable benchmark suite for dagger/rust vs incremental Cargo."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from datetime import date
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shlex
import shutil
import statistics
import subprocess
import sys
import time

try:
    from bench.command import run_logged
except ImportError:
    from command import run_logged

IMAGE = "rust:1.100.1-bookworm@sha256:49b7b30d7c9511319995d1d5f6ad7a1859588064d6d8cb67dac487c548d71d86"
ENGINE = "registry.dagger.io/engine:v1.0.0-beta.31"
ORPHAN_PREFIX = "dagger-bench-"
MIN_FREE_GIB = 60.0
MIN_FREE_PCT = 12.0
ENGINE_GC_CONFIG = {
    "gc": {"enabled": True, "reservedSpace": "30GB", "maxUsedSpace": "50GB", "minFreeSpace": "15%"}
}
CARGO_LOCK_NEEDLE = "Blocking waiting for file lock"
_GC_PATTERNS = (
    re.compile(r"dagql prune(?:d result| applied)", re.IGNORECASE),
    re.compile(r"\b(?:reclaimed|evicted)(?:Bytes|_bytes|Entries)?=[1-9]\d*", re.IGNORECASE),
    re.compile(r"\bpruned\s+[1-9]\d*\s+(?:bytes|entries|records|results|snapshots)", re.IGNORECASE),
)
_FN_DECL = re.compile(r"^[ \t]*(?:pub(?:\([^)]*\))?[ \t]+)?(?:async[ \t]+)?fn[ \t]+[A-Za-z_][A-Za-z0-9_]*[ \t]*\(")
_DROP_ENV = {
    "SSH_AUTH_SOCK", "DAGGER_SESSION_PORT", "DAGGER_SESSION_TOKEN", "DAGGER_CLOUD_TOKEN",
    "DAGGER_CLOUD_URL", "DAGGER_ENGINE", "DAGGER_CLOUD_ENGINE",
    "_EXPERIMENTAL_DAGGER_RUNNER_HOST", "TRACEPARENT", "TRACESTATE", "BAGGAGE",
}


@dataclass(frozen=True)
class ProjectSpec:
    name: str
    repo: str | None
    rev: str | None
    leaf: str
    shared: str | None = None
    crate: str | None = None
    crate_file: str | None = None
    apt: tuple[str, ...] = ()
    local_dir: Path | None = None


PROJECTS: dict[str, ProjectSpec] = {
    "ripgrep": ProjectSpec("ripgrep", "https://github.com/BurntSushi/ripgrep", "6892bc2b7efe5909cbbeec8f757ed2c4c76b1d30",
                           "crates/core/main.rs", "crates/matcher/src/lib.rs", "globset", "crates/globset/src/lib.rs"),
    "fd": ProjectSpec("fd", "https://github.com/sharkdp/fd", "240f5f872a41bc4d4685d033fc0bc480fbf2bd4d",
                      "src/main.rs", None, "fd-find", "src/main.rs"),
    "hk": ProjectSpec("hk", "https://github.com/jdx/hk", "93ac7a2873333b861b6225a39785f893168aeaf5",
                      "src/main.rs", None, "hk", "src/main.rs"),
    "mise": ProjectSpec("mise", "https://github.com/jdx/mise", "6a4d9253d8102e764bfd48d6c43115758d8bc831",
                        "src/cli/version.rs", "crates/mise-util/src/lib.rs", "mise-util",
                        "crates/mise-util/src/lib.rs", ("cmake", "pkg-config", "libssl-dev")),
}


def sh(*cmd, check=True, **kw):
    proc = subprocess.run(cmd, text=True, capture_output=True, **kw)
    if check and proc.returncode:
        sys.stderr.write(proc.stderr or proc.stdout)
        proc.check_returncode()
    return proc.stdout.strip()


def git(directory, *args):
    return sh("git", "-C", str(directory), "-c", "user.name=bench",
              "-c", "user.email=bench@example.com", "-c", "commit.gpgsign=false", *args)


def existing_ancestor(path: Path) -> Path:
    cur = path.resolve()
    while not cur.exists() and cur != cur.parent:
        cur = cur.parent
    return cur


def docker_root_dir() -> Path:
    proc = subprocess.run(["docker", "info", "--format", "{{.DockerRootDir}}"], text=True, capture_output=True)
    return Path(proc.stdout.strip()) if proc.returncode == 0 and proc.stdout.strip() else Path("/var/lib/docker")


def check_disk_headroom(paths, *, min_free_gib=MIN_FREE_GIB, min_free_pct=MIN_FREE_PCT, disk_usage_fn=None):
    usage_fn = disk_usage_fn or shutil.disk_usage
    reports, violations = [], []
    for raw in paths:
        target = existing_ancestor(Path(raw))
        u = usage_fn(target)
        free_gib = u.free / (1024 ** 3)
        free_pct = (u.free / u.total) * 100.0 if u.total else 0.0
        reports.append({"path": str(raw), "checked": str(target), "free_gib": round(free_gib, 2), "free_pct": round(free_pct, 2)})
        if free_gib < min_free_gib or free_pct < min_free_pct:
            violations.append(f"{raw} ({target}): {free_gib:.1f} GiB / {free_pct:.1f}% free (need >= {min_free_gib:.0f} GiB and >= {min_free_pct:.1f}%)")
    return reports, violations


def detect_engine_gc(log_text: str) -> list[str]:
    hits = []
    for line in log_text.splitlines():
        if "skip policy" in line or "defer policy" in line:
            continue
        if any(p.search(line) for p in _GC_PATTERNS):
            hits.append(line.strip())
    return hits


def inject_body_edit(original: bytes, tag: int) -> bytes:
    """Inject a non-elided black_box statement in a non-inline fn body, or append a private fn."""
    text = original.decode("utf-8")
    lines = text.splitlines(keepends=True)
    probe = f"    let _ = std::hint::black_box({tag}u64);\n"
    for idx, line in enumerate(lines):
        if not _FN_DECL.match(line) or "const fn" in line or "extern " in line:
            continue
        # Skip #[inline] and #[cfg(test)] items so shared-lib body edits preserve .rmeta.
        attrs = "".join(lines[max(0, idx - 5):idx])
        if "#[inline" in attrs or "#[cfg(test)]" in attrs:
            continue
        for end in range(idx, min(len(lines), idx + 12)):
            chunk = lines[end]
            semi, brace = chunk.find(";"), chunk.find("{")
            if semi != -1 and (brace == -1 or semi < brace):
                break
            if brace != -1:
                sig = "".join(lines[idx:end + 1])[:sum(len(l) for l in lines[idx:end]) + brace]
                if "<" not in sig.split("(", 1)[0] and not re.search(r"\b(?:impl|where)\b", sig):
                    lines[end] = chunk[:brace + 1] + "\n" + probe + chunk[brace + 1:]
                    return "".join(lines).encode("utf-8")
                break
    nl = "" if text.endswith("\n") else "\n"
    return (f"{text}{nl}\n#[allow(dead_code)]\n#[inline(never)]\n"
            f"fn __dagger_bench_body_probe() -> u64 {{\n    std::hint::black_box({tag}u64)\n}}\n").encode("utf-8")


def inject_abi_edit(original: bytes, tag: int) -> bytes:
    """Append a documented pub fn that forces a public ABI/.rmeta change."""
    text = original.decode("utf-8")
    nl = "" if text.endswith("\n") else "\n"
    return (f"{text}{nl}\n/// Benchmark ABI probe.\n#[allow(dead_code)]\n"
            f"pub fn bench_abi_{tag}() -> u64 {{\n    std::hint::black_box({tag}u64)\n}}\n").encode("utf-8")


def cleanup_orphans(run_fn=None) -> tuple[list[str], list[str]]:
    """Remove only dagger-bench-* containers and volumes; never touch user engines."""
    runner = run_fn or subprocess.run
    c_out = runner(["docker", "ps", "-a", "--format", "{{.Names}}"], text=True, capture_output=True, check=True).stdout
    v_out = runner(["docker", "volume", "ls", "--format", "{{.Name}}"], text=True, capture_output=True, check=True).stdout
    ctrs = [n.strip() for n in c_out.splitlines() if n.strip().startswith(ORPHAN_PREFIX)]
    vols = [n.strip() for n in v_out.splitlines() if n.strip().startswith(ORPHAN_PREFIX)]
    if ctrs:
        runner(["docker", "rm", "-f", *ctrs], text=True, capture_output=True, check=False)
    if vols:
        runner(["docker", "volume", "rm", "-f", *vols], text=True, capture_output=True, check=False)
    return ctrs, vols


def discover_local_project(project_dir: Path, *, leaf=None, shared=None, crate=None, apt=()) -> ProjectSpec:
    root = project_dir.resolve()
    if not (root / "Cargo.toml").is_file():
        raise ValueError(f"--project-dir {root} does not contain Cargo.toml")
    if not leaf:
        for cand in ("src/main.rs", "src/lib.rs"):
            if (root / cand).is_file():
                leaf = cand
                break
        if not leaf:
            found = [p.relative_to(root).as_posix() for pat in ("main.rs", "lib.rs")
                     for p in sorted(root.rglob(pat)) if "target" not in p.parts]
            if not found:
                raise ValueError(f"cannot auto-detect leaf .rs file under {root}; pass --leaf-file")
            leaf = found[0]
    if not crate:
        m = re.search(r'(?ms)^\[package\].*?^\s*name\s*=\s*"([^"]+)"', (root / "Cargo.toml").read_text())
        crate = m.group(1) if m else None
    return ProjectSpec(root.name, None, None, leaf, shared, crate,
                       shared if (crate and shared and crate in shared) else leaf, apt, root)


def snapshot_module(src: Path, dest: Path) -> dict[str, str]:
    if dest.exists():
        shutil.rmtree(dest)
    dest.mkdir(parents=True)
    for f in sorted(src.glob("*.dang")):
        shutil.copy2(f, dest / f.name)
    for name in ("dagger-module.toml", "dagger.json"):
        if (src / name).is_file():
            shutil.copy2(src / name, dest / name)
    for folder in ("compiler", "scripts"):
        if (src / folder).is_dir():
            shutil.copytree(src / folder, dest / folder, ignore=shutil.ignore_patterns("__pycache__", ".git", "target"))
    sh("git", "init", "--quiet", str(dest))
    return {p.relative_to(dest).as_posix(): hashlib.sha256(p.read_bytes()).hexdigest()
            for p in sorted(dest.rglob("*")) if p.is_file() and ".git" not in p.parts}


def prepare_checkout(spec: ProjectSpec, checkouts_dir: Path, dest: Path):
    if spec.local_dir is not None:
        shutil.copytree(spec.local_dir, dest, ignore=shutil.ignore_patterns("target", ".git", "dagger.toml", "dagger.lock"))
        sh("git", "init", "--quiet", str(dest))
        git(dest, "add", "-A")
        git(dest, "commit", "--quiet", "--allow-empty", "-m", "bench base")
        return
    clone = checkouts_dir / spec.name
    if not (clone / ".git").exists():
        clone.mkdir(parents=True, exist_ok=True)
        sh("git", "init", "--quiet", str(clone))
    if subprocess.run(["git", "-C", str(clone), "cat-file", "-e", f"{spec.rev}^{{commit}}"], capture_output=True).returncode:
        git(clone, "fetch", "--quiet", "--depth", "1", spec.repo, spec.rev)
    git(clone, "checkout", "--quiet", "--detach", spec.rev)
    sh("git", "init", "--quiet", str(dest))
    git(dest, "fetch", "--quiet", "--depth", "1", str(clone.resolve()), spec.rev)
    git(dest, "checkout", "--quiet", "--detach", "FETCH_HEAD")


def write_dagger_toml(source: Path, module_path: Path, *, locked: bool, apt: tuple[str, ...]):
    lines = ["[modules.rust]", f"source = {json.dumps(str(module_path))}",
             "[modules.rust.settings]", f"image = {json.dumps(IMAGE)}"]
    if locked:
        lines.append("locked = true")
    if apt:
        lines.append(f"extraPackages = {json.dumps(list(apt))}")
    (source / "dagger.toml").write_text("\n".join(lines) + "\n")


def start_engine(ename: str, cfg_path: Path, prime: Path, cli: Path, cenv: dict[str, str], mpath: Path):
    sh("docker", "run", "--detach", "--privileged", "--name", ename, "--publish", "127.0.0.1::1234",
       "--mount", f"type=volume,src={ename},dst=/var/lib/dagger",
       "--mount", f"type=bind,src={cfg_path.resolve()},dst=/etc/dagger/engine.json,readonly",
       ENGINE, "--addr", "tcp://0.0.0.0:1234")
    port = json.loads(sh("docker", "inspect", ename))[0]["NetworkSettings"]["Ports"]["1234/tcp"][0]["HostPort"]
    cenv["DAGGER_ENGINE"] = f"tcp://127.0.0.1:{port}"
    for _ in range(90):
        if subprocess.run([str(cli), "api", "query", "--doc", "prime.graphql"],
                          cwd=prime, env=cenv, capture_output=True).returncode == 0:
            break
        time.sleep(1)
    else:
        raise RuntimeError(f"{ename}: timed out priming {IMAGE}")
    helper = mpath / "compiler" / "replay"
    if helper.is_dir():
        subprocess.run([str(cli), "api", "call", "-m", str(helper), "--help"],
                       cwd=prime, env=cenv, capture_output=True, check=True)


def expand_scenarios(raw: str) -> list[str]:
    groups = ["core", "concurrent", "flow"] if raw == "all" else [s.strip() for s in raw.split(",") if s.strip()]
    if not groups or any(g not in {"core", "concurrent", "flow"} for g in groups):
        raise ValueError(f"invalid --scenarios {raw!r}; choose all or subset of core,concurrent,flow")
    return groups


def build_summary(meta: dict, rows: list[dict]) -> dict:
    results: dict = {}
    for row in rows:
        cell = results.setdefault(row["project"], {}).setdefault(row["scenario"], {}).setdefault(
            row["tool"], {"samples": [], "failures": 0, "invalid": 0, "invalid_reasons": []})
        reason = row.get("invalid_reason")
        if reason:
            cell["invalid"] += 1
            if reason not in cell["invalid_reasons"]:
                cell["invalid_reasons"].append(reason)
        elif row["ok"]:
            cell["samples"].append(row["seconds"])
        else:
            cell["failures"] += 1
        if row.get("cargo_lock_blocked"):
            cell["cargo_lock_blocked"] = True
    for proj in results.values():
        for scen in proj.values():
            for cell in scen.values():
                cell["median"] = round(statistics.median(cell["samples"]), 4) if cell["samples"] else None
                if cell["samples"]:
                    cell["min"], cell["max"] = round(min(cell["samples"]), 4), round(max(cell["samples"]), 4)
    return {**meta, "schema_version": 2, "results": results}


def run_suite(args) -> int:
    disk_reports, violations = check_disk_headroom(["/", docker_root_dir(), args.output])
    if violations:
        for msg in violations:
            print(f"PREFLIGHT FAILED: {msg}", file=sys.stderr)
        return 2

    scenarios = expand_scenarios(args.scenarios)
    tools = [t.strip() for t in args.tools.split(",") if t.strip()]
    if not tools or any(t not in {"dagger", "cargo"} for t in tools):
        raise ValueError(f"invalid --tools {args.tools!r}; expected subset of dagger,cargo")

    if args.project_dir:
        apt = tuple(p.strip() for p in args.apt_packages.split(",") if p.strip()) if args.apt_packages else ()
        specs = [discover_local_project(args.project_dir, leaf=args.leaf_file, shared=args.shared_file, crate=args.crate, apt=apt)]
    else:
        names = [p.strip() for p in args.projects.split(",") if p.strip()]
        unknown = [n for n in names if n not in PROJECTS]
        if unknown:
            raise ValueError(f"unknown projects: {unknown}; choose from {sorted(PROJECTS)}")
        specs = [PROJECTS[n] for n in names]

    cli, out = args.cli.resolve(), args.output.resolve()
    out.mkdir(parents=True, exist_ok=True)
    checkouts = args.checkouts.expanduser().resolve()
    checkouts.mkdir(parents=True, exist_ok=True)
    base_env = {k: v for k, v in os.environ.items() if k not in _DROP_ENV and not k.startswith("OTEL_EXPORTER_")}
    base_env["DAGGER_NO_NAG"] = "1"

    mod_dir = out / "_module"
    mod_hashes = snapshot_module(args.module.resolve(), mod_dir)
    base_dir = out / "_baseline" if args.baseline else None
    base_hashes = snapshot_module(args.baseline.resolve(), base_dir) if base_dir else None

    rows, lock_hashes, tag = [], {}, [100]

    def next_tag() -> int:
        tag[0] += 1
        return tag[0]

    def record(rno, proj, scen, tool, timing, ok, **extra):
        row = {"round": rno, "project": proj, "scenario": scen, "tool": tool, **timing, "ok": ok, **extra}
        rows.append(row)
        (out / "observations.json").write_text(json.dumps(rows, indent=2) + "\n")
        print(f"[r{rno}] {proj:10} {scen:18} {tool:10} {timing['seconds']:7.2f}s{'' if ok else '  FAILED'}", flush=True)
        return row

    for rno in range(args.rounds):
        for spec in specs:
            slug = f"r{rno}-{spec.name}"
            work = out / slug
            work.mkdir(parents=True, exist_ok=True)
            source, prime, cfg_path = work / "source", work / "prime", work / "engine.json"
            cfg_path.write_text(json.dumps(ENGINE_GC_CONFIG, indent=2) + "\n")
            engines: list[tuple[str, str, Path, dict[str, str]]] = []
            cargo_ctr = f"{ORPHAN_PREFIX}{os.getpid()}-{slug}-cargo" if "cargo" in tools else None
            round_rows: dict[str, list[dict]] = {"dagger": [], "baseline": []}
            wt_dirs: list[Path] = []
            try:
                prepare_checkout(spec, checkouts, source)
                locked = (source / "Cargo.lock").is_file()
                if cargo_ctr:
                    sh("docker", "run", "--detach", "--name", cargo_ctr, IMAGE, "sleep", "infinity")
                    sh("docker", "cp", str(Path(__file__).with_name("command.py").resolve()), f"{cargo_ctr}:/tmp/bench-command.py")
                    sh("docker", "cp", f"{source}/.", f"{cargo_ctr}:/src")
                    sh("docker", "exec", cargo_ctr, "rm", "-rf", "/src/.git", "/src/dagger.toml")
                    if spec.apt:
                        sh("docker", "exec", cargo_ctr, "sh", "-c",
                           "apt-get update -qq && apt-get install -y -qq --no-install-recommends " + " ".join(spec.apt) + " >/dev/null")
                    if not locked:
                        sh("docker", "exec", "-w", "/src", "-e", "CARGO_HOME=/tmp/res", cargo_ctr, "cargo", "generate-lockfile")
                        sh("docker", "cp", f"{cargo_ctr}:/src/Cargo.lock", str(source / "Cargo.lock"))
                        git(source, "add", "-f", "Cargo.lock")
                        git(source, "commit", "--quiet", "-m", "Pin Cargo.lock")
                        locked = True
                if locked:
                    host_sha = hashlib.sha256((source / "Cargo.lock").read_bytes()).hexdigest()
                    if cargo_ctr:
                        ctr_sha = sh("docker", "exec", cargo_ctr, "sha256sum", "/src/Cargo.lock").split()[0]
                        if ctr_sha != host_sha:
                            raise RuntimeError(f"Cargo.lock SHA-256 mismatch: host={host_sha} cargo={ctr_sha}")
                    lock_hashes[spec.name] = host_sha

                flags = "--workspace" + (" --locked" if locked else "")
                if "dagger" in tools:
                    prime.mkdir(exist_ok=True)
                    sh("git", "init", "--quiet", str(prime))
                    (prime / "dagger.toml").write_text("")
                    (prime / "prime.graphql").write_text(f"{{container{{from(address:{json.dumps(IMAGE)}){{sync}}}}}}\n")
                    roles = [("dagger", mod_dir)] + ([("baseline", base_dir)] if base_dir else [])
                    for role, mpath in roles:
                        ename = f"{ORPHAN_PREFIX}{os.getpid()}-{slug}-{role}"
                        cenv = dict(base_env, XDG_CONFIG_HOME=str(work / f"cfg-{role}"))
                        engines.append((role, ename, mpath, cenv))
                        start_engine(ename, cfg_path, prime, cli, cenv, mpath)

                def set_file(rel: str, data: bytes):
                    (source / rel).write_bytes(data)
                    if cargo_ctr:
                        subprocess.run(["docker", "exec", "-i", cargo_ctr, "tee", f"/src/{rel}"],
                                       input=data, stdout=subprocess.DEVNULL, check=True)

                def run_both(scen: str, d_cmd: list[str], c_args: str, *, warmup: bool = False):
                    for role, _, mpath, cenv in engines:
                        write_dagger_toml(source, mpath, locked=locked, apt=spec.apt)
                        t = run_logged([str(cli), *d_cmd], work / f"{len(rows):03}-{role}-{scen}.log",
                                       timeout=args.timeout, cwd=source, env=cenv)
                        if not warmup:
                            round_rows[role].append(record(rno, spec.name, scen, role, t, t["exit_code"] == 0))
                    if cargo_ctr:
                        t = json.loads(sh("docker", "exec", "-w", "/src", "-e", "CARGO_INCREMENTAL=1",
                                          "-e", "CARGO_TARGET_DIR=/t1", cargo_ctr, "python3", "/tmp/bench-command.py",
                                          "--log", "/tmp/log", "--timeout", str(args.timeout), "--", "cargo", *shlex.split(c_args)))
                        with (work / f"{len(rows):03}-cargo-{scen}.log").open("wb") as fh:
                            subprocess.run(["docker", "exec", cargo_ctr, "cat", "/tmp/log"], stdout=fh, check=True)
                        if not warmup:
                            record(rno, spec.name, scen, "cargo", t, t["exit_code"] == 0)

                build_d, build_c = ["api", "call", "rust", "artifacts", "sync"], f"build {flags}"
                orig_leaf = (source / spec.leaf).read_bytes()
                orig_shared = (source / spec.shared).read_bytes() if spec.shared else None
                warmed = False

                if "core" in scenarios:
                    run_both("cold", build_d, build_c)
                    warmed = True
                    run_both("noop", build_d, build_c)
                    # Two consecutive leaf edits: first stabilizes -C incremental, second is measured.
                    set_file(spec.leaf, inject_body_edit(orig_leaf, next_tag()))
                    run_both("edit_leaf_prime", build_d, build_c, warmup=True)
                    set_file(spec.leaf, inject_body_edit(orig_leaf, next_tag()))
                    run_both("edit_leaf", build_d, build_c)
                    set_file(spec.leaf, orig_leaf)
                    if spec.shared and orig_shared is not None:
                        set_file(spec.shared, inject_body_edit(orig_shared, next_tag()))
                        run_both("edit_shared_body", build_d, build_c)
                        set_file(spec.shared, inject_abi_edit(orig_shared, next_tag()))
                        run_both("edit_shared_abi", build_d, build_c)
                        set_file(spec.shared, orig_shared)

                if "concurrent" in scenarios:
                    if not warmed:
                        run_both("concurrent_prime", build_d, build_c, warmup=True)
                    wt1, wt2 = work / "wt1", work / "wt2"
                    wt_dirs.extend([wt1, wt2])
                    ed1, ed2 = inject_body_edit(orig_leaf, next_tag()), inject_body_edit(orig_leaf, next_tag())
                    for wt, data in ((wt1, ed1), (wt2, ed2)):
                        if wt.exists():
                            shutil.rmtree(wt)
                        shutil.copytree(source, wt)
                        (wt / spec.leaf).write_bytes(data)
                    for role, _, mpath, cenv in engines:
                        for wt in (wt1, wt2):
                            write_dagger_toml(wt, mpath, locked=locked, apt=spec.apt)
                        def _dw(i, w):
                            if i:
                                time.sleep(0.3)
                            return run_logged([str(cli), *build_d], work / f"{len(rows):03}-{role}-wt{i}.log",
                                              timeout=args.timeout, cwd=w, env=cenv)
                        t0 = time.monotonic()
                        with ThreadPoolExecutor(max_workers=2) as pool:
                            f1, f2 = pool.submit(_dw, 0, wt1), pool.submit(_dw, 1, wt2)
                            r1, r2 = f1.result(), f2.result()
                        round_rows[role].append(record(
                            rno, spec.name, "concurrent_2wt", role,
                            {"seconds": time.monotonic() - t0, "exit_code": max(r1["exit_code"], r2["exit_code"])},
                            r1["exit_code"] == 0 and r2["exit_code"] == 0,
                            worker1_seconds=r1["seconds"], worker2_seconds=r2["seconds"]))
                    if cargo_ctr:
                        sh("docker", "exec", cargo_ctr, "sh", "-c", "rm -rf /src-wt1 /src-wt2 && cp -a /src /src-wt1 && cp -a /src /src-wt2")
                        for dst, data in (("/src-wt1", ed1), ("/src-wt2", ed2)):
                            subprocess.run(["docker", "exec", "-i", cargo_ctr, "tee", f"{dst}/{spec.leaf}"],
                                           input=data, stdout=subprocess.DEVNULL, check=True)
                        def _cw(i, w):
                            if i:
                                time.sleep(0.3)
                            t = json.loads(sh("docker", "exec", "-w", w, "-e", "CARGO_INCREMENTAL=1",
                                              "-e", "CARGO_TARGET_DIR=/t1", cargo_ctr, "python3", "/tmp/bench-command.py",
                                              "--log", f"/tmp/log-wt{i}", "--timeout", str(args.timeout), "--", "cargo", *shlex.split(build_c)))
                            return t, sh("docker", "exec", cargo_ctr, "cat", f"/tmp/log-wt{i}", check=False)
                        t0 = time.monotonic()
                        with ThreadPoolExecutor(max_workers=2) as pool:
                            f1, f2 = pool.submit(_cw, 0, "/src-wt1"), pool.submit(_cw, 1, "/src-wt2")
                            (r1, l1), (r2, l2) = f1.result(), f2.result()
                        record(rno, spec.name, "concurrent_2wt", "cargo",
                               {"seconds": time.monotonic() - t0, "exit_code": max(r1["exit_code"], r2["exit_code"])},
                               r1["exit_code"] == 0 and r2["exit_code"] == 0,
                               worker1_seconds=r1["seconds"], worker2_seconds=r2["seconds"],
                               cargo_lock_blocked=(CARGO_LOCK_NEEDLE in l1) or (CARGO_LOCK_NEEDLE in l2))

                if "flow" in scenarios:
                    run_both("flow_build", build_d, build_c)
                    run_both("flow_test", ["check", "--rust", "--check=test"], f"test {flags}")
                    if spec.crate:
                        pkg_c = f"test --package {spec.crate}" + (" --locked" if locked else "")
                        pkg_d = ["check", "--rust", f"--rust-crate={spec.crate}"]
                        run_both("flow_crate", pkg_d, pkg_c)
                        cfile = spec.crate_file or spec.leaf
                        orig_cf = (source / cfile).read_bytes()
                        set_file(cfile, inject_body_edit(orig_cf, next_tag()))
                        run_both("flow_edit_crate", pkg_d, pkg_c)
                        set_file(cfile, orig_cf)
            finally:
                for role, ename, _, _ in engines:
                    proc = subprocess.run(["docker", "logs", "--timestamps", ename], text=True, capture_output=True)
                    text = proc.stdout + proc.stderr
                    (work / f"{ename}.log").write_text(text)
                    gc_hits = detect_engine_gc(text)
                    if gc_hits:
                        for row in round_rows[role]:
                            row.update(ok=False, invalid_reason="engine_gc_triggered", gc_matches=gc_hits[:5])
                        (out / "observations.json").write_text(json.dumps(rows, indent=2) + "\n")
                for ctr in [e[1] for e in engines] + ([cargo_ctr] if cargo_ctr else []):
                    subprocess.run(["docker", "rm", "-f", ctr], capture_output=True)
                for _, ename, _, _ in engines:
                    subprocess.run(["docker", "volume", "rm", "-f", ename], capture_output=True)
                for p in [source, prime, *wt_dirs]:
                    shutil.rmtree(p, ignore_errors=True)

    meta = {
        "date": date.today().isoformat(), "engine_image": ENGINE, "rust_image": IMAGE,
        "cli_version": sh(str(cli), "version", env=base_env).splitlines()[0],
        "rounds": args.rounds, "scenarios": scenarios, "tools": tools,
        "machine": {"os": platform.system(), "arch": platform.machine(), "logical_cpus": os.cpu_count()},
        "preflight": {"disk": disk_reports}, "module_files": mod_hashes,
        "projects": {s.name: {"repo": s.repo, "rev": s.rev, "local_dir": str(s.local_dir) if s.local_dir else None} for s in specs},
        "lockfile_sha256": lock_hashes,
    }
    if base_hashes is not None:
        meta["baseline_files"] = base_hashes
    (out / "summary.json").write_text(json.dumps(build_summary(meta, rows), indent=2) + "\n")
    print(f"Wrote {len(rows)} observations and summary to {out}", flush=True)
    return 1 if any(not r["ok"] for r in rows) else 0


def parse_args(argv=None):
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--cli", type=Path, help="Path to dagger CLI binary")
    p.add_argument("--module", type=Path, default=Path(__file__).resolve().parents[1], help="Candidate module path")
    p.add_argument("--baseline", type=Path, help="Optional baseline module path for paired comparison")
    p.add_argument("--projects", default="ripgrep,fd,hk,mise", help="Comma-separated corpus projects")
    p.add_argument("--project-dir", type=Path, help="Local Cargo workspace directory to benchmark")
    p.add_argument("--leaf-file", help="Relative .rs path for leaf edits with --project-dir")
    p.add_argument("--shared-file", help="Relative .rs path for shared-lib edits with --project-dir")
    p.add_argument("--crate", help="Package name for --rust-crate flow with --project-dir")
    p.add_argument("--apt-packages", default="", help="Comma-separated apt packages for --project-dir")
    p.add_argument("--scenarios", default="all", help="all, core, concurrent, flow (or comma-separated)")
    p.add_argument("--tools", default="dagger,cargo", help="Comma-separated subset of dagger,cargo")
    p.add_argument("--rounds", type=int, default=3)
    p.add_argument("--timeout", type=int, default=3600)
    p.add_argument("--checkouts", type=Path, default=Path("~/.cache/dagger-rust-bench"))
    p.add_argument("--output", type=Path, help="Output directory for observations.json and summary.json")
    p.add_argument("--cleanup-orphans", action="store_true", help="Remove leftover dagger-bench-* containers/volumes")
    args = p.parse_args(argv)
    if args.rounds < 1 or args.timeout < 1:
        p.error("--rounds and --timeout must be positive")
    if not args.cleanup_orphans and (not args.cli or not args.output):
        p.error("--cli and --output are required unless running --cleanup-orphans alone")
    return args


def main(argv=None) -> int:
    args = parse_args(argv)
    if args.cleanup_orphans:
        ctrs, vols = cleanup_orphans()
        print(f"Removed {len(ctrs)} orphan container(s) and {len(vols)} orphan volume(s).", flush=True)
        if not args.cli or not args.output:
            return 0
    return run_suite(args)


if __name__ == "__main__":
    raise SystemExit(main())
