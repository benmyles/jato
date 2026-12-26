"""Exercise actual holder lifetimes with an overlapping Cargo build throughout."""
import fcntl
import struct
import termios
import os
from pathlib import Path
import signal
import subprocess
import sys
import time

jato, root = sys.argv[1], Path(sys.argv[2])
pool = 3
cache = root / "cache"
tools = root / "tools"
tools.mkdir()
env = os.environ.copy()
for k in list(env):
    if k.startswith(("JATO_", "CARGO_TARGET_")) or k in (
        "CARGO_BUILD_JOBS", "CARGO_MAKEFLAGS", "MAKEFLAGS", "MFLAGS",
        "RUSTC_WORKSPACE_WRAPPER", "CARGO_ENCODED_RUSTFLAGS",
    ):
        del env[k]
env.update(JATO_CACHE_DIR=str(cache), JATO_JOBS=str(pool), JATO_JOBSERVER="1",
           JATO_CACHE_SCRIPTS="0", JATO_CACHE_TESTS="0", JATO_TEST_EVENT_LIMIT="0",
           JATO_EDIT_WINDOW="0", JATO_BUSY="0", CARGO_HOME=str(root/"cargo-home"),
           CARGO_NET_OFFLINE="true", PATH=f"{tools}:{env['PATH']}")

def package(name, script=None, lib=False):
    p = root / name
    (p/"src").mkdir(parents=True)
    (p/"Cargo.toml").write_text(f'[package]\nname="{name}"\nversion="0.1.0"\nedition="2021"\n')
    (p/"src"/("lib.rs" if lib else "main.rs")).write_text(
        '#[test] fn running() { wait(); }\n' + wait_code if lib else 'fn main() {}')
    if script:
        (p/"build.rs").write_text(script)
    return p

wait_code = '''
fn wait() {
    std::fs::write(std::env::var("MARK").unwrap(), std::process::id().to_string()).unwrap();
    loop { std::thread::park(); }
}
'''

def start(p, args, **extra):
    stream = (p/"log").open("ab")
    try:
        proc = subprocess.Popen([jato, "cargo", *args], cwd=p, env=env | extra,
                                stdout=stream, stderr=stream, start_new_session=True)
    finally:
        stream.close()
    groups.append(proc)
    return proc

def until(test, description, proc=None):
    deadline = time.monotonic() + 90
    while time.monotonic() < deadline:
        value = test()
        if value:
            return value
        if proc and proc.poll() is not None:
            break
        time.sleep(.02)
    tail = '\n'.join(f"{p}: {p.read_text(errors='replace')[-1000:]}" for p in root.glob("*/log"))
    raise AssertionError(f"waiting for {description}\n{tail}")

def occupied(path):
    # A slot moves from a wrapper flock to the compiler's record lock.
    try:
        with path.open("rb") as f:
            try:
                fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                return True
            want = struct.pack("hhqqi", fcntl.F_WRLCK, os.SEEK_SET, 0, 0, 0)
            answer = fcntl.fcntl(f, fcntl.F_GETLK, want)
            return struct.unpack_from("h", answer)[0] != fcntl.F_UNLCK
    except FileNotFoundError:
        return False

def capacity(held):
    return sum(occupied(cache/"locks/permits"/str(i)) for i in range(pool)) == held

def queued():
    return occupied(cache/"locks/permits/queue")

def pipe_bytes(fd):
    return struct.unpack("i", fcntl.ioctl(fd, termios.FIONREAD, bytes(4)))[0]

def parent(pid):
    return int(Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[1])

def stop(proc):
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    proc.wait(timeout=15)
    groups.remove(proc)

def gate(path, text):
    path.write_text("#!" + sys.executable + "\nimport os,signal\nfrom pathlib import Path\n" + text)
    path.chmod(0o755)

groups = []
try:
    anchor_dir = package("anchor", "fn main() {wait()}" + wait_code)
    anchor = start(anchor_dir, ["build"], MARK=str(anchor_dir/"here"))
    until((anchor_dir/"here").exists, "anchor build script", anchor)
    assert capacity(0)
    local = next((cache/"locks/jobs").glob("tokens-local-*"))
    with open(local, "rb", buffering=0, opener=lambda path, flags: os.open(path, flags | os.O_NONBLOCK)) as f:
        assert f.read(4096)
    # Simulate a still-running old build with a dry, then overfilled FIFO.
    legacy = cache/"locks/jobs/tokens-shared"
    os.mkfifo(legacy)
    fd = os.open(legacy, os.O_NONBLOCK | os.O_RDWR)
    assert pipe_bytes(fd) == 0
    os.write(fd, b"|"*40)
    assert pipe_bytes(fd) == 40 and capacity(0)

    # Park a real rustc inside the linker. Its wrapper, Cargo and Jato
    # supervisor are all live and independently killable. The linker stays
    # alive across rustc's death, even with inherited file descriptors.
    linker = tools/"gate-link"
    gate(linker, 'Path(os.environ["GATES"], str(os.getpid())).write_text(str(os.getppid()))\nsignal.pause()\n')
    for victim in ("rustc", "wrapper", "cargo", "supervisor"):
        p = package("kill-" + victim)
        gates = p/"gates"
        gates.mkdir()
        proc = start(p, ["build"], GATES=str(gates), RUSTFLAGS=f"-Clinker={linker}")
        file = until(lambda: next((f for f in gates.iterdir() if f.stat().st_size), None), victim, proc)
        compiler = int(file.read_text())
        wrapper = parent(compiler)
        cargo = parent(wrapper)
        wrapper_exe = Path(f"/proc/{wrapper}/exe")
        assert wrapper_exe.samefile(jato) or wrapper_exe.read_bytes() == Path(jato).read_bytes(), wrapper
        assert Path(f"/proc/{cargo}/exe").resolve().name == "cargo"
        assert capacity(1)
        target = {"rustc": compiler, "wrapper": wrapper, "cargo": cargo, "supervisor": proc.pid}[victim]
        os.kill(target, signal.SIGKILL)
        if target != compiler and Path(f"/proc/{compiler}").exists():
            # An orphan still compiling owns its slot until its own exit.
            os.kill(compiler, signal.SIGKILL)
        until(lambda: capacity(0), f"permit after killing {victim}")
        assert anchor.poll() is None
        stop(proc)

    p = package("native", 'fn main(){assert!(std::process::Command::new("cc").args(["-c","probe.c","-o","probe.o"]).status().unwrap().success());}')
    (p/"probe.c").write_text("int probe;")
    gate(tools/"cc", 'import sys\nif "probe.c" not in sys.argv: os.execv("/usr/bin/cc",["/usr/bin/cc",*sys.argv[1:]])\nPath(os.environ["MARK"]).write_text(str(os.getpid()))\nsignal.pause()\n')
    proc = start(p, ["build"], MARK=str(p/"here"))
    until(lambda: (p/"here").exists() and (p/"here").stat().st_size, "cc", proc)
    assert capacity(1)
    os.kill(int((p/"here").read_text()), signal.SIGKILL)
    until(lambda: capacity(0), "permit after killed cc")
    stop(proc)

    p = package("testphase", lib=True)
    proc = start(p, ["test", "--lib"], MARK=str(p/"here"))
    until(lambda: (p/"here").exists() and (p/"here").stat().st_size, "running test", proc)
    assert capacity(0)
    os.kill(int((p/"here").read_text()), signal.SIGKILL)
    proc.wait(timeout=30)
    assert proc.returncode != 0 and capacity(0)
    stop(proc)

    # Prove simultaneous admission, in addition to reading the counters.
    p = root/"workspace"
    p.mkdir()
    members = [package(f"member-{i}") for i in range(pool)]
    for member in members:
        member.rename(p/member.name)
    (p/"Cargo.toml").write_text('[workspace]\nresolver="2"\nmembers=["member-*"]\n')
    gates = p/"gates"
    gates.mkdir()
    proc = start(p, ["build", "--workspace"], GATES=str(gates), RUSTFLAGS=f"-Clinker={linker}")
    until(lambda: len(list(gates.iterdir())) == pool, "all compiler slots concurrently", proc)
    assert capacity(pool) and anchor.poll() is None
    waiter = package("waiting")
    blocked = start(waiter, ["build"])
    until(lambda: queued(), "another build waiting for a slot", blocked)
    stop(blocked)
    until(lambda: not queued(), "killed waiting build removed from queue")
    assert capacity(pool)
    stop(proc)
    until(lambda: capacity(0), "all slots returned with anchor still active")
    os.close(fd)
finally:
    for proc in groups[:]:
        stop(proc)
