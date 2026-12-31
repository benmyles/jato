"""The generated sources determine the verdict for every invocation."""

import json
from pathlib import Path
import tempfile
import unittest

from random_builds import Bench, generate, invocation, says


class Histories(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.bench = Bench(directory.name, "jato", {}, ["one"])

    def test_cli_keeps_the_action_and_cargo_arguments(self):
        for how, prefix in [
            ("dev", ["jato", "dev"]),
            ("cargo", ["jato", "cargo"]),
            ("plain", ["cargo"]),
        ]:
            for command in ["check -p user", "test -p user -- --nocapture", "run -p app -- foo"]:
                step = {"command": command, "how": how}
                self.assertEqual(invocation("jato", step), prefix + command.split())
        step = {"command": "build -p app", "how": "dev", "implicit": True}
        self.assertEqual(invocation("jato", step), ["jato", "dev", "-p", "app", "--message-format=json"])

    def test_deny_requires_the_warning_and_cargos_failure_status(self):
        self.bench.states[0]["scripted"]["warn"] = 1
        warning = "warning: function `unused_scripted` is never used"
        for how in ("dev", "cargo", "plain"):
            step = {"command": "check -p user", "deny": True, "how": how}
            self.assertIsNone(self.bench.judge(0, step, 101, "", warning))
            self.assertIsNotNone(self.bench.judge(0, step, 0, "", warning))
            self.assertIsNotNone(self.bench.judge(0, step, 101, "", ""))
            step["deny"] = False
            self.assertIsNone(self.bench.judge(0, step, 0, "", warning))
            self.assertIsNotNone(self.bench.judge(0, step, 0, "", ""))

    def test_denied_lint_must_actually_be_shown(self):
        self.bench.states[0]["plain"]["lint"] = 1
        step = {"command": "clippy --workspace", "deny": True, "how": "dev"}
        warning = "warning: unneeded `return` statement\n  --> plain/src/lib.rs:2:1"
        self.assertIsNone(self.bench.judge(0, step, 101, "", warning))
        self.assertIsNotNone(self.bench.judge(0, step, 101, "", "error: unrelated"))

    def test_denied_warning_can_finish_before_a_broken_crate(self):
        self.bench.states[0]["inner"]["bad"] = 1
        self.bench.states[0]["plain"]["warn"] = 1
        warning = "warning: function `unused_plain` is never used"
        denial = "error: warnings are denied by `build.warnings` configuration"
        step = {"command": "check --workspace", "deny": True, "how": "plain"}
        self.assertIsNone(self.bench.judge(0, step, 101, "", "error: bad_inner"))
        self.assertIsNone(self.bench.judge(0, step, 101, "", warning + "\n" + denial))
        for code, text in [(0, warning + denial), (101, warning), (101, denial),
                           (101, "error: unrelated"), (101, "warning: `unused_user`\n" + denial)]:
            self.assertIsNotNone(self.bench.judge(0, step, code, "", text))

    def test_denied_clippy_lint_can_finish_before_a_broken_crate(self):
        self.bench.states[0]["inner"]["bad"] = 1
        self.bench.states[0]["plain"]["lint"] = 1
        step = {"command": "clippy --workspace", "deny": True, "how": "dev"}
        lint = "warning: unneeded `return` statement\n  --> plain/src/lib.rs:2:1"
        denial = "error: warnings are denied by `build.warnings` configuration"
        self.assertIsNone(self.bench.judge(0, step, 101, "", "error: bad_inner"))
        self.assertIsNone(self.bench.judge(0, step, 101, "", lint + "\n" + denial))
        for text in (lint, denial, "error: unrelated", lint.replace("plain/", "user/") + "\n" + denial):
            self.assertIsNotNone(self.bench.judge(0, step, 101, "", text))

    def test_json_build_checks_both_the_warning_and_cargos_format_specific_verdict(self):
        step = {"command": "build -p app", "how": "dev", "implicit": True, "deny": True}
        self.bench.states[0]["plain"]["warn"] = 1
        app = Path(self.bench.where, "app")
        app.write_text(f"#!/bin/sh\necho 'app=0 {says(self.bench.states[0], False)}'\n")
        app.chmod(0o755)
        artifact = json.dumps({"reason": "compiler-artifact", "target": {"name": "app"}, "executable": str(app)})
        warning = json.dumps({"reason": "compiler-message", "message": {"rendered": "warning: unused `unused_plain`"}})
        self.bench.deny_formats = {"text"}
        self.assertEqual(self.bench.environment(0, step)["CARGO_BUILD_WARNINGS"], "deny")
        self.assertIsNone(self.bench.judge(0, step, 0, warning + "\n" + artifact, ""))
        self.assertIsNotNone(self.bench.judge(0, step, 0, artifact, ""))
        self.assertIsNotNone(self.bench.judge(0, step, 101, warning, ""))
        self.bench.deny_formats.add("json")
        self.assertIsNone(self.bench.judge(0, step, 101, warning, ""))
        self.assertIsNotNone(self.bench.judge(0, step, 0, warning + "\n" + artifact, ""))

    def test_failures_and_backdated_repairs_are_always_judged(self):
        steps = generate(39, 6, 1, 0, False)
        self.assertEqual(steps, generate(39, 6, 1, 0, False))
        _, broken, dev, cargo, fixed, repaired = steps
        self.bench.take(broken)
        error = f"error: bad_{broken['crate']}"
        for step in (dev, cargo):
            self.assertIsNone(self.bench.judge(0, step, 101, "", error))
            self.assertIsNotNone(self.bench.judge(0, step, 0, "", ""))
            self.assertIsNotNone(self.bench.judge(0, step, 101, "", "error: unrelated"))
            self.assertIsNotNone(self.bench.judge(0, step, 1, "", error))
        self.bench.take(fixed)
        for how in ("dev", "cargo", "plain"):
            step = dict(repaired, how=how)
            self.assertIsNone(self.bench.judge(0, step, 0, "", ""))
            self.assertIsNotNone(self.bench.judge(0, step, 101, "", error))

    def test_dev_checks_the_executable_reported_by_the_build(self):
        step = {"command": "build -p app", "how": "dev"}
        app = Path(self.bench.where, "private", "app")
        app.parent.mkdir()
        message = json.dumps({"reason": "compiler-artifact", "target": {"name": "app"}, "executable": str(app)})
        self.assertIsNotNone(self.bench.judge(0, step, 0, message, ""))
        app.write_text(f"#!/bin/sh\necho 'app=0 {says(self.bench.states[0], False)}'\n")
        app.chmod(0o755)
        self.assertIsNone(self.bench.judge(0, step, 0, message, ""))
        self.bench.states[0]["app"]["v"] += 1
        self.assertIsNotNone(self.bench.judge(0, step, 0, message, ""))


if __name__ == "__main__":
    unittest.main()
