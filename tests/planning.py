"""Check the planner's file boundaries without compiling a project."""

import json
import os
from pathlib import Path
import sys
import tarfile
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "compiler/scripts"))
import plan
from plan import Command, Unsupported, command_outputs, compiler_inputs, detach, prebuilt_outputs
import plan_inputs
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


class DetachedUnits(unittest.TestCase):
    """The third-party units that read nothing of the workspace, as one plan."""

    def plan(self, records, workspace_command="rustc app"):
        def unit(out, external, deps=(), **more):
            reads = [dict(output=dep, name="lib.rmeta", path=dep + "/lib.rmeta") for dep in deps]
            return dict(dict(out=out, external=external, kind="lib", clippy=False, deps=list(deps), inputs=reads,
                             sources=[], prebuilt=[], view="", command="rustc"), **more)
        units = [
            unit("/t/leaf", True, sources=["/registry/leaf"], prebuilt=["/t/script/out"]),
            unit("/t/own", False, ["/t/leaf"], command=workspace_command),
            unit("/t/above", True, ["/t/leaf"], sources=["/registry/above"]),
            # Third-party crates too, but not on their own: one is built
            # from a workspace crate, one by the Clippy driver, one reads
            # what this pass generated.
            unit("/t/patched", True, ["/t/own"], sources=["/registry/patched"]),
            unit("/t/linted", True, clippy=True),
            unit("/t/generated", True, view="/rec/actions/views/generated.tar"),
            unit("/t/app", False, ["/t/above", "/t/patched"], command=workspace_command),
        ]
        crates = {"/registry/" + name: dict(name=name, path="/registry/" + name) for name in ("leaf", "above", "patched")}
        detach(records, units, crates, {"/t/script/out": "script.tar", "/t/other/out": "other.tar"})
        return units

    def test_only_units_that_read_nothing_of_the_workspace_are_detached(self):
        with tempfile.TemporaryDirectory() as temp:
            records = Path(temp)
            units = self.plan(records)
            self.assertEqual([u["out"] for u in units if u["detached"]], ["/t/leaf", "/t/above"])
            plan = json.loads((records / "detached.json").read_text())
            self.assertEqual([u["out"] for u in plan["units"]], ["/t/leaf", "/t/above"])
            self.assertEqual([c["name"] for c in plan["crates"]], ["above", "leaf"])
            self.assertEqual(plan["prebuilt"], [dict(path="/t/script/out", archive="script.tar")])
            # What the rest of the plan reads from them, the workspace's
            # units included.
            self.assertEqual(plan["reads"], [dict(output="/t/above", name="lib.rmeta"),
                                             dict(output="/t/leaf", name="lib.rmeta")])

    def test_a_change_to_the_workspace_leaves_the_detached_plan_as_it_was(self):
        with tempfile.TemporaryDirectory() as temp:
            records = Path(temp)
            self.plan(records)
            before = (records / "detached.json").read_bytes()
            self.plan(records, workspace_command="rustc app --cfg edited")
            self.assertEqual((records / "detached.json").read_bytes(), before)


class LauncherVariables(unittest.TestCase):
    def test_the_dependency_sources_are_searched_once_for_every_plan(self):
        with tempfile.TemporaryDirectory() as temp:
            home, boot = Path(temp) / "cargo", Path(temp) / "boot"
            crates = home / "registry/src/index.crates.io-0"
            for name, text in (("reader", 'option_env!("CLIPPY_ARGS")'), ("plain", "fn main() {}")):
                (crates / name / "src").mkdir(parents=True)
                (crates / name / "src/lib.rs").write_text(text)
            boot.mkdir()
            with patch.object(plan, "CARGO_HOME", home):
                plan.find_launcher_readers(boot)
            # A plan reads the note: it does not search the sources again.
            with patch.object(plan.subprocess, "run", side_effect=AssertionError("searched again")):
                self.assertEqual(plan.launcher_readers(boot), [crates / "reader/src/lib.rs"])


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
            self.assertEqual(needs_source(messages), (manifest, None))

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

    def test_the_workspace_passes_start_from_the_registry_pass(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            target, records, boot, workspace = root / "t", root / "records", root / "boot", root / "src"
            for directory in (records, boot, workspace):
                directory.mkdir()
            messages = []

            def recorded(name, directory, real, script=False):
                unit = target / "debug/build" / name / "0123456789abcdef"
                (unit / "out").mkdir(parents=True)
                (unit / "fingerprint").mkdir()
                base = records / (name + ".sh")
                base.touch()
                crate = "build_script_build" if script else name
                base.with_suffix(".sh.args").write_bytes(
                    f"rustc\0/src\0rustc\0--crate-name\0{crate}\0--out-dir\0{unit / 'out'}\0".encode())
                base.with_suffix(".sh.env").write_bytes(f"CARGO_MANIFEST_DIR={directory}\0".encode())
                if real:
                    base.with_suffix(".sh.real").touch()
                if script:
                    messages.append(dict(reason="compiler-artifact", package_id=name,
                                         manifest_path=str(directory / "Cargo.toml"),
                                         filenames=[str(unit / "out/build_script_build")],
                                         target={"kind": ["custom-build"]}))
                return unit

            script = recorded("dep-script", Path("/registry/dep"), real=True, script=True)
            library = recorded("dep", Path("/registry/dep"), real=False)
            own = recorded("own", workspace, real=False)
            ran = target / "debug/build/own/run0123456789abc"
            (ran / "out").mkdir(parents=True)
            messages.append(dict(reason="build-script-executed", package_id=f"path+file://{workspace}#own@0.1.0",
                                 out_dir=str(ran / "out")))
            (records / "cargo.jsonl").write_text("\n".join(map(json.dumps, messages)))
            for marker in ("cargo-complete", "registry-only"):
                (records / marker).touch()
            with patch.object(script_cache, "SOURCE", workspace):
                script_cache.carry(records, target, boot)
                # The third-party units stay, built or only recorded: Cargo
                # finds them done. What was recorded of the workspace over
                # stubs is gone, so the next pass records it as it is.
                self.assertTrue((script / "fingerprint").is_dir() and (library / "fingerprint").is_dir())
                self.assertFalse(own.exists() or ran.exists())
                self.assertEqual(sorted(path.name for path in records.iterdir()),
                                 ["dep-script.sh", "dep-script.sh.args", "dep-script.sh.env", "dep-script.sh.real",
                                  "dep.sh", "dep.sh.args", "dep.sh.env"])
                # Nothing reads a build script's executable from an archive.
                self.assertEqual((boot / "archived").read_text(), "")
                # A pass that did not finish gives nothing to start from.
                script_cache.carry(records, target, boot)
                self.assertEqual(list(target.iterdir()) + list(records.iterdir()), [])

    def test_the_registry_pass_archives_what_compilers_read_of_its_outputs(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            target, records, boot = root / "t", root / "records", root / "boot"
            records.mkdir()
            boot.mkdir()
            messages = []

            def built(package, crate, generated=None):
                """A unit Cargo compiled for real; with generated, a build
                script and the directory its run filled."""
                unit = target / "debug/build" / package / (crate + "0123456789ab")
                (unit / "out").mkdir(parents=True)
                (unit / "fingerprint").mkdir()
                (unit / "out" / f"lib{crate}.rlib").write_bytes(b"compiled")
                base = records / (crate + ".sh")
                base.touch()
                base.with_suffix(".sh.args").write_bytes(
                    f"rustc\0/registry\0rustc\0--crate-name\0{crate}\0--out-dir\0{unit / 'out'}\0".encode())
                base.with_suffix(".sh.env").write_bytes(f"CARGO_MANIFEST_DIR=/registry/{package}\0".encode())
                base.with_suffix(".sh.real").touch()
                if generated is None:
                    return unit
                messages.append(dict(reason="compiler-artifact", package_id=package,
                                     manifest_path=f"/registry/{package}/Cargo.toml",
                                     filenames=[str(unit / "out" / crate)], target={"kind": ["custom-build"]}))
                run = target / "debug/build" / package / "run0123456789ab"
                (run / "out").mkdir(parents=True)
                (run / "fingerprint").mkdir()
                (run / "run").mkdir()
                (run / "run/stdout").write_text("cargo::rustc-link-lib=static=native\n")
                (run / "out/libnative.a").write_bytes(generated)
                messages.append(dict(reason="build-script-executed", package_id=package, out_dir=str(run / "out")))
                return run

            run = built("native-sys", "build_script_build", generated=b"native archive")
            library = built("cc", "cc")
            (records / "cargo.jsonl").write_text("\n".join(map(json.dumps, messages)))
            for marker in ("cargo-complete", "registry-only"):
                (records / marker).touch()
            (boot / "required").write_text(f"{library / 'out'}\n")
            (boot / "script-runs").write_text(f"{run / 'out'}\n")

            # The pass archives what a script generated and what it was
            # compiled from, and not the script's own executable.
            start = root / "pass-start"
            script_cache.archive(records, root / "prebuilt", target, start)
            names = sorted(path.name for path in (root / "prebuilt").iterdir())
            self.assertEqual(names, ["debug-build-cc-cc0123456789ab.tar", "debug-build-native-sys-run0123456789ab.tar"])
            with tarfile.open(root / "prebuilt" / names[1]) as tar:
                member = str(run / "out/libnative.a").lstrip("/")
                self.assertEqual(tar.extractfile(member).read(), b"native archive")

            # A command's pass that started with those units, from another
            # command's, packs none it left as it was, and one Cargo built
            # again in it.
            start.touch()
            after = start.stat().st_mtime_ns + 10**9
            os.utime(start, ns=(after, after))
            script_cache.archive(records, root / "started", target, start)
            self.assertEqual(list((root / "started").iterdir()), [])
            marker = records / "cc.sh.real"
            before = marker.stat().st_mtime_ns
            os.utime(marker, ns=(after + 1, after + 1))
            script_cache.archive(records, root / "started", target, start)
            self.assertEqual([path.name for path in (root / "started").iterdir()], [names[0]])
            os.utime(marker, ns=(before, before))

            # A pass that starts from this one reads those units from the
            # archives, as long as it leaves them as they were.
            script_cache.carry(records, target, boot)
            commands = [Command.read(path) for path in sorted(records.glob("*.args"))]
            archived = lambda: prebuilt_outputs(commands, start, target, boot)
            self.assertEqual(archived(), {str(run / "out"): names[1], str(library / "out"): names[0]})
            # Cargo ran the script again in this pass: its output is this
            # pass's own, and travels with the plan.
            later = start.stat().st_mtime_ns + 10**9
            os.utime(run / "run/stdout", ns=(later, later))
            self.assertEqual(archived(), {str(library / "out"): names[0]})

    def test_workspace_links_metadata_blocks_reuse_from_a_partial_tree(self):
        with tempfile.TemporaryDirectory() as temp:
            workspace = Path(temp)
            manifest = workspace / "Cargo.toml"
            manifest.write_text('[package]\nlinks = "fixture"\n')
            with patch.object(script_cache, "SOURCE", workspace):
                self.assertTrue(script_cache.registry_needs_workspace({"fixture": manifest}, []))



class BuildScriptSources(unittest.TestCase):
    """What a pass names when a workspace's build script lacks Rust sources."""

    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.source = Path(temp.name).resolve() / "src"
        self.view = Path(temp.name).resolve() / "view"
        for path in ("build.rs", "src/main.rs", "schema/types.rs", "schema/notes.txt",
                     "crates/member/Cargo.toml", "crates/member/src/lib.rs"):
            (self.source / path).parent.mkdir(parents=True, exist_ok=True)
            (self.source / path).write_text("")
        self.show("build.rs", "schema/notes.txt", "crates/member/Cargo.toml")
        self.manifest = self.source / "Cargo.toml"
        self.out = self.source.parent / "target/build/root-0/out"
        self.out.mkdir(parents=True)
        self.messages = [
            dict(reason="compiler-artifact", package_id="root", manifest_path=str(self.manifest),
                 target={"kind": ["custom-build"], "src_path": str(self.source / "build.rs")}),
            dict(reason="build-script-executed", package_id="root", out_dir=str(self.out)),
        ]
        for name, value in (("SOURCE", self.source), ("VIEW", self.view)):
            patcher = patch.object(plan_inputs, name, value)
            patcher.start()
            self.addCleanup(patcher.stop)
        patcher = patch.object(plan_inputs, "compiler_inputs", return_value=True)
        patcher.start()
        self.addCleanup(patcher.stop)

    def show(self, *paths):
        for path in paths:
            (self.view / path).parent.mkdir(parents=True, exist_ok=True)
            (self.view / path).write_text("")

    def declare(self, *lines):
        (self.out.parent / "output").write_text("".join(f"{line}\n" for line in lines))

    def test_a_script_that_declares_nothing_reads_its_package_alone(self):
        self.declare("cargo::rustc-cfg=probed")
        self.assertEqual(needs_source(self.messages),
                         (str(self.manifest), ["!**/*.rs", "crates/member/**/*.rs"]))
        self.show("src/main.rs", "schema/types.rs")
        self.assertIsNone(needs_source(self.messages))

    def test_a_declared_path_names_the_rust_files_under_it(self):
        self.declare("cargo::rerun-if-changed=build.rs", "cargo::rerun-if-changed=schema",
                     "cargo::rerun-if-changed=src/main.rs")
        self.assertEqual(needs_source(self.messages),
                         (str(self.manifest), ["!schema/**/*.rs", "!src/main.rs"]))
        self.show("src/main.rs", "schema/types.rs")
        self.assertIsNone(needs_source(self.messages))

    def test_a_declared_path_without_rust_files_is_already_there(self):
        (self.source / "schema/types.rs").unlink()
        self.declare("cargo::rerun-if-changed=schema", "cargo::rerun-if-env-changed=PROFILE")
        self.assertIsNone(needs_source(self.messages))

    def test_a_link_is_followed_as_cargo_follows_it(self):
        (self.source / "linked").symlink_to(self.source / "crates/member/src")
        self.declare()
        self.assertEqual(needs_source(self.messages),
                         (str(self.manifest), ["!**/*.rs", "crates/member/**/*.rs", "!crates/member/src/**/*.rs"]))
        self.show("src/main.rs", "schema/types.rs", "crates/member/src/lib.rs")
        self.assertIsNone(needs_source(self.messages))

    def test_a_path_outside_the_workspace_takes_all_of_the_sources(self):
        self.declare("cargo::rerun-if-changed=../elsewhere")
        self.assertEqual(needs_source(self.messages), (str(self.manifest), None))
        (self.source / "linked").symlink_to(self.source.parent)
        self.declare()
        self.assertEqual(needs_source(self.messages), (str(self.manifest), None))


if __name__ == "__main__":
    unittest.main()
