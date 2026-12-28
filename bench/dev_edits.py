#!/usr/bin/env python3
"""Compare live tests after a one-module edit with warm Cargo and dev builds.

Run with --before /path/to/previous/jato --jato /path/to/current/jato.
Each executable uses a private checkout, target, Cargo home and cache.
"""

import argparse
import os
from pathlib import Path
import resource
import statistics
import subprocess
import tempfile
import time


def project(root):
    src = root / "src"
    src.mkdir(parents=True)
    (root / "Cargo.toml").write_text("""[package]
name = "edits"
version = "0.1.0"
edition = "2021"

[profile.warm]
inherits = "dev"
opt-level = 0
lto = "off"
codegen-units = 16
debug = "line-tables-only"
split-debuginfo = "unpacked"
incremental = true
""")
    modules = []
    for module in range(24):
        name = f"part{module}"
        modules.append(name)
        lines = []
        for number in range(64):
            lines.append(f"#[inline(never)] pub fn f{number}(mut n: u64) -> u64 {{")
            for i in range(8):
                factor = 2 * (1 + i + 8 * number + 512 * module) + 1
                lines.append(f"n = n.wrapping_mul({factor}).rotate_left({i + 1});")
            lines.append("n }")
        calls = " ^ ".join(f"f{i}(n)" for i in range(64))
        lines.append(f"pub fn all(n: u64) -> u64 {{ {calls} }}")
        (src / f"{name}.rs").write_text("\n".join(lines))
    decls = "".join(f"mod {m};\n" for m in modules)
    work = " ^ ".join(f"{m}::all(n)" for m in modules)
    (src / "lib.rs").write_text(decls + f"""mod edit;
#[test] fn live() {{
    let n = std::hint::black_box(9);
    std::hint::black_box({work});
    let expected = std::fs::read_to_string("expected").unwrap();
    assert_eq!(edit::value().to_string(), expected);
}}
""")
    (src / "edit.rs").write_text("pub fn value() -> usize { 0 }")
    subprocess.run(["git", "init", "-q"], cwd=root, check=True)


def environment(base):
    env = {k: v for k, v in os.environ.items()
           if not k.startswith(("CARGO_", "JATO_", "RUSTC", "GIT_"))
           and k not in ("CARGO", "RUSTFLAGS")}
    env.update(CARGO_HOME=str(base / "cargo"), CARGO_BUILD_JOBS="3",
               CARGO_TARGET_DIR=str(base / "target"), CARGO_NET_OFFLINE="true",
               JATO_CACHE_DIR=str(base / "cache"), JATO_BUSY="0",
               JATO_STAMPS_MB="4", TMPDIR=str(base / "tmp"))
    (base / "tmp").mkdir()
    return env


def measure(root, env, command, number):
    # The first run warms the target. Subsequent edits change exactly one
    # module. An untracked runtime file independently checks every result.
    (root / "src/edit.rs").write_text(f"pub fn value() -> usize {{ {number} }}")
    (root / "expected").write_text(str(number))
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    start = time.monotonic()
    result = subprocess.run(command, cwd=root, capture_output=True,
                            env=dict(env, CODEX_TOOL_CALL_ID=f"edit-{number}"))
    elapsed = time.monotonic() - start
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    if result.returncode or b"1 passed" not in result.stdout:
        raise RuntimeError((command, result.stderr[-3000:], result.stdout[-1000:]))
    cpu = (after.ru_utime - before.ru_utime) + (after.ru_stime - before.ru_stime)
    return elapsed, cpu, (after.ru_oublock - before.ru_oublock) / 2048


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--before", type=Path, required=True)
    parser.add_argument("--jato", type=Path, required=True)
    parser.add_argument("--runs", type=int, default=5)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="dev-edits-") as temp:
        trials = {}
        for name, binary in [("before", args.before), ("dev", args.jato), ("cargo", None)]:
            base = Path(temp) / name
            root = base / "work"
            project(root)
            env = environment(base)
            subprocess.run(["cargo", "generate-lockfile"], cwd=root, env=env, check=True)
            cmd = ([binary.resolve(), "dev", "test"] if binary else
                   ["cargo", "test", "--profile", "warm"])
            cmd += ["--lib", "--locked", "-q", "--", "--nocapture", "--test-threads=1"]
            trials[name] = (root, env, cmd)
        samples = {name: [] for name in trials}
        order = list(trials)
        print("round mode wall_s cpu_s output_MiB")
        for i in range(args.runs + 1):
            for name in order:
                sample = measure(*trials[name], i)
                print(i, name, *(round(x, 3) for x in sample), flush=True)
                if i:
                    samples[name].append(sample)
            order = order[1:] + order[:1]
        for name, rows in samples.items():
            print("median", name, *(round(statistics.median(col), 3) for col in zip(*rows)))


if __name__ == "__main__":
    main()
