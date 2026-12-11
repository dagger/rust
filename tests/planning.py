"""Check trace parsing for planner and unit steps."""

from pathlib import Path
import tempfile
import unittest

from trace_steps import trace_steps


class CacheTrace(unittest.TestCase):
    def test_a_plan_printed_as_a_compiler_argument_has_not_run(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "trace"
            path.write_text('''1 : withExec /w/planner plan build partial build --workspace
1 : Container.withExec CACHED [0.0s]
2 : compiler(
2 :   built: withExec /w/planner plan build partial build --workspace
2 : compiler DONE [0.0s]
3 : withExec /w/unit compile /rec/library.json
3 : Container.withExec DONE [0.1s]
''')
            result = trace_steps(path)
        self.assertFalse(result["layers"])
        self.assertEqual(result["compiled"], {"library"})

    def test_workspace_build_script_and_compile_classification(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "trace"
            path.write_text('''1 : withExec /w/unit compile /rec/build_script_build-0123456789abcdef.json /t/debug/build/d/0123456789abcdef/out 1 1 /src/d -
1 : Container.withExec DONE [0.2s]
2 : withExec /w/planner script-run /rec/d-fedcba9876543210.json /t/debug/build/d/fedcba9876543210/out /src/d /view/named traced
2 : Container.withExec DONE [0.1s]
3 : withExec /w/unit compile /rec/d-1111222233334444.json /t/debug/deps/d/1111222233334444/out 1 0 /src/d -
3 : Container.withExec DONE [0.2s]
''')
            result = trace_steps(path)
        self.assertEqual(result["layers"], {"plan"})
        self.assertEqual(result["compiled"], {"d"})
        self.assertEqual(result["plan_compiled"], {"workspace:d:script"})
        self.assertEqual(result["plan_ran"], {"workspace:d"})

    def test_cached_replay_noop_satisfies_require_steps(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "trace"
            path.write_text('''1 : Replay.waves(command: ["/w/planner", "plan", "build", "wave"])
1 : Replay.waves CACHED [0.0s]
2 : Replay.schedule(request: "{}")
2 : Replay.schedule CACHED [0.0s]
''')
            result = trace_steps(path)
        self.assertFalse(result["layers"])
        self.assertFalse(result["compiled"])


if __name__ == "__main__":
    unittest.main()
