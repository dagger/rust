"""Unit tests for bench/run.py and bench/report.py."""

from collections import namedtuple
from io import StringIO
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import report
import run

Usage = namedtuple("Usage", ["total", "used", "free"])
GIB = 1024 ** 3


class TestPreflightAndGuards(unittest.TestCase):
    def test_disk_headroom_pass(self):
        fake = lambda _: Usage(total=1000 * GIB, used=800 * GIB, free=200 * GIB)
        reports, violations = run.check_disk_headroom(["/", "/tmp"], disk_usage_fn=fake)
        self.assertEqual(len(reports), 2)
        self.assertEqual(violations, [])

    def test_disk_headroom_fails_low_gib(self):
        # 50 GiB free is 50% of 100 GiB, but below the 60 GiB absolute floor.
        fake = lambda _: Usage(total=100 * GIB, used=50 * GIB, free=50 * GIB)
        _, violations = run.check_disk_headroom(["/"], disk_usage_fn=fake)
        self.assertEqual(len(violations), 1)
        self.assertIn("50.0 GiB", violations[0])

    def test_disk_headroom_fails_low_pct(self):
        # 80 GiB free on a 1000 GiB disk is 8.0%, below the 12.0% floor.
        fake = lambda _: Usage(total=1000 * GIB, used=920 * GIB, free=80 * GIB)
        _, violations = run.check_disk_headroom(["/"], disk_usage_fn=fake)
        self.assertEqual(len(violations), 1)
        self.assertIn("8.0%", violations[0])

    def test_run_suite_exits_2_on_preflight_violation(self):
        args = run.parse_args(["--cli", "/bin/true", "--output", "/tmp/out", "--projects", "fd"])
        low = lambda _: Usage(total=100 * GIB, used=95 * GIB, free=5 * GIB)
        with patch.object(run, "docker_root_dir", return_value=Path("/")), \
             patch.object(run.shutil, "disk_usage", side_effect=low), \
             patch("sys.stderr", new_callable=StringIO) as err:
            code = run.run_suite(args)
        self.assertEqual(code, 2)
        self.assertIn("PREFLIGHT FAILED", err.getvalue())

    def test_detect_engine_gc_ignores_benign_startup_logs(self):
        logs = "\n".join([
            'time="2026-12-11T02:36:21Z" level=DEBUG msg="dagql prune skip policy: no reclaim target" policyIndex=0 usedBytes=0',
            'time="2026-12-11T02:36:21Z" level=DEBUG msg="dagql prune defer policy: in progress"',
            'time="2026-12-11T02:36:21Z" level=DEBUG msg="collected snapshot garbage" stats="{MetaD:25µs ContentD:0s SnapshotD:map[]}"',
            'time="2026-12-11T02:36:22Z" level=INFO msg="reclaimedBytes=0"',
        ])
        self.assertEqual(run.detect_engine_gc(logs), [])

    def test_detect_engine_gc_flags_real_evictions(self):
        logs = "\n".join([
            'time="2026-12-11T02:36:21Z" level=DEBUG msg="dagql prune skip policy: no reclaim target"',
            'time="2026-12-11T02:37:10Z" level=INFO msg="dagql prune applied plan" reclaimedBytes=4194304',
            'time="2026-12-11T02:37:11Z" level=DEBUG msg="dagql pruned result" id=abc',
        ])
        hits = run.detect_engine_gc(logs)
        self.assertEqual(len(hits), 2)

    def test_cleanup_orphans_only_touches_dagger_bench_prefix(self):
        calls = []

        def fake_run(cmd, **kw):
            calls.append(cmd)
            out = ""
            if cmd[:2] == ["docker", "ps"]:
                out = "dagger-engine-v1.0.0-beta.31\ndagger-bench-123-r0-fd-dagger\npostgres-dev\n"
            elif cmd[:3] == ["docker", "volume", "ls"]:
                out = "dagger-engine-vol\ndagger-bench-123-r0-fd-dagger\nuser-cache\n"
            return type("P", (), {"stdout": out, "returncode": 0})()

        ctrs, vols = run.cleanup_orphans(run_fn=fake_run)
        self.assertEqual(ctrs, ["dagger-bench-123-r0-fd-dagger"])
        self.assertEqual(vols, ["dagger-bench-123-r0-fd-dagger"])
        self.assertIn(["docker", "rm", "-f", "dagger-bench-123-r0-fd-dagger"], calls)
        self.assertIn(["docker", "volume", "rm", "-f", "dagger-bench-123-r0-fd-dagger"], calls)


class TestEditInjectionAndDiscovery(unittest.TestCase):
    def test_inject_body_edit_into_real_fn_body_and_revert(self):
        original = b"fn main() -> Result<()> {\n    run()\n}\n"
        edited = run.inject_body_edit(original, 42)
        self.assertIn(b"std::hint::black_box(42u64);", edited)
        self.assertNotEqual(edited, original)
        self.assertEqual(edited.index(b"{"), original.index(b"{"))
        self.assertLess(edited.index(b"black_box(42u64)"), edited.index(b"run()"))
        # Different tags produce distinct deterministic bytes without mutating original.
        self.assertNotEqual(edited, run.inject_body_edit(original, 43))

    def test_inject_body_edit_skips_inline_and_generic_fns(self):
        original = (
            b"#[inline]\npub fn fast() -> usize { 1 }\n"
            b"pub fn gen<T>(x: T) -> T { x }\n"
            b"pub fn impl_arg(x: impl Copy) -> u8 { let _ = x; 0 }\n"
        )
        edited = run.inject_body_edit(original, 7)
        self.assertIn(b"fn __dagger_bench_body_probe() -> u64", edited)
        self.assertIn(b"std::hint::black_box(7u64)", edited)

    def test_inject_abi_edit_is_documented_and_unique(self):
        original = b"#![deny(missing_docs)]\npub mod sub;\n"
        edited = run.inject_abi_edit(original, 99)
        self.assertIn(b"/// Benchmark ABI probe.", edited)
        self.assertIn(b"pub fn bench_abi_99() -> u64", edited)
        self.assertIn(b"std::hint::black_box(99u64)", edited)

    def test_discover_local_project(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "demo"
            (root / "src").mkdir(parents=True)
            (root / "Cargo.toml").write_text('[package]\nname = "demo-pkg"\nversion = "0.1.0"\n')
            (root / "src" / "main.rs").write_text("fn main() {}\n")
            spec = run.discover_local_project(root)
            self.assertEqual(spec.name, "demo")
            self.assertEqual(spec.leaf, "src/main.rs")
            self.assertEqual(spec.crate, "demo-pkg")


class TestReportAndRegressionGate(unittest.TestCase):
    def _sample_summary(self, cand_edit=2.0, base_edit=2.5, cargo_edit=3.0, gc_invalid=False):
        rows = [
            {"round": 0, "project": "fd", "scenario": "edit_leaf", "tool": "baseline", "seconds": base_edit, "ok": True},
            {"round": 0, "project": "fd", "scenario": "edit_leaf", "tool": "dagger", "seconds": cand_edit,
             "ok": not gc_invalid, **({"invalid_reason": "engine_gc_triggered"} if gc_invalid else {})},
            {"round": 0, "project": "fd", "scenario": "edit_leaf", "tool": "cargo", "seconds": cargo_edit, "ok": True},
            {"round": 0, "project": "fd", "scenario": "concurrent_2wt", "tool": "dagger", "seconds": 2.4, "ok": True},
            {"round": 0, "project": "fd", "scenario": "concurrent_2wt", "tool": "cargo", "seconds": 4.8, "ok": True,
             "cargo_lock_blocked": True},
        ]
        meta = {"date": "2026-12-11", "rounds": 1, "engine_image": run.ENGINE, "rust_image": run.IMAGE,
                "machine": {"os": "Linux", "arch": "x86_64", "logical_cpus": 8}}
        return run.build_summary(meta, rows)

    def test_render_markdown_table_and_annotations(self):
        summary = self._sample_summary()
        md, regs = report.render_report(summary, max_regression_pct=5.0)
        self.assertEqual(regs, [])
        self.assertIn("| Scenario | Baseline | Candidate | Delta | Speedup | Cargo (inc) | vs Cargo |", md)
        self.assertIn("| `edit_leaf` | 2.50 s | 2.00 s | -0.50 s (-20.0%) | 1.25x | 3.00 s | 1.50x |", md)
        self.assertIn("cargo lock blocked", md)

    def test_render_flags_gc_invalidation(self):
        summary = self._sample_summary(gc_invalid=True)
        md, _ = report.render_report(summary)
        self.assertIn("INVALID: engine_gc_triggered", md)
        self.assertIn("[!WARNING]", md)

    def test_regression_gate_exit_codes(self):
        with tempfile.TemporaryDirectory() as tmp:
            p_ok = Path(tmp) / "ok.json"
            p_bad = Path(tmp) / "bad.json"
            p_ok.write_text(json.dumps(self._sample_summary(cand_edit=2.0, base_edit=2.5)))
            p_bad.write_text(json.dumps(self._sample_summary(cand_edit=3.0, base_edit=2.5)))

            with patch("sys.stdout", new_callable=StringIO):
                self.assertEqual(report.main([str(p_ok), "--max-regression-pct", "5"]), 0)
            with patch("sys.stdout", new_callable=StringIO), patch("sys.stderr", new_callable=StringIO) as err:
                self.assertEqual(report.main([str(p_bad), "--max-regression-pct", "5"]), 1)
            self.assertIn("exceeded --max-regression-pct", err.getvalue())


if __name__ == "__main__":
    unittest.main()
