#!/usr/bin/env python3
"""Compare Jato with Cargo on a non-cloning mount. Use a cloning TMPDIR."""

import argparse
import errno
import fcntl
import json
import os
from pathlib import Path
import subprocess
import tempfile


def clones(root):
    with tempfile.NamedTemporaryFile(dir=root) as src, tempfile.NamedTemporaryFile(dir=root) as dst:
        src.write(b"x" * 4096)
        src.flush()
        try:
            fcntl.ioctl(dst, getattr(fcntl, "FICLONE", 0x40049409), src.fileno())
        except OSError as error:
            if error.errno not in (errno.ENOTTY, errno.EOPNOTSUPP, errno.EINVAL, errno.ENOSYS):
                raise
            return False
        return True


def project(work):
    (work / "src").mkdir(parents=True)
    (work / "tests").mkdir()
    (work / "Cargo.toml").write_text("""[package]
name = "plain"
version = "0.1.0"
edition = "2021"
[profile.dev]
opt-level = 1
debug = 0
[profile.test]
opt-level = 2
[[test]]
name = "probe"
harness = false
""")
    (work / "build.rs").write_text("""fn main() {
    assert_eq!(std::env::var("CARGO_ENCODED_RUSTFLAGS").unwrap(), "-Ccodegen-units=1");
    for key in ["RUSTC_WRAPPER", "JATO_SESSION", "JATO_MANAGED", "JATO_BUILD_GROUP"] {
        assert!(std::env::var_os(key).is_none(), "{key}");
    }
    println!("cargo:rustc-env=LEVEL={}", std::env::var("OPT_LEVEL").unwrap());
}""")
    for name in ("src/main.rs", "tests/probe.rs"):
        (work / name).write_text("""fn main() {
    println!("{} {:?}", env!("LEVEL"), std::env::args().skip(1).collect::<Vec<_>>());
}""")


def exercise(jato, mode, layout, mount, scratch):
    def place(name):
        return (mount if layout in ("all", name) else scratch) / name

    work, cache, target = map(place, ("workspace", "cache", "target"))
    if layout == "excluded":
        work = work / "excluded"
        target = mount / "target"
    project(work)
    if layout == "excluded":
        (work.parent / "Cargo.toml").write_text("[workspace]\nexclude = ['excluded']\n")
        target.mkdir()
        (work / "target").symlink_to(target, target_is_directory=True)
    if layout == "explicit":
        workspace = scratch / "actual-workspace"
        workspace.mkdir()
        (workspace / "Cargo.toml").write_text(
            "[workspace]\nmembers = ['../workspace']\nresolver = '2'\n"
            "[profile.dev]\nopt-level = 1\ndebug = 0\n[profile.test]\nopt-level = 2\n"
        )
        manifest = work / "Cargo.toml"
        manifest.write_text(manifest.read_text().replace(
            '[package]\n', "[package]\nworkspace = '../actual-workspace'\n", 1
        ))
        target = mount / "target"
        target.mkdir()
        (workspace / "target").symlink_to(target, target_is_directory=True)
    cache.mkdir()
    env = {k: v for k, v in os.environ.items() if not k.startswith(("CARGO", "RUSTC", "JATO_"))}
    env.update(CARGO_HOME=str(scratch / "home"), CARGO_NET_OFFLINE="true", CARGO_TERM_COLOR="never",
               JATO_CACHE_DIR=str(cache), TMPDIR=str(scratch), RUSTFLAGS="-Ccodegen-units=1")

    build_options = []
    if layout in ("build", "build-template", "build-override"):
        intermediate = mount / "intermediate"
        if layout == "build":
            (work / ".cargo").mkdir()
            (work / ".cargo/config.toml").write_text(f"build.build-dir = '{intermediate}'\n")
        elif layout == "build-template":
            (work / "obj").symlink_to(intermediate, target_is_directory=True)
            intermediate.mkdir()
            env["CARGO_BUILD_BUILD_DIR"] = "{workspace-root}/obj"
        else:
            env["CARGO_BUILD_BUILD_DIR"] = str(scratch / "cloning-build")
            build_options = ["--config", f"build.build-dir='{intermediate}'"]
        metadata = subprocess.check_output(
            ["cargo", "metadata", *build_options, "--no-deps", "--format-version=1"], cwd=work, env=env
        )
        if "build_directory" not in json.loads(metadata):
            print("Cargo has no separate build directory")
            return

    def run(cmd, dest):
        settings = dict(env)
        if dest is not None:
            settings["CARGO_TARGET_DIR"] = str(dest)
        out = subprocess.run(cmd, cwd=work, env=settings,
                             text=True, capture_output=True, timeout=90)
        assert out.returncode == 0, (layout, cmd, out)
        return out

    for action, level in [("build", None), ("run", "1"), ("test", "2")]:
        args = ["-q"]
        if action == "test":
            args += ["--test", "probe"]
        if action != "build":
            args += ["--", "two words", "--release"]
        plain = run(["cargo", action, *build_options, *args], scratch / "control")
        if level:
            assert plain.stdout.startswith(level + " "), plain
        # The command line takes precedence over a cloning CARGO_TARGET_DIR.
        explicit = layout == "target" and action == "test"
        options = ["--target-dir", str(target)] if explicit else []
        dest = None if layout in ("excluded", "explicit") else scratch / "unused" if explicit else target
        cmd = [jato, mode, action, *options, *build_options, *args]
        for _ in range(2 if action == "test" else 1):
            out = run(cmd, dest)
            warnings = [s for s in out.stderr.splitlines(True) if "file cloning" in s]
            assert len(warnings) == 1 and "plain Cargo" in warnings[0], (layout, cmd, out)
            assert out.stderr.replace(warnings[0], "", 1) == plain.stderr, (layout, cmd, out)
            assert out.stdout == plain.stdout, (layout, cmd, out)
    if layout in ("build", "build-template", "build-override"):
        assert intermediate.is_dir()
    assert (target / "debug/plain").is_file() and not (target / "jato-dev").exists()
    assert not (scratch / "unused").exists()
    assert layout == "excluded" or not (work / "target").exists()
    assert not any(cache.iterdir()) and not list(cache.parent.glob(".jato-*")), (layout, mode)
    print(f"{layout} on non-cloning storage, jato {mode} matched Cargo", flush=True)


def script_workspace(jato, mount, scratch):
    work = scratch / "workspace"
    project(work)
    (work / "scripts").symlink_to(mount, target_is_directory=True)
    (mount / "hello.rs").write_text('fn main() { println!("hello"); }\n')
    cache = scratch / "cache"
    cache.mkdir()
    env = {k: v for k, v in os.environ.items() if not k.startswith(("CARGO", "RUSTC", "JATO_"))}
    env.update(CARGO_HOME=str(scratch / "home"), CARGO_NET_OFFLINE="true",
               CARGO_TARGET_DIR=str(scratch / "target"), JATO_CACHE_DIR=str(cache), TMPDIR=str(scratch))
    nightly = os.environ.get("JATO_TEST_NIGHTLY")
    if nightly:
        env.update(CARGO=str(Path(nightly).with_name("cargo")), RUSTC=nightly)
    cargo = env.get("CARGO", "cargo")
    args = ["-Zscript", "--manifest-path", "scripts/hello.rs"]
    probe = subprocess.run([cargo, "metadata", "--no-deps", "--format-version=1", *args],
                           cwd=work, env=env, text=True, capture_output=True, timeout=90)
    if probe.returncode and not nightly:
        print("Cargo script manifests unavailable")
        return
    assert probe.returncode == 0, probe
    assert Path(json.loads(probe.stdout)["workspace_root"]).samefile(mount)
    for mode in ("cargo", "dev"):
        out = subprocess.run([jato, mode, "run", "-j1", *args], cwd=work, env=env,
                             text=True, capture_output=True, timeout=90)
        assert out.returncode == 0 and out.stdout == "hello\n", out
        warnings = [line for line in out.stderr.splitlines() if "file cloning" in line]
        assert len(warnings) == 1 and "plain Cargo" in warnings[0], out
        assert not any(cache.iterdir()) and not list(scratch.glob(".jato-*")), mode
    print("script workspace on non-cloning storage matched Cargo", flush=True)


def ignored_build_directory(jato, mount, scratch):
    work = scratch / "workspace"
    (work / "src").mkdir(parents=True)
    (work / "Cargo.toml").write_text(
        '[package]\nname = "ignored-build-dir"\nversion = "0.1.0"\nedition = "2021"\n'
    )
    (work / "src/main.rs").write_text("fn main() {}\n")
    env = {k: v for k, v in os.environ.items() if not k.startswith(("CARGO", "RUSTC", "JATO_"))}
    env.update(CARGO_HOME=str(scratch / "home"), CARGO_NET_OFFLINE="true",
               CARGO_TARGET_DIR=str(scratch / "target"), CARGO_BUILD_BUILD_DIR=str(mount / "build"),
               JATO_CACHE_DIR=str(scratch / "cache"), TMPDIR=str(scratch))
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--no-deps", "--format-version=1"], cwd=work, env=env
    ))
    if "build_directory" in metadata:
        return
    out = subprocess.run([jato, "cargo", "build", "-q"], cwd=work, env=env,
                         text=True, capture_output=True, timeout=90)
    assert out.returncode == 0 and "file cloning" not in out.stderr, out
    assert (scratch / "target/debug/ignored-build-dir").is_file()
    assert not (mount / "build").exists()
    print("ignored build directory does not cause fallback", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--jato", type=Path, required=True)
    parser.add_argument("--root", type=Path, required=True)
    args = parser.parse_args()
    jato = args.jato.resolve(strict=True)
    if clones(args.root):
        parser.error("--root must be on a filesystem without file cloning")
    with tempfile.TemporaryDirectory(dir=args.root.resolve()) as mount, tempfile.TemporaryDirectory() as tmp:
        ignored_build_directory(jato, Path(mount), Path(tmp))
    with tempfile.TemporaryDirectory(dir=args.root.resolve()) as mount, tempfile.TemporaryDirectory() as tmp:
        script_workspace(jato, Path(mount), Path(tmp))
    shared = ("all", "cache", "workspace")
    cargo_only = ("target", "build", "build-template", "build-override", "excluded", "explicit")
    for layout in (*shared, *cargo_only):
        if layout == "cache" and not clones(tempfile.gettempdir()):
            parser.error("set TMPDIR to a cloning filesystem for mixed layouts")
        for mode in (["cargo"] if layout in cargo_only else ["dev", "cargo"]):
            with tempfile.TemporaryDirectory(dir=args.root.resolve()) as mount, tempfile.TemporaryDirectory() as tmp:
                exercise(jato, mode, layout, Path(mount), Path(mount if layout == "all" else tmp))


if __name__ == "__main__":
    main()
