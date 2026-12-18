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
if sys.argv[1] in ("build", "check"):
    assert (sys.argv[1] == "check") == Path("checking").exists()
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
    import json
    counters = dict(evicted=7, hit=5, miss=2, coalesce_waits=3, coalesce_wait_ms=124, coalesced=2)
    stats = dict(counters=counters)
    if Path("checking").exists():
        stats["index_writers"] = {"publish": {"writes": 2, "wait_us": 651}, "retire": {"writes": 0}}
    print(json.dumps(stats))
elif sys.argv[1] == "why":
    assert Path(sys.argv[3]) == Path.cwd() / "target"
    print("[cargo] Cargo ran cargo_ms=10 exit=0")
    print("[cargo] whole-build recording record_ms=5 inputs_ms=2 stage_ms=1 publish_ms=2")
    print("[script:app] whole-build recording record_ms=800")
    print("[cargo] unit recording record_ms=200")
    print("[cargo] not stored: ignored_ms=40")
    print("[cargo] after Cargo post_cargo_ms=9 join_recorders_ms=3 flush_plans_ms=1 join_sync_ms=4")
    if Path.cwd().name == "checkout-1":
        print("[cargo] whole-build recording record_ms=0 inputs_ms=0")
        print("[cargo] after Cargo post_cargo_ms=1")
        print("[cargo] index leases=6 max_wait_us=904 waiter=publish max_held_us=540 holder=retire sync_us=434")
        print("[cargo] miss: /another/dir/wrong_us=700")
""")
    fake.chmod(0o700)
    command = [sys.executable, repo / "bench/concurrent.py", "--project", project,
               "--tools", "jato", "--jato", fake, "--offline", "--scratch", root,
               "--builds", "2", "--post-cargo", "--jato-max-size", "8MiB"]
    result = json.loads(subprocess.check_output(command, timeout=30))
    assert result["command"] == "build"
    assert not result["same_flags"]
    sample, = result["samples"]["jato"]
    assert sample["evicted"] == 7
    assert sample["index_writers"] == {}
    first, second = sample["targets"]
    assert first["passes"] == [{"post_cargo_ms": 9, "join_recorders_ms": 3,
                                  "flush_plans_ms": 1, "join_sync_ms": 4}]
    assert second["passes"] == first["passes"] + [{"post_cargo_ms": 1}]
    assert first["recordings"] == [{"record_ms": 5, "inputs_ms": 2, "stage_ms": 1, "publish_ms": 2}]
    assert second["recordings"] == first["recordings"] + [{"record_ms": 0, "inputs_ms": 0}]
    assert first["index_leases"] == []
    assert second["index_leases"] == [{"max_wait_us": 904, "max_held_us": 540, "sync_us": 434}]
    assert max(sample["each"]) == sample["seconds"]
    (project / "same-flags").touch()
    result = json.loads(subprocess.check_output([*command, "--same-flags", "--package", "demo"], timeout=30))
    assert result["same_flags"]
    sample, = result["samples"]["jato"]
    assert (sample["hit"], sample["miss"]) == (5, 2)
    assert (sample["coalesce_waits"], sample["coalesce_wait_ms"], sample["coalesced"]) == (3, 124, 2)

    (project / "checking").touch()
    check = [*command, "--command", "check", "--same-flags", "--package", "demo"]
    result = json.loads(subprocess.check_output(check, timeout=30))
    assert result["command"] == "check"
    sample, = result["samples"]["jato"]
    assert sample["targets"][-1]["passes"][-1] == {"post_cargo_ms": 1}
    assert sample["index_writers"] == {"publish": {"writes": 2, "wait_us": 651}}
    rejected = subprocess.run([*check, "--verify", "demo"], capture_output=True, timeout=30)
    assert rejected.returncode == 2 and b"--verify requires --command build" in rejected.stderr
