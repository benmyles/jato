#!/usr/bin/env python3
"""Compare incremental reuse across branches with different Unicode tables."""
import argparse
from multiprocessing.pool import ThreadPool
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile
import time

OLD = "4226f214c56e584304520adb9080bcc4c792390e"
NEW = "fde4946d4a3cb367338a21493ec91ec7106a12b4"
STATES = [(OLD, 0), (NEW, 0), (OLD, 1), (NEW, 2)]
COUNTERS = ("hit", "miss", "state_given", "state_variant_saved", "state_older_given", "state_clone_bytes", "state_warm_given")


def git(root, *args):
    return subprocess.check_output(["git", *args], cwd=root)


def make_project(repo, source):
    repo.mkdir()
    git(repo, "init", "-q")
    git(repo, "config", "user.name", "Jato benchmark")
    git(repo, "config", "user.email", "bench@invalid")
    (repo / ".gitignore").write_text("/target/\n")
    (repo / "Cargo.toml").write_text(
        '[workspace]\nmembers=["regex-syntax"]\n[workspace.package]\ninclude=["/**"]\n'
        '[package]\nname="smoke"\nversion="0.1.0"\nedition="2021"\n'
        '[dependencies]\nregex-syntax={path="regex-syntax"}\n'
    )
    (repo / "src").mkdir()
    (repo / "src/main.rs").write_text(
        'fn main() { let count = (0..=0x10ffff).filter_map(char::from_u32)'
        '.filter(|c| regex_syntax::is_word_character(*c)).count();'
        ' println!("{count} {}", regex_syntax::benchmark_tag()); }'
    )
    commits = []
    for ref, marker in STATES:
        package = repo / "regex-syntax"
        if package.exists():
            shutil.rmtree(package)
        with tarfile.open(fileobj=io.BytesIO(git(source, "archive", ref, "regex-syntax"))) as archive:
            archive.extractall(repo, filter="data")
        with (package / "src/lib.rs").open("a") as src:
            src.write(f"\n/// Benchmark edit.\npub fn benchmark_tag() -> u32 {{ {marker} }}\n")
        subprocess.run(["cargo", "generate-lockfile", "--offline"], cwd=repo, check=True, capture_output=True)
        git(repo, "add", "-A")
        git(repo, "commit", "-qm", f"{ref} edit {marker}")
        commits.append(git(repo, "rev-parse", "HEAD").decode().strip())
    return commits


def lane(command, env, work, label):
    def counters():
        if label == "cargo":
            return {}
        data = subprocess.check_output([command, "stats", "--json"], cwd=work, env=env)
        return json.loads(data)["counters"]

    before = counters()
    load = os.getloadavg()[0]
    start = time.monotonic()
    with tempfile.TemporaryFile() as log:
        with subprocess.Popen([command, "build", "--offline", "--locked", "-j", "3"],
                              cwd=work, env=env, stdout=log, stderr=log) as child:
            _, status, usage = os.wait4(child.pid, 0)
            child.returncode = os.waitstatus_to_exitcode(status)
            if child.returncode:
                log.seek(0)
                raise RuntimeError(log.read().decode(errors="replace"))
    elapsed = time.monotonic() - start
    output = subprocess.check_output([work / "target/debug/smoke"], cwd=work).decode().strip()
    after = counters()
    return dict(seconds=elapsed, cpu=usage.ru_utime + usage.ru_stime, load1=load, output=output,
                counters={k: after.get(k, 0) - before.get(k, 0) for k in COUNTERS})


def main():
    args = argparse.ArgumentParser(description=__doc__)
    args.add_argument("--regex", required=True, type=Path, help="local clone of rust-lang/regex with the two revisions")
    args.add_argument("--baseline", required=True, type=Path, help="previous Jato binary")
    args.add_argument("--candidate", required=True, type=Path)
    args.add_argument("--runs", type=int, default=3)
    args.add_argument("--scratch", type=Path, default=Path("/var/tmp"))
    args.add_argument("--defaults", action="store_true", help="include whole builds and normal recording policies")
    args.add_argument("--warm-merge", action="store_true",
                      help="build each revision, then merge the edited update into the first populated target")
    args.add_argument("--baseline-opt-in", action="store_true",
                      help="enable JATO_ACCELERATE on the baseline binary as well")
    options = args.parse_args()
    binaries = {"cargo": shutil.which("cargo"), "baseline": options.baseline.resolve(),
                "candidate": options.candidate.resolve()}
    registry = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo")) / "registry"
    rows = []
    with tempfile.TemporaryDirectory(dir=options.scratch) as private:
        root = Path(private)
        repo = root / "project"
        commits = make_project(repo, options.regex)
        base = {k: v for k, v in os.environ.items() if not k.startswith("JATO_") and k not in {
            "CARGO_TARGET_DIR", "CARGO_BUILD_BUILD_DIR", "RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS",
            "RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER",
        }}
        base.update(CARGO_INCREMENTAL="1", CARGO_PROFILE_DEV_OPT_LEVEL="2")
        if not options.defaults:
            base.update(JATO_STATE_MIN_MS="0", JATO_WHOLE_BUILDS="0", JATO_BUSY="0",
                        JATO_EDIT_WINDOW="0", JATO_KEEP_FOR="0")
        for label in binaries:
            home = root / f"{label}-cargo"
            home.mkdir()
            (home / "registry").symlink_to(registry.resolve(), target_is_directory=True)
        for run in range(options.runs):
            sequence = (0, 1, 3) if options.warm_merge else range(len(commits))
            for step, source in enumerate(sequence):
                warm = options.warm_merge and step == 2
                destination = 0 if warm else step
                checkouts = {label: root / f"{label}-{run}-{destination}" for label in binaries}
                for work in checkouts.values():
                    if warm:
                        git(work, "checkout", "-q", "--detach", commits[source])
                    else:
                        git(repo, "worktree", "add", "-q", "--detach", str(work), commits[source])
                with ThreadPool(processes=len(binaries)) as pool:
                    pending = []
                    for label, command in binaries.items():
                        work = checkouts[label]
                        env = dict(base, CARGO_HOME=str(root / f"{label}-cargo"),
                                   JATO_CACHE_DIR=str(root / f"{label}-{run}-cache"),
                                   JATO_ACCELERATE="1" if label == "candidate" or (label == "baseline" and options.baseline_opt_in) else "0")
                        pending.append((label, pool.apply_async(lane, (command, env, work, label))))
                    for label, future in pending:
                        rows.append(dict(contender=label, run=run, step=step, **future.get()))
                outputs = {row["output"] for row in rows[-len(binaries):]}
                expected = f"{144667 if STATES[source][0] == OLD else 162226} {STATES[source][1]}"
                if outputs != {expected}:
                    raise ValueError(f"step {step + 1} returned {outputs}, expected {expected}")
    print(json.dumps(rows, indent=2))


if __name__ == "__main__":
    main()
