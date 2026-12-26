#!/usr/bin/env python3
"""Random edits and commands in checkouts that share a cache.

The sources are generated from a small state, and the state says what the
program has to print, which warnings a command has to show and whether it has
to fail. So nothing is built a second time for comparison. The workspace has
what Jato finds hardest: a build script that replaces files it has read, one
that runs a Cargo of its own, a procedural macro that reads a file.

    python3 tests/random_builds.py --seed 1 --steps 100
    python3 tests/random_builds.py --shrink DIR/steps.json

A run is a list of steps, written to steps.json before the first is taken. With
--shrink the list of a run that went wrong is cut down to the steps it takes.
"""

import argparse
import copy
import json
import os
import random
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time

CRATES = ["app", "user", "plain", "scripted", "carried", "mac"]
BELOW = {
    "app": ["app", "user", "plain", "scripted", "carried", "mac"],
    "user": ["user", "plain", "scripted", "carried", "mac"],
    "plain": ["plain"],
    "scripted": ["scripted"],
    "carried": ["carried"],
    "mac": ["mac"],
}
FIRST = {
    "app": {"v": 0, "warn": 0, "lint": 0, "bad": 0},
    "user": {"v": 0, "warn": 0, "lint": 0, "bad": 0, "table": 0},
    "plain": {"v": 0, "warn": 0, "lint": 0, "bad": 0},
    "scripted": {"warn": 0, "lint": 0, "bad": 0, "input": 0, "script": 0, "says": 0},
    "carried": {"warn": 0, "bad": 0, "script": 0, "below": 0},
    "mac": {"v": 0, "bad": 0},
    "inner": {"v": 0, "leaf": 0, "data": 0, "bad": 0},
}

SCRIPTED = """use std::io::{Read, Seek, Write};
// Script SCRIPT.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=input.txt");
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let input = std::fs::read_to_string("input.txt").unwrap();
    let (value, says) = input.trim().split_once(' ').unwrap();
    // Opened for update, as `zig cc` opens its lists of headers.
    let mut list = std::fs::OpenOptions::new()
        .read(true).write(true).create(true).truncate(false)
        .open(out.join("list.txt")).unwrap();
    let mut had = String::new();
    list.read_to_string(&mut had).unwrap();
    if had != value {
        list.rewind().unwrap();
        list.set_len(0).unwrap();
        list.write_all(value.as_bytes()).unwrap();
    }
    // Read, and then replaced by another file.
    let state = out.join("state.txt");
    let runs = std::fs::read_to_string(&state).map_or(0, |s| s.len());
    std::fs::write(out.join("state.new"), "x".repeat(runs % 5 + 1)).unwrap();
    std::fs::rename(out.join("state.new"), &state).unwrap();
    std::fs::write(out.join("made.rs"), format!("pub const MADE: &str = {value:?};\\n")).unwrap();
    println!("cargo:rustc-env=SCRIPTED={value}.SCRIPT");
    if says == "1" {
        println!("cargo:warning=scripted has {value} to say");
    }
}
"""

CARRIED = """use std::path::PathBuf;
use std::process::Command;
// Script SCRIPT.
fn main() {
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let inner = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("../inner");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=RANDOM_CACHE_HOME");
    for file in ["Cargo.toml", "src/main.rs", "leaf/Cargo.toml", "leaf/build.rs", "leaf/data.txt", "leaf/src/lib.rs"] {
        println!("cargo:rerun-if-changed={}", inner.join(file).display());
    }
    let target = if BELOW {
        let profile = out.ancestors().find(|dir| dir.ends_with("debug")).unwrap();
        profile.parent().unwrap().join("carried")
    } else {
        out.join("nested")
    };
    let mut cargo = Command::new(std::env::var_os("CARGO").unwrap());
    cargo.args(["build", "-q", "--offline", "--manifest-path"]).arg(inner.join("Cargo.toml"));
    cargo.arg("--target-dir").arg(&target);
    for name in ["CARGO_BUILD_WARNINGS", "RUSTC_WORKSPACE_WRAPPER", "CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR"] {
        cargo.env_remove(name);
    }
    assert!(cargo.status().unwrap().success(), "the inner build failed");
    // A cache of the script's own, for every checkout.
    let home = PathBuf::from(std::env::var_os("RANDOM_CACHE_HOME").unwrap());
    std::fs::create_dir_all(home.join("carried").join("SCRIPT")).unwrap();
    let said = Command::new(target.join("debug/inner")).output().unwrap();
    std::fs::write(out.join("said.txt"), said.stdout).unwrap();
}
"""

MAC = """use proc_macro::TokenStream;
#[proc_macro]
pub fn version(_: TokenStream) -> TokenStream {
    "V_".parse().unwrap()
}
#[proc_macro]
pub fn table(_: TokenStream) -> TokenStream {
    let dir = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    std::fs::read_to_string(dir.join("table.txt")).unwrap().trim().parse().unwrap()
}
"""


def package(name, more=""):
    return f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2021"\n{more}'


def depends(*names, features=""):
    return "[dependencies]\n" + "".join(f'{n} = {{ path = "../{n}" }}\n' for n in names) + features


def locked(packages):
    """The lock file of packages that lie beside one another."""
    text = "# This file is automatically @generated by Cargo.\n# It is not intended for manual editing.\nversion = 4\n"
    for name in sorted(packages):
        text += f'\n[[package]]\nname = "{name}"\nversion = "0.1.0"\n'
        if packages[name]:
            text += "dependencies = [\n" + "".join(f' "{n}",\n' for n in sorted(packages[name])) + "]\n"
    return text


LOCKS = {
    "Cargo.lock": locked(
        {
            "app": ["plain", "user"],
            "user": ["plain", "scripted", "carried", "mac"],
            "plain": [],
            "scripted": [],
            "carried": [],
            "mac": [],
        }
    ),
    "inner/Cargo.lock": locked({"inner": ["leaf"], "leaf": []}),
}


def extras(name, state):
    """What a compiler or Clippy has something to say about."""
    text = ""
    if state.get("warn"):
        text += f"fn unused_{name}() {{}}\n"
    if state.get("lint"):
        text += f"pub fn lint_{name}(n: u32) -> u32 {{\n    return n + 1;\n}}\n"
    if state.get("bad"):
        text += f'compile_error!("bad_{name}");\n'
    return text


def sources(s):
    """Every file of a checkout in this state."""
    files = {
        "Cargo.toml": '[workspace]\nresolver = "2"\nmembers = ['
        + ", ".join(f'"{n}"' for n in CRATES)
        + ']\nexclude = ["inner"]\n',
        "app/Cargo.toml": package(
            "app", depends("user", "plain", features='[features]\nextra = ["user/extra"]\n')
        ),
        "app/src/main.rs": f'fn main() {{\n    println!("app={s["app"]["v"]} {{}}", user::all());\n'
        "    assert!(plain::PLAIN < std::hint::black_box(1000));\n}\n" + extras("app", s["app"]),
        "user/Cargo.toml": package(
            "user", depends("plain", "scripted", "carried", "mac", features="[features]\nextra = []\n")
        ),
        "user/src/lib.rs": "pub fn all() -> String {\n    format!(\n"
        f'        "user={s["user"]["v"]} extra={{}} plain={{}} made={{}} said={{}} mac={{}} table={{}}",\n'
        '        cfg!(feature = "extra"),\n        plain::PLAIN,\n        scripted::all(),\n'
        "        carried::SAID.trim(),\n        mac::version!(),\n        mac::table!(),\n    )\n}\n"
        'pub const TABLE: &str = include_str!("../table.txt");\n'
        + extras("user", s["user"])
        + "#[cfg(test)]\nmod tests {\n    #[test]\n    fn unit() {\n"
        '        println!("UNIT {}", crate::all());\n    }\n}\n',
        "user/table.txt": f'{s["user"]["table"]}\n',
        "user/tests/says.rs": '#[test]\nfn says() {\n    println!("TEST {}", user::all());\n}\n',
        "plain/Cargo.toml": package("plain"),
        "plain/src/lib.rs": f'pub const PLAIN: u32 = {s["plain"]["v"]};\n' + extras("plain", s["plain"]),
        "scripted/Cargo.toml": package("scripted"),
        "scripted/build.rs": SCRIPTED.replace("SCRIPT.", f'{s["scripted"]["script"]}.').replace(
            ".SCRIPT", f'.{s["scripted"]["script"]}'
        ),
        "scripted/input.txt": f'{s["scripted"]["input"]} {s["scripted"]["says"]}\n',
        "scripted/src/lib.rs": 'include!(concat!(env!("OUT_DIR"), "/made.rs"));\n'
        'pub fn all() -> String {\n    format!("{MADE}/{}", env!("SCRIPTED"))\n}\n'
        + extras("scripted", s["scripted"]),
        "carried/Cargo.toml": package("carried"),
        "carried/build.rs": CARRIED.replace("SCRIPT", str(s["carried"]["script"])).replace(
            "BELOW", "true" if s["carried"]["below"] else "false"
        ),
        "carried/src/lib.rs": 'pub const SAID: &str = include_str!(concat!(env!("OUT_DIR"), "/said.txt"));\n'
        + extras("carried", s["carried"]),
        "mac/Cargo.toml": package("mac", "[lib]\nproc-macro = true\n"),
        "mac/src/lib.rs": MAC.replace("V_", str(s["mac"]["v"])) + extras("mac", s["mac"]),
        "inner/Cargo.toml": package(
            "inner", '[dependencies]\nleaf = { path = "leaf" }\n[workspace]\nmembers = ["leaf"]\n'
        ),
        "inner/src/main.rs": f'fn main() {{\n    println!("inner={s["inner"]["v"]},{{}}", leaf::all());\n}}\n'
        + ('compile_error!("bad_inner");\n' if s["inner"]["bad"] else ""),
        "inner/leaf/Cargo.toml": package("leaf"),
        "inner/leaf/build.rs": "fn main() {\n"
        '    println!("cargo:rerun-if-changed=data.txt");\n'
        '    let data = std::fs::read_to_string("data.txt").unwrap();\n'
        '    println!("cargo:rustc-env=DATA={}", data.trim());\n}\n',
        "inner/leaf/data.txt": f'{s["inner"]["data"]}\n',
        "inner/leaf/src/lib.rs": "pub fn all() -> String {\n"
        f'    format!("leaf={s["inner"]["leaf"]},data={{}}", env!("DATA"))\n}}\n',
    }
    return files


def says(s, extra):
    """What `user::all` says in this state."""
    made = f'{s["scripted"]["input"]}/{s["scripted"]["input"]}.{s["scripted"]["script"]}'
    inner = f'inner={s["inner"]["v"]},leaf={s["inner"]["leaf"]},data={s["inner"]["data"]}'
    return (
        f'user={s["user"]["v"]} extra={"true" if extra else "false"} plain={s["plain"]["v"]} '
        f'made={made} said={inner} mac={s["mac"]["v"]} table={s["user"]["table"]}'
    )


COMMANDS = [
    ("build -p app", 6),
    ("build --workspace", 3),
    ("build -p app --features extra", 2),
    ("build -p plain", 1),
    ("check --workspace", 3),
    ("check -p app", 3),
    ("check -p user", 1),
    ("clippy --workspace", 3),
    ("clippy -p user", 1),
    ("clippy --workspace --all-targets", 2),
    ("test --workspace --no-run", 3),
    ("test -p user -- --nocapture", 3),
    ("test -p user --test says -- --nocapture", 2),
    ("run -q -p app", 5),
    ("run -q -p app --features app/extra", 1),
    ("diag --workspace", 1),
    ("diag -p user", 1),
]


def selected(command):
    match = re.search(r"-p (\w+)", command)
    return BELOW[match.group(1)] if match else CRATES


def actual_command(step):
    # Plain Cargo (with or without a compiler wrapper) has no diag
    # command. Judge its warning policy and output as the check it ran.
    command = step["command"]
    if step["how"] != "jato" and command.split()[0] == "diag":
        return "check" + command[4:]
    return command


class Bench:
    def __init__(self, where, jato, env, places, locks=True):
        self.where, self.jato, self.extra = where, jato, env
        self.places = places
        for at in range(len(places)):
            # Without them the first Cargo to come writes them.
            for name, text in LOCKS.items() if locks else ():
                path = os.path.join(self.root(at), name)
                os.makedirs(os.path.dirname(path), exist_ok=True)
                with open(path, "w") as file:
                    file.write(text)
        self.states = [copy.deepcopy(FIRST) for _ in places]
        self.disk = [{} for _ in places]
        self.times = [{} for _ in places]
        self.doubt = [False for _ in places]
        for at in range(len(places)):
            self.write(at, self.states[at], False)

    def root(self, at):
        return os.path.join(self.where, self.places[at], "ws")

    def target(self, at):
        # The second checkout has its target directory beside it.
        root = self.root(at)
        return root + "-target" if at == 1 else os.path.join(root, "target")

    def environment(self, at, step):
        env = {
            k: v
            for k, v in os.environ.items()
            if not k.startswith(("CARGO_", "JATO_", "RUSTC", "CLIPPY_"))
            and k not in ("CARGO", "RUSTFLAGS")
        }
        for name in ("CARGO_HOME",):
            if name in os.environ:
                env[name] = os.environ[name]
        env.update(
            CARGO_NET_OFFLINE="true",
            CARGO_TERM_COLOR="never",
            JATO_CACHE_DIR=os.path.join(self.where, "cache"),
            RANDOM_CACHE_HOME=os.path.join(self.where, "cache-home"),
            TMPDIR=os.path.join(self.where, "tmp"),
            JATO_LOG=os.path.join(self.where, "log"),
        )
        env.update(self.extra)
        if at == 1:
            env["CARGO_TARGET_DIR"] = self.target(at)
        if step.get("deny"):
            env["CARGO_BUILD_WARNINGS"] = "deny"
        if step["how"] == "wrapper":
            env["RUSTC_WRAPPER"] = self.jato
        return env

    def write(self, at, state, old):
        """Bring a checkout to a state as an editor would, or, where `old`
        says so, with the time a text had when it was there last."""
        want, root = sources(state), self.root(at)
        for name, text in want.items():
            if self.disk[at].get(name) == text:
                continue
            path = os.path.join(root, name)
            os.makedirs(os.path.dirname(path), exist_ok=True)
            with open(path, "w") as file:
                file.write(text)
            before = self.times[at].get((name, text))
            if old and before is not None:
                os.utime(path, ns=(before, before))
                self.doubt[at] = True
            self.times[at][(name, text)] = os.stat(path).st_mtime_ns
            self.disk[at][name] = text
        self.states[at] = state

    def take(self, step):
        """Do one step. Returns what was wrong with it."""
        at = step["at"]
        if at >= len(self.places):
            return None
        do = step["do"]
        if do == "edit":
            state = copy.deepcopy(self.states[at])
            state[step["crate"]][step["what"]] = step["to"]
            self.write(at, state, step.get("old"))
        elif do == "switch":
            self.write(at, copy.deepcopy(self.states[step["like"]]), False)
        elif do == "touch":
            path = os.path.join(self.root(at), step["file"])
            os.utime(path)
        elif do == "remove":
            self.remove(at, step["what"], step["pick"])
        elif do == "run":
            return self.run(at, step)
        return None

    def remove(self, at, what, pick):
        target = self.target(at)
        if what == "target":
            shutil.rmtree(target, ignore_errors=True)
            self.doubt[at] = False
            return
        found = []
        for dir, dirs, names in os.walk(target):
            for name in dirs if what == "nested" else names:
                if (
                    (what == "list" and name in ("list.txt", "state.txt", "said.txt", "made.rs"))
                    or (what == "info" and name == ".rustc_info.json")
                    or (what == "said" and name.startswith(("output", "stdout")))
                    or (what == "nested" and name in ("nested", "carried") and "incremental" not in dir)
                ):
                    found.append(os.path.join(dir, name))
        found.sort()
        if found:
            gone = found[pick % len(found)]
            shutil.rmtree(gone, ignore_errors=True) if os.path.isdir(gone) else os.remove(gone)
            # Cargo alone runs no script again for a file of its that is gone.
            self.doubt[at] |= what != "info"

    def run(self, at, step):
        words = actual_command(step).split()
        program = self.jato if step["how"] == "jato" else "cargo"
        log = os.path.join(self.where, "log")
        if os.path.exists(log):
            os.remove(log)
        started = time.time()
        child = subprocess.Popen(
            [program, *words],
            cwd=self.root(at),
            env=self.environment(at, step),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            errors="replace",
            umask=int(step.get("umask", "022"), 8),
            start_new_session=True,
        )
        if step.get("stop"):
            how, after = step["stop"]
            try:
                child.communicate(timeout=after)
            except subprocess.TimeoutExpired:
                os.killpg(child.pid, signal.SIGKILL if how == "kill" else signal.SIGINT)
                child.communicate()
                self.took = time.time() - started
                return None
        try:
            out, err = child.communicate(timeout=900)
        except subprocess.TimeoutExpired:
            os.killpg(child.pid, signal.SIGKILL)
            out, err = child.communicate()
            return f"stood still\n{out}\n{err}"
        self.took = time.time() - started
        self.out, self.err = out, err
        return self.judge(at, step, child.returncode, out, err)

    def judge(self, at, step, code, out, err):
        state, command = self.states[at], actual_command(step)
        # Cargo goes by the times of files. A text that came back with its
        # old time can be taken for the one compiled last by Cargo alone.
        if self.doubt[at] and step["how"] != "jato":
            return None
        names = selected(command)
        bad = [f"bad_{n}" for n in names if state[n].get("bad")]
        if "carried" in names and state["inner"]["bad"]:
            bad.append("bad_inner")
        clippy = command.startswith("clippy")
        warned = {f"unused_{n}" for n in names if state[n].get("warn")}
        linted = {f"lint_{n}" for n in names if state[n].get("lint")} if clippy else set()
        spoken = "scripted" in names and state["scripted"]["says"] == 1
        text = out + err
        if "panicked at" in text and "bad_inner" not in bad:
            return "something panicked"
        shown = set(re.findall(r"\bunused_\w+(?=`)", text))
        if clippy and not bad:
            # Clippy shows the line in the function and names the file.
            places = re.findall(r"unneeded `return` statement\n\s*--> (\w+)/", text)
            places = {f"lint_{name}" for name in places}
            if places - linted or (linted - places and not step.get("deny")):
                return f"lints shown for {sorted(places)} and wanted for {sorted(linted)}"
        # A quick check shows a warning and goes by no setting on them.
        denies = step.get("deny") and not command.startswith("diag")
        denied = denies and (warned or linted)
        fails = bool(bad) or bool(denied)
        if (code != 0) != fails:
            return f"exit {code}, but bad={bad} denied={sorted(warned | linted) if denies else 'no'}"
        if shown - warned:
            return f"warned of {sorted(shown - warned)}, which is not there"
        if bad:
            if "bad_inner" in bad and "the inner build failed" in text:
                return None
            return None if any(b in text for b in bad) else f"says nothing of {bad}"
        if denied:
            # Cargo stops at the first crate with something to say.
            return None if shown or linted else "says nothing of a warning"
        if warned - shown:
            return f"no word of {sorted(warned - shown)}"
        # A quick check runs no build script again whose record it has, and
        # `run -q` shows no lines of scripts.
        if (
            spoken != ("scripted has" in text)
            and not command.startswith("diag")
            and "-q" not in command.split()
        ):
            return f"the script's warning: wanted {spoken}"
        extra = "extra" in command
        want = f'app={state["app"]["v"]} {says(state, extra)}'
        if command.startswith("run") and out.strip() != want:
            return f"printed\n  {out.strip()}\nand not\n  {want}"
        if command.startswith("test") and "--nocapture" in command:
            found = re.findall(r"(?:TEST|UNIT) (user=.*)", out)
            wanted = 1 if "--test" in command else 2
            if [f for f in found if f != says(state, False)] or len(found) != wanted:
                return f"the tests printed\n  {found}\nand not\n  {says(state, False)}"
        if command.startswith("build") and "app" in names:
            said = subprocess.run(
                [os.path.join(self.target(at), "debug/app")], capture_output=True, text=True
            ).stdout.strip()
            if said != want:
                return f"the program prints\n  {said}\nand not\n  {want}"
        return None


def edits(rnd):
    """One edit of a source."""
    crate, what = rnd.choice(
        [(c, w) for c in FIRST for w in FIRST[c] for _ in range(1 if w in ("bad", "below") else 3)]
    )
    to = rnd.randrange(4) if what in ("v", "table", "input", "leaf", "data", "script") else rnd.randrange(2)
    if what == "bad" and rnd.random() < 0.5:
        to = 0
    return {"do": "edit", "crate": crate, "what": what, "to": to, "old": rnd.random() < 0.25}


def generate(seed, count, checkouts, plain, stops):
    rnd = random.Random(seed)
    steps = []
    broken = [set() for _ in range(checkouts)]
    commands = [c for c, weight in COMMANDS for _ in range(weight)]
    while len(steps) < count:
        at = rnd.randrange(checkouts) if rnd.random() < 0.5 else 0
        x = rnd.random()
        if broken[at] and x < 0.5:
            # Mend what is broken, so that most commands have something to do.
            crate = broken[at].pop()
            steps.append({"at": at, "do": "edit", "crate": crate, "what": "bad", "to": 0, "old": rnd.random() < 0.3})
        elif x < 0.38:
            step = {"at": at, **edits(rnd)}
            if step["what"] == "bad":
                (broken[at].add if step["to"] else broken[at].discard)(step["crate"])
            steps.append(step)
        elif x < 0.42 and checkouts > 1:
            like = rnd.randrange(checkouts)
            broken[at] = set(broken[like])
            steps.append({"at": at, "do": "switch", "like": like})
        elif x < 0.45:
            steps.append({"at": at, "do": "touch", "file": rnd.choice(sorted(sources(FIRST)))})
        elif x < 0.51:
            what = rnd.choice(["target", "list", "info", "said", "nested"])
            steps.append({"at": at, "do": "remove", "what": what, "pick": rnd.randrange(1000)})
        else:
            how = rnd.choices(["jato", "cargo", "wrapper"], [12, plain, 1])[0]
            step = {"at": at, "do": "run", "command": rnd.choice(commands), "how": how}
            if rnd.random() < 0.1:
                step["deny"] = True
            if rnd.random() < 0.1:
                step["umask"] = rnd.choice(["077", "002"])
            if stops and rnd.random() < 0.06:
                step["stop"] = [rnd.choice(["kill", "int"]), round(rnd.uniform(0.05, 4), 2)]
            steps.append(step)
    return steps


def told(step):
    if step["do"] == "run":
        marks = "".join(f" {k}={step[k]}" for k in ("deny", "umask", "stop") if k in step)
        return f"[{step['at']}] {step['how']} {step['command']}{marks}"
    rest = " ".join(f"{k}={v}" for k, v in step.items() if k not in ("at", "do"))
    return f"[{step['at']}] {step['do']} {rest}"


PLACES = ["one", "two/deeper", "three/down/the/road"]


def play(steps, where, args, env, loud):
    """Take the steps in an empty directory. Returns the first that went
    wrong and how."""
    shutil.rmtree(where, ignore_errors=True)
    os.makedirs(os.path.join(where, "tmp"))
    os.makedirs(os.path.join(where, "cache-home"))
    bench = Bench(where, args.jato, env, PLACES[: args.checkouts], args.locks)
    for number, step in enumerate(steps):
        wrong = bench.take(step)
        if loud and step["do"] == "run":
            how = decided(os.path.join(where, "log"))
            print(f"{number:4} {told(step)}: {bench.took:.1f} s {how}{' WRONG' if wrong else ''}", flush=True)
        if wrong:
            return number, wrong, bench
    return None, None, bench


def decided(log):
    """How Jato went about a command, in a word or two."""
    try:
        text = open(log, errors="replace").read()
    except OSError:
        return ""
    words = []
    for sign, word in [
        ("[cargo] hit", "hit"),
        ("resting on another", "rests"),
        ("continuing in-place", "in place"),
        ("starting from", "starts from"),
        ("from another command's up-to-date build", "keeps another's"),
        ("[cargo] not stored", "not stored"),
        ("[cargo] stored", "stored"),
        ("direct exec", "direct"),
        ("verified live binary", "live"),
    ]:
        if sign in text:
            words.append(word)
    why = re.search(r"\[cargo\] not stored: (.*)", text)
    return ", ".join(words) + (f": {why.group(1)[:300]}" if why else "")


def shrink(steps, args, env, where):
    """Leave out steps as long as the run still goes wrong."""
    number, wrong, _ = play(steps, where, args, env, False)
    if wrong is None:
        print("these steps go well")
        return steps
    steps = steps[: number + 1]
    print(f"{len(steps)} steps go wrong: {wrong.splitlines()[0]}", flush=True)
    size = max(1, len(steps) // 2)
    while True:
        at, shorter = 0, False
        while at < len(steps) - 1:
            fewer = steps[:at] + steps[min(at + size, len(steps) - 1) :]
            number, wrong, _ = play(fewer, where, args, env, False)
            if wrong is not None:
                steps, shorter = fewer[: number + 1], True
                print(f"{len(steps)} steps", flush=True)
            else:
                at += size
        if size == 1 and not shorter:
            break
        size = max(1, size // 2)
    return steps


def knows_denied_warnings(where, env):
    """Whether this Cargo follows `build.warnings`. An older one builds on."""
    os.makedirs(os.path.join(where, "src"), exist_ok=True)
    for name, text in {"Cargo.toml": package("probe") + "[workspace]\n", "src/lib.rs": "fn unused() {}\n"}.items():
        with open(os.path.join(where, name), "w") as file:
            file.write(text)
    env = {**os.environ, **env, "CARGO_BUILD_WARNINGS": "deny", "CARGO_TARGET_DIR": os.path.join(where, "target")}
    done = subprocess.run(["cargo", "check", "-q", "--offline"], cwd=where, env=env, capture_output=True, text=True)
    shutil.rmtree(where, ignore_errors=True)
    if "unused" not in done.stderr:
        sys.exit(f"no Cargo to try this with:\n{done.stderr}")
    return done.returncode != 0


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--jato", default=None, help="the program to try (target/debug/jato)")
    parser.add_argument("--seed", type=int, default=1)
    parser.add_argument("--steps", type=int, default=100)
    parser.add_argument("--checkouts", type=int, default=2, choices=(1, 2, 3))
    parser.add_argument("--plain", type=int, default=1, help="how often Cargo runs alone, out of 13 or so")
    parser.add_argument("--stops", action="store_true", help="end some commands in the middle")
    parser.add_argument("--no-locks", dest="locks", action="store_false", help="leave lock files to Cargo")
    parser.add_argument("--env", action="append", default=[], metavar="NAME=VALUE")
    parser.add_argument("--dir", default=None, help="where to work; removed first")
    parser.add_argument("--play", metavar="FILE", help="take the steps of this file")
    parser.add_argument("--shrink", metavar="FILE", help="cut the steps of this file down")
    args = parser.parse_args()
    here = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    built = os.path.join(os.environ.get("CARGO_TARGET_DIR", os.path.join(here, "target")), "debug/jato")
    args.jato = os.path.abspath(args.jato or built)
    env = {"JATO_EDIT_WINDOW": "0", "JATO_BUSY": "0", "JATO_KEEP_FOR": "0", "JATO_PUBLISH_EDITS": "0"}
    env.update(JATO_STAMPS_MB="4", JATO_ATTIC="0")
    env.update(pair.split("=", 1) for pair in args.env)
    where = os.path.abspath(args.dir or tempfile.mkdtemp(prefix="jato-random-"))
    denies = knows_denied_warnings(os.path.join(where, "probe"), env)
    listed = args.play or args.shrink
    if listed:
        kept = json.load(open(listed))
        steps, args.checkouts, args.locks = kept["steps"], kept["checkouts"], kept.get("locks", True)
    else:
        steps = generate(args.seed, args.steps, args.checkouts, args.plain, args.stops)
    if not denies:
        steps = [{name: step[name] for name in step if name != "deny"} for step in steps]
    os.makedirs(where, exist_ok=True)
    work = os.path.join(where, "work")
    if args.shrink:
        steps = shrink(steps, args, env, work)
    with open(os.path.join(where, "steps.json"), "w") as file:
        json.dump({"checkouts": args.checkouts, "locks": args.locks, "steps": steps}, file, indent=1)
    if args.shrink:
        for step in steps:
            print(" ", told(step))
        print(f"written to {where}/steps.json")
        return 0
    started = time.time()
    number, wrong, bench = play(steps, work, args, env, True)
    if wrong is None:
        print(f"seed {args.seed}: {len(steps)} steps, nothing wrong, {time.time() - started:.0f} s")
        if not args.dir:
            shutil.rmtree(where, ignore_errors=True)
        return 0
    print(f"step {number} went wrong: {told(steps[number])}\n{wrong}\n--- it said\n{bench.err[-6000:]}")
    print(f"--- the steps are in {where}/steps.json, the rest in {work}")
    return 1


if __name__ == "__main__":
    sys.exit(main())
