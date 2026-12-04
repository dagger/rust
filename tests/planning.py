"""Check the planner's file boundaries without compiling a project."""

from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "compiler/scripts"))
from plan import Command, Unsupported, command_outputs, compiler_inputs
from plan_inputs import needs_source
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


if __name__ == "__main__":
    unittest.main()
