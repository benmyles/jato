"""Exercise concurrent builds with both distinct and identical compiler flags."""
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
    fake.write_text("""#!/usr/bin/env python3
import os
from pathlib import Path
import sys
import time

ready = Path("../ready")
if sys.argv[1] == "build":
    assert os.environ["JATO_MAX_SIZE"] == "8MiB"
    if Path("same-flags").exists():
        assert sys.argv[2:] == ["--locked", "-p", "demo"]
    else:
        assert "--config" in sys.argv
        assert sys.argv[-1].endswith('jato_bench_build_0_' + Path.cwd().name[-1] + '"]')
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
elif sys.argv[1] == "stats":
    print('{"counters":{"evicted":7,"hit":5,"miss":2,"coalesce_waits":3,"coalesce_wait_ms":124,"coalesced":2}}')
elif sys.argv[1] == "why":
    assert Path(sys.argv[3]) == Path.cwd() / "target"
    print("[cargo] Cargo ran cargo_ms=10 exit=0")
    print("[cargo] after Cargo post_cargo_ms=5 join_recorders_ms=3")
    if Path.cwd().name == "checkout-1":
        print("[cargo] after Cargo post_cargo_ms=1")
""")
    fake.chmod(0o700)
    command = [sys.executable, repo / "bench/concurrent.py", "--project", project,
               "--tools", "jato", "--jato", fake, "--offline", "--scratch", root,
               "--builds", "2", "--post-cargo", "--jato-max-size", "8MiB"]
    result = json.loads(subprocess.check_output(command, timeout=30))
    assert not result["same_flags"]
    sample, = result["samples"]["jato"]
    assert sample["evicted"] == 7
    first, second = sample["targets"]
    assert first["passes"] == [{"post_cargo_ms": 5, "join_recorders_ms": 3}]
    assert second["passes"] == first["passes"] + [{"post_cargo_ms": 1}]
    assert max(sample["each"]) == sample["seconds"]
    (project / "same-flags").touch()
    result = json.loads(subprocess.check_output([*command, "--same-flags", "--package", "demo"], timeout=30))
    assert result["same_flags"]
    sample, = result["samples"]["jato"]
    assert (sample["hit"], sample["miss"]) == (5, 2)
    assert (sample["coalesce_waits"], sample["coalesce_wait_ms"], sample["coalesced"]) == (3, 124, 2)
