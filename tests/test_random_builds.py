"""The command histories must apply the verdict rules of the command run."""

import tempfile
import unittest

from random_builds import Bench, actual_command


class WarningPolicy(unittest.TestCase):
    def test_wrapper_only_diagnostics_are_cargo_checks(self):
        with tempfile.TemporaryDirectory() as directory:
            bench = Bench(directory, "jato", {}, ["one"])
            bench.states[0]["scripted"]["warn"] = 1
            text = "warning: function `unused_scripted` is never used"
            step = {"command": "diag -p user", "deny": True, "how": "jato"}
            self.assertEqual(actual_command(step), "diag -p user")
            self.assertIsNone(bench.judge(0, step, 0, "", text))
            for how in ("wrapper", "cargo"):
                step["how"] = how
                self.assertEqual(actual_command(step), "check -p user")
                self.assertIsNone(bench.judge(0, step, 101, "", text))
                self.assertIsNotNone(bench.judge(0, step, 0, "", text))


if __name__ == "__main__":
    unittest.main()
