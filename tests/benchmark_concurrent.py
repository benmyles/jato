"""A later build must be able to drain stderr while the first build is waiting."""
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
    print('{"counters":{"evicted":7}}')
elif sys.argv[1] == "why":
    assert Path(sys.argv[3]) == Path.cwd() / "target"
    print("[cargo] Cargo ran cargo_ms=10 exit=0")
    print("[cargo] after Cargo post_cargo_ms=5 join_recorders_ms=3")
    if Path.cwd().name == "checkout-1":
        print("[cargo] after Cargo post_cargo_ms=1")
""")
    fake.chmod(0o700)
    result = subprocess.check_output(
        [sys.executable, repo / "bench/concurrent.py", "--project", project,
         "--tools", "jato", "--jato", fake, "--offline", "--scratch", root,
         "--builds", "2", "--post-cargo", "--jato-max-size", "8MiB"],
        timeout=30,
    )
    sample, = json.loads(result)["samples"]["jato"]
    assert sample["evicted"] == 7
    first, second = sample["targets"]
    assert first["passes"] == [{"post_cargo_ms": 5, "join_recorders_ms": 3}]
    assert second["passes"] == first["passes"] + [{"post_cargo_ms": 1}]
    assert max(sample["each"]) == sample["seconds"]
