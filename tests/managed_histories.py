#!/usr/bin/env python3
"""Compare jato dev and jato cargo with Cargo in a fresh copy after each edit.

    python3 tests/managed_histories.py --jato path/to/jato --seed 17

The seed orders independent changes to the same build. Keep their effects
between commands so that a stale input can survive several changes of plan.
"""

import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import random
import re
import shlex
import shutil
import subprocess
import sys
import tempfile


PROJECT = {
    "Cargo.toml": """[workspace]
members = ["app", "leaf", "read_env"]
resolver = "2"

[profile.dev]
debug = 0
""",
    "app/Cargo.toml": """[package]
name = "app"
version = "0.1.0"
edition = "2021"

[dependencies]
leaf = { path = "../leaf" }
read_env = { path = "../read_env", optional = true }

[features]
extra = ["leaf/extra"]

[[test]]
name = "probe"
harness = false
""",
    "app/macro_file": "same bytes",
    "app/checkout": "first",
    "app/src/main.rs": """fn main() {
    let here = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/checkout")).unwrap();
    println!("{} {}", here, leaf::value());
    #[cfg(feature = "read_env")]
    println!("{}", read_env::value!());
    if let Some(code) = std::env::args().nth(1) {
        std::process::exit(code.parse().unwrap());
    }
}
""",
    "app/tests/probe.rs": """fn main() {
    let now = std::time::SystemTime::now();
    println!("live={}", now.duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos());
    let mode = std::env::var("PROBE_MODE").unwrap();
    println!("{} {}", mode, leaf::value());
    if mode == "fail" { std::process::exit(101); }
}
""",
    "leaf/Cargo.toml": """[package]
name = "leaf"
version = "0.1.0"
edition = "2021"

[features]
extra = []
""",
    "leaf/input": "first",
    "leaf/tool": "#!/bin/sh\nprintf alpha\n",
    "leaf/build.rs": """use std::{env, fs, os::unix::fs::PermissionsExt, path::PathBuf, process::Command};
fn main() {
    println!("cargo:rerun-if-changed=input");
    // Some inputs deliberately have no rerun directive.
    let input = fs::read_to_string("input").unwrap();
    let mode = fs::metadata("input").unwrap().permissions().mode() & 0o777;
    let optional = fs::read_to_string("optional").unwrap_or_else(|_| "missing".into());
    let tool = Command::new("./tool").output().unwrap();
    assert!(tool.status.success());
    let text = String::from_utf8(tool.stdout).unwrap();
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(out.join("made"), format!("v1 {input} {mode:o} {optional} {text}")).unwrap();
    println!("cargo:rustc-env=GENERATED={}", env::var("SCRIPT_INPUT").unwrap());
}
""",
    "leaf/src/lib.rs": """pub fn value() -> String {
    format!("one {} {} {} {} {} {}", env!("CARGO_PKG_VERSION"), env!("COMPILE_INPUT"),
        env!("GENERATED"), include_str!(concat!(env!("OUT_DIR"), "/made")),
        cfg!(feature = "extra"), cfg!(debug_assertions))
}
""",
    "read_env/Cargo.toml": """[package]
name = "read_env"
version = "0.1.0"
edition = "2021"

[lib]
proc-macro = true
""",
    "read_env/src/lib.rs": """use proc_macro::TokenStream;
use std::{env, fs, os::unix::fs::PermissionsExt, path::PathBuf};
#[proc_macro]
pub fn value(_: TokenStream) -> TokenStream {
    let key = ["MACRO", "INPUT"].join("_");
    let value = env::var(key).unwrap();
    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let mode = fs::metadata(root.join("macro_file")).unwrap().permissions().mode() & 0o777;
    let text = format!("{value} {mode:o}");
    format!("{text:?}").parse().unwrap()
}
""",
}


def environment(base):
    env = {
        k: v for k, v in os.environ.items()
        if not k.startswith(("CARGO_", "JATO_", "RUSTC", "CLIPPY_", "GIT_"))
        and k not in ("CARGO", "RUSTFLAGS")
    }
    env.update(
        TMPDIR=str(base / "tmp"),
        CARGO_HOME=str(base / "cargo"),
        CARGO_NET_OFFLINE="true",
        CARGO_TERM_COLOR="never",
        GIT_CONFIG_GLOBAL=os.devnull,
        GIT_CONFIG_SYSTEM=os.devnull,
        SCRIPT_INPUT="script",
        COMPILE_INPUT="rust",
        MACRO_INPUT="macro",
        PROBE_MODE="pass",
    )
    return env


def invoke(cwd, env, args):
    result = subprocess.run(
        args, cwd=cwd, env=env, stdin=subprocess.DEVNULL,
        capture_output=True, text=True, timeout=90,
    )
    return result.returncode, result.stdout, result.stderr


def replace_preserving_date(file, old, new):
    before = file.stat().st_mtime_ns
    text = file.read_text()
    if text.count(old) != 1:
        raise AssertionError(f"expected one {old!r} in {file}")
    file.write_text(text.replace(old, new))
    os.utime(file, ns=(before, before))


def artifacts(result):
    """Keep the diagnostics and read Cargo's paths before another build runs."""
    code, out, err = result
    messages = []
    app = made = None
    for line in out.splitlines():
        event = json.loads(line)
        if event["reason"] == "compiler-message":
            messages.append(event["message"]["rendered"])
        elif event["reason"] == "compiler-artifact" and event["target"]["name"] == "app":
            app = Path(event["executable"])
        elif event["reason"] == "build-script-executed":
            made = Path(event["out_dir"]) / "made"
    if not code and (not app or not made):
        raise AssertionError(f"Cargo did not report the app and its generated input {result!r}")
    return (code, "".join(messages), err), app, made


class History:
    def __init__(self, base, jato):
        self.base = base
        self.jato = jato
        (base / "tmp").mkdir()
        self.env = environment(base)
        # Both checkouts use one store. Exercise each command's default policy.
        self.settings = dict(
            JATO_CACHE_DIR=str(base / "cache"),
            JATO_BUSY="0",
            JATO_STAMPS_MB="4",
        )
        for key in ("JATO_STORAGE", "JATO_NOTES"):
            if key in os.environ:
                self.settings[key] = os.environ[key]
        self.seen = set()
        self.step = 0
        self.current = "preparing project"
        self.work = base / "first"
        for path, text in PROJECT.items():
            file = self.work / path
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_text(text)
        (self.work / "leaf/tool").chmod(0o755)
        (self.work / "app/macro_file").chmod(0o644)

    def git(self, *args):
        git = ["git", "-c", "user.name=Jato", "-c", "user.email=jato@example.invalid"]
        code, _, err = invoke(self.work, self.env, [*git, *args])
        if code:
            raise AssertionError(f"git {args!r} failed {err}")

    def compare(self, why, command="build -p app", *, mode="dev", fails=False, warning=None):
        self.step += 1
        self.current = f"{self.step} ({self.work.name}) {why}, jato {mode} {command}"
        args = (command or "build").split()
        args.insert(1, "-q")
        if command and args[0] == "build":
            args.append("--message-format=json")
        with tempfile.TemporaryDirectory(dir=self.base) as fresh:
            copy = Path(fresh) / "src"
            shutil.copytree(self.work, copy, ignore=shutil.ignore_patterns("target", ".git"))
            target = Path(fresh) / "target"
            plain = dict(
                self.env, TMPDIR=fresh, CARGO_HOME=str(Path(fresh) / "cargo"),
                CARGO_TARGET_DIR=str(target),
            )
            env = dict(self.env, **self.settings)
            ordinary = self.base / "ordinary"
            if mode == "cargo":
                env["CARGO_TARGET_DIR"] = str(ordinary)
            else:
                # The script and procedural macro read these directly.
                # COMPILE_INPUT is covered by env! and the probe runs live.
                env["JATO_KEY_ENV"] = "SCRIPT_INPUT,MACRO_INPUT"
            actual = [self.jato, mode, *(args if command else args[1:])]
            # Only the reference runs concurrently. Finish both commands before
            # the next edit so that the managed checkout sees one history.
            with ThreadPoolExecutor(max_workers=1) as worker:
                cargo = worker.submit(invoke, copy, plain, ["cargo", *args])
                result = invoke(self.work, env, actual)
                expected = cargo.result()
            if bool(expected[0]) != fails or (warning and warning not in expected[2]):
                raise AssertionError(f"unexpected Cargo result {expected!r}")
            if command and args[0] == "build":
                expected, plain_app, _ = artifacts(expected)
                result, app, made = artifacts(result)
            self.check(expected, result, copy, args[0] == "test")
            if (copy / "Cargo.lock").read_bytes() != (self.work / "Cargo.lock").read_bytes():
                raise AssertionError("Cargo.lock differs")
            if command and args[0] == "build" and not fails:
                # Run exactly what this command made. A later 'run' could repair it.
                if mode == "cargo" and app != ordinary / "debug/app":
                    raise AssertionError(f"ignored Cargo's target directory {app}")
                if mode == "dev" and (app.parent.name != "jato-dev" or app.is_relative_to(self.work)):
                    raise AssertionError(f"expected a private development build, found {app}")
                expected = invoke(copy, plain, [plain_app])
                result = invoke(self.work, env, [app])
                self.check(expected, result, copy)
                return made

    def check(self, expected, result, copy, test=False):
        code, out, err = expected
        actual, stdout, stderr = result
        if test:
            # A cached success could have the right status and all the right
            # fixture output. Require a new witness even for identical tests.
            witness = re.match(r"live=(\d+)\n", stdout)
            if not witness or witness[1] in self.seen:
                raise AssertionError(f"test did not run again {result!r}")
            self.seen.add(witness[1])
            stdout = stdout[witness.end():]
            out = re.sub(r"^live=\d+\n", "", out)
        expected = (
            code, out.replace(str(copy), str(self.work)), err.replace(str(copy), str(self.work))
        )
        if expected != (actual, stdout, stderr):
            raise AssertionError(f"Cargo {expected!r}\nJato  {(actual, stdout, stderr)!r}")

    def play(self, seed):
        first = self.work
        self.compare("empty")
        self.compare("with Cargo.lock")
        made = self.compare("unchanged")

        # A runnable executable alone cannot show whether include_str!'s
        # prerequisite was put back. Damage it in place, then remove it.
        if not made.resolve().is_relative_to(self.base.resolve()):
            raise AssertionError(f"generated file outside the fixture {made}")
        before = made.read_bytes()
        replace_preserving_date(made, "v1 ", "v0 ")
        self.compare("damaged generated input")
        if made.read_bytes() != before:
            raise AssertionError(f"{made} still damaged")
        made.unlink()
        self.compare("missing generated input")
        if made.read_bytes() != before:
            raise AssertionError(f"{made} restored with different contents")

        self.compare("ordinary target", mode="cargo")
        self.compare("ordinary settings", "check --workspace", mode="cargo")
        self.git("init", "-q")
        self.git("add", "-A")
        self.git("commit", "-qm", "first")
        # No message-format override here. Dev can share the first Git build,
        # including when the first worktree was the only one at the time.
        self.compare("default build", "")
        self.compare("first Git checkout", "run -p app")
        second = self.base / "second copy"
        self.git("worktree", "add", "-q", "--detach", second)

        lib = first / "leaf/src/lib.rs"
        original = lib.read_text()
        lib.write_text(original + "fn unused_first() {}\n")
        self.compare("new warning", "check --workspace", warning="unused_first")
        self.compare("unchanged warning", "check --workspace")
        replace_preserving_date(lib, "unused_first", "unused_other")
        self.compare("changed warning", "check --workspace", warning="unused_other")
        lib.write_text(original)
        self.compare("warning gone", "check --workspace")

        self.compare("build after check")
        replace_preserving_date(lib, "one ", "two ")
        self.compare("backdated library edit")
        main = first / "app/src/main.rs"
        message = main.read_text()
        main.write_text(message + 'compile_error!("broken app");\n')
        self.compare("broken app", fails=True)
        self.compare("broken app in ordinary target", mode="cargo", fails=True)
        replace_preserving_date(lib, "two ", "six ")
        self.compare("library rebuilt before failure", fails=True)
        main.write_text(message)
        self.compare("repaired app")
        self.compare("repaired app in ordinary target", mode="cargo")
        self.compare("smaller selection", "check -p leaf")
        self.compare("enable feature", "build --workspace --features app/extra")
        self.compare("disable feature", "run -p app")

        edits = [
            "script", "input", "mode", "new file", "tool", "version",
            "SCRIPT_INPUT", "COMPILE_INPUT", "CARGO_PROFILE_DEV_DEBUG_ASSERTIONS",
        ]
        random.Random(seed).shuffle(edits)
        leaf = first / "leaf"
        for edit in edits:
            if edit == "script":
                replace_preserving_date(leaf / "build.rs", "v1 ", "v2 ")
            elif edit == "input":
                replace_preserving_date(leaf / "input", "first", "other")
            elif edit == "mode":
                (leaf / "input").chmod(0o755)
            elif edit == "new file":
                (leaf / "optional").write_text("present")
            elif edit == "tool":
                replace_preserving_date(leaf / "tool", "alpha", "bravo")
            elif edit == "version":
                replace_preserving_date(leaf / "Cargo.toml", "0.1.0", "0.2.0")
            else:
                self.env[edit] = "false" if edit.startswith("CARGO_") else "changed"
            self.compare(edit)
        (leaf / "optional").unlink()
        self.compare("file gone")

        # No env! or rerun-if-env-changed for this lookup from inside rustc.
        macros = "build -p app --features read_env"
        self.compare("procedural macro", macros)
        self.env["MACRO_INPUT"] = "changed"
        self.compare("procedural macro environment", macros)
        (first / "app/macro_file").chmod(0o600)
        self.compare("procedural macro checks group and other permissions", macros)

        # Compare the real process and its output even when the code is
        # unchanged. tests/test_history.rs exercises incremental selection.
        test = "test -p app --test probe -- --nocapture"
        for mode in ("dev", "cargo"):
            self.compare("test", test, mode=mode)
            self.compare("same test", test, mode=mode)
            self.env["PROBE_MODE"] = "fail"
            self.compare("failing test", test, mode=mode, fails=True)
            self.env["PROBE_MODE"] = "pass"
            self.compare("passing test again", test, mode=mode)
        self.compare("program exit", "run -p app -- 37", fails=True)
        self.compare("program exit", "run -p app -- 37", mode="cargo", fails=True)

        # Put every source back with its old time, leaving all managed files.
        self.env = environment(self.base)
        shutil.copytree(second, first, dirs_exist_ok=True, ignore=shutil.ignore_patterns(".git"))
        self.compare("undo")
        self.work = second
        self.compare("default build in second worktree", "")
        (second / "app/checkout").write_text("second")
        self.compare("second checkout", "run -p app")
        replace_preserving_date(second / "leaf/input", "first", "third")
        self.compare("only second changed", "run -p app")
        self.work = first
        self.compare("first checkout again", "run -p app")


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    repo = Path(__file__).resolve().parents[1]
    target = Path(os.environ.get("CARGO_TARGET_DIR", repo / "target"))
    parser.add_argument("--jato", type=Path, default=target / "debug/jato")
    parser.add_argument("--seed", type=int, action="append", help="repeat to try several histories")
    args = parser.parse_args()
    for seed in args.seed or [1]:
        with tempfile.TemporaryDirectory(prefix="jato-history-") as scratch:
            history = History(Path(scratch), args.jato.absolute())
            try:
                history.play(seed)
            except (AssertionError, OSError, ValueError, subprocess.TimeoutExpired) as error:
                keys = ("RUSTUP_TOOLCHAIN", "JATO_NOTES", "JATO_STORAGE")
                replay = ["env"] + [f"{k}={os.environ[k]}" for k in keys if k in os.environ]
                replay += [sys.executable, __file__, "--jato", str(history.jato), "--seed", str(seed)]
                sys.exit(f"step {history.current}\n{error}\nrepeat with {shlex.join(replay)}")
            print(f"seed {seed} matched Cargo for {history.step} commands", flush=True)


if __name__ == "__main__":
    main()
