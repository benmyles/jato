#!/usr/bin/env python3
"""Start several builds of one project at the same moment.

Each build or check has its own project copy and target directory.
By default each build uses a distinct compiler setting to measure how
the builds share the machine. With --same-flags they can also reuse one
another's compilations. All builds of one contender share its store and
daemon, as they would on a developer's machine.

Reported per contender: seconds until the last build finished, processor
seconds used by all of them, the largest number of compilers running at
one moment, and the largest total resident memory of everything the
builds started (shared pages are counted once per process). Jato 0.22.40+
also reports cumulative index writer counters for each private cache.
Concurrent waits can overlap and exceed the elapsed time.
"""
import argparse
import json
import os
from pathlib import Path
import platform
import re
import resource
import shlex
import shutil
import subprocess
import sys
import tempfile
import threading
import time

TOOLS = ["cargo", "jato", "jato-unlimited", "kache"]
PAGE = os.sysconf("SC_PAGE_SIZE")
TICK = os.sysconf("SC_CLK_TCK")


def processes(roots):
    """Sample just the benchmark's process trees, including children of worker threads."""
    found = {}
    pending = list(roots)
    while pending:
        pid = pending.pop()
        if pid in found:
            continue
        proc = Path("/proc") / str(pid)
        try:
            head, rest = proc.joinpath("stat").read_text().rsplit(") ", 1)
            fields = rest.split()
            found[pid] = dict(name=head.split("(", 1)[1], state=fields[0], rss=int(fields[21]) * PAGE,
                              cpu=sum(int(fields[i]) for i in (11, 12, 13, 14)) / TICK)
            for children in proc.glob("task/*/children"):
                try:
                    pending.extend(map(int, children.read_text().split()))
                except OSError:
                    continue  # A thread can exit during sampling.
        except (OSError, IndexError, ValueError):
            continue
    return found


def daemon_pids(private):
    needle = os.fsencode(str(private))
    found = []
    for proc in Path("/proc").glob("[0-9]*"):
        try:
            if proc.joinpath("comm").read_bytes().strip() in {b"kache-engine", b"kache"} \
                    and needle in proc.joinpath("environ").read_bytes():
                found.append(int(proc.name))
        except OSError:
            continue
    return found


def collect(running, start, tool):
    """Drain every pipe immediately. A late build can finish before an early one."""
    results = [None] * len(running)

    def drain(i, proc):
        tail = b""
        with proc.stderr as errors:
            while block := errors.read(65536):
                tail = (tail + block)[-4000:]
        status = proc.wait()
        results[i] = (time.perf_counter() - start, status, tail)

    readers = [threading.Thread(target=drain, args=(i, proc)) for i, proc in enumerate(running)]
    for reader in readers:
        reader.start()
    for reader in readers:
        reader.join()
    for i, (_, status, errors) in enumerate(results):
        if status:
            sys.stderr.buffer.write(errors)
            raise SystemExit(f"{tool} build {i} failed with status {status}")
    return [elapsed for elapsed, _, _ in results]


def timings(report, prefix):
    # Use only the timing lines, never workspace paths or recorded inputs.
    return [{key: int(value) for key, value in re.findall(r"\s(\w+_[mu]s)=(\d+)(?=\s|$)", line)}
            for line in report.splitlines() if line.startswith(prefix)]


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--project", type=Path, required=True, help="a Cargo project with a Cargo.lock; it is copied, never changed")
    parser.add_argument("--package", action="append", default=[])
    parser.add_argument("--command", choices=["build", "check"], default="build",
                        help="the Cargo command each contender runs")
    parser.add_argument("--verify", type=shlex.split, metavar="COMMAND",
                        help="a program under the profile directory to run from each build, with its arguments, as one word")
    parser.add_argument("--profile-dir", default="debug")
    parser.add_argument("--builds", type=int, default=4)
    parser.add_argument("--same-flags", action="store_true",
                        help="use the project's compiler settings in every checkout so builds can share results")
    parser.add_argument("--tools", nargs="+", choices=TOOLS, default=["cargo", "jato", "jato-unlimited"])
    parser.add_argument("--jato", default="jato")
    parser.add_argument("--post-cargo", action="store_true",
                        help="include supervised pass timings from each Jato target report after timing the builds")
    parser.add_argument("--jato-max-size", help="set JATO_MAX_SIZE on each private Jato cache to exercise eviction")
    parser.add_argument("--kache", default="kache")
    parser.add_argument("--runs", type=int, default=1)
    parser.add_argument("--offline", action="store_true")
    parser.add_argument("--scratch", default=os.environ.get("TMPDIR") or "/var/tmp")
    options = parser.parse_args()

    if options.builds <= 0:
        parser.error("--builds must be positive")
    if options.command == "check" and options.verify:
        parser.error("--verify requires --command build")

    def program(name):
        return Path(shutil.which(name) or name).resolve(strict=True)

    jato = program(options.jato) if any(t.startswith("jato") for t in options.tools) else None
    kache = program(options.kache) if "kache" in options.tools else None
    source = options.project.resolve(strict=True)
    rustc = Path(subprocess.check_output(["rustc", "--print", "sysroot"], cwd=source, text=True).strip()) / "bin/rustc"
    cargo = rustc.with_name("cargo")
    versions = {"cargo": subprocess.check_output([cargo, "-V"], text=True).strip(),
                "rustc": subprocess.check_output([rustc, "-V"], text=True).strip()}
    for name, exe in (("jato", jato), ("kache", kache)):
        if exe:
            versions[name] = subprocess.check_output([exe, "--version"], text=True).strip()
    samples = {tool: [] for tool in options.tools}

    with tempfile.TemporaryDirectory(dir=options.scratch, prefix="jcc-") as scratch:
        root = Path(scratch).resolve()
        home = root / "cargo-home"
        home.mkdir()
        real_home = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo"))
        for name in ["registry", "git"]:
            if (real_home / name).exists():
                (home / name).symlink_to((real_home / name).resolve(), target_is_directory=True)
        empty = root / "empty.toml"
        empty.touch()
        base = {k: v for k, v in os.environ.items()
                if not k.startswith(("CARGO_", "KACHE_", "JATO_", "RUSTC_", "RUSTFLAGS", "RUSTUP_TOOLCHAIN"))}
        path = [p for p in os.environ["PATH"].split(os.pathsep) if "kache" not in p]
        base.update(CARGO=str(cargo), RUSTC=str(rustc), RUSTDOC=str(rustc.with_name("rustdoc")), CARGO_HOME=str(home),
                    PATH=os.pathsep.join([str(rustc.parent), *path]),
                    CC="/usr/bin/cc", CXX="/usr/bin/c++", HOST_CC="/usr/bin/cc", HOST_CXX="/usr/bin/c++")
        if options.offline:
            base["CARGO_NET_OFFLINE"] = "true"

        for trial in range(options.runs):
            order = options.tools[trial % len(options.tools):] + options.tools[:trial % len(options.tools)]
            for tool in order:
                private = root / f"{tool}-{trial}"
                private.mkdir()
                store = private / "store"
                env = dict(base, JATO_CACHE_DIR=str(store), KACHE_CACHE_DIR=str(store),
                           KACHE_RUNTIME_DIR=str(private / "run"), KACHE_SOCKET_PATH=str(private / "k.sock"),
                           KACHE_CONFIG=str(empty), KACHE_HOST_CONFIG="", KACHE_LOCAL_ONLY="1", KACHE_MAX_SIZE="40GiB")
                front = [str(cargo)]
                if tool.startswith("jato"):
                    front = [str(jato)]
                    if options.jato_max_size:
                        env["JATO_MAX_SIZE"] = options.jato_max_size
                    if tool == "jato-unlimited":
                        env["JATO_JOBS"] = "0"
                elif tool == "kache":
                    env["RUSTC_WRAPPER"] = str(kache)
                    subprocess.run([kache, "daemon", "start"], env=env, cwd=source, check=True, capture_output=True)
                try:
                    builds = []
                    for n in range(options.builds):
                        project = private / f"checkout-{n}"
                        subprocess.run(["cp", "-a", "--reflink=auto", source, project], check=True)
                        shutil.rmtree(project / "target", ignore_errors=True)
                        command = [*front, options.command, "--locked"]
                        if not options.same_flags:
                            setting = f"target.'cfg(all())'.rustflags=[\"--cfg=jato_bench_build_{trial}_{n}\"]"
                            command.extend(["--config", setting])
                        command.extend(a for p in options.package for a in ("-p", p))
                        builds.append((project, command))
                    watched = daemon_pids(private) if tool == "kache" else []
                    served = sum(processes([pid]).get(pid, {}).get("cpu", 0) for pid in watched)
                    before = resource.getrusage(resource.RUSAGE_CHILDREN)
                    load = os.getloadavg()[0]
                    start = time.perf_counter()
                    running = [subprocess.Popen(command, cwd=project, env=dict(env, CARGO_TARGET_DIR=str(project / "target")),
                                                stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
                               for project, command in builds]
                    peak = dict(rss=0, compilers=0, runnable=0)
                    done = threading.Event()

                    def watch():
                        roots = [p.pid for p in running] + watched
                        while not done.wait(0.2):
                            table = processes(roots)
                            ours = table.keys()
                            peak["rss"] = max(peak["rss"], sum(table[pid]["rss"] for pid in ours))
                            compilers = [pid for pid in ours if table[pid]["name"] == "rustc"]
                            peak["compilers"] = max(peak["compilers"], len(compilers))
                            peak["runnable"] = max(peak["runnable"], sum(table[pid]["state"] == "R" for pid in ours))

                    watcher = threading.Thread(target=watch, daemon=True)
                    watcher.start()
                    try:
                        finished = collect(running, start, tool)
                        elapsed = max(finished)
                    finally:
                        done.set()
                        watcher.join()
                    after = resource.getrusage(resource.RUSAGE_CHILDREN)
                    cpu = (after.ru_utime - before.ru_utime) + (after.ru_stime - before.ru_stime)
                    cpu += sum(processes([pid]).get(pid, {}).get("cpu", 0) for pid in watched) - served
                    if options.verify:
                        for project, _ in builds:
                            subprocess.run([project / "target" / options.profile_dir / options.verify[0], *options.verify[1:]],
                                           cwd=project, check=True, capture_output=True)
                    sample = dict(seconds=round(elapsed, 2), each=[round(t, 2) for t in sorted(finished)], cpu=round(cpu, 1),
                                  peak_compilers=peak["compilers"], peak_runnable=peak["runnable"],
                                  peak_rss_mib=round(peak["rss"] / 2**20), load_before=round(load, 1))
                    if tool.startswith("jato"):
                        if options.post_cargo:
                            sample["targets"] = []
                            for (project, _), seconds in zip(builds, finished):
                                report = subprocess.check_output(
                                    [jato, "why", "--target-dir", project / "target"], env=env, cwd=project,
                                    text=True, errors="replace")
                                sample["targets"].append(dict(
                                    seconds=round(seconds, 3),
                                    passes=timings(report, "[cargo] after Cargo post_cargo_ms="),
                                    recordings=timings(report, "[cargo] whole-build recording record_ms="),
                                    index_leases=timings(report, "[cargo] index leases="),
                                ))
                        stats = json.loads(subprocess.check_output([jato, "stats", "--json"], env=env, cwd=source))
                        if options.post_cargo:
                            sample["index_writers"] = {
                                name: fields for name, fields in stats.get("index_writers", {}).items()
                                if fields["writes"]
                            }
                        sample.update((key, value) for key, value in stats["counters"].items()
                                      if key.startswith("index_"))
                        for key in ("hit", "miss", "coalesce_waits", "coalesce_wait_ms", "coalesced"):
                            sample[key] = stats["counters"].get(key, 0)
                        if options.jato_max_size:
                            sample["jato_max_size"] = options.jato_max_size
                            sample["evicted"] = stats["counters"].get("evicted", 0)
                        sample["queued"] = stats["counters"].get("queued", 0)
                        sample["queued_seconds"] = round(stats["counters"].get("queued_ms", 0) / 1000, 1)
                    samples[tool].append(sample)
                    print(trial + 1, tool, sample, file=sys.stderr, flush=True)
                finally:
                    if tool == "kache":
                        subprocess.run([kache, "daemon", "stop"], env=env, cwd=source, capture_output=True)
                shutil.rmtree(private, ignore_errors=True)

    print(json.dumps(dict(project=source.name, command=options.command, packages=options.package, builds=options.builds,
                          same_flags=options.same_flags, versions=versions,
                          processors=os.cpu_count(), kernel=platform.release(), runs=options.runs, samples=samples), indent=2))


if __name__ == "__main__":
    main()
