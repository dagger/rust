"""Check the planner's file boundaries without compiling a project."""

import json
from pathlib import Path
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "compiler/scripts"))
from package_files import keeps, listed
import plan
from plan import Command, Unsupported, command_outputs, compiler_inputs, crate_root, detach, package_files
import plan_inputs
from plan_inputs import narrow_needed, needs_source, required_sources, stubs_read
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
        files, generated, prebuilt = compiler_inputs(command, self.outputs, self.lib_files)
        self.assertEqual(files, {self.lib: {"liblibrary.rmeta", "libmacro.so"}})
        self.assertFalse(generated or prebuilt)

    def test_link_consumers_key_archives_and_macros(self):
        command = self.command("--emit=dep-info,link", "-L", f"dependency={self.lib}")
        files, _, _ = compiler_inputs(command, self.outputs, self.lib_files)
        self.assertEqual(files, {self.lib: {"liblibrary.rlib", "libmacro.so"}})

    def test_rlib_compiles_key_metadata_not_archives(self):
        command = self.command("--crate-type", "lib", "--emit=dep-info,metadata,link", "-L", f"dependency={self.lib}")
        files, _, _ = compiler_inputs(command, self.outputs, self.lib_files)
        self.assertEqual(files, {self.lib: {"liblibrary.rmeta", "libmacro.so"}})
        for linking in (
            self.command("--crate-type", "cdylib", "--emit=dep-info,link", "-L", f"dependency={self.lib}"),
            self.command("--crate-type", "lib", "--test", "--emit=dep-info,link", "-L", f"dependency={self.lib}"),
            self.command("--crate-type", "proc-macro", "--emit=dep-info,link", "-L", f"dependency={self.lib}"),
        ):
            files, _, _ = compiler_inputs(linking, self.outputs, self.lib_files)
            self.assertEqual(files, {self.lib: {"liblibrary.rlib", "libmacro.so"}})

    def test_extern_reads_the_file_named_by_cargo(self):
        command = self.command("--emit=dep-info,metadata", "--extern", f"library={self.lib}/liblibrary.rlib")
        files, _, _ = compiler_inputs(command, self.outputs, self.lib_files)
        self.assertEqual(files, {self.lib: {"liblibrary.rlib"}})

    def test_a_build_script_output_directory_is_read_from_its_step(self):
        # The directory holds nothing while Cargo plans: the script ran in a
        # step of its own, and the compiler mounts what it left there.
        out = "/t/debug/build/native-sys/run/out"
        command = Command(Path("command.sh"), "rustc", Path("/src"), "rustc",
                          ["-L", f"native={out}/lib"], {"OUT_DIR": out})
        files, generated, prebuilt = compiler_inputs(command, self.outputs, self.lib_files, {out: "key.tar"})
        self.assertEqual((files, generated, prebuilt), ({}, set(), {out}))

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

    def test_a_pass_surveys_only_what_the_fetch_step_did_not(self):
        with tempfile.TemporaryDirectory() as temp:
            boot = Path(temp) / "boot"
            with patch.object(plan, "CARGO_HOME", Path(temp) / "cargo"), patch.object(plan, "check_config") as check:
                # Without a lockfile no step fetched: the first pass checks
                # the configuration and searches.
                plan.survey(boot)
                self.assertEqual((check.call_count, plan.launcher_readers(boot)), (1, []))
                # A pass after it, as every pass after the step that fetches
                # the sources, does neither.
                with patch.object(plan.subprocess, "run", side_effect=AssertionError("searched again")):
                    plan.survey(boot)
                self.assertEqual(check.call_count, 1)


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
            # A run is Cargo's own only where Cargo compiled the script: one
            # that the recorder stood in for gives nothing to another command.
            messages[0]["filenames"] = [str(placeholder / "build_script_build")]
            (records / "cargo.jsonl").write_text("\n".join(map(json.dumps, messages)))
            stood_in = root / "stood-in"
            script_cache.index(records, stood_in, target)
            self.assertEqual(sorted(path.name for path in (stood_in / "debug/build/pkg").iterdir()), ["script", "unused"])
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

    def test_a_pass_that_lacked_sources_gives_only_third_party_units(self):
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
            with patch.object(script_cache, "SOURCE", workspace), patch.object(plan, "SOURCE", workspace):
                script_cache.index(records, root / "seen", target)
                # The pass did not see the workspace as it is: its script's
                # units were not built from it.
                (records / "needs-source").touch()
                script_cache.index(records, root / "narrow", target)
            self.assertEqual(kept(root / "seen"), ["dep", "own"])
            self.assertEqual(kept(root / "narrow"), ["dep"])

    def test_workspace_links_metadata_blocks_reuse_from_a_partial_tree(self):
        with tempfile.TemporaryDirectory() as temp:
            workspace = Path(temp)
            manifest = workspace / "Cargo.toml"
            manifest.write_text('[package]\nlinks = "fixture"\n')
            with patch.object(script_cache, "SOURCE", workspace):
                self.assertTrue(script_cache.registry_needs_workspace({"fixture": manifest}, []))



class Waves(unittest.TestCase):
    """What each pass over stubs leaves to do before the next (wave.json).

    A third-party package (sys) has a build script; another (high) has one
    that is told what the first declared; the workspace's package (own) has
    one compiled from a third-party crate (helper)."""

    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name).resolve()
        self.records, self.boot, self.answers = root / "rec", root / "boot", root / "answers"
        self.target, self.source, self.home = root / "t", root / "src", root / "cargo"
        for directory in (self.records / "scripts", self.boot, self.answers, self.source):
            directory.mkdir(parents=True)
        for name, value in (("TARGET", self.target), ("SOURCE", self.source), ("CARGO_HOME", self.home)):
            patcher = patch.object(plan, name, value)
            patcher.start()
            self.addCleanup(patcher.stop)
        # Each third-party crate is one the lockfile pins: its source is
        # mounted from the crate's own archive.
        locked = {f"{name}-1.0.0": dict(name=name, version="1.0.0", checksum=name) for name in ("sys", "high", "helper")}
        for name, value in (("launcher_readers", []), ("locked_archives", locked)):
            patcher = patch.object(plan, name, return_value=value)
            patcher.start()
            self.addCleanup(patcher.stop)
        self.messages = []
        registry = self.home / "registry/src/index.crates.io-0"
        self.sys_script = self.compile("sys", registry / "sys-1.0.0", script=True)
        self.sys_run = self.started("sys", registry / "sys-1.0.0", self.sys_script, key="1" * 32)
        self.sys = self.compile("sys", registry / "sys-1.0.0", generated=self.sys_run)
        self.high_script = self.compile("high", registry / "high-1.0.0", script=True)
        self.high_run = self.started("high", registry / "high-1.0.0", self.high_script, key="2" * 32)
        self.high = self.compile("high", registry / "high-1.0.0", generated=self.high_run, reads=[self.sys])
        self.helper = self.compile("helper", registry / "helper-1.0.0")
        self.own_script = self.compile("own", self.source, script=True, reads=[self.helper])
        self.own_run = self.started("own", self.source, self.own_script, key="3" * 32)
        self.own = self.compile("own", self.source, generated=self.own_run, reads=[self.high])

    def compile(self, package, directory, script=False, generated=None, reads=()):
        """A compiler command Cargo recorded, and the placeholder it left."""
        crate = "build_script_build" if script else package
        out = self.target / "debug/build" / package / (crate + "-hash") / "out"
        out.mkdir(parents=True)
        (out / (crate if script else f"lib{crate}.rlib")).touch()
        args = ["rustc", str(directory), "rustc", "--crate-name", crate, "--emit=dep-info,link", "--out-dir", str(out)]
        for dep in reads:
            args += ["--extern", f"{Path(dep).parent.parent.name}={dep}/lib{Path(dep).parent.parent.name}.rlib"]
        env = {"CARGO_MANIFEST_DIR": str(directory), "CARGO_PKG_NAME": package}
        if generated:
            env["OUT_DIR"] = generated
        base = self.records / f"{package}-{crate}.sh"
        base.write_text(f"rustc {crate}\n")
        base.with_suffix(".sh.args").write_bytes("".join(f"{a}\0" for a in args).encode())
        base.with_suffix(".sh.env").write_bytes("".join(f"{k}={v}\0" for k, v in env.items()).encode())
        if script:
            self.messages.append(dict(reason="compiler-artifact", package_id=package,
                                      manifest_path=str(directory / "Cargo.toml"),
                                      filenames=[str(out / crate)], executable=None, profile={"test": False},
                                      target={"kind": ["custom-build"]}))
        return str(out)

    def started(self, package, directory, compiled, key):
        """A build script as the recorder wrote Cargo starting it."""
        out = self.target / "debug/build" / package / "run-hash" / "out"
        out.mkdir(parents=True)
        base = self.records / "scripts" / f"{package}-run-hash.sh"
        base.write_text(f"run {package}\n")
        base.with_suffix(".sh.args").write_bytes(f"script\0{directory}\0{compiled}/build_script_build\0".encode())
        base.with_suffix(".sh.env").write_bytes(f"CARGO_MANIFEST_DIR={directory}\0OUT_DIR={out}\0".encode())
        base.with_suffix(".sh.key").write_text(key + "\n")
        return str(out)

    def wave(self):
        commands = [Command.read(path) for path in sorted(self.records.glob("*.args"))]
        plan.wave(self.records, commands, self.messages, self.boot, self.answers)
        return json.loads((self.records / "wave.json").read_text())

    def test_a_script_runs_once_those_it_is_told_of_have_answered(self):
        first = self.wave()
        # The script of high is told what the script of sys declares, and
        # the workspace's is not run in a step: only sys can run.
        self.assertEqual([s["name"] for s in first["scripts"]], ["sys-run-hash"])
        self.assertEqual(first["scripts"][0]["program"],
                         dict(output=self.sys_script, name="build_script_build",
                              path=self.sys_script + "/build_script_build"))
        # What the workspace's script is compiled from waits for no script:
        # it is built beside this one, for the next pass to give Cargo.
        self.assertEqual([g["out"] for g in first["serve"]], [self.helper])
        self.assertEqual(sorted(u["out"] for u in first["units"]), sorted([self.sys_script, self.helper]))
        (self.answers / ("1" * 32)).write_text("cargo::rustc-cfg=probed\n")
        (self.records / "helper-helper.sh.served").touch()
        second = self.wave()
        self.assertEqual([s["name"] for s in second["scripts"]], ["high-run-hash"])
        self.assertEqual(second["scripts"][0]["prebuilt"], [self.sys_run])
        self.assertEqual((second["serve"], [u["out"] for u in second["units"]]), ([], [self.high_script]))
        self.assertFalse((self.boot / "required").exists())

    def test_what_a_workspace_script_is_compiled_from_is_built_in_steps(self):
        for key in ("1" * 32, "2" * 32):
            (self.answers / key).write_text("")
        asked = self.wave()
        # Only the workspace's script waits: a step builds the third-party
        # crate it is compiled from, and the next pass gives it to Cargo.
        self.assertFalse(asked["scripts"])
        self.assertEqual([g["out"] for g in asked["serve"]], [self.helper])
        self.assertEqual(asked["serve"][0]["recorded"], plan.recorded("rustc helper\n"))
        self.assertEqual([u["out"] for u in asked["units"]], [self.helper])
        self.assertFalse((self.boot / "required").exists())
        (self.records / "helper-helper.sh.served").touch()
        last = self.wave()
        self.assertEqual((last["scripts"], last["serve"], last["units"]), ([], [], []))
        # The passes that see the workspace build the script itself, and
        # Cargo holds no placeholder for it.
        self.assertEqual((self.boot / "required").read_text(), self.own_script + "\n")
        self.assertTrue((self.boot / "workspace-scripts").exists())
        self.assertFalse((self.boot / "needs-source").exists())
        self.assertFalse(Path(self.own_script).exists() or Path(self.own_run).exists())
        self.assertTrue(Path(self.helper).exists())

    def test_a_library_of_the_workspace_that_a_script_is_compiled_from_is_named_to_the_passes(self):
        unit = lambda directory, external: SimpleNamespace(external=external, package_dir=Path(directory))
        outputs = {"/t/script": unit("/src", False), "/t/lib": unit("/src/crates/lib", False),
                   "/t/dep": unit("/registry/dep", True)}
        runs = [SimpleNamespace(compiled="/t/script", out="/t/run")]
        # A third-party crate comes whole from its archive, and the script
        # says itself what it lacks: the library's package is what a pass
        # cannot do without.
        plan.note_required({"/t/script", "/t/dep"}, outputs, runs, self.boot)
        self.assertFalse((self.boot / "needs-source").exists())
        plan.note_required({"/t/script", "/t/lib", "/t/dep"}, outputs, runs, self.boot)
        self.assertEqual((self.boot / "needs-source").read_text(), "/src/crates/lib\n")

    def test_cargo_is_asked_again_for_a_unit_it_is_given_as_built(self):
        built = self.records.parent / "built"
        built.mkdir()
        (built / "sums").write_text(f"helper-helper {plan.recorded('rustc helper' + chr(10))}\n")
        (self.boot / "launcher-readers").touch()
        # Cargo holds the placeholder as built. Without it Cargo starts the
        # compiler again, and the recorder gives it what the step built.
        plan.begin(self.records, self.boot, self.answers, built)
        self.assertFalse(Path(self.helper).exists())
        self.assertTrue(Path(self.sys_script).exists())
        # What Cargo has taken stays.
        Path(self.helper).mkdir(parents=True)
        (self.records / "helper-helper.sh.served").touch()
        plan.begin(self.records, self.boot, self.answers, built)
        self.assertTrue(Path(self.helper).exists())

    def test_a_script_left_to_the_workspace_passes_is_not_asked_again(self):
        # The script of sys failed in its step, or watches the workspace.
        # Cargo compiles and runs it where it sees the workspace, and then
        # the script of high, which is told what it declares.
        (self.answers / ("1" * 32 + ".pass")).write_text("workspace\n")
        (self.records / "helper-helper.sh.served").touch()
        left = self.wave()
        self.assertEqual((left["scripts"], left["serve"]), ([], []))
        self.assertEqual((self.boot / "required").read_text(),
                         "".join(f"{out}\n" for out in sorted([self.own_script, self.sys_script, self.high_script])))

    def test_with_every_script_answered_the_pass_is_the_plan(self):
        # A workspace without a build script of its own.
        for path in [*self.records.glob("own-*"), *self.records.glob("scripts/own-*")]:
            path.unlink()
        for key in ("1" * 32, "2" * 32):
            (self.answers / key).write_text("")
        done = self.wave()
        self.assertEqual((done["scripts"], done["serve"], done["units"]), ([], [], []))
        planned = json.loads((self.records / "plan.json").read_text())
        by_out = {unit["out"]: unit for unit in planned["units"]}
        # The plan runs no script and compiles none: each library mounts
        # what its script's step archived.
        self.assertEqual(sorted(by_out), sorted([self.sys, self.high, self.helper]))
        self.assertEqual(by_out[self.high]["prebuilt"], [self.high_run])
        self.assertEqual(planned["prebuilt"], [dict(path=self.high_run, archive="2" * 32 + ".tar"),
                                               dict(path=self.sys_run, archive="1" * 32 + ".tar")])


class ListedFiles(unittest.TestCase):
    """A package is the files its manifest lists, where it lists them."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)

    def manifest(self, text, at="Cargo.toml"):
        path = self.root / at
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        return path

    def test_a_rule_is_read_as_a_line_of_a_gitignore_at_the_package_root(self):
        patterns = listed(self.manifest('[package]\nname = "a"\nreadme = false\n'
                                        'include = ["/src/**/*.rs", "assets/*", "build.rs", "pkl/", "# a note", ""]\n'))
        self.assertEqual(patterns, ["Cargo.toml", "Cargo.lock", "src/**/*.rs", "assets/*", "**/build.rs", "**/pkl"])
        for path in ("Cargo.toml", "src/lib.rs", "src/a/b/c.rs", "assets/logo.png", "assets/fonts/a.ttf",
                     "build.rs", "vendor/build.rs", "pkl/a/b.pkl"):
            self.assertTrue(keeps(patterns, path), path)
        for path in ("README.md", "src/data.json", "docs/index.md", "tests/it.rs", "src-tauri/main.rs"):
            self.assertFalse(keeps(patterns, path), path)

    def test_the_readme_and_the_license_file_belong_to_the_package(self):
        patterns = listed(self.manifest('[package]\nname = "a"\ninclude = ["src"]\nlicense-file = "legal/LICENSE"\n'))
        self.assertEqual(patterns[2:], ["**/src", "README.md", "README.txt", "README", "legal/LICENSE"])
        named = listed(self.manifest('[package]\nname = "a"\ninclude = ["src"]\nreadme = "docs/intro.md"\n'))
        self.assertEqual(named[2:], ["**/src", "docs/intro.md"])
        above = listed(self.manifest('[package]\nname = "a"\ninclude = ["src"]\nreadme = "../README.md"\n', "a/Cargo.toml"))
        self.assertEqual(above[2:], ["**/src"])

    def test_a_list_can_come_from_the_workspace(self):
        self.manifest('[workspace]\nmembers = ["a"]\n[workspace.package]\ninclude = ["src/**/*.rs"]\nreadme = "README.md"\n')
        member = self.manifest('[package]\nname = "a"\ninclude.workspace = true\nreadme.workspace = true\n', "a/Cargo.toml")
        # The rules are read from the member's root, the readme's path from
        # the workspace's: this one is not the member's.
        self.assertEqual(listed(member), ["Cargo.toml", "Cargo.lock", "src/**/*.rs"])

    def test_a_package_that_lists_nothing_is_its_directory(self):
        for text in ('[package]\nname = "a"\n', '[package]\nname = "a"\nexclude = ["docs"]\n',
                     '[package]\nname = "a"\ninclude = []\n', '[workspace]\n', 'not a manifest ['):
            self.assertEqual(listed(self.manifest(text)), [], text)

    def test_a_list_that_takes_files_back_out_is_not_read(self):
        for rules in ('["src", "!src/generated"]', '["src/a\\\\ b.rs"]'):
            self.assertEqual(listed(self.manifest(f'[package]\nname = "a"\ninclude = {rules}\n')), [], rules)

    def test_only_a_unit_whose_crate_root_is_listed_compiles_from_the_list(self):
        self.manifest('[package]\nname = "a"\nreadme = false\ninclude = ["src/**/*.rs"]\n', "a/Cargo.toml")
        for name in ("a/src/lib.rs", "a/tests/it.rs"):
            (self.root / name).parent.mkdir(parents=True, exist_ok=True)
            (self.root / name).write_text("")

        def unit(root, kind="rustc", directory="a"):
            return Command(Path("command.sh"), kind, self.root, "rustc", ["--crate-name", "a", root],
                           {"CARGO_MANIFEST_DIR": str(self.root / directory)})
        with patch.object(plan, "SOURCE", self.root):
            self.assertEqual(package_files(unit("a/src/lib.rs"), {}), ["Cargo.toml", "Cargo.lock", "src/**/*.rs"])
            # A test target outside the list, and a doctest, which runs,
            # are given the whole directory.
            self.assertEqual(package_files(unit("a/tests/it.rs"), {}), [])
            self.assertEqual(package_files(unit("a/src/lib.rs", kind="rustdoc"), {}), [])
        # A third-party crate comes from its archive.
        self.assertEqual(package_files(unit("a/src/lib.rs"), {}), [])

    def test_crate_root_reports_relative_path_for_workspace_units(self):
        for name in ("a/src/lib.rs", "a/src/main.rs", "a/tests/it.rs"):
            (self.root / name).parent.mkdir(parents=True, exist_ok=True)
            (self.root / name).write_text("")

        def unit(root, kind="rustc", directory="a"):
            return Command(Path("command.sh"), kind, self.root, "rustc", ["--crate-name", "a", root],
                           {"CARGO_MANIFEST_DIR": str(self.root / directory)})
        with patch.object(plan, "SOURCE", self.root):
            self.assertEqual(crate_root(unit("a/src/lib.rs")), "src/lib.rs")
            self.assertEqual(crate_root(unit("a/src/main.rs")), "src/main.rs")
            self.assertEqual(crate_root(unit("a/tests/it.rs")), "tests/it.rs")
            self.assertEqual(crate_root(unit("a/src/lib.rs", kind="rustdoc")), "")
        self.assertEqual(crate_root(unit("a/src/lib.rs")), "")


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

    def test_a_unit_compiled_over_stubs_is_given_the_stubs_it_read(self):
        member = self.source / "crates/member"
        script, included, other = (self.source / path for path in ("build.rs", "schema/types.rs", "src/main.rs"))
        # rustc lists what a compile read, the script itself and what it
        # includes: the stub among them is what it lacked, and no other
        # file of the package is named. One that compiled is named too:
        # what was built from a stub is not the project's.
        self.assertEqual(stubs_read([(self.source, [script, included], True)]), ["!schema/types.rs"])
        self.assertEqual(stubs_read([(self.source, [script, included], False)]), ["!schema/types.rs"])
        self.assertEqual(stubs_read([(member, [member / "src/lib.rs"], False), (self.source, [script, included, included], True)]),
                         ["!crates/member/src/lib.rs", "!schema/types.rs"])
        # What is not a Rust file of the workspace was never a stub.
        self.assertEqual(stubs_read([(self.source, [script, self.source / "schema/notes.txt",
                                                    self.source.parent / "registry/lib.rs", included], True)]),
                         ["!schema/types.rs"])
        # A compile that failed without reading a stub, or that rustc listed
        # nothing for, takes its package's sources; one that passed lacked
        # nothing.
        self.assertEqual(stubs_read([(self.source, [script], True)]), ["!**/*.rs", "crates/member/**/*.rs"])
        self.assertEqual(stubs_read([(self.source, None, True)]), ["!**/*.rs", "crates/member/**/*.rs"])
        self.assertEqual(stubs_read([(self.source, [script], False), (member, None, False)]), [])
        self.assertEqual(stubs_read([(member, None, True), (self.source, None, True)]),
                         ["!**/*.rs", "crates/member/**/*.rs", "!crates/member/**/*.rs"])
        # A file comes after every package: no pattern that leaves a nested
        # package out takes it back.
        self.assertEqual(stubs_read([(self.source, [script, member / "src/lib.rs"], False), (self.source, None, True)]),
                         ["!**/*.rs", "crates/member/**/*.rs", "!crates/member/src/lib.rs"])
        # A package that lacks nothing failed for another reason, as did a
        # crate from outside the workspace: only all of the sources will do.
        self.show("crates/member/src/lib.rs")
        self.assertEqual(stubs_read([(member, [member / "src/lib.rs"], True)]), [])
        self.assertEqual(stubs_read([(self.source, None, True), (member, None, True)]), [])
        self.assertEqual(stubs_read([(self.source, [script, included], True), (self.source.parent / "registry", None, True)]), [])
        self.assertEqual(stubs_read([]), [])

    def test_a_library_a_script_is_compiled_from_is_given_its_package(self):
        member = self.source / "crates/member"
        self.assertEqual(required_sources([member]), ["!crates/member/**/*.rs"])
        self.assertEqual(required_sources([member, self.source]),
                         ["!**/*.rs", "crates/member/**/*.rs", "!crates/member/**/*.rs"])
        # A view that holds them lacks nothing; a package that is not the
        # workspace's has no pattern.
        self.show("crates/member/src/lib.rs")
        self.assertEqual(required_sources([member]), [])
        self.assertIsNone(required_sources([member, self.source.parent / "registry"]))

    def test_a_compile_lists_what_it_read_beside_its_output(self):
        out = self.source.parent / "target/build/root-1"
        out.mkdir(parents=True)
        records = self.source.parent / "rec"
        records.mkdir()
        (records / "start").touch()
        (records / "unit.sh.args").write_text("\0".join([
            "rustc", str(self.source), "rustc", "--crate-name", "build_script_build", "build.rs",
            "--out-dir", str(out), "-C", "debuginfo=2", "-C", "extra-filename=-1f"]) + "\0")
        (records / "unit.sh.env").write_text(f"CARGO_MANIFEST_DIR={self.source}\0")
        command = plan.Command.read(records / "unit.sh.args")
        self.assertIsNone(command.compiled_from)
        (out / "build_script_build-1f.d").write_text(
            f"{out}/build_script_build-1f.d: build.rs schema/types.rs\n\n"
            f"{out}/build_script_build-1f: build.rs schema/types.rs\n\nbuild.rs:\nschema/types.rs:\n")
        read = [self.source / "build.rs", self.source / "schema/types.rs"]
        self.assertEqual(command.compiled_from, read)
        # The units of a pass are those it compiled itself, since it began.
        self.assertEqual(list(plan.compiled(records, records / "start")), [])
        (records / "unit.sh.real").touch()
        self.assertEqual(list(plan.compiled(records, records / "start")), [(self.source, read, False)])
        (records / "unit.sh.failed").touch()
        self.assertEqual(stubs_read(plan.compiled(records, records / "start")), ["!schema/types.rs"])

    def test_a_path_outside_the_workspace_takes_all_of_the_sources(self):
        self.declare("cargo::rerun-if-changed=../elsewhere")
        self.assertEqual(needs_source(self.messages), (str(self.manifest), None))
        (self.source / "linked").symlink_to(self.source.parent)
        self.declare()
        self.assertEqual(needs_source(self.messages), (str(self.manifest), None))


class NarrowBuildScriptTracing(unittest.TestCase):
    """Adversarial soundness tests for narrow_needed() + trace_script.rs records."""

    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name).resolve()
        self.source = root / "src"
        self.view = root / "view"
        self.named = root / "named"
        self.trace = root / "script-reads"
        self.named.write_text("")
        for path in ("Cargo.toml", "build.rs", "src/main.rs", "secret.json",
                     "migrations/001.sql", "real.txt"):
            (self.source / path).parent.mkdir(parents=True, exist_ok=True)
            (self.source / path).write_text("x\n")
        for path in ("Cargo.toml", "build.rs"):
            (self.view / path).parent.mkdir(parents=True, exist_ok=True)
            (self.view / path).write_text("x\n")
        self.manifest = self.source / "Cargo.toml"
        self.out = root / "target/build/root-0/out"
        self.out.mkdir(parents=True)
        self.script_bin = self.out.parent / "build-script-build"
        self.script_bin.write_text("")
        (self.out.parent / "build-script-build.d").write_text(
            f"{self.script_bin}: build.rs\n\nbuild.rs:\n"
        )
        self.messages = [
            dict(reason="compiler-artifact", package_id="root", manifest_path=str(self.manifest),
                 filenames=[str(self.script_bin)],
                 target={"kind": ["custom-build"], "src_path": str(self.source / "build.rs")}),
            dict(reason="build-script-executed", package_id="root", out_dir=str(self.out)),
        ]
        for name, value in (("SOURCE", self.source), ("VIEW", self.view)):
            patcher = patch.object(plan_inputs, name, value)
            patcher.start()
            self.addCleanup(patcher.stop)

    def declare(self, *lines):
        (self.out.parent / "output").write_text("".join(f"{line}\n" for line in lines))

    def test_enoent_probe_watches_future_creation(self):
        self.declare("cargo::rerun-if-changed=build.rs")
        self.trace.write_text(f"PATH\t{self.source / 'optional.txt'}\n")
        needed = narrow_needed(self.messages, self.trace, self.named, failed=False)
        self.assertEqual(needed, ["!optional.txt/**", "!optional.txt"])
        # Once requested in named_file, a repeat pass asks for nothing more.
        self.named.write_text("\n".join(needed) + "\n")
        self.assertEqual(narrow_needed(self.messages, self.trace, self.named, failed=False), [])

    def test_lying_build_script_undeclared_read_is_captured(self):
        # Script claims rerun-if-changed=build.rs only, but actually opened secret.json.
        self.declare("cargo::rerun-if-changed=build.rs")
        self.trace.write_text(f"PATH\t{self.source / 'secret.json'}\n")
        self.assertEqual(
            narrow_needed(self.messages, self.trace, self.named, failed=False),
            ["!secret.json"],
        )

    def test_directory_scan_from_getdents_includes_entire_directory(self):
        self.declare("cargo::rerun-if-changed=build.rs")
        self.trace.write_text(f"DIR\t{self.source / 'migrations'}\n")
        self.assertEqual(
            narrow_needed(self.messages, self.trace, self.named, failed=False),
            ["!migrations/**"],
        )

    def test_symlink_inside_workspace_follows_target_and_outside_falls_back(self):
        self.declare("cargo::rerun-if-changed=build.rs")
        (self.source / "link.txt").symlink_to("real.txt")
        self.trace.write_text(f"PATH\t{self.source / 'link.txt'}\n")
        self.assertEqual(
            narrow_needed(self.messages, self.trace, self.named, failed=False),
            ["!link.txt", "!real.txt"],
        )
        (self.source / "escape.txt").symlink_to(self.source.parent / "named")
        self.trace.write_text(f"PATH\t{self.source / 'escape.txt'}\n")
        self.assertIsNone(narrow_needed(self.messages, self.trace, self.named, failed=False))

    def test_failed_script_recovers_narrowly_without_falling_back_to_full(self):
        # Script prints one directive, reads a missing file, then panics before completing.
        self.declare("cargo::rerun-if-changed=migrations")
        self.trace.write_text(
            f"SCRIPT\t{self.source}\t{self.out}\n"
            f"PATH\t{self.source / 'secret.json'}\n"
        )
        needed = narrow_needed([], self.trace, self.named, failed=True)
        self.assertEqual(needed, ["!migrations/**", "!secret.json"])

    def test_unsupported_ptrace_falls_back_to_full(self):
        self.declare("cargo::rerun-if-changed=build.rs")
        self.trace.write_text("UNSUPPORTED\n")
        self.assertIsNone(narrow_needed(self.messages, self.trace, self.named, failed=False))


if __name__ == "__main__":
    unittest.main()
