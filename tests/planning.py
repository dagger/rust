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


if __name__ == "__main__":
    unittest.main()
