"""Exercise the source installer against two live Cargo commands and an outer gate."""
import fcntl
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time

tmp, binary, cargo = map(Path, sys.argv[1:])
installer = Path(__file__).resolve().parents[1] / "scripts/install-bin"
home = tmp / "home"
lock_path = home / ".local/state/jato/install.lock"
home.mkdir()
prefix = tmp / "installed"
old = prefix / "bin/jato"
old.parent.mkdir(parents=True)
shutil.copy2(binary, old)
env = dict(os.environ, HOME=str(home), CARGO_HOME=str(tmp / "cargo"),
           CARGO_INSTALL_ROOT=str(prefix), CARGO=str(cargo), CARGO_NET_OFFLINE="true",
           PATH=str(cargo.parent) + os.pathsep + os.environ["PATH"],
           JATO_BUSY="0", JATO_EDIT_WINDOW="0", JATO_KEEP_FOR="0")
for key in ("RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER", "JATO_SESSION", "JATO_DISABLE"):
    env.pop(key, None)

# The fixtures expose the exact lifecycle phase, independent of compile time.
pause = '''
fn pause(name: &str) {
    let dir = std::path::PathBuf::from(std::env::var_os("INSTALL_TEST_DIR").unwrap());
    std::fs::write(dir.join(format!("{name}.ready")), "").unwrap();
    let start = std::time::Instant::now();
    while !dir.join(format!("{name}.go")).exists() {
        assert!(start.elapsed().as_secs() < 90);
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}
'''
env["INSTALL_TEST_DIR"] = str(tmp)


def package(name):
    root = tmp / name
    (root / "src").mkdir(parents=True)
    (root / "Cargo.toml").write_text(
        f'[package]\nname="{name}"\nversion="0.1.0"\nedition="2021"\n')
    (root / "Cargo.lock").write_text(
        f'version = 3\n\n[[package]]\nname = "{name}"\nversion = "0.1.0"\n')
    return root


subject = package("subject")
(subject / "build.rs").write_text(pause + '''
fn main() {
    if std::env::var_os("PAUSE_BUILD").is_some() { pause("build"); }
}
''')
(subject / "src/lib.rs").write_text(pause + '#[test] fn ready() { pause("test"); }')
replacement = package("jato")
(replacement / "build.rs").write_text(pause + 'fn main() { pause("install"); }')
(replacement / "src/main.rs").write_text('fn main() { println!("replacement image"); }')
children = []


def start(name, args, cwd, **settings):
    with (tmp / f"{name}.log").open("w") as log:
        proc = subprocess.Popen(args, cwd=cwd, stdout=log, stderr=subprocess.STDOUT,
                                env=dict(env, CARGO_TARGET_DIR=str(tmp / f"target-{name}"),
                                         JATO_CACHE_DIR=str(tmp / f"cache-{name}"), **settings))
    children.append(proc)
    return proc


def wait_for(proc, name, condition):
    until = time.monotonic() + 90
    while not condition():
        if proc.poll() is not None or time.monotonic() >= until:
            raise AssertionError(f"{name}: {(tmp / (name + '.log')).read_text()}")
        time.sleep(0.02)


def finish(proc, name):
    assert proc.wait(timeout=90) == 0, (tmp / f"{name}.log").read_text()


def assert_held():
    with lock_path.open("r+") as probe:
        try:
            fcntl.lockf(probe, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return
    raise AssertionError("the active command did not hold the install lock")


try:
    build = start("build", [old, "build"], subject, PAUSE_BUILD="1")
    wait_for(build, "build", (tmp / "build.ready").exists)
    assert_held()
    install = start("install", [installer], replacement)
    log = tmp / "install.log"
    wait_for(install, "install", lambda: "waiting for" in log.read_text())

    # Another shared reader must still be able to start with a writer waiting.
    # Native Cargo execs over Jato here and owns the lock through its test run.
    test = start("test", [old, "test", "--lib"], subject, JATO_DISABLE="1")
    wait_for(test, "test", (tmp / "test.ready").exists)
    (tmp / "build.go").touch()
    finish(build, "build")
    assert_held()
    with lock_path.open("a+") as gate:
        fcntl.lockf(gate, fcntl.LOCK_SH)
        (tmp / "test.go").touch()
        finish(test, "test")
        assert "proceeding" not in log.read_text()

    wait_for(install, "install", (tmp / "install.ready").exists)
    assert "proceeding" in log.read_text()
    assert_held()
    # This process loads the old executable while Cargo holds the write
    # lock. On admission it must run the newly installed image.
    late = start("late", [old, "build"], subject)
    assert os.path.samefile(f"/proc/{late.pid}/exe", old)
    (tmp / "install.go").touch()
    finish(install, "install")
    finish(late, "late")
    assert (tmp / "late.log").read_text().strip() == "replacement image"
    assert log.read_text().count("waiting for") == 1

    (replacement / "src/main.rs").write_text('compile_error!("install failed");')
    failed = start("failed", [installer], replacement)
    assert failed.wait(timeout=90) != 0
    assert subprocess.check_output([old], text=True).strip() == "replacement image"
    with lock_path.open("r+") as probe:
        fcntl.lockf(probe, fcntl.LOCK_EX | fcntl.LOCK_NB)
finally:
    for name in ("build", "test", "install"):
        (tmp / f"{name}.go").touch()
    for child in children:
        try:
            child.wait(timeout=10)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait()
