"""Real Cargo runners whose test has exited while another process holds its pipes."""
from contextlib import contextmanager
import ctypes
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import time

jato = sys.argv[1]
base = Path(sys.argv[2])
root = base / "project"
(root / "src").mkdir(parents=True)
(root / "Cargo.toml").write_text("""[package]
name="pipe-test"
version="0.1.0"
edition="2021"

[[test]]
name="a_orphan"
path="orphan.rs"
harness=false

[[test]]
name="b_next"
path="next.rs"
harness=false
""")
(root / "src/lib.rs").write_text("")
(root / "orphan.rs").write_text("""
use std::{env, fs, io::{self, Write}, path::PathBuf, process::{self, Command}, thread, time::Duration};
fn main() {
    let marker = PathBuf::from(env::var_os("HOLDER_PID").unwrap());
    if let Some(mode) = env::var_os("WRITER_MODE") {
        fs::write(marker.with_extension("ready"), "").unwrap();
        let parent = PathBuf::from("/proc").join(env::var_os("DIRECT_PARENT").unwrap());
        while parent.exists() { thread::sleep(Duration::from_millis(1)); }
        if mode == "tail" {
            println!("last stdout after reaping");
            eprintln!("last stderr after reaping");
        } else {
            while writeln!(io::stdout(), "descendant still writing").is_ok() {
                thread::sleep(Duration::from_millis(2));
            }
        }
        return;
    }
    let mut cmd = match env::var_os("PIPE_CASE") {
        Some(mode) => {
            let mut cmd = Command::new(env::current_exe().unwrap());
            cmd.env("WRITER_MODE", mode).env("DIRECT_PARENT", process::id().to_string());
            cmd
        }
        None => {
            let mut cmd = Command::new("sleep");
            cmd.arg("600");
            cmd
        }
    };
    let child = cmd.spawn().unwrap();
    if env::var_os("PIPE_CASE").is_some() {
        while !marker.with_extension("ready").exists() { thread::sleep(Duration::from_millis(1)); }
        io::stdout().write_all(&vec![b'A'; 192*1024]).unwrap();
        io::stderr().write_all(&vec![b'B'; 192*1024]).unwrap();
    }
    println!("before test exit: stdout");
    eprintln!("before test exit: stderr");
    if env::var_os("PIPE_CASE").is_some() || env::var_os("NEXT_GATE").is_some() {
        fs::write(marker.with_extension("parent"), process::id().to_string()).unwrap();
        fs::write(marker, child.id().to_string()).unwrap();
    }
    process::exit(env::var("TEST_EXIT").unwrap().parse().unwrap());
}
""")
(root / "next.rs").write_text("""
fn main() {
    if let Some(gate) = std::env::var_os("NEXT_GATE") {
        let gate = std::path::Path::new(&gate);
        std::fs::write(gate.with_extension("waiting"), "").unwrap();
        while !gate.exists() { std::thread::sleep(std::time::Duration::from_millis(5)); }
    }
    println!("next test binary ran");
}
""")
# Adopt only this fixture's orphaned children. Reap them even when testing
# a runner that hangs. PR_SET_CHILD_SUBREAPER is Linux prctl option 36.
assert ctypes.CDLL(None).prctl(36, 1, 0, 0, 0) == 0
env = dict(
    os.environ,
    CARGO_HOME=str(base / "cargo"),
    CARGO_TARGET_DIR=str(base / "target"),
    CARGO_NET_OFFLINE="true",
    JATO_CACHE_DIR=str(base / "cache"),
    JATO_WHOLE_BUILDS="0",
    JATO_BUSY="0",
    JATO_EDIT_WINDOW="0",
    # Marker paths are distinct. Exercise the observer on positive limits.
    JATO_CACHE_TESTS="1",
    CARGO=sys.argv[3],
)
for key in ("JATO_SESSION", "RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER", "RUSTFLAGS",
            "CARGO_ENCODED_RUSTFLAGS", "JATO_LOG", "NEXT_GATE", "PIPE_CASE", "WRITER_MODE"):
    env.pop(key, None)
args = [jato, "test", "--tests", "--no-fail-fast"]
subprocess.run([*args, "--no-run"], cwd=root, env=env, capture_output=True, check=True, timeout=90)


def wait_for(what, predicate, timeout=3):
    deadline = time.monotonic() + timeout
    while not (value := predicate()):
        assert time.monotonic() < deadline, what
        time.sleep(.005)
    return value


def adopted_sleep(group):
    # Test runs get their own process group. Adoption signals the test's
    # exit without a file write that would independently prevent caching.
    for child in Path(f"/proc/self/task/{os.getpid()}/children").read_text().split():
        pid = int(child)
        try:
            if os.getpgid(pid) == group and Path(f"/proc/{pid}/comm").read_text().strip() == "sleep":
                return pid
        except (ProcessLookupError, FileNotFoundError):
            pass


@contextmanager
def run_test(name, workers="2", limit="32768", exit_code=1, cmd=args, **extra):
    marker = base / name
    settings = dict(env, JATO_PARALLEL_TESTS=workers, JATO_TEST_EVENT_LIMIT=limit,
                    HOLDER_PID=str(marker), TEST_EXIT=str(exit_code), **extra)
    proc = subprocess.Popen(cmd, cwd=root, env=settings, start_new_session=True,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    holder = None
    try:
        if "PIPE_CASE" in extra or "NEXT_GATE" in extra:
            value = wait_for("test never reached its exit", lambda: marker.is_file() and marker.read_text(), 30)
            holder = int(value)
        else:
            holder = wait_for("test did not leave a live sleep", lambda: adopted_sleep(proc.pid), 30)
        yield proc, holder, marker
    finally:
        if "NEXT_GATE" in extra:
            Path(extra["NEXT_GATE"]).touch()
        if holder is not None:
            try:
                os.kill(holder, signal.SIGKILL)
            except ProcessLookupError:
                pass
        try:
            proc.communicate(timeout=5)
        except subprocess.TimeoutExpired:
            os.killpg(proc.pid, signal.SIGKILL)
            proc.communicate(timeout=5)
        if holder is not None:
            try:
                os.waitpid(holder, 0)
            except ChildProcessError:
                pass


# The deadline covers every remaining binary, Cargo and cache bookkeeping.
# Prove progress with the live writer itself. A zombie passes kill(pid, 0).
SUITE_TIMEOUT = 30


def finish_with_live_writer(proc, holder):
    output = proc.communicate(timeout=SUITE_TIMEOUT)
    status = os.waitid(os.P_PID, holder, os.WEXITED | os.WNOHANG | os.WNOWAIT)
    assert status is None, f"pipe holder exited before the suite finished: {status}"
    return output


cases = [("0", "32768", 1), ("2", "32768", 1), ("2", "0", 1), ("2", "32768", 0)]
for i, (workers, limit, exit_code) in enumerate(cases):
    with run_test(f"pid-{i}", workers, limit, exit_code) as (proc, holder, marker):
        started = time.monotonic()
        stdout, stderr = finish_with_live_writer(proc, holder)
        elapsed = time.monotonic() - started
        assert (proc.returncode == 0) == (exit_code == 0), (proc.returncode, stdout, stderr)
        assert b"before test exit: stdout" in stdout and b"before test exit: stderr" in stderr
        assert b"next test binary ran" in stdout, stdout
        assert b"a_orphan" in stderr and f"sleep (pid {holder})".encode() in stderr, stderr
        print(f"parallel={workers} observe={limit} test_exit={exit_code} elapsed_after_exit={elapsed:.3f}s", flush=True)

def counters():
    return json.loads(subprocess.check_output([jato, "stats", "--json"], cwd=root, env=env))["counters"]


# The observer may also report an incomplete trace of the exiting process.
# Verify admission and replay directly, for the same single passing binary.
before = counters()
for _ in range(2):
    with run_test("cache-probe", exit_code=0, cmd=[jato, "test", "--test", "a_orphan"],
                  JATO_CACHE_TESTS="1") as (proc, holder, marker):
        out, err = finish_with_live_writer(proc, holder)
        assert proc.returncode == 0 and f"sleep (pid {holder})".encode() in err, (out, err)
after = counters()
for name, delta in [("test_miss", 2), ("test_uncacheable", 2), ("test_hit", 0), ("test_stored", 0)]:
    assert after.get(name, 0) - before.get(name, 0) == delta, (name, before, after)


def helper_pid(proc):
    for children in Path(f"/proc/{proc.pid}/task").glob("*/children"):
        try:
            for pid in children.read_text().split():
                if b"__answer" in Path(f"/proc/{pid}/cmdline").read_bytes().split(b"\0"):
                    return int(pid)
        except OSError:
            pass


# Hold a second test open while the service and its observer helper exit.
# The supervisor must reap its own children before the whole suite finishes.
gate = base / "finish-next"
with run_test("helper-pid", NEXT_GATE=str(gate)) as (proc, holder, marker):
    helper = wait_for("no surviving-task helper", lambda: helper_pid(proc))
    parent = marker.with_suffix(".parent").read_text()
    wait_for("direct child was not reaped", lambda: not Path(f"/proc/{parent}").exists())
    wait_for("second test never reached its gate", gate.with_suffix(".waiting").is_file, 30)
    os.kill(holder, signal.SIGKILL)
    wait_for("observer helper still exists", lambda: not Path(f"/proc/{helper}").exists())
    assert proc.poll() is None
    gate.touch()
    # The helper is already gone. Allow the same time for suite shutdown
    # as the other cases, including Cargo and cache bookkeeping.
    out, err = proc.communicate(timeout=SUITE_TIMEOUT)
    assert proc.returncode != 0 and b"next test binary ran" in out, (out, err)

for case in ("tail", "steady"):
    with run_test(f"pid-{case}", PIPE_CASE=case) as (proc, holder, marker):
        out, err = proc.communicate(timeout=SUITE_TIMEOUT)
        assert proc.returncode != 0 and b"next test binary ran" in out
        assert b"A" * (192 * 1024) in out and b"B" * (192 * 1024) in err
        if case == "tail":
            assert b"last stdout after reaping" in out and b"last stderr after reaping" in err
        else:
            assert b"descendant still writing" in out
