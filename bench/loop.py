#!/usr/bin/env python3
"""Measure the same small edits in a Rust workspace and a Go module."""

import argparse
import json
import os
from pathlib import Path
import platform
import shutil
import statistics
import subprocess
import tempfile
import time

from cargo_output import executable, test_counts


def positive(value):
    if int(value) < 1:
        raise argparse.ArgumentTypeError("expected a positive integer")
    return int(value)


def tool(name):
    found = shutil.which(name)
    if not found:
        raise argparse.ArgumentTypeError(f"cannot find {name}")
    # Resolving a rustup link changes which program runs.
    return Path(found).absolute()


def write(path, contents):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(contents + "\n")


class Project:
    def __init__(self, base, args, rust):
        self.rust = rust
        self.name = "jato" if rust else "go"
        self.tool = args.jato if rust else args.go
        self.mode = args.mode
        self.n = args.libs
        root = base / self.name
        self.workspace = root / "repo"
        self.workspace.mkdir(parents=True)
        self.binary = root / ("target/debug/loopbench" if rust else "program")
        self.env = os.environ.copy()
        for key in list(self.env):
            if key.startswith("JATO_") or key in (
                "CARGO", "CARGO_INCREMENTAL", "CARGO_BUILD_TARGET_DIR", "CARGO_BUILD_BUILD_DIR",
                "CARGO_MAKEFLAGS", "RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER", "MAKEFLAGS",
            ):
                self.env.pop(key)
        self.env.update(
            CARGO_TARGET_DIR=str(root / "target"), CARGO_NET_OFFLINE="true",
            CARGO_BUILD_JOBS=str(args.jobs), JATO_CACHE_DIR=str(root / "cache"),
            JATO_JOBS=str(args.jobs), JATO_STAMPS_MB="128", JATO_MIN_FREE="0",
        )
        if rust:
            if self.mode == "dev":
                self.env.pop("CARGO_TARGET_DIR")
            self.version = self.run([self.tool, "--version"]).stdout.strip()
            self.compiler = self.run(["rustc", "--version"]).stdout.strip()
            package = "[package]\nname='{}'\nversion='0.1.0'\nedition='2021'\n"
            for i in range(self.n):
                write(self.workspace / f"p{i}/Cargo.toml", package.format(f"p{i}"))
            deps = "".join(f"p{i}={{path='p{i}'}}\n" for i in range(self.n))
            write(self.workspace / "Cargo.toml", package.format("loopbench") +
                  "[workspace]\nmembers=['p*']\nresolver='2'\n[dependencies]\n" + deps)
        else:
            self.env.update(
                GOFLAGS=f"-p={args.jobs}", GOMAXPROCS=str(args.jobs), CGO_ENABLED="0",
                GOCACHE=str(root / "cache"), GOMODCACHE=str(root / "modules"),
                GOENV="off", GOWORK="off", GOTOOLCHAIN="local", GOTELEMETRY="off",
                GOPROXY="off", GOSUMDB="off", GOPATH=str(root / "gopath"),
                HOME=str(root), XDG_CONFIG_HOME=str(root / "config"),
            )
            self.version = self.run([self.tool, "version"]).stdout.strip()
            write(self.workspace / "go.mod", "module example.invalid/loop\ngo 1.22")
            # Rust distributes a built standard library. Measure the Go
            # preparation separately, before writing any of the packages.
            write(self.workspace / "main.go", 'package main\nimport "fmt"\nfunc main(){fmt.Println(0)}')
            write(self.workspace / "main_test.go",
                  'package main\nimport "testing"\nfunc TestSeed(t *testing.T){}')
            start = time.perf_counter()
            self.run([self.tool, "test", "."])
            self.run([self.tool, "build", "-o", root / "seed", "."])
            self.prepare = time.perf_counter() - start
        for i in range(self.n):
            self.library(i, i)
        self.program("0")
        self.expect(0, 0)
        if rust:
            self.run(["cargo", "generate-lockfile", "--offline"])
        self.run(["git", "init", "-q"])
        self.run(["git", "add", "."])
        self.run(["git", "-c", "user.name=Loop", "-c", "user.email=loop@example.invalid",
                  "-c", "commit.gpgsign=false", "commit", "-qm", "Initial sources"])

    def run(self, argv, expect_error=False):
        result = subprocess.run(argv, cwd=self.workspace, env=self.env, timeout=600,
                                capture_output=True, text=True, errors="replace")
        if (result.returncode == 0) == expect_error:
            raise RuntimeError((argv, result.returncode, result.stderr[-800:], result.stdout[-800:]))
        return result

    def library(self, i, value):
        if self.rust:
            write(self.workspace / f"p{i}/src/lib.rs", f"pub fn value() -> i32 {{ {value} }}")
        else:
            write(self.workspace / f"p{i}/part.go", f"package p{i}\nfunc Value() int {{ return {value} }}")

    def program(self, term):
        if self.rust:
            total = " + ".join(f"p{i}::value()" for i in range(self.n))
            write(self.workspace / "src/main.rs", f"fn total() -> i32 {{ {total} + {term} }}\n"
                  'fn main() { println!("{}", total()); }\n'
                  '#[test] fn known() { assert_eq!(total(), include!("expected.in")); }')
        else:
            imports = "".join(f'"example.invalid/loop/p{i}"\n' for i in range(self.n))
            total = " + ".join(f"p{i}.Value()" for i in range(self.n))
            write(self.workspace / "main.go", f'package main\nimport (\n"fmt"\n{imports})\n'
                  f"func total() int {{ return {total} + {term} }}\nfunc main() {{ fmt.Println(total()) }}")

    def expect(self, term, first):
        self.value = str(self.n * (self.n - 1) // 2 + term + first)
        if self.rust:
            write(self.workspace / "src/expected.in", self.value)
        else:
            write(self.workspace / "main_test.go", 'package main\nimport "testing"\n'
                  f'func TestKnown(t *testing.T){{if total()!={self.value}{{t.Fatal(total())}}}}')

    def measure(self, action, phase):
        broken = phase == "error"
        if self.rust:
            cmd = {
                "build": ["build", "-q", "-p", "loopbench"],
                "run": ["run", "-q", "-p", "loopbench"],
                "test": ["test", "-q", "-p", "loopbench", "--bin", "loopbench", "known", "--", "--exact"],
                "check": ["check", "-q", "-p", "loopbench"],
            }[action]
            cmd.insert(0, self.mode)
            if action == "build" and self.mode == "dev":
                cmd.append("--message-format=json")
        else:
            cmd = {"run": ["run", "."], "test": ["test", "-run", "^TestKnown$", "."]}.get(
                action, ["build", "-o", self.binary, "."])
        load = os.getloadavg()[0]
        start = time.perf_counter_ns()
        result = self.run([self.tool, *cmd], broken)
        ms = (time.perf_counter_ns() - start) / 1e6
        sample = dict(tool=self.name, ms=round(ms, 3), load=round(load, 2), status=result.returncode)
        if self.rust and action == "check":
            if broken and not any(code in result.stderr for code in ("E0277", "E0308")):
                raise RuntimeError(result.stderr)
        elif broken:
            if "mismatched types" not in result.stderr and "cannot convert" not in result.stderr:
                raise RuntimeError(result.stderr)
        elif action == "test" and self.rust:
            passed, skipped = test_counts(result.stdout, result.stderr,
                                          allow_skips=self.mode == "dev" and phase == "warm")
            if passed + skipped != 1:
                raise RuntimeError((result.stdout, result.stderr))
            sample.update(tests_passed=passed, test_binaries_skipped=skipped)
        elif action == "test":
            if not any(line.split()[:2] == ["ok", "example.invalid/loop"] for line in result.stdout.splitlines()):
                raise RuntimeError(result.stdout)
        else:
            if self.rust and action == "build" and self.mode == "dev":
                self.binary = executable(result.stdout.splitlines(), "loopbench")
            output = result.stdout if action == "run" else self.run([self.binary]).stdout
            if output.strip() != self.value:
                raise RuntimeError((self.name, output, self.value))
        return sample


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--jato", default="jato", type=tool)
    parser.add_argument("--mode", choices=("cargo", "dev"), default="cargo")
    parser.add_argument("--go", default="go", type=tool)
    parser.add_argument("--libs", default=12, type=positive)
    parser.add_argument("--runs", default=5, type=positive)
    parser.add_argument("--jobs", default=2, type=positive)
    parser.add_argument("--scratch", default=os.environ.get("TMPDIR"))
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(dir=args.scratch, prefix="jato-loop-") as tmp:
        root = Path(tmp).resolve()
        projects = [Project(root, args, rust) for rust in (True, False)]
        rust, go = projects
        samples = []
        medians = {}

        def pair(phase, action, iteration):
            name = f"{phase}/{action}"
            row = medians.setdefault(name, {})
            # Alternate within every repeated comparison.
            order = projects if iteration % 2 == 0 else reversed(projects)
            for position, project in enumerate(order):
                sample = project.measure(action, phase)
                samples.append(dict(phase=phase, action=action, iteration=iteration,
                                    first=position == 0, **sample))
                row.setdefault(project.name, []).append(sample["ms"])

        for i in range(args.runs + 1):
            for action in ("build", "run", "test", "check"):
                pair("warm" if i else "first", action, i)
            if not i:
                continue
            for p in projects:
                p.program('"bad"')
            pair("error", "check", i)
            for p in projects:
                p.program(str(2 * i - 1))
                p.expect(2 * i - 1, i - 1)
            pair("fixed", "check", i)
            # Go diagnoses a file by building it. Make a separate edit
            # so neither runner starts with this compilation cached.
            for p in projects:
                p.program(str(2 * i))
                p.expect(2 * i, i - 1)
            for action in ("run", "test"):
                pair("program", action, i)
            for p in projects:
                p.library(0, i)
                p.expect(2 * i, i)
            for action in ("build", "test", "check"):
                pair("library", action, i)

        report = dict(jato=rust.version, mode=args.mode, rustc=rust.compiler, go=go.version, host=platform.platform(),
                      processors=os.cpu_count(), libs=args.libs, jobs=args.jobs, runs=args.runs,
                      go_prepare_seconds=go.prepare,
                      median_ms={k: {tool: statistics.median(values) for tool, values in row.items()}
                                 for k, row in medians.items()}, samples=samples)
        print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
