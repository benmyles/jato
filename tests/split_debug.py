"""Check real rustc output and the DWARF IDs in its installed companions.

split_debug.py BASE JATO CARGO ROUTE: a compiler starts from what the cache
kept (`cache`) or from the other checkout's target directory (`checkout`).
"""
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys

base, jato = map(Path, sys.argv[1:3])
route = sys.argv[4]
given = {"cache": "[leaf] given the compiler", "checkout": "[leaf] its compiler starts from what one of"}
# This fixture exercises handoff of incremental state, which Cargo can
# disable by default when CI is set.
env = dict(os.environ, CARGO_HOME=str(base / "cargo-home"), CARGO=sys.argv[3], CARGO_INCREMENTAL="1",
           JATO_CACHE_DIR=str(base / "cache"), CARGO_NET_OFFLINE="true",
           JATO_BUSY="0", JATO_EDIT_WINDOW="0", JATO_WHOLE_BUILDS="1", JATO_SAVED_STATE="1",
           JATO_STATE_MIN_MS="0", JATO_STATE_FROM_CHECKOUTS=str(int(route == "checkout")))
for name in ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER",
             "JATO_SESSION", "JATO_LOG", "JATO_WHY_RUN", "RUST_TEST_THREADS",
             "CARGO_PROFILE_DEV_DEBUG", "CARGO_PROFILE_TEST_DEBUG",
             "CARGO_PROFILE_DEV_SPLIT_DEBUGINFO", "CARGO_PROFILE_TEST_SPLIT_DEBUGINFO"):
    env.pop(name, None)


def dump(file):
    return subprocess.check_output(["readelf", "--debug-dump=no-follow-links", "--debug-dump=info",
                                    "--dwarf-depth=1", file], stderr=subprocess.DEVNULL, text=True)


def verify_debug_info(root, binary):
    if not shutil.which("readelf"):
        return
    matched = 0
    id_pattern = r"(?:DW_AT_GNU_dwo_id\s*:|DWO ID:)\s*(0x[0-9a-f]+)"
    for unit in dump(binary).split("Compilation Unit @ offset"):
        name = re.search(r"DW_AT_(?:GNU_)?dwo_name\s*:.*?(/proc/self/cwd/target/[^\n]+)", unit)
        if not name:
            continue
        path = root / name[1].removeprefix("/proc/self/cwd/")
        assert path.is_file(), path
        skeleton_id = re.search(id_pattern, unit)
        split_id = re.search(id_pattern, dump(path))
        assert skeleton_id and split_id and skeleton_id[1] == split_id[1], path
        matched += 1
    assert matched >= 2, f"expected referenced codegen units in {binary}, found {matched}"


def build(root, label, whole=True):
    log = base / (label + ".log")
    opts = dict(env, JATO_WHOLE_BUILDS=str(int(whole)), JATO_LOG=str(log),
                CARGO_TARGET_DIR=str(root / "target"))
    p = subprocess.run([jato, "cargo", "test", "--lib", "--no-run", "--message-format=json"],
                       cwd=root, env=opts, capture_output=True, text=True, timeout=90)
    assert p.returncode == 0, p.stderr
    artifacts = [json.loads(line) for line in p.stdout.splitlines()]
    binary, = {a["executable"] for a in artifacts if a.get("executable") and a["target"]["name"] == "outer"}
    assert subprocess.run([binary], cwd=root, capture_output=True).returncode == 0, binary
    verify_debug_info(root, binary)
    events = log.read_text()
    assert "building from nothing" not in events, events
    for crate in ("leaf", "outer"):
        assert events.count(f"[{crate}] stored:") <= 1, events
    return events


a, b = base / "a", base / "b"
(a / "src").mkdir(parents=True)
(a / "leaf/src").mkdir(parents=True)
(a / "Cargo.toml").write_text("""[package]
name='outer'
version='0.1.0'
edition='2021'
[dependencies]
leaf={path='leaf'}
[profile.dev]
debug=1
split-debuginfo='unpacked'
codegen-units=8
""")
(a / "leaf/Cargo.toml").write_text("[package]\nname='leaf'\nversion='0.1.0'\nedition='2021'\n")
(a / "src/lib.rs").write_text("pub fn n()->u32 {leaf::n()}\n#[test] fn number(){assert_eq!(n(), 78)}")
(a / "leaf/src/lib.rs").write_text("pub mod one; pub fn n()->u32 {one::f()+1}")
(a / "leaf/src/one.rs").write_text("#[inline(never)] pub fn f()->u32 {77}")

assert "[cargo] stored:" in build(a, "cold")
shutil.copytree(a, b, ignore=shutil.ignore_patterns("target"))
(b / "leaf/src/lib.rs").write_text("pub mod one; pub fn n()->u32 {one::f()+1+0}")
first = build(b, "checkout-edit")
assert given[route] in first, first
assert "starting from an earlier build" in first and "[cargo] stored:" in first, first
(b / "leaf/src/one.rs").write_text("#[inline(never)] pub fn f()->u32 {79-2}")
# A different session's companion can be left next to a compiler's
# outputs. Only include names it wrote or its actual DWARF references.
prior = next((b / "target").rglob("leaf-*.rcgu.dwo"))
stale = prior.with_name(prior.name.rsplit(".", 3)[0] + ".0000000.rcgu.dwo")
assert not stale.exists()
shutil.copyfile(prior, stale)
second = build(b, "local-edit")
assert "[cargo] stored:" in second and "[leaf] stored:" in second, second
shutil.rmtree(b / "target")
assert "[cargo] hit:" in build(b, "whole-restore")
assert not stale.exists(), stale
c = base / "c"
shutil.copytree(b, c, ignore=shutil.ignore_patterns("target"))
individual = build(c, "unit-restore", whole=False)
assert "[leaf] hit" in individual and "[outer] hit" in individual, individual
assert not (c / stale.relative_to(b)).exists(), stale

# A newer target may already own a different file under one of the saved
# names. Decline that handoff without replacing the file. Cargo's nightly
# 1.102 empties a unit's directory before it compiles the unit, so with it
# no file stands there by the time the state is handed over: a file no
# build makes, beside the other, tells which Cargo this is.
d = base / "collision"
shutil.copytree(a, d, ignore=shutil.ignore_patterns("target"))
old_dwo = next(p for p in (a / "target").rglob("leaf-*.rcgu.dwo"))
sentinel = d / old_dwo.relative_to(a)
sentinel.parent.mkdir(parents=True)
sentinel.write_bytes(b"preexisting different debug file")
unmade = sentinel.with_name("made-by-no-build")
unmade.write_bytes(b"kept")
(d / "leaf/src/lib.rs").write_text("pub mod one; pub fn n()->u32 { (one::f() + 2) - 1 }")
collision = build(d, "declined-handoff", whole=False)
if unmade.exists():
    assert "[leaf] stored:" in collision and not any(way in collision for way in given.values()), collision
    assert sentinel.read_bytes() == b"preexisting different debug file"
else:
    version = subprocess.check_output([sys.argv[3], "-V"], text=True).strip()
    print(f"not run here: a declined handoff, since {version} empties a unit's directory before it "
          "compiles the unit, so no file stands under a saved name when the state is handed over")

if route == "checkout":
    sys.exit()

# A newer donor and an older native session coexist in the same warm target.
# Verify the linked executable and every referenced split DWARF companion.
env["JATO_ACCELERATE"] = "1"
env["JATO_CACHE_DIR"] = str(base / "warm-cache")
warm = base / "warm"
donor = base / "donor"
for root in (warm, donor):
    shutil.copytree(a, root, ignore=shutil.ignore_patterns("target"))
    (root / "leaf/src/lib.rs").write_text(
        "mod one; mod two; mod three; pub fn n()->u32 {one::f()+two::f()+three::f()}"
    )


def terms(root, one, two, three):
    for name, expr in (("one", one), ("two", two), ("three", three)):
        (root / f"leaf/src/{name}.rs").write_text(f"#[inline(never)] pub fn f()->u32 {{ {expr} }}")


terms(warm, 10, 60, "8")
build(warm, "warm-original", whole=False)
terms(donor, 20, 50, "8")
build(donor, "warm-donor", whole=False)
terms(warm, 20, 50, "7+1")
merged = build(warm, "warm-merged", whole=False)
assert "[leaf] offered a newer, closer session" in merged, merged
