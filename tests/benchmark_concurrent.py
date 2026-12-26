"""Check simultaneous launches, argument forwarding and verification of each build."""

import json
from pathlib import Path
import subprocess
import sys
import tempfile


repo = Path(__file__).resolve().parents[1]
with tempfile.TemporaryDirectory() as work:
    root = Path(work)
    project = root / "project"
    project.mkdir()
    fake = root / "jato"
    fake.write_text(r"""#!/usr/bin/env python3
import json
import os
from pathlib import Path
import sys
import time

if sys.argv[1:] == ["--version"]:
    print("jato fixture")
    sys.exit(0)

mode, action, *args = sys.argv[1:]
assert mode in ("dev", "cargo")
assert action == ("check" if Path("checking").exists() else "build")
assert os.environ["JATO_MAX_SIZE"] == "8MiB"
assert ("CARGO_TARGET_DIR" in os.environ) == (mode == "cargo")
assert (os.environ.get("JATO_JOBS") == "0") == Path("unlimited").exists()
verify = Path("verify").exists()
if verify and mode == "dev":
    args.remove("--message-format=json")
if Path("same-flags").exists():
    assert args == ["--locked", "-p", "demo"]
else:
    assert "--config" in args
    assert args[-1].endswith('jato_bench_build_0_' + Path.cwd().name[-1] + '"]')

# A reader that waits for the first child before draining the second hangs.
ready = Path("../ready")
if Path.cwd().name == "checkout-0":
    for _ in range(500):
        if ready.exists():
            break
        time.sleep(.01)
    else:
        sys.exit("blocked by sibling stderr")
else:
    sys.stderr.buffer.write(b"x" * (2**21))
    sys.stderr.buffer.flush()
    ready.touch()
    if Path("fail").exists():
        sys.exit("deliberate build failure")

if verify:
    if mode == "dev":
        binary = Path.cwd().parent / "private" / Path.cwd().name / "demo"
        print(json.dumps({"reason": "compiler-artifact", "executable": str(binary)}))
    else:
        binary = Path(os.environ["CARGO_TARGET_DIR"]) / "debug/demo"
    binary.parent.mkdir(parents=True)
    value = Path.cwd().name if Path("different").exists() else "answer"
    binary.write_text('#!/bin/sh\ntest "$1" = probe || exit 1\necho ' + value + '\n')
    binary.chmod(0o700)
""")
    fake.chmod(0o700)
    command = [sys.executable, repo / "bench/concurrent.py", "--project", project,
               "--jato", fake, "--offline", "--scratch", root, "--builds", "2",
               "--jato-max-size", "8MiB", "--tools", "jato", "jato-dev"]

    def measure(args, tools=("jato", "jato-dev")):
        result = json.loads(subprocess.check_output(args, timeout=30))
        assert set(result["samples"]) == set(tools)
        for samples in result["samples"].values():
            sample, = samples
            assert sample["jato_max_size"] == "8MiB"
            assert len(sample["each"]) == 2 and max(sample["each"]) == sample["seconds"]
        return result

    result = measure(command)
    assert result["command"] == "build" and not result["same_flags"]
    (project / "same-flags").touch()
    same = [*command, "--same-flags", "--package", "demo"]
    (project / "verify").touch()
    verify = [*same, "--verify", "demo probe"]
    assert measure(verify)["same_flags"]
    (project / "different").touch()
    rejected = subprocess.run(verify, capture_output=True, timeout=30)
    assert rejected.returncode and b"different output" in rejected.stderr
    (project / "verify").unlink()
    (project / "checking").touch()
    check = [*same, "--command", "check"]
    assert measure(check)["command"] == "check"
    rejected = subprocess.run([*check, "--verify", "demo"], capture_output=True, timeout=30)
    assert rejected.returncode == 2 and b"--verify requires --command build" in rejected.stderr

    (project / "unlimited").touch()
    unlimited = [*check, "--tools", "jato-unlimited"]
    measure(unlimited, ("jato-unlimited",))
    (project / "fail").touch()
    failed = subprocess.run(unlimited, capture_output=True, timeout=30)
    assert failed.returncode and b"deliberate build failure" in failed.stderr
