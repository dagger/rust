"""Unit tests for the shared test harness and trace parser."""

from pathlib import Path
import tempfile
import unittest

from harness import DEFAULT_IMAGE, clean_env, copy_module, strip_ansi, write_dagger_toml
from trace_steps import trace_steps


class HarnessTests(unittest.TestCase):
    def test_clean_env_strips_outer_dagger_otel_and_ssh(self):
        base = {
            "PATH": "/usr/bin",
            "CARGO_HOME": "/cargo",
            "SSH_AUTH_SOCK": "/tmp/ssh.sock",
            "TRACEPARENT": "00-abc-def-01",
            "TRACESTATE": "vendor=1",
            "BAGGAGE": "k=v",
            "DAGGER_SESSION_PORT": "1234",
            "DAGGER_SESSION_TOKEN": "tok",
            "DAGGER_CLOUD_TOKEN": "cloud",
            "DAGGER_ENGINE": "tcp://outer:1",
            "OTEL_EXPORTER_OTLP_ENDPOINT": "http://otel",
            "OTEL_RESOURCE_ATTRIBUTES": "a=b",
            "_EXPERIMENTAL_DAGGER_RUNNER_HOST": "tcp://exp:1",
        }
        env = clean_env("tcp://engine:1234", Path("/tmp/out"), base=base, extra={"NO_COLOR": "1"})
        self.assertEqual(env["PATH"], "/usr/bin")
        self.assertEqual(env["CARGO_HOME"], "/cargo")
        self.assertEqual(env["DAGGER_ENGINE"], "tcp://engine:1234")
        self.assertEqual(env["DAGGER_NO_NAG"], "1")
        self.assertEqual(env["XDG_CONFIG_HOME"], "/tmp/out/config")
        self.assertEqual(env["NO_COLOR"], "1")
        for stripped in (
            "SSH_AUTH_SOCK", "TRACEPARENT", "TRACESTATE", "BAGGAGE",
            "DAGGER_SESSION_PORT", "DAGGER_SESSION_TOKEN", "DAGGER_CLOUD_TOKEN",
            "OTEL_EXPORTER_OTLP_ENDPOINT", "OTEL_RESOURCE_ATTRIBUTES",
            "_EXPERIMENTAL_DAGGER_RUNNER_HOST",
        ):
            self.assertNotIn(stripped, env)

    def test_copy_module_and_inject_main(self):
        with tempfile.TemporaryDirectory() as temp:
            src, dst = Path(temp) / "src", Path(temp) / "dst"
            (src / "compiler/planner").mkdir(parents=True)
            (src / "tests").mkdir()
            (src / "dagger-module.toml").write_text('name = "rust"\n')
            (src / "main.dang").write_text("type Rust {\n  pub ok(): Boolean! { true }\n}\n")
            (src / "compiler.dang").write_text("# compiler\n")
            (src / "compiler/planner/main.rs").write_text("fn main() {}\n")
            (src / "tests/ignored.py").write_text("# not copied\n")
            (src / "README.md").write_text("# not copied\n")
            copy_module(src, dst, inject_main="\n  pub extra(): Int! { 1 }\n")
            self.assertTrue((dst / "dagger-module.toml").is_file())
            self.assertTrue((dst / "compiler.dang").is_file())
            self.assertTrue((dst / "compiler/planner/main.rs").is_file())
            self.assertFalse((dst / "tests").exists())
            self.assertFalse((dst / "README.md").exists())
            self.assertIn("pub extra(): Int! { 1 }", (dst / "main.dang").read_text())

    def test_write_dagger_toml_variants(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            write_dagger_toml(root, "locked = true", source="/mod")
            text = (root / "dagger.toml").read_text()
            self.assertIn(f'image = "{DEFAULT_IMAGE}"', text)
            self.assertIn("locked = true", text)
            write_dagger_toml(root, source="/mod", image=None)
            self.assertEqual((root / "dagger.toml").read_text(), '[modules.rust]\nsource = "/mod"\n')


class CacheTrace(unittest.TestCase):
    def _trace(self, content, **kwargs):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "trace"
            path.write_text(content)
            return trace_steps(path, **kwargs)

    def test_a_plan_printed_as_a_compiler_argument_has_not_run(self):
        result = self._trace('''1 : withExec /w/planner plan build partial build --workspace
1 : Container.withExec CACHED [0.0s]
2 : compiler(
2 :   built: withExec /w/planner plan build partial build --workspace
2 : compiler DONE [0.0s]
3 : withExec /w/unit compile /rec/library.json
3 : Container.withExec DONE [0.1s]
''')
        self.assertFalse(result["layers"])
        self.assertEqual(result["compiled"], {"library"})

    def test_workspace_build_script_and_compile_classification(self):
        result = self._trace('''1 : withExec /w/unit compile /rec/build_script_build-0123456789abcdef.json /t/debug/build/d/0123456789abcdef/out 1 1 /src/d -
1 : Container.withExec DONE [0.2s]
2 : withExec /w/planner script-run /rec/d-fedcba9876543210.json /t/debug/build/d/fedcba9876543210/out /src/d /view/named traced
2 : Container.withExec DONE [0.1s]
3 : withExec /w/unit compile /rec/d-1111222233334444.json /t/debug/deps/d/1111222233334444/out 1 0 /src/d -
3 : Container.withExec DONE [0.2s]
''')
        self.assertEqual(result["layers"], {"plan"})
        self.assertEqual(result["compiled"], {"d"})
        self.assertEqual(result["plan_compiled"], {"workspace:d:script"})
        self.assertEqual(result["plan_ran"], {"workspace:d"})

    def test_cached_replay_noop_satisfies_require_steps(self):
        result = self._trace('''1 : Replay.resolveBuildScripts(command: ["/w/planner", "plan", "build", "wave"])
1 : Replay.resolveBuildScripts CACHED [0.0s]
2 : Replay.compileWorkspace(request: "{}")
2 : Replay.compileWorkspace CACHED [0.0s]
''')
        self.assertFalse(result["layers"])
        self.assertFalse(result["compiled"])

    def test_test_runs_fmt_ansi_and_empty_trace(self):
        result = self._trace('''\x1b[32m1 : withExec /w/unit run app /rec/app_it-0123456789abcdef.json\x1b[0m
1 : Container.withExec DONE [0.1s]
2 : withExec /w/unit run c /rec/c-doctest-0123456789abcdef.json
2 : Container.withExec CACHED [0.0s]
3 : withExec cargo fmt --check
3 : Container.withExec DONE [0.0s]
''')
        self.assertEqual(strip_ansi("\x1b[31mhi\x1b[0m"), "hi")
        self.assertEqual(result["layers"], {"fmt"})
        self.assertEqual(result["tested"], {"app"})
        self.assertEqual(result["targets"], {("app", "app_it")})
        self.assertEqual(result["planned_tests"], {("app", "app_it"), ("c", "c-doctest")})
        with self.assertRaises(AssertionError):
            self._trace("1 : unrelated DONE [0.0s]\n", require_steps=True)
        self.assertFalse(self._trace("1 : unrelated DONE [0.0s]\n", require_steps=False)["counts"])

    def test_scan_member_stub_metadata_and_tracked_ignored_classification(self):
        result = self._trace('''1 : withExec /w/planner stub
1 : Container.withExec CACHED [0.0s]
2 : withExec cargo metadata --no-deps --format-version=1
2 : Container.withExec CACHED [0.0s]
3 : withExec /w/planner scan-member /pkg a --root src/lib.rs -- a b c
3 : Container.withExec CACHED [0.0s]
4 : withExec /w/planner scan-member /pkg c --root src/lib.rs -- a b c
4 : Container.withExec DONE [0.0s]
5 : withExec sh -c mkdir -p .git/objects .git/refs && git -c core.quotePath=false ls-files --cached --ignored --exclude-standard
5 : Container.withExec DONE [0.0s]
''')
        self.assertEqual(result["scanned_members"], {"c"})
        self.assertEqual(result["counts"]["scan-member"], 1)
        self.assertEqual(result["counts"]["stub"], 0)
        self.assertEqual(result["counts"]["metadata"], 0)
        self.assertEqual(result["counts"]["tracked-ignored"], 1)
        self.assertFalse(result["layers"])


if __name__ == "__main__":
    unittest.main()
