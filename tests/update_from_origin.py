"""Exercise scheduled updates against a local Git remote without installing."""

import fcntl
import os
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory


UPDATE = Path(__file__).resolve().parents[1] / "scripts/update-from-origin"


with TemporaryDirectory() as tmp:
    root = Path(tmp)
    origin = root / "origin"
    checkout = root / "working copy"
    calls = root / "calls"
    env = dict(HOME=tmp, PATH=tmp + os.pathsep + os.environ["PATH"], GIT_CONFIG_NOSYSTEM="1")

    def git(repo, *args):
        return subprocess.check_output(["git", "-C", repo, *args], env=env, text=True).strip()

    def update(expected="", fail=None):
        calls.write_text("")
        result = subprocess.run([UPDATE, checkout], env=dict(env, FAIL=fail or ""),
                                capture_output=True, text=True, timeout=15)
        assert (result.returncode != 0) == bool(fail), result
        assert calls.read_text() == expected, (result, calls.read_text())

    for name in ("just", "jato"):
        tool = root / name
        tool.write_text('''#!/bin/sh
echo "${0##*/} $*" >> "$HOME/calls"
test "$FAIL" != "${0##*/}"
''')
        tool.chmod(0o755)
    install = "just install\n"
    both = install + "jato install-agent-kit\n"

    git(root, "config", "--global", "user.name", "Test")
    git(root, "config", "--global", "user.email", "test@example.org")
    git(root, "init", "-q", "-b", "main", origin)
    git(origin, "commit", "-q", "--allow-empty", "-m", "initial")
    git(root, "clone", "-q", origin, checkout)
    update()
    before = git(checkout, "rev-parse", "HEAD")
    git(origin, "commit", "-q", "--allow-empty", "-m", "new")

    (checkout / "local").touch()
    update()
    (checkout / "local").unlink()
    git(checkout, "switch", "-q", "-c", "work", "--track", "origin/main")
    update()
    git(checkout, "switch", "-q", "main")
    with (checkout / ".git/jato-update-head.lock").open("w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        update()
    assert git(checkout, "rev-parse", "HEAD") == before

    # The first check in a stale checkout can already need a pull.
    stamp = checkout / ".git/jato-update-head"
    stamp.unlink()
    update(install, fail="just")
    assert git(checkout, "rev-parse", "HEAD") == git(origin, "rev-parse", "HEAD")
    update(both, fail="jato")
    update(both)
    update()

    # A manual pull between polls still requires installation.
    git(origin, "commit", "-q", "--allow-empty", "-m", "another")
    git(checkout, "pull", "-q", "--ff-only")
    update(both)
    update()

    git(checkout, "commit", "-q", "--allow-empty", "-m", "local")
    stamp.unlink()
    update()
    assert stamp.read_text().strip() == git(origin, "rev-parse", "HEAD")
    git(origin, "commit", "-q", "--allow-empty", "-m", "remote")
    before = git(checkout, "rev-parse", "HEAD")
    update(fail="pull")
    assert git(checkout, "rev-parse", "HEAD") == before
