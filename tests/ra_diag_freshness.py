#!/usr/bin/env python3
"""Exercise direct rustc diagnostics: cold worktrees, uncompiled files, spaces, and timeouts."""
import json
import os
from pathlib import Path
import subprocess
import sys
import time


def run_suite(jato, root, cargo):
    project = root / "project"
    src = project / "src/lib.rs"
    src.parent.mkdir(parents=True)
    src.write_text("pub fn original() {}\n")
    (project / "Cargo.toml").write_text('[package]\nname="diag_test"\nversion="0.1.0"\nedition="2021"\n')
    for args in (["init", "-q"], ["add", "."], ["-c", "user.name=Test", "-c",
                "user.email=test@localhost", "commit", "-qm", "initial"]):
        subprocess.run(["git", *args], cwd=project, check=True)
    env = dict(os.environ, JATO_CACHE_DIR=str(root / "store"), CARGO_TARGET_DIR=str(root / "target"), CARGO=cargo,
               CARGO_NET_OFFLINE="true", JATO_EDIT_WINDOW="0", JATO_BUSY="0", JATO_WHOLE_BUILDS="0")

    def run(*args, cwd=project, extra_env=None):
        e = dict(env, **(extra_env or {}))
        return subprocess.run([jato, *args], cwd=cwd, env=e, capture_output=True, text=True, timeout=50)

    def wait(until):
        end = time.monotonic() + 12
        while not until():
            assert time.monotonic() < end, "timed out waiting for test condition"
            time.sleep(.015)

    # 1. Warm up a CheckPlan in `project`, then test cold sibling git worktree
    #    with a completely empty target directory.
    r = run("diag", "src/lib.rs", "--json")
    assert r.returncode == 0, (r.stdout, r.stderr)
    # Second run in `project` uses direct rustc with zero rust-analyzer daemon!
    r2 = run("diag", "src/lib.rs", "--json")
    assert r2.returncode == 0, (r2.stdout, r2.stderr)
    v2 = json.loads(r2.stdout)
    assert v2["mode"] == "rustc-direct" and v2["compiler_check"] == "passed", v2
    st = json.loads(run("rust-analyzer", "status", "--json").stdout)
    assert st == {"running": False}, f"jato diag must never spawn rust-analyzer: {st}"

    sibling = root / "sibling"
    subprocess.run(["git", "worktree", "add", "-q", "--detach", sibling, "HEAD"],
                   cwd=project, check=True)
    sib_env = {"CARGO_TARGET_DIR": str(sibling / "target")}
    probe = sibling / "src/lib.rs"
    probe.write_text('fn probe() { let _x: u32 = "s"; not_a_fn_at_all(); }\n')
    r = run("diag", "src/lib.rs", "--json", cwd=sibling, extra_env=sib_env)
    v = json.loads(r.stdout)
    assert r.returncode == 1 and v["compiler_check"] == "failed", (r, v)
    assert v["mode"] == "rustc-direct", f"cold sibling worktree should hit direct rustc: {v}"
    assert {"E0308", "E0425"} <= {d["code"] for d in v["diagnostics"] if d["source"] == "rustc"}, v

    probe.write_text("pub fn repaired() {}\n")
    r = run("diag", "src/lib.rs", "--json", cwd=sibling, extra_env=sib_env)
    v = json.loads(r.stdout)
    assert r.returncode == 0 and v["compiler_check"] == "passed", (r, v)

    # Unreferenced `.rs` file must never be declared clean -> exit 2 + unverified_files.
    unused = sibling / "src/unreferenced.rs"
    unused.write_text('fn unseen() { not_a_fn_at_all(); }\n')
    r = run("diag", "src/lib.rs", "src/unreferenced.rs", "--json", cwd=sibling, extra_env=sib_env)
    v = json.loads(r.stdout)
    assert r.returncode == 2 and v["unverified_files"] == ["src/unreferenced.rs"], (r, v)
    plain = run("diag", "src/unreferenced.rs", cwd=sibling, extra_env=sib_env)
    assert plain.returncode == 2 and "Diagnostics incomplete" in plain.stderr, plain

    # 2. Module filename containing a space (`src/checked module.rs`) is covered
    #    accurately in `.d` depfiles; unreferenced files still exit 2.
    module = project / "src/checked module.rs"
    src.write_text('#[path="checked module.rs"] mod checked;\n')
    module.write_text("pub fn answer() -> u8 { 42 }\n")
    r = run("diag", str(module), "--json")
    v = json.loads(r.stdout)
    assert r.returncode == 0 and v["compiler_check"] == "passed" and v["packages"] == ["diag_test"], (r, v)
    module.write_text("pub fn broken() { let _ = Vec::new(); }\n")
    r = run("diag", str(module), "--json")
    v = json.loads(r.stdout)
    assert r.returncode == 1 and v["errors"] == 1 and v["compiler_check"] == "failed", (r, v)
    assert any(d["source"] == "rustc" and d["code"] == "E0282" for d in v["diagnostics"]), v
    module.write_text("pub fn answer() -> u8 { 42 }\n")
    missing = project / "src/not_a_module.rs"
    missing.write_text("pub fn unrelated() {}\n")
    r = run("diag", str(missing), "--json")
    v = json.loads(r.stdout)
    assert r.returncode == 2 and v["unverified_files"] == ["src/not_a_module.rs"], (r, v)

    # 3. A rustc check that hits its deadline also releases the build script's
    #    child process group and returns promptly even though the child inherited
    #    both pipes.
    (project / "build.rs").write_text(r'''
fn main() {
    println!("cargo:rerun-if-env-changed=DIAG_CHILD_PID");
    if let Some(pid) = std::env::var_os("DIAG_CHILD_PID") {
        let mut child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let pid_path = std::path::PathBuf::from(pid);
        let tmp = pid_path.with_extension("tmp");
        std::fs::write(&tmp, child.id().to_string()).unwrap();
        std::fs::rename(&tmp, &pid_path).unwrap();
        child.wait().unwrap();
    }
}
''')
    src.write_text("pub fn ok() {}\n")
    assert run("diag", "--check", extra_env={"JATO_DISABLE": "1"}).returncode == 0
    start_time = time.monotonic()
    r = run("diag", "--check", "--timeout", "8",
            extra_env={"JATO_DISABLE": "1", "DIAG_CHILD_PID": str(root / "pid")})
    assert r.returncode != 0 and not r.stdout and "timed out" in r.stderr, r
    assert time.monotonic() - start_time < 18
    stat = Path("/proc") / (root / "pid").read_text() / "stat"
    def child_exited():
        try:
            return stat.read_text().rsplit(")", 1)[1].split()[0] in ("Z", "X")
        except FileNotFoundError:
            return True
    wait(child_exited)


if __name__ == "__main__":
    run_suite(sys.argv[1], Path(sys.argv[2]), sys.argv[3])
