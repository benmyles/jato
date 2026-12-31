"""Exercise the agent kit from a copied executable outside the checkout."""

import argparse
import os
from pathlib import Path
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest


REPO = Path(__file__).resolve().parents[1]
SOURCE = REPO / "skills/jato/SKILL.md"
TARGET = Path(os.environ.get("CARGO_TARGET_DIR") or REPO / "target")
JATO = Path(os.environ.get("CARGO_BIN_EXE_jato") or TARGET / "debug/jato")
OLD = b"---\nname: jato\ndescription: An earlier version\n---\n\n# Jato\n"


def write(path, content):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(content)


class GlobalSkillInstall(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        scratch = TemporaryDirectory()
        cls.addClassCleanup(scratch.cleanup)
        cls.binary = Path(scratch.name) / "jato"
        shutil.copy2(JATO, cls.binary)

    def setUp(self):
        scratch = TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.base = Path(scratch.name)
        self.project = self.base / "empty project"
        self.project.mkdir()
        empty = self.base / "empty bin"
        empty.mkdir()
        self.home = self.base / "user home"
        self.env = {"HOME": str(self.home), "PATH": str(empty), "TMPDIR": str(self.base)}
        self.agents = self.home / ".agents/skills/jato/SKILL.md"
        self.claude = self.home / ".claude/skills/jato/SKILL.md"
        self.agy = self.home / ".gemini/antigravity-cli/skills/jato/SKILL.md"
        self.current = (self.agents, self.claude, self.agy)
        self.legacy = (self.home / ".codex/skills/jato/SKILL.md",
                       self.home / ".pi/agent/skills/jato/SKILL.md")

    def tearDown(self):
        self.assertEqual(list(self.project.iterdir()), [])

    def invoke(self, *args, reject=False, **settings):
        out = subprocess.run([self.binary, *args], cwd=self.project,
                             env={**self.env, **settings}, capture_output=True, text=True, timeout=15)
        if reject:
            self.assertGreater(out.returncode, 0, out)
        else:
            self.assertEqual(out.returncode, 0, out)
        return out

    def install(self, *args, **kwargs):
        return self.invoke("install-agent-kit", *args, **kwargs)

    def test_help_describes_the_kit_without_installing_it(self):
        self.assertIn("jato install-agent-kit", self.invoke("--help").stdout)
        help_text = self.install("--help").stdout
        self.assertIn("jato install-agent-kit", help_text)
        self.assertIn("--uninstall", help_text)
        self.assertFalse(self.home.exists())

    def test_embedded_skill_and_repeat_install(self):
        self.install()
        for path in self.current:
            self.assertEqual(path.read_bytes(), SOURCE.read_bytes())
            self.assertFalse(path.samefile(SOURCE))
            self.assertFalse(path.is_symlink())
        for path in self.legacy:
            self.assertFalse(path.parent.exists())
        before = [path.stat() for path in self.current]
        self.install(CLAUDE_CONFIG_DIR="")
        for path, previous in zip(self.current, before):
            self.assertEqual(path.stat().st_ino, previous.st_ino)
            self.assertEqual(path.stat().st_mtime_ns, previous.st_mtime_ns)

    def test_replace_stale_files_and_uninstall_only_the_skill(self):
        for path in self.current:
            write(path, b"stale local instructions")
        notes = self.agy.with_name("notes.md")
        adjacent = self.agents.parent.parent / "other/SKILL.md"
        write(notes, b"personal notes")
        write(adjacent, b"another skill")
        self.install()
        for path in self.current:
            self.assertEqual(path.read_bytes(), SOURCE.read_bytes())
        for _ in range(2):
            self.install("--uninstall")
            self.assertFalse(self.agents.parent.exists())
            self.assertFalse(self.claude.parent.exists())
            self.assertEqual(list(self.agy.parent.iterdir()), [notes])
            self.assertEqual(notes.read_bytes(), b"personal notes")
            self.assertEqual(adjacent.read_bytes(), b"another skill")

    def test_custom_claude_root_and_absent_uninstall(self):
        profile = self.base / "separate Claude profile"
        self.env["CLAUDE_CONFIG_DIR"] = str(profile)
        self.install("--uninstall")
        self.assertFalse(self.home.exists())
        self.assertFalse(profile.exists())
        self.install()
        custom = profile / "skills/jato/SKILL.md"
        self.assertEqual(custom.read_bytes(), SOURCE.read_bytes())
        self.assertFalse(self.claude.exists())
        self.install("--uninstall")
        self.assertFalse(custom.parent.exists())

    def test_install_and_uninstall_retire_only_recognized_old_skills(self):
        codex, pi = self.legacy
        notes = pi.with_name("notes.md")
        write(notes, b"keep")
        for args in [(), ("--uninstall",)]:
            for path in self.legacy:
                write(path, OLD)
            self.install(*args)
            self.assertFalse(codex.parent.exists())
            self.assertEqual(list(pi.parent.iterdir()), [notes])
            self.assertEqual(notes.read_bytes(), b"keep")
        other = b"---\nname: jato-extra\n---\nname: jato\n"
        for path in self.legacy:
            write(path, other)
        self.install()
        self.install("--uninstall")
        for path in self.legacy:
            self.assertEqual(path.read_bytes(), other)

    def test_first_install_with_a_link_to_a_missing_shared_root(self):
        alias = self.claude.parent.parent
        alias.parent.mkdir(parents=True)
        alias.symlink_to("../.agents/skills", target_is_directory=True)
        self.install()
        self.assertTrue(self.claude.samefile(self.agents))
        self.assertEqual(self.agents.read_bytes(), SOURCE.read_bytes())
        self.assertEqual(self.agy.read_bytes(), SOURCE.read_bytes())
        inode = self.agents.stat().st_ino
        self.install()
        self.assertEqual(self.claude.stat().st_ino, inode)
        self.install("--uninstall")
        self.assertFalse(self.agents.parent.exists())
        self.assertTrue(alias.is_symlink())

    def test_aliases_of_the_active_skills_root_are_not_retired(self):
        write(self.agents, OLD)
        root = self.agents.parent.parent
        for path in (self.claude, *self.legacy):
            alias = path.parent.parent
            alias.parent.mkdir(parents=True)
            alias.symlink_to(root, target_is_directory=True)
        self.install()
        self.assertEqual(self.agents.read_bytes(), SOURCE.read_bytes())
        self.assertEqual(self.agy.read_bytes(), SOURCE.read_bytes())
        inode = self.agents.stat().st_ino
        self.install()
        self.assertEqual(self.agents.stat().st_ino, inode)
        self.install("--uninstall")
        self.assertFalse(self.agents.parent.exists())
        for path in (self.claude, *self.legacy):
            self.assertTrue(path.parent.parent.is_symlink())

    def test_refuse_linked_skill_files_and_directories_before_any_changes(self):
        original = self.base / "elsewhere/SKILL.md"
        write(original, b"another skill")
        write(self.agents, OLD)
        write(self.legacy[0], OLD)
        self.agy.parent.mkdir(parents=True)
        self.agy.symlink_to(original)
        for link in (self.agy, self.agy.parent):
            if link == self.agy.parent:
                self.agy.unlink()
                link.rmdir()
                link.symlink_to(original.parent, target_is_directory=True)
            for args in [(), ("--uninstall",)]:
                self.install(*args, reject=True)
                self.assertTrue(link.is_symlink())
                self.assertEqual(original.read_bytes(), b"another skill")
                self.assertEqual(self.agents.read_bytes(), OLD)
                self.assertEqual(self.legacy[0].read_bytes(), OLD)
                self.assertFalse((self.home / ".claude").exists())

    def test_invalid_flags_and_relative_roots_have_no_effects(self):
        write(self.agents, OLD)
        write(self.legacy[0], OLD)
        before = set(self.home.rglob("*"))
        for args in [("--force",), ("--unknown",), ("--uninstall", "extra")]:
            self.install(*args, reject=True)
        for key in ("HOME", "CLAUDE_CONFIG_DIR"):
            for args in [(), ("--uninstall",)]:
                self.install(*args, reject=True, **{key: "relative"})
        self.assertEqual(set(self.home.rglob("*")), before)
        self.assertEqual(self.agents.read_bytes(), OLD)
        self.assertEqual(self.legacy[0].read_bytes(), OLD)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--jato", type=Path, default=JATO, help="built Jato executable")
    options, remaining = parser.parse_known_args()
    JATO = options.jato
    unittest.main(argv=[sys.argv[0], *remaining])
