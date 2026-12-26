"""Exercise publication and target locking with independent Cargo processes."""
import concurrent.futures
import contextlib
import fcntl
import hashlib
import os
from pathlib import Path
import shutil
import struct
import subprocess
import sys
import time

mode, raw_dir, jato, cargo = sys.argv[1:]
base = Path(raw_dir)
env = dict(os.environ, CARGO_HOME=str(base / "cargo-home"), JATO_CACHE_DIR=str(base / "cache"),
           CARGO_NET_OFFLINE="true", JATO_BUSY="0", JATO_EDIT_WINDOW="0", JATO_WHOLE_BUILDS="1",
           JATO_SAVED_STATE="0", CARGO=cargo)
for key in ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER",
            "JATO_SESSION", "JATO_LOG", "JATO_WHY_RUN", "JATO_STAND_INS", "JATO_SUBVOLUME"):
    env.pop(key, None)
if mode == "targets":
    # Its files are moved out of the target directory. No rename leaves a
    # Btrfs subvolume.
    env["JATO_SUBVOLUME"] = "0"


def crate(root, name, code, extra=""):
    (root / "src").mkdir(parents=True)
    (root / "Cargo.toml").write_text(f"[package]\nname='{name}'\nversion='0.1.0'\nedition='2021'\n{extra}")
    (root / "src/lib.rs").write_text(code)


def wait_until(predicate, why):
    deadline = time.monotonic() + 60
    while not predicate():
        if time.monotonic() >= deadline:
            raise AssertionError(why)
        time.sleep(.025)


def check(root, label):
    log = base / (root.name + "-" + label + ".log")
    cmd_env = dict(env, JATO_LOG=str(log), CARGO_TARGET_DIR=str(root / "target"))
    cmd = [jato, "cargo", "check", "--lib"]
    if mode == "writers" and root.name in ("project1", "project3") and env.get("JATO_TEST_PID_NAMESPACES") == "1":
        # Two clients see themselves as PID 1, alongside ordinary users of
        # the same cache. Requires unprivileged user and mount namespaces.
        cmd = ["unshare", "--user", "--map-current-user", "--pid", "--fork", "--mount-proc", *cmd]
    proc = subprocess.run(cmd, cwd=root, env=cmd_env, capture_output=True, timeout=120)
    assert proc.returncode == 0, proc.stderr
    return log.read_text()


def writers():
    roots = [base / f"project{i}" for i in range(4)]
    for root in roots:
        crate(root, root.name, "pub const N: u32 = 1;")
    with concurrent.futures.ThreadPoolExecutor(len(roots)) as pool:
        list(pool.map(lambda p: check(p, "first"), roots))
        for root in roots:
            (root / "src/lib.rs").write_text("pub const N: u32 = 2;")
        lock_fd = os.open(base / "cache/locks/index-writer.lock", os.O_RDWR | os.O_CREAT, 0o644)
        # Hold Jato's index-writer OFD lock across multiple concurrent commits.
        wrlck = struct.pack("hhqqii", fcntl.F_WRLCK, os.SEEK_SET, 0, 1, 0, 0)
        fcntl.fcntl(lock_fd, getattr(fcntl, "F_OFD_SETLKW", 38), wrlck)
        try:
            builds = [pool.submit(check, p, "blocked") for p in roots]

            def reached(p):
                log = base / (p.name + "-blocked.log")
                return log.exists() and f"[{p.name}] miss:" in log.read_text()

            wait_until(lambda: all(reached(p) for p in roots), "compilers did not reach publication")
            # Hold the writer lock long enough to verify concurrent writers wait cleanly.
            time.sleep(3)
        finally:
            os.close(lock_fd)
        for p, build in zip(roots, builds):
            log = build.result()
            assert f"[{p.name}] stored:" in log and "[cargo] stored:" in log, log
            shutil.rmtree(p / "target")
        for log in pool.map(lambda p: check(p, "restored"), roots):
            assert "[cargo] hit:" in log, log

        # Model a committed eviction that has passed the writer on but
        # holds reservations covering every new digest. Publication must
        # hold byte 1 while waiting to reuse a name. Merely waiting for
        # exclusive access to byte 0 without acquiring the gate is wrong.
        with contextlib.ExitStack() as stack:
            batch = stack.enter_context((base / "cache/locks/index-writer.lock").open("r+b"))
            def region(kind, start, length):
                return struct.pack("hhqqii", kind, os.SEEK_SET, start, length, 0, 0)

            reserve = getattr(fcntl, "F_OFD_SETLK", 37)
            fcntl.fcntl(batch, reserve, region(fcntl.F_RDLCK, 0, 1))
            for i in range(8):
                shard = stack.enter_context((base / f"cache/locks/index-objects-{i}.lock").open("a+b"))
                fcntl.fcntl(shard, reserve, region(fcntl.F_WRLCK, 4, 0))
            root = roots[1]
            (root / "src/lib.rs").write_text("pub const N: u32 = 3;")
            pending = pool.submit(check, root, "handoff")
            log = base / (root.name + "-handoff.log")
            def waiting():
                if pending.done():
                    raise AssertionError(pending.result())
                if not log.exists() or f"[{root.name}] miss:" not in log.read_text():
                    return False
                info = fcntl.fcntl(batch, getattr(fcntl, "F_OFD_GETLK", 36),
                                   region(fcntl.F_WRLCK, 1, 1))
                return struct.unpack_from("h", info)[0] == fcntl.F_WRLCK

            wait_until(waiting, "compiler did not reach the handoff")
            assert f"[{root.name}] stored:" not in log.read_text()
        assert f"[{root.name}] stored:" in pending.result()
        shutil.rmtree(root / "target")
        assert "[cargo] hit:" in check(root, "after-handoff")


def targets():
    p = base / "project"
    crate(p, "consumer", "pub const N: u32 = leaf::N;", "[dependencies]\nleaf={path='leaf'}\n")
    crate(p / "leaf", "leaf", "pub const N: u32 = 1;")
    assert "[cargo] stored:" in check(p, "first")
    old_locks = {f: f.stat().st_ino for f in (p / "target/debug").glob(".cargo*lock")}
    (p / "leaf/src/lib.rs").write_text("pub const N: u32 = 2;")
    gate = base / "wrapper.py"
    gate.write_text("""#!/usr/bin/env python3
import os,sys,time
from pathlib import Path
if '--crate-name' in sys.argv and sys.argv[sys.argv.index('--crate-name')+1] == 'consumer':
    dep = next(a.split('=', 1)[1] for a in sys.argv if a.startswith('leaf='))
    root = Path(__file__).parent
    marker = root / f'extern-{os.getpid()}.tmp'
    marker.write_text(dep)
    marker.replace(root / 'extern')
    deadline = time.monotonic()+90
    while not (root / 'release').exists() and time.monotonic()<deadline: time.sleep(.025)
os.execvp(sys.argv[1], sys.argv[1:])
""")
    gate.chmod(0o755)
    native_env = dict(env, RUSTC_WRAPPER=str(gate), CARGO_TARGET_DIR=str(p / "target"))
    with subprocess.Popen([cargo, "check", "--lib"], cwd=p, env=native_env, stderr=subprocess.PIPE) as native:
        with concurrent.futures.ThreadPoolExecutor(1) as pool:
            try:
                wait_until(lambda: (base / "extern").exists() or native.poll() is not None, "Cargo never reached its consumer")
                assert (base / "extern").exists(), native.stderr.read()
                dep = Path((base / "extern").read_text())
                original = hashlib.sha256(dep.read_bytes()).digest()
                (p / "leaf/src/lib.rs").write_text("pub const N: u32 = 1;")
                second = pool.submit(check, p, "during-native")
                log = base / "project-during-native.log"
                wait_until(lambda: second.done() or (log.exists() and "Cargo target lock unavailable" in log.read_text()),
                           "restore did not attempt to acquire the native lock")
                assert "Cargo target lock unavailable" in log.read_text(), log.read_text()
                assert dep.is_file() and original == hashlib.sha256(dep.read_bytes()).digest(), dep
            finally:
                (base / "release").touch()
            _, stderr = native.communicate(timeout=60)
            assert native.returncode == 0, stderr
            second.result()
    # The concurrent builds can leave a populated target that Jato correctly
    # hands straight to Cargo. Move the artifacts aside so the retry starts
    # from the recorded build, keeping the original native locks in place.
    artifacts = base / "after-contention"
    artifacts.mkdir()
    for path in (p / "target/debug").iterdir():
        if path not in old_locks:
            path.rename(artifacts / path.name)

    other = base / "second"
    shutil.copytree(p, other, ignore=shutil.ignore_patterns("target"))
    (other / "leaf/src/lib.rs").write_text("pub const N: u32 = 3;")
    cmd_env = dict(env, CARGO_TARGET_DIR=str(p / "target"), JATO_TEST_DOUBT="forced", JATO_LOG=str(base/"doubt.log"))
    subprocess.run([jato, "cargo", "check", "--lib"], cwd=other, env=cmd_env, check=True, capture_output=True)
    retry_log = (base / "doubt.log").read_text()
    assert retry_log.count("Cargo did not remake forced.") == 1, retry_log
    assert retry_log.count("so Cargo runs once more") == 1, retry_log
    assert "undo_files=" in retry_log and "undo_ms=" in retry_log, retry_log
    assert old_locks and all(f.stat().st_ino == ino for f, ino in old_locks.items()), old_locks


{"writers": writers, "targets": targets}[mode]()
