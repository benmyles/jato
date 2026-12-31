"""Publish with a paused build, a native test and an explicit gate."""
import fcntl
import json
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
# Every Cargo the installer starts is recorded with its arguments.
recorder = tmp / "recorder"
recorder.mkdir()
calls = tmp / "cargo-calls"
(recorder / "cargo").write_text(
    f'#!/bin/sh\nprintf \'%s\\n\' "$*" >> "{calls}"\nexec "{cargo}" "$@"\n')
(recorder / "cargo").chmod(0o755)
env = dict(os.environ, HOME=str(home), CARGO_HOME=str(tmp / "cargo"),
           CARGO_INSTALL_ROOT=str(prefix), CARGO=str(cargo), CARGO_NET_OFFLINE="true",
           PATH=str(cargo.parent) + os.pathsep + os.environ["PATH"],
           JATO_BUSY="0", JATO_EDIT_WINDOW="0", JATO_KEEP_FOR="0", JATO_TOOLS="1",
           JATO_STAMPS_MB="4")
for key in ("RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER", "JATO_SESSION", "JATO_DISABLE"):
    env.pop(key, None)
recorded = {"PATH": str(recorder) + os.pathsep + env["PATH"]}

# The fixtures expose the exact lifecycle phase, independent of compile time.
pause = '''
fn pause(name: &str) {
    let dir = std::path::PathBuf::from(std::env::var_os("INSTALL_TEST_DIR").unwrap());
    use std::io::Write;
    let mut ready = std::fs::OpenOptions::new().create(true).append(true)
        .open(dir.join(format!("{name}.ready"))).unwrap();
    writeln!(ready, "ready").unwrap();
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
    if std::env::var_os("PAUSE_BUILD").is_none() { return; }
    pause("build");
    let wrapper = std::path::PathBuf::from(std::env::var_os("RUSTC_WRAPPER").unwrap());
    let stand_ins = std::path::PathBuf::from(std::env::var_os("JATO_STAND_INS").unwrap());
    use std::os::unix::fs::MetadataExt;
    let driver = stand_ins.join("cc").canonicalize().unwrap();
    assert_eq!(driver.file_name().unwrap(), "cc");
    let same = |path: &std::path::Path| {
        let meta = path.metadata().unwrap();
        (meta.dev(), meta.ino())
    };
    assert_eq!(same(&driver), same(&wrapper));
    let cc = std::process::Command::new(driver).arg("--version").output().unwrap();
    assert!(cc.status.success());
    let rustc = std::process::Command::new(wrapper)
        .arg(std::env::var_os("RUSTC").unwrap()).arg("-vV").output().unwrap();
    assert!(rustc.status.success() && rustc.stdout.starts_with(b"rustc "));
}
''')
(subject / "src/lib.rs").write_text(pause + '''
#[test] fn ready() {
    pause("test");
    assert!(std::env::var_os("RUSTC_WRAPPER").is_none());
    let version = std::process::Command::new(std::env::var_os("LEASED_JATO").unwrap())
        .arg("--version").output().unwrap();
    assert!(version.status.success() && version.stdout.starts_with(b"jato "));
}
''')
other = package("other")
(other / "src/main.rs").write_text("fn main() {}")
replacement = package("jato")
(replacement / "build.rs").write_text(pause + 'fn main() { println!("cargo:rerun-if-changed=build.rs"); pause("install"); }')
(replacement / "src/main.rs").write_text('fn main() { println!("replacement image"); }')
children = []


def start(name, args, cwd, **settings):
    child_env = dict(env, CARGO_TARGET_DIR=str(tmp / f"target-{name}"),
                     JATO_CACHE_DIR=str(tmp / f"cache-{name}"))
    child_env.update(settings)
    if child_env["CARGO_TARGET_DIR"] is None:
        del child_env["CARGO_TARGET_DIR"]
    with (tmp / f"{name}.log").open("w") as log:
        proc = subprocess.Popen(args, cwd=cwd, stdout=log, stderr=subprocess.STDOUT,
                                env=child_env)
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


def assert_held(lease):
    with lease.open("r+") as probe:
        try:
            fcntl.lockf(probe, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return
    raise AssertionError("the active command did not hold its lock")


def check_tracking():
    listing = subprocess.check_output([cargo, "install", "--list"], env=env, text=True)
    for name in ("other", "jato"):
        assert f"{name} v0.1.0 " in listing, listing
        assert f"{name} 0.1.0 " in (prefix / ".crates.toml").read_text()
        installs = json.loads((prefix / ".crates2.json").read_text())["installs"]
        assert any(k.startswith(f"{name} 0.1.0 ") for k in installs)


try:
    finish(start("other", [cargo, "install", "--locked", "--path", "."], other), "other")
    build = start("build", [old, "cargo", "build"], subject, PAUSE_BUILD="1")
    wait_for(build, "build", (tmp / "build.ready").exists)
    images = lock_path.parent / "images"
    image, = images.glob("*/jato")
    assert image.samefile(old)
    assert image.with_name("cc").samefile(image) and not image.with_name("cc").is_symlink()
    lease = image.with_name("lease")
    assert_held(lease)
    os.utime(lease, (1, 1))
    test = start("test", [old, "cargo", "test", "--lib"], subject,
                 JATO_DISABLE="1", LEASED_JATO=str(image))
    wait_for(test, "test", (tmp / "test.ready").exists)
    assert lease.stat().st_mtime > 1, "startup left the hard-link lease expired"
    os.utime(lease, (1, 1))

    with lock_path.open("r+") as gate:
        # Neither command is still holding install.lock.
        fcntl.lockf(gate, fcntl.LOCK_EX | fcntl.LOCK_NB)
        fcntl.lockf(gate, fcntl.LOCK_SH)
        install = start("install", [installer], replacement, **recorded)
        log = tmp / "install.log"
        wait_for(install, "install", (tmp / "install.ready").exists)
        assert "proceeding" not in log.read_text()
        (tmp / "install.go").touch()
        wait_for(install, "install", lambda: "waiting for" in log.read_text())
        assert "proceeding" not in log.read_text() and image.samefile(old)

    finish(install, "install")
    assert (tmp / "install.ready").read_text().splitlines() == ["ready"], log.read_text()
    # Publication must not refresh the registry index: that rewrites a file
    # every running build has read, and none of them could be recorded.
    published = [line for line in calls.read_text().splitlines() if line.startswith("install ")]
    assert published and all("--offline" in line.split() for line in published), published
    assert image.exists() and not image.samefile(old)
    fresh = start("fresh", [old, "cargo", "build"], subject)
    finish(fresh, "fresh")
    assert (tmp / "fresh.log").read_text().strip() == "replacement image"
    check_tracking()

    # The paused script starts cc and rustc after publication. Cargo then
    # wraps the crate compilation. Native Cargo alone keeps the lease next.
    (tmp / "build.go").touch()
    finish(build, "build")
    assert_held(lease)
    (tmp / "test.go").touch()
    finish(test, "test")
    with lease.open("r+") as probe:
        fcntl.lockf(probe, fcntl.LOCK_EX | fcntl.LOCK_NB)

    # A process that loaded the old file while publication already held
    # the write lock re-execs the new version when admitted.
    race = tmp / "late-jato"
    os.link(image, race)
    with lock_path.open("r+") as gate:
        fcntl.lockf(gate, fcntl.LOCK_EX)
        late = start("late", [race, "cargo", "build"], subject)
        assert os.path.samefile(f"/proc/{late.pid}/exe", image)
        shutil.copy2(old, tmp / "new-jato")
        os.replace(tmp / "new-jato", race)
    finish(late, "late")
    assert (tmp / "late.log").read_text().strip() == "replacement image"

    # A home with no usable images directory keeps the old shared lock.
    blocked = tmp / "blocked"
    state = blocked / ".local/state/jato"
    state.mkdir(parents=True)
    (state / "images").touch()
    (tmp / "test.ready").unlink()
    (tmp / "test.go").unlink()
    fallback = start("fallback", [image, "cargo", "test", "--lib"], subject,
                     HOME=str(blocked), JATO_DISABLE="1", LEASED_JATO=str(image))
    wait_for(fallback, "fallback", (tmp / "test.ready").exists)
    assert_held(state / "install.lock")
    (tmp / "test.go").touch()
    finish(fallback, "fallback")

    # A later publication collects expired images, with a grace period
    # for new ones. Leave the target unspecified to cover private staging.
    young = images / "1-2"
    young.mkdir()
    (young / "lease").touch()
    (young / "jato").touch()
    unrelated = images / "3-4"
    unrelated.mkdir()
    (unrelated / "jato").touch()
    (unrelated / "cc").write_text("different program")
    (unrelated / "lease").touch()
    os.utime(unrelated / "lease", (1, 1))
    finish(start("again", [installer], replacement, CARGO_TARGET_DIR=None, **recorded), "again")
    assert not image.parent.exists() and (young / "jato").exists()
    assert (unrelated / "cc").read_text() == "different program"

    # Archive timestamps can be much older than an unrelated build already
    # in a shared CARGO_TARGET_DIR. A failed build must never publish it.
    shared = tmp / "shared"
    finish(start("prime", [cargo, "build", "--release", "--locked", "--bin", "jato"],
                 replacement, CARGO_TARGET_DIR=str(shared)), "prime")
    source = replacement / "src/main.rs"
    source.write_text('compile_error!("install failed");')
    os.utime(source, (1_100_000_000, 1_100_000_000))
    failed = start("failed", [installer], replacement, CARGO_TARGET_DIR=str(shared), **recorded)
    assert failed.wait(timeout=90) != 0
    assert "proceeding" not in (tmp / "failed.log").read_text()
    assert subprocess.check_output([old], text=True).strip() == "replacement image"
    check_tracking()
    published = [line for line in calls.read_text().splitlines() if line.startswith("install ")]
    assert len(published) == 2 and all("--offline" in line.split() for line in published), published
finally:
    for name in ("build", "test", "install"):
        (tmp / f"{name}.go").touch()
    for child in children:
        try:
            child.wait(timeout=10)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait()
