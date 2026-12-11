#!/usr/bin/env python3
"""Adversarial 5-real-commit benchmark: Pure-DAG Dagger + fastc (ZERO cache volumes)
vs Stock Dagger --release (lto="thin") vs Stock Host Cargo lto="thin" (INCR=0 & INCR=1).

Replays 5 consecutive real .rs-touching ripgrep commits from /home/dagger/demo-rg:
  C0: 5302ffa  feat: add --max-bytes flag (cold base)
  C1: f831189  feat: add --in/--in0 flags (crates/core/flags/*, 4 files)
  C2: 9c49a25  fix: fall back past MAX_LOOK_AHEAD (crates/printer/src/util.rs)
  C3: b674410  feat: support RIPGREP_THREADS (crates/core/flags/{defs,hiargs}.rs)
  C4: 3e85c6c  fix: clear trailing backgrounds (crosses 16.0.0 version bump + dep update!)

Each Dagger track runs in its own fresh, isolated ephemeral dagger-engine-volatile:beta31
container (no shared engine cache between tracks, no pre-warmed ripgrep state).
"""

import argparse
import json
import os
from pathlib import Path
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import time

RUST_IMAGE = "rust:1.100.1-bookworm@sha256:49b7b30d7c9511319995d1d5f6ad7a1859588064d6d8cb67dac487c548d71d86"
ENGINE_IMAGE = "dagger-engine-volatile:beta31"

COMMITS = [
    ("C0", "5302ffa", "feat: add --max-bytes flag (cold base)"),
    ("C1", "f831189", "feat: add --in/--in0 flags (crates/core/flags/*)"),
    ("C2", "9c49a25", "fix: MAX_LOOK_AHEAD (crates/printer/src/util.rs)"),
    ("C3", "b674410", "feat: RIPGREP_THREADS (crates/core/flags/{defs,hiargs}.rs)"),
    ("C4", "3e85c6c", "fix: trailing backgrounds (crosses 16.0.0 bump + dep update)"),
]


def sh(cmd, *, cwd=None, env=None, capture=True, check=True):
    res = subprocess.run(
        cmd,
        cwd=cwd,
        env=env,
        text=True,
        capture_output=capture,
    )
    if check and res.returncode != 0:
        err = (res.stderr or res.stdout or "").strip()
        raise RuntimeError(f"command {cmd!r} failed (rc={res.returncode}):\n{err[-1500:]}")
    return res


def git(repo: Path, *args: str) -> str:
    return sh(
        [
            "git",
            "-C",
            str(repo),
            "-c",
            "user.name=fastc-bench",
            "-c",
            "user.email=bench@example.com",
            "-c",
            "commit.gpgsign=false",
            *args,
        ]
    ).stdout.strip()


def audit_zero_cache_volumes(module_dir: Path) -> dict:
    """Verify zero mutable cacheVolume / withMountedCache calls exist in the Dagger module."""
    targets = [
        module_dir / "main.dang",
        module_dir / "compiler" / "main.dang",
        *sorted((module_dir / "compiler" / "replay").glob("*.go")),
    ]
    pattern = re.compile(r"\b(cacheVolume|withMountedCache)\b", re.IGNORECASE)
    hits = []
    files_scanned = []
    for path in targets:
        if not path.is_file():
            continue
        rel = str(path.relative_to(module_dir))
        files_scanned.append(rel)
        for lineno, line in enumerate(path.read_text(errors="replace").splitlines(), 1):
            stripped = line.lstrip()
            # Ignore pure comments mentioning why cacheVolume is NOT used
            if stripped.startswith("//") or stripped.startswith("#"):
                continue
            if pattern.search(line):
                hits.append({"file": rel, "line": lineno, "text": line.strip()})
    return {
        "zero_cache_volumes_verified": len(hits) == 0,
        "files_scanned": files_scanned,
        "matches": hits,
    }


def prepare_commit_chain(src_repo: Path, work_repo: Path) -> list[tuple[str, str, str, str]]:
    """Create a real local git clone with a clean 5-commit chain C0->C1->C2->C3->C4.

    Uses `git commit-tree` + real `git checkout --detach` so working-tree file and
    directory permissions match authentic host umask (identical to a real `git clone` /
    `git checkout`), rather than `tarfile.extractall`'s hybrid 0644-file/0775-dir mode.
    """
    if work_repo.exists():
        shutil.rmtree(work_repo)
    sh(["git", "clone", "--quiet", "--local", "--no-checkout", str(src_repo), str(work_repo)])
    chain = []
    parent_sha = None
    for label, rev, desc in COMMITS:
        tree_sha = git(work_repo, "rev-parse", f"{rev}^{{tree}}")
        cmd = ["commit-tree", tree_sha, "-m", f"{label}: {rev} {desc}"]
        if parent_sha is not None:
            cmd.extend(["-p", parent_sha])
        sha = git(work_repo, *cmd)
        chain.append((label, rev, desc, sha))
        parent_sha = sha
    return chain


def checkout_commit(work_repo: Path, sha: str):
    """Switch work_repo to exact commit sha via real git checkout (preserving dagger.toml)."""
    git(work_repo, "checkout", "--quiet", "--force", "--detach", sha)
    git(work_repo, "clean", "-fdq", "-e", "dagger.toml")


def write_dagger_toml(work_repo: Path, module_dir: Path, fast_release: bool):
    val = "true" if fast_release else "false"
    (work_repo / "dagger.toml").write_text(
        f'[modules.rust]\n'
        f'source = {json.dumps(str(module_dir.resolve()))}\n'
        f'[modules.rust.settings]\n'
        f'image = {json.dumps(RUST_IMAGE)}\n'
        f'cargoProfile = "release"\n'
        f'cargoConfig = [\'profile.release.lto="thin"\']\n'
        f'fastRelease = {val}\n'
    )


def start_ephemeral_engine(name: str, module_dir: Path, work_root: Path, dagger_bin: str) -> dict:
    """Start an isolated fresh dagger-engine-volatile:beta31 container and prime image + helper.

    Mounts a fresh named Docker volume at /var/lib/dagger (required so BuildKit runs on the
    host ext4/NVMe filesystem rather than OverlayFS-on-OverlayFS) and disables GC mid-run
    (matching bench/benchmark.py).
    """
    vol_name = f"{name}-state"
    subprocess.run(["docker", "rm", "-f", "-v", name], capture_output=True)
    subprocess.run(["docker", "volume", "rm", "-f", vol_name], capture_output=True)
    engine_cfg = work_root / f"engine-{name}.json"
    engine_cfg.write_text(json.dumps({"gc": {"enabled": False}}) + "\n")
    sh([
        "docker", "run", "-d", "--privileged", "--name", name,
        "--mount", f"type=volume,src={vol_name},dst=/var/lib/dagger",
        "--mount", f"type=bind,src={engine_cfg.resolve()},dst=/etc/dagger/engine.json,readonly",
        ENGINE_IMAGE, "--debug",
    ])

    env = {
        k: v
        for k, v in os.environ.items()
        if k not in {
            "DAGGER_SESSION_PORT",
            "DAGGER_SESSION_TOKEN",
            "DAGGER_CLOUD_TOKEN",
            "DAGGER_CLOUD_URL",
            "DAGGER_ENGINE",
            "DAGGER_CLOUD_ENGINE",
            "_EXPERIMENTAL_DAGGER_RUNNER_HOST",
            "TRACEPARENT",
            "TRACESTATE",
            "BAGGAGE",
        }
        and not k.startswith("OTEL_EXPORTER_")
    }
    env["DAGGER_NO_NAG"] = "1"
    env["_EXPERIMENTAL_DAGGER_RUNNER_HOST"] = f"docker-container://{name}"

    prime_dir = work_root / f"prime-{name}"
    prime_dir.mkdir(parents=True, exist_ok=True)
    sh(["git", "init", "--quiet", str(prime_dir)])
    (prime_dir / "dagger.toml").write_text("")
    prime_q = prime_dir / "prime.graphql"
    prime_q.write_text(
        '{container{from(address:' + json.dumps(RUST_IMAGE) + '){sync}} '
        '__type(name:"Container"){fields{name}}}\n'
    )

    volatile_field_present = False
    for _ in range(60):
        res = subprocess.run(
            [dagger_bin, "api", "query", "--doc", str(prime_q)],
            cwd=prime_dir,
            env=env,
            text=True,
            capture_output=True,
        )
        if res.returncode == 0:
            volatile_field_present = "withVolatileDirectory" in res.stdout
            break
        time.sleep(1)
    else:
        raise RuntimeError(f"engine {name} did not become ready in time")

    if not volatile_field_present:
        raise RuntimeError(f"engine {name} does not expose Container.withVolatileDirectory!")

    # Prime the compiler/replay Go helper outside timing (matching bench/benchmark.py)
    t_prime = time.perf_counter()
    helper = module_dir / "compiler" / "replay"
    sh([dagger_bin, "-m", str(helper), "api", "call", "ready"], cwd=prime_dir, env=env)
    print(f"  [primed] {name} ready (withVolatileDirectory=True, helper={time.perf_counter()-t_prime:.1f}s)", flush=True)
    return env


def find_exported_rg(export_dir: Path) -> Path:
    for cand in [
        export_dir / "release" / "rg",
        export_dir / "rg",
        *export_dir.rglob("rg"),
    ]:
        if cand.is_file() and os.access(cand, os.X_OK):
            return cand
    raise RuntimeError(f"could not locate exported rg binary under {export_dir}")


def stripped_size_bytes(bin_path: Path, scratch_dir: Path) -> int:
    copy = scratch_dir / f"{bin_path.name}.{os.getpid()}.strip"
    shutil.copy2(bin_path, copy)
    subprocess.run(["strip", "--strip-all", str(copy)], check=False)
    sz = copy.stat().st_size
    copy.unlink(missing_ok=True)
    return sz


def rg_version_line(bin_path: Path) -> str:
    res = sh([str(bin_path), "--version"])
    return res.stdout.splitlines()[0].strip() if res.stdout.strip() else ""


def run_dagger_track(
    track_id: str,
    fast_release: bool,
    src_repo: Path,
    module_dir: Path,
    work_root: Path,
    dagger_bin: str,
) -> dict:
    engine_name = f"bench-{track_id}-{os.getpid()}"
    print(f"\n=== Track: {track_id} (fastRelease={fast_release}, engine={engine_name}) ===", flush=True)
    results = []
    saved_bins = {}
    noop_s = None
    try:
        env = start_ephemeral_engine(engine_name, module_dir, work_root, dagger_bin)
        work_repo = work_root / f"repo-{track_id}"
        chain = prepare_commit_chain(src_repo, work_repo)
        write_dagger_toml(work_repo, module_dir, fast_release)

        for label, rev, desc, sha in chain:
            checkout_commit(work_repo, sha)
            out_dir = work_root / f"out-{track_id}-{label}"
            if out_dir.exists():
                shutil.rmtree(out_dir)
            t0 = time.perf_counter()
            proc = subprocess.run(
                [dagger_bin, "api", "call", "rust", "artifacts", "export", "--path", str(out_dir)],
                cwd=work_repo,
                env=env,
                text=True,
                capture_output=True,
            )
            dt = time.perf_counter() - t0
            ok = proc.returncode == 0
            if not ok:
                print(f"  {label} ({rev}): FAILED in {dt:.2f}s\n{proc.stderr[-800:]}", flush=True)
                results.append({
                    "commit_label": label,
                    "rev": rev,
                    "desc": desc,
                    "seconds": round(dt, 4),
                    "ok": False,
                    "error": proc.stderr[-1000:],
                })
                break

            rg_bin = find_exported_rg(out_dir)
            sz = stripped_size_bytes(rg_bin, work_root)
            ver = rg_version_line(rg_bin)
            print(f"  {label} ({rev}): {dt:6.2f}s | stripped={sz/1048576:.2f} MiB | {ver}", flush=True)
            if label in ("C3", "C4"):
                saved = work_root / f"bin-{track_id}-{label}-rg"
                shutil.copy2(rg_bin, saved)
                saved_bins[label] = saved
            results.append({
                "commit_label": label,
                "rev": rev,
                "desc": desc,
                "seconds": round(dt, 4),
                "ok": True,
                "stripped_bytes": sz,
                "rg_version": ver,
            })
            shutil.rmtree(out_dir, ignore_errors=True)

        # Post-C4 no-op check (verifies pure content-addressed cache hit on unchanged tree)
        if results and results[-1]["ok"]:
            out_noop = work_root / f"out-{track_id}-noop"
            t0 = time.perf_counter()
            proc = subprocess.run(
                [dagger_bin, "api", "call", "rust", "artifacts", "export", "--path", str(out_noop)],
                cwd=work_repo,
                env=env,
                text=True,
                capture_output=True,
            )
            dt = time.perf_counter() - t0
            if proc.returncode == 0:
                noop_s = round(dt, 4)
                print(f"  C4 no-op:   {dt:6.2f}s", flush=True)
            shutil.rmtree(out_noop, ignore_errors=True)
    finally:
        subprocess.run(["docker", "rm", "-f", "-v", engine_name], capture_output=True)
        subprocess.run(["docker", "volume", "rm", "-f", f"{engine_name}-state"], capture_output=True)

    return {
        "track_id": track_id,
        "fast_release": fast_release,
        "commits": results,
        "c4_noop_s": noop_s,
        "saved_bins": saved_bins,
    }


def run_host_cargo_track(track_id: str, incremental: int, src_repo: Path, work_root: Path) -> dict:
    print(f"\n=== Track: {track_id} (Host Cargo lto=thin, CARGO_INCREMENTAL={incremental}) ===", flush=True)
    work_repo = work_root / f"repo-{track_id}"
    target_dir = work_root / f"target-{track_id}"
    shutil.rmtree(target_dir, ignore_errors=True)
    chain = prepare_commit_chain(src_repo, work_repo)

    env = {
        k: v
        for k, v in os.environ.items()
        if not k.startswith(("FASTC_", "CARGO_PROFILE_RELEASE_"))
        and k not in {"RUSTC_WRAPPER", "RUSTFLAGS", "CARGO_INCREMENTAL", "CARGO_TARGET_DIR"}
    }
    env["CARGO_TARGET_DIR"] = str(target_dir)
    env["CARGO_INCREMENTAL"] = str(incremental)
    env["CARGO_PROFILE_RELEASE_LTO"] = "thin"

    results = []
    saved_bins = {}
    last_lock = None
    for label, rev, desc, sha in chain:
        checkout_commit(work_repo, sha)
        cur_lock = (work_repo / "Cargo.lock").read_bytes()
        if cur_lock != last_lock:
            # Fetch crates outside timing so network jitter never skews compile timings
            sh(["cargo", "fetch", "--locked"], cwd=work_repo, env=env)
            last_lock = cur_lock

        t0 = time.perf_counter()
        proc = subprocess.run(
            ["cargo", "build", "--release", "--locked", "--offline"],
            cwd=work_repo,
            env=env,
            text=True,
            capture_output=True,
        )
        dt = time.perf_counter() - t0
        ok = proc.returncode == 0
        if not ok:
            print(f"  {label} ({rev}): FAILED in {dt:.2f}s\n{proc.stderr[-800:]}", flush=True)
            results.append({
                "commit_label": label,
                "rev": rev,
                "desc": desc,
                "seconds": round(dt, 4),
                "ok": False,
                "error": proc.stderr[-1000:],
            })
            break

        rg_bin = target_dir / "release" / "rg"
        sz = stripped_size_bytes(rg_bin, work_root)
        ver = rg_version_line(rg_bin)
        print(f"  {label} ({rev}): {dt:6.2f}s | stripped={sz/1048576:.2f} MiB | {ver}", flush=True)
        if label in ("C3", "C4"):
            saved = work_root / f"bin-{track_id}-{label}-rg"
            shutil.copy2(rg_bin, saved)
            saved_bins[label] = saved
        results.append({
            "commit_label": label,
            "rev": rev,
            "desc": desc,
            "seconds": round(dt, 4),
            "ok": True,
            "stripped_bytes": sz,
            "rg_version": ver,
        })

    noop_s = None
    if results and results[-1]["ok"]:
        t0 = time.perf_counter()
        proc = subprocess.run(
            ["cargo", "build", "--release", "--locked", "--offline"],
            cwd=work_repo,
            env=env,
            text=True,
            capture_output=True,
        )
        if proc.returncode == 0:
            noop_s = round(time.perf_counter() - t0, 4)
            print(f"  C4 no-op:   {noop_s:6.2f}s", flush=True)

    shutil.rmtree(target_dir, ignore_errors=True)
    return {
        "track_id": track_id,
        "incremental": incremental,
        "commits": results,
        "c4_noop_s": noop_s,
        "saved_bins": saved_bins,
    }


def run_rg_once(bin_path: Path, args: list[str]) -> tuple[float, int]:
    t0 = time.perf_counter()
    res = subprocess.run([str(bin_path), *args], capture_output=True, text=True)
    ms = (time.perf_counter() - t0) * 1000.0
    if res.returncode != 0:
        raise RuntimeError(f"rg {bin_path} failed: {res.stderr}")
    total = 0
    for line in res.stdout.splitlines():
        if ":" in line:
            _, num = line.rsplit(":", 1)
            if num.strip().isdigit():
                total += int(num.strip())
    return ms, total


def benchmark_runtime_parity(bins_by_track: list[tuple[str, Path]], corpus: Path, runs: int, commit_label: str) -> list[dict]:
    workloads = [
        ("rg_regex_1t", ["--no-ignore", "--hidden", "-j1", "-c", r"fn\s+worker_[0-9]{2,4}\(", str(corpus)]),
        ("rg_regex_mt", ["--no-ignore", "--hidden", "-c", r"fn\s+worker_[0-9]{2,4}\(", str(corpus)]),
        ("rg_literal_1t", ["--no-ignore", "--hidden", "-j1", "-c", "FASTC_NEEDLE_ALPHA|FASTC_NEEDLE_OMEGA", str(corpus)]),
    ]
    rows = []
    print(f"\n=== Runtime Speed & Output Parity ({commit_label}, interleaved {runs}-run median on 160 MB corpus) ===", flush=True)
    for wname, args in workloads:
        for _, b in bins_by_track:
            run_rg_once(b, args)  # warmup
        samples = {tid: [] for tid, _ in bins_by_track}
        counts = {}
        for _ in range(runs):
            for tid, b in bins_by_track:
                ms, cnt = run_rg_once(b, args)
                samples[tid].append(round(ms, 3))
                counts[tid] = cnt
        ref_med = statistics.median(samples["stock_dagger_thinlto"]) if "stock_dagger_thinlto" in samples else None
        ref_cnt = counts.get("stock_dagger_thinlto")
        for tid, _ in bins_by_track:
            med = statistics.median(samples[tid])
            delta_pct = ((med - ref_med) / ref_med * 100.0) if ref_med else None
            parity_ok = (counts[tid] == ref_cnt) if ref_cnt is not None else True
            print(
                f"  {commit_label} {wname:14} {tid:26}: med={med:6.2f}ms "
                f"(min={min(samples[tid]):5.2f}, max={max(samples[tid]):5.2f}) "
                f"delta={f'{delta_pct:+.2f}%' if delta_pct is not None else '—':>7} "
                f"cnt={counts[tid]} parity={'PASS' if parity_ok else 'FAIL'}",
                flush=True,
            )
            rows.append({
                "commit_label": commit_label,
                "workload": wname,
                "track_id": tid,
                "median_ms": round(med, 3),
                "min_ms": min(samples[tid]),
                "max_ms": max(samples[tid]),
                "samples_ms": samples[tid],
                "match_count": counts[tid],
                "delta_pct_vs_stock_dagger": round(delta_pct, 3) if delta_pct is not None else None,
                "parity_ok": parity_ok,
            })
    return rows


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--module", type=Path, default=Path("/home/dagger/dagger-rust-fastc"))
    parser.add_argument("--demo-rg", type=Path, default=Path("/home/dagger/demo-rg"))
    parser.add_argument("--corpus", type=Path, default=Path("/tmp/fastc-bench-corpus/rg-corpus"))
    parser.add_argument("--out", type=Path, default=Path("/home/dagger/dagger-rust-fastc/bench/results/dagger-fastc-5commit.json"))
    parser.add_argument("--dagger-bin", default=shutil.which("dagger") or "/home/dagger/.local/bin/dagger")
    parser.add_argument("--runtime-runs", type=int, default=5)
    args = parser.parse_args()

    if not args.corpus.is_dir():
        raise SystemExit(f"corpus not found at {args.corpus}; run bench/gates first to generate it")

    audit = audit_zero_cache_volumes(args.module)
    print(f"Zero-cache-volume audit: verified={audit['zero_cache_volumes_verified']} (scanned {len(audit['files_scanned'])} files)", flush=True)
    if not audit["zero_cache_volumes_verified"]:
        raise SystemExit(f"FAILED zero-cache-volume audit: {audit['matches']}")

    host_rustc = sh(["rustc", "-Vv"]).stdout.strip()
    loadavg = Path("/proc/loadavg").read_text().strip()
    module_rev = git(args.module, "rev-parse", "HEAD")
    module_branch = git(args.module, "rev-parse", "--abbrev-ref", "HEAD")

    work_root = Path(tempfile.mkdtemp(prefix="dagger-fastc-5commit-"))
    try:
        t_stock_dagger = run_dagger_track("stock_dagger_thinlto", False, args.demo_rg, args.module, work_root, args.dagger_bin)
        t_fastc_dagger = run_dagger_track("pure_dag_dagger_fastc", True, args.demo_rg, args.module, work_root, args.dagger_bin)
        t_cargo_incr0 = run_host_cargo_track("host_cargo_thinlto_incr0", 0, args.demo_rg, work_root)
        t_cargo_incr1 = run_host_cargo_track("host_cargo_thinlto_incr1", 1, args.demo_rg, work_root)

        tracks = [t_stock_dagger, t_fastc_dagger, t_cargo_incr0, t_cargo_incr1]

        runtime_rows = []
        for commit_label in ("C3", "C4"):
            bins = [(t["track_id"], t["saved_bins"][commit_label]) for t in tracks if commit_label in t["saved_bins"]]
            if len(bins) >= 2:
                runtime_rows.extend(benchmark_runtime_parity(bins, args.corpus, args.runtime_runs, commit_label))

        # Strip ephemeral local paths before writing JSON
        clean_tracks = [{k: v for k, v in t.items() if k != "saved_bins"} for t in tracks]

        # Evaluate overall parity & speedup summary
        fastc_rt = [r for r in runtime_rows if r["track_id"] == "pure_dag_dagger_fastc"]
        rt_all_parity = all(r["parity_ok"] for r in fastc_rt)
        rt_max_delta = max((r["delta_pct_vs_stock_dagger"] for r in fastc_rt if r["delta_pct_vs_stock_dagger"] is not None), default=None)

        payload = {
            "schema_version": 1,
            "benchmark": "dagger_fastc_pure_dag_5commit_adversarial",
            "timestamp_unix": int(time.time()),
            "host": {
                "cpus": os.cpu_count(),
                "loadavg_start": loadavg,
                "host_rustc_vv": host_rustc,
                "dagger_rust_image": RUST_IMAGE,
                "dagger_engine_image": ENGINE_IMAGE,
                "module_dir": str(args.module),
                "module_branch": module_branch,
                "module_commit": module_rev,
            },
            "zero_cache_volume_audit": audit,
            "commits": [{"label": l, "rev": r, "desc": d} for l, r, d in COMMITS],
            "tracks": clean_tracks,
            "runtime_parity": runtime_rows,
            "verdict": {
                "zero_cache_volumes": audit["zero_cache_volumes_verified"],
                "all_builds_succeeded": all(all(c["ok"] for c in t["commits"]) and len(t["commits"]) == len(COMMITS) for t in clean_tracks),
                "exact_rg_output_parity": rt_all_parity,
                "fastc_max_runtime_delta_pct_vs_stock_dagger": rt_max_delta,
                "runtime_parity_within_2pct": (rt_max_delta is not None and rt_max_delta <= 2.0),
            },
        }

        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(json.dumps(payload, indent=2) + "\n")
        print(f"\nWrote structured JSON to {args.out}", flush=True)

        # Print Markdown Summary Table
        print("\n### 5-Commit Adversarial Replay Results (`ripgrep`)\n")
        print("| Commit | Description | Stock Dagger (`lto=thin`) | Pure-DAG Dagger + `fastc` | Host Cargo `lto=thin` (`INCR=0`) | Host Cargo `lto=thin` (`INCR=1`) | `fastc` vs Stock Dagger | `fastc` vs Host `INCR=1` |")
        print("|---|---|---:|---:|---:|---:|---:|---:|")
        by_id = {t["track_id"]: {c["commit_label"]: c["seconds"] for c in t["commits"] if c["ok"]} for t in clean_tracks}
        for label, rev, desc in COMMITS:
            sd = by_id["stock_dagger_thinlto"].get(label)
            fd = by_id["pure_dag_dagger_fastc"].get(label)
            c0 = by_id["host_cargo_thinlto_incr0"].get(label)
            c1 = by_id["host_cargo_thinlto_incr1"].get(label)
            vs_sd = f"{sd/fd:.2f}x" if (sd and fd) else "—"
            vs_c1 = f"{c1/fd:.2f}x" if (c1 and fd) else "—"
            print(
                f"| `{label}` (`{rev}`) | {desc} | "
                f"{f'{sd:.2f}s' if sd else 'FAIL'} | "
                f"**{f'{fd:.2f}s' if fd else 'FAIL'}** | "
                f"{f'{c0:.2f}s' if c0 else 'FAIL'} | "
                f"{f'{c1:.2f}s' if c1 else 'FAIL'} | "
                f"**{vs_sd}** | **{vs_c1}** |"
            )
    finally:
        shutil.rmtree(work_root, ignore_errors=True)


if __name__ == "__main__":
    main()
