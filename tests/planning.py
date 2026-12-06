"""Check the planner's file boundaries without compiling a project."""

import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "compiler/scripts"))
from plan import Command, Unsupported, command_outputs, compiler_inputs
from plan_inputs import needs_source
import script_cache
from trace_steps import trace_steps


class PlannerInputs(unittest.TestCase):
    def command(self, *args):
        return Command(Path("command.sh"), "rustc", Path("/src"), "rustc", list(args), {})

    def setUp(self):
        self.lib = "/t/debug/build/library/hash/out"
        self.lib_files = {self.lib: {"liblibrary.rlib", "liblibrary.rmeta", "libmacro.so", "library.d"}}
        self.outputs = command_outputs([self.command("--out-dir", self.lib)])

    def test_metadata_consumers_key_metadata_and_macros(self):
        command = self.command("--emit=dep-info,metadata", "-L", f"dependency={self.lib}")
        files, generated = compiler_inputs(command, self.outputs, self.lib_files)
        self.assertEqual(files, {self.lib: {"liblibrary.rmeta", "libmacro.so"}})
        self.assertFalse(generated)

    def test_link_consumers_key_archives_and_macros(self):
        command = self.command("--emit=dep-info,link", "-L", f"dependency={self.lib}")
        files, _ = compiler_inputs(command, self.outputs, self.lib_files)
        self.assertEqual(files, {self.lib: {"liblibrary.rlib", "libmacro.so"}})

    def test_extern_reads_the_file_named_by_cargo(self):
        command = self.command("--emit=dep-info,metadata", "--extern", f"library={self.lib}/liblibrary.rlib")
        files, _ = compiler_inputs(command, self.outputs, self.lib_files)
        self.assertEqual(files, {self.lib: {"liblibrary.rlib"}})

    def test_shared_outputs_are_rejected(self):
        with self.assertRaisesRegex(Unsupported, "output directory"):
            command_outputs([self.command("--out-dir", self.lib), self.command("--out-dir", self.lib)])

    def test_undeclared_target_input_is_rejected(self):
        command = self.command("--extern", f"library={self.lib}/missing.rlib")
        with self.assertRaisesRegex(Unsupported, "plan does not own"):
            compiler_inputs(command, self.outputs, self.lib_files)


class CacheTrace(unittest.TestCase):
    def test_a_plan_printed_as_a_compiler_argument_has_not_run(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "trace"
            path.write_text('''1 : withExec bash /w/plan.sh build partial build --workspace
1 : Container.withExec CACHED [0.0s]
2 : compiler(
2 :   built: withExec bash /w/plan.sh build partial build --workspace
2 : compiler DONE [0.0s]
3 : withExec bash /w/unit.sh /rec/library.sh
3 : Container.withExec DONE [0.1s]
''')
            result = trace_steps(path)
        self.assertFalse(result["layers"])
        self.assertEqual(result["compiled"], {"library"})


class BuildScriptInputs(unittest.TestCase):
    def test_a_registry_build_script_can_declare_a_workspace_input(self):
        with tempfile.TemporaryDirectory() as temp:
            crate = Path(temp)
            out = crate / "out"
            out.mkdir()
            manifest = str(crate / "Cargo.toml")
            messages = [
                dict(reason="compiler-artifact", package_id="dependency", manifest_path=manifest,
                     target={"kind": ["custom-build"]}),
                dict(reason="build-script-executed", package_id="dependency", out_dir=str(out)),
            ]
            output = crate / "output"
            output.write_text("cargo::rerun-if-changed=build.rs\n")
            self.assertIsNone(needs_source(messages))
            output.write_text("cargo::rerun-if-changed=/src/workspace-input\n")
            self.assertEqual(needs_source(messages), manifest)

    def test_restore_uses_only_real_units_requested_by_the_new_command(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            target, records, boot = root / "t", root / "records", root / "boot"
            records.mkdir()
            boot.mkdir()
            def output(name):
                path = target / "debug/build/pkg" / name
                (path / "out").mkdir(parents=True)
                (path / "fingerprint").mkdir()
                return path / "out"
            compiled, run, placeholder, unused = (output(n) for n in ("script", "run", "fake", "unused"))
            for name, out in (("script", compiled), ("fake", placeholder), ("unused", unused)):
                base = records / (name + ".sh")
                base.touch()
                base.with_suffix(".sh.args").write_bytes(f"rustc\0/src\0rustc\0--out-dir\0{out}\0".encode())
                base.with_suffix(".sh.env").write_bytes(b"CARGO_MANIFEST_DIR=/registry/pkg\0")
                if name != "fake":
                    base.with_suffix(".sh.real").touch()
            messages = [dict(reason="compiler-artifact", package_id="pkg", manifest_path="/registry/pkg/Cargo.toml",
                             filenames=[str(compiled / "build_script_build")],
                             target={"kind": ["custom-build"]}),
                        dict(reason="build-script-executed", package_id="pkg", out_dir=str(run))]
            (records / "cargo.jsonl").write_text("\n".join(map(json.dumps, messages)))
            (records / "cargo-complete").touch()
            (run / "value.a").write_bytes(b"native archive")
            (run.parent / "run").mkdir()
            (run.parent / "run/stdout").write_text("cargo::rustc-link-lib=static=value\n")
            (boot / "required").write_text(f"{compiled}\n{placeholder}\n")
            (boot / "script-runs").write_text(f"{run}\n")
            cache = root / "index"
            script_cache.index(records, cache, target)
            messages[0]["filenames"] = [str(placeholder / "build_script_build")]
            (records / "cargo.jsonl").write_text("\n".join(map(json.dumps, messages)))
            invalid = root / "invalid"
            script_cache.index(records, invalid, target)
            self.assertEqual(list(invalid.iterdir()), [])
            previous = root / "previous"
            target.rename(previous)
            received = root / "received"
            received.mkdir()
            script_cache.restore(cache, received, previous, target, boot)
            self.assertEqual((run / "value.a").read_bytes(), b"native archive")
            self.assertEqual((run.parent / "run/stdout").read_text(), "cargo::rustc-link-lib=static=value\n")
            self.assertTrue((compiled.parent / "fingerprint").is_dir())
            self.assertTrue((received / "script.sh.real").is_file())
            self.assertFalse(placeholder.exists())
            self.assertFalse(unused.exists())
            # A second restore leaves a unit an earlier one gave as it is.
            script_cache.restore(cache, received, previous, target, boot)
            self.assertFalse((compiled.parent / compiled.parent.name).exists())

    def test_a_pass_over_stubs_gives_only_third_party_units(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            target, records, workspace = root / "t", root / "records", root / "src"
            records.mkdir()
            workspace.mkdir()
            (workspace / "Cargo.toml").write_text('[package]\nname = "own"\n')
            messages = []
            for name, directory in (("dep", Path("/registry/dep")), ("own", workspace)):
                unit = target / "debug/build" / name / "0123456789abcdef"
                (unit / "out").mkdir(parents=True)
                (unit / "fingerprint").mkdir()
                base = records / (name + ".sh")
                base.touch()
                base.with_suffix(".sh.args").write_bytes(f"rustc\0/src\0rustc\0--out-dir\0{unit / 'out'}\0".encode())
                base.with_suffix(".sh.env").write_bytes(f"CARGO_MANIFEST_DIR={directory}\0".encode())
                base.with_suffix(".sh.real").touch()
                messages.append(dict(reason="compiler-artifact", package_id=name,
                                     manifest_path=str(directory / "Cargo.toml"),
                                     filenames=[str(unit / "out/build_script_build")],
                                     target={"kind": ["custom-build"]}))
            (records / "cargo.jsonl").write_text("\n".join(map(json.dumps, messages)))
            (records / "cargo-complete").touch()
            kept = lambda cache: sorted(path.parent.name for path in cache.glob("debug/build/*/*"))
            with patch.object(script_cache, "SOURCE", workspace):
                script_cache.index(records, root / "seen", target)
                # The pass ran over stubs: the workspace's script was not its own.
                (records / "registry-only").touch()
                script_cache.index(records, root / "stubbed", target)
            self.assertEqual(kept(root / "seen"), ["dep", "own"])
            self.assertEqual(kept(root / "stubbed"), ["dep"])

    def test_workspace_links_metadata_blocks_reuse_from_a_partial_tree(self):
        with tempfile.TemporaryDirectory() as temp:
            workspace = Path(temp)
            manifest = workspace / "Cargo.toml"
            manifest.write_text('[package]\nlinks = "fixture"\n')
            with patch.object(script_cache, "SOURCE", workspace):
                self.assertTrue(script_cache.registry_needs_workspace({"fixture": manifest}, []))


if __name__ == "__main__":
    unittest.main()
