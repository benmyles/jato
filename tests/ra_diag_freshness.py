#!/usr/bin/env python3
"""Control the analyzer's load notifications and exactly when it answers a pull."""
import json
import os
from pathlib import Path
import subprocess
import sys
import threading
import time


def backend(state):
    if "--version" in sys.argv:
        print("rust-analyzer diag-test")
        return
    mutex = threading.Lock()

    def send(frame):
        body = json.dumps(dict(jsonrpc="2.0", **frame)).encode()
        with mutex:
            sys.stdout.buffer.write(f"Content-Length: {len(body)}\r\n\r\n".encode() + body)
            sys.stdout.buffer.flush()

    def status(ready, health="ok"):
        send({"method": "experimental/serverStatus",
              "params": {"quiescent": ready, "health": health, "message": "fixture workspace status"}})

    def controls():
        last = ""
        while True:
            change = (state / "control").read_text()
            if change and change != last:
                last = change
                status(change != "busy", "error" if change == "failed" else "ok")
            time.sleep(.01)

    while True:
        headers = {}
        while (line := sys.stdin.buffer.readline()) != b"\r\n":
            if not line:
                return
            key, val = line.split(b":", 1)
            headers[key.lower()] = val.strip()
        msg = json.loads(sys.stdin.buffer.read(int(headers[b"content-length"])))
        method = msg.get("method")
        if method == "initialized":
            status(False)
            status(True)
            threading.Thread(target=controls, daemon=True).start()
        if method == "workspace/didChangeWorkspaceFolders":
            # Group-wide quiescence can be true although this file is unseen.
            status(False)
            status(True)
        if method == "$/cancelRequest" and (state / "silent-id").exists():
            if str(msg["params"]["id"]) == (state / "silent-id").read_text():
                (state / "cancelled").touch()
                # A late result must not answer a subsequent editor snapshot request.
                send({"id": msg["params"]["id"], "result": {"kind": "full", "items": []}})
        if method == "exit":
            return
        if "id" not in msg or method is None:
            continue
        result = None
        if method == "initialize":
            result = {"capabilities": {"textDocumentSync": 1}}
        elif method == "textDocument/diagnostic":
            mode = (state / "reply").read_text()
            if mode in ("cancel", "retry", "cancel-always"):
                if mode == "retry":
                    (state / "reply").write_text("problem")
                send({"id": msg["id"], "error": {"code": -32802, "message": "server cancelled the request",
                      "data": {"retriggerRequest": mode != "cancel"}}})
                continue
            if mode == "silent":
                (state / "silent-id").write_text(str(msg["id"]))
                continue
            items = []
            if mode in ("problem", "inference"):
                items.append({"severity": 1, "code": "E0282" if mode == "inference" else "E0308", "message": "new analysis",
                              "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}})
            result = {"kind": "full", "items": items}
            if mode == "unchanged":
                result = {"kind": "unchanged", "resultId": "no-previous-result"}
            if mode == "null":
                result = None
            if mode == "no-items":
                result = {"kind": "full"}
            if (state / "hold").exists():
                (state / "waiting").touch()
                while (state / "hold").exists():
                    time.sleep(.01)
        send({"id": msg["id"], "result": result})


def locations(jato, root, cargo):
    project = root / "project"
    src = project / "src/lib.rs"
    src.parent.mkdir(parents=True)
    src.write_text("pub fn original() {}")
    (project / "Cargo.toml").write_text('[package]\nname="diag_test"\nversion="0.1.0"\nedition="2021"\n')
    for args in (["init", "-q"], ["add", "."], ["-c", "user.name=Test", "-c",
                "user.email=test@localhost", "commit", "-qm", "initial"]):
        subprocess.run(["git", *args], cwd=project, check=True)
    env = dict(os.environ, JATO_CACHE_DIR=str(root / "store"), CARGO_TARGET_DIR=str(root / "target"), CARGO=cargo,
               CARGO_NET_OFFLINE="true", JATO_RA_SEED="0", JATO_RA_LAZY="0", JATO_RA_CHECK_ON_SAVE="0",
               DIAG_TEST_STATE=str(root), JATO_RUST_ANALYZER=str(Path(__file__).resolve()))
    control, reply, hold, waiting = (root / name for name in ("control", "reply", "hold", "waiting"))
    control.write_text("")
    reply.write_text("clean")

    def run(*args, **kwargs):
        return subprocess.run([jato, *args], cwd=project, env=env, capture_output=True, text=True, timeout=30, **kwargs)

    def start():
        return subprocess.Popen([jato, "diag", "src/lib.rs", "--json", "--timeout", "20"],
                                cwd=project, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)

    def wait(until):
        end = time.monotonic() + 12
        while not until():
            assert time.monotonic() < end, "timed out waiting for test fixture"
            time.sleep(.015)

    def info():
        return json.loads(run("rust-analyzer", "status", "--json").stdout)["backends"][0]

    def finish(child):
        out, err = child.communicate(timeout=15)
        return child.returncode, out, err

    def held():
        waiting.unlink(missing_ok=True)
        hold.touch()
        child = start()
        wait(waiting.exists)
        return child

    try:
        assert run("diag", "src/lib.rs").returncode == 0
        # A backend can report quiescence and still return a full empty
        # fallback for a file in a newly attached linked worktree.
        sibling = root / "sibling"
        subprocess.run(["git", "worktree", "add", "-q", "--detach", sibling, "HEAD"],
                       cwd=project, check=True)
        probe = sibling / "src/lib.rs"
        probe.write_text('fn probe() { let _x: u32 = "s"; not_a_fn_at_all(); }')
        def sibling_diag(*args):
            return subprocess.run([jato, "diag", *args, "--json"], cwd=sibling, env=env,
                                  capture_output=True, text=True, timeout=50)
        r = sibling_diag("src/lib.rs")
        v = json.loads(r.stdout)
        assert r.returncode == 1 and v["compiler_check"] == "failed", (r, v)
        assert {"E0308", "E0425"} <= {d["code"] for d in v["diagnostics"] if d["source"] == "rustc"}, v
        probe.write_text("pub fn repaired() {}")
        r = sibling_diag("src/lib.rs")
        assert r.returncode == 0 and json.loads(r.stdout)["compiler_check"] == "passed", r
        unused = sibling / "src/unreferenced.rs"
        unused.write_text('fn unseen() { not_a_fn_at_all(); }')
        r = sibling_diag("src/lib.rs", "src/unreferenced.rs")
        v = json.loads(r.stdout)
        assert r.returncode == 2 and v["unverified_files"] == ["src/unreferenced.rs"], (r, v)
        plain = subprocess.run([jato, "diag", "src/unreferenced.rs"], cwd=sibling, env=env,
                               capture_output=True, text=True, timeout=50)
        assert plain.returncode == 2 and "Diagnostics incomplete" in plain.stderr and "no diagnostics" not in plain.stdout, plain

        # A retriggerable pull can still answer from the analyzer. A final
        # cancellation and a silent backend both get an independent compiler verdict.
        reply.write_text("retry")
        result = run("diag", "src/lib.rs", "--json")
        v = json.loads(result.stdout)
        assert result.returncode == 1 and v["compiler_check"] == "not_run" and not v.get("analyzer_fallback"), v
        assert any(d["message"] == "new analysis" for d in v["diagnostics"]), v
        for mode in ("cancel", "cancel-always", "silent"):
            src.write_text('fn probe() { let _: u32 = "s"; not_a_fn_at_all(); }')
            reply.write_text(mode)
            result = run("diag", "src/lib.rs", "--json", "--timeout", "20")
            assert result.stdout, (mode, result.returncode, result.stderr)
            v = json.loads(result.stdout)
            assert result.returncode == 1 and v["compiler_check"] == "failed", (result, v)
            assert v["analyzer_fallback"]["file"] == "src/lib.rs" and "rustc" in result.stderr, (result, v)
            assert {"E0308", "E0425"} <= {d["code"] for d in v["diagnostics"] if d["source"] == "rustc"}, v
        wait(lambda: (root / "cancelled").exists())
        src.write_text("pub fn repaired() {}")
        reply.write_text("cancel")
        result = run("diag", "src/lib.rs", "--json")
        v = json.loads(result.stdout)
        assert result.returncode == 0 and v["compiler_check"] == "passed" and not v["unverified_files"], v
        reply.write_text("clean")

        # The Git change list is identical before and after the second write.
        src.write_text("pub fn before() {}")
        child = held()
        src.with_suffix(".next").write_text("pub fn after() { let _: u8 = false; }")
        src.with_suffix(".next").replace(src)
        hold.unlink()
        code, out, err = finish(child)
        assert code != 0 and not out and "changed on disk" in err, (code, out, err)

        for invalid in ("null", "unchanged", "no-items"):
            reply.write_text(invalid)
            r = run("diag", "src/lib.rs", "--json")
            assert r.returncode != 0 and not r.stdout and "full diagnostic report" in r.stderr, r

        reply.write_text("clean")
        control.write_text("busy")
        wait(lambda: not info()["quiescent"])
        r = run("diag", "src/lib.rs", "--timeout", "1")
        assert r.returncode != 0 and not r.stdout and "timed out" in r.stderr, r
        child = start()
        wait(lambda: info()["waiting_diagnostics"] == 1)
        reply.write_text("problem")
        control.write_text("ready")
        code, out, err = finish(child)
        assert code == 1 and json.loads(out)["errors"] == 1, (code, out, err)

        # Even if a full reload finishes before the old answer gets back, the
        # in-flight clean answer must be discarded and the new error returned.
        reply.write_text("clean")
        child = held()
        control.write_text("busy")
        wait(lambda: not info()["quiescent"])
        reply.write_text("problem")
        control.write_text("ready")
        wait(lambda: info()["quiescent"])
        hold.unlink()
        code, out, err = finish(child)
        assert code == 1 and json.loads(out)["errors"] == 1, (code, out, err)

        # A false inference diagnostic in a compiled module disappears.
        # Keep genuine rustc errors and never declare an uncompiled file clean.
        reply.write_text("inference")
        module = project / "src/checked module.rs"
        src.write_text('#[path="checked module.rs"] mod checked;')
        module.write_text("pub fn answer() -> u8 { 42 }")
        def verify(file, code):
            r = run("diag", str(file), "--json")
            assert r.returncode == code, (r.returncode, r.stdout, r.stderr)
            return json.loads(r.stdout)
        verified = verify(module, 0)
        assert verified["compiler_check"] == "passed" and verified["packages"] == ["diag_test"], verified
        module.write_text("pub fn broken() { let _ = Vec::new(); }")
        verified = verify(module, 1)
        assert verified["errors"] == 1 and verified["compiler_check"] == "failed", verified
        assert any(d["source"] == "rustc" and d["code"] == "E0282" for d in verified["diagnostics"]), verified
        module.write_text("pub fn answer() -> u8 { 42 }")
        missing = project / "src/not_a_module.rs"
        missing.write_text("pub fn unrelated() {}")
        unverified = verify(missing, 2)
        assert unverified["unverified_inference"][0]["file"] == "src/not_a_module.rs", unverified
        assert verify(module, 0)["unverified_inference"] == []
        reply.write_text("clean")

        control.write_text("failed")
        wait(lambda: info().get("analysis_error"))
        r = run("diag", "src/lib.rs")
        assert r.returncode != 0 and not r.stdout and "workspace analysis failed" in r.stderr, r
    finally:
        hold.unlink(missing_ok=True)
        run("rust-analyzer", "stop")

    # A rustc check that hits its deadline also releases the build script's
    # child and returns promptly even though the child inherited both pipes.
    (project / "build.rs").write_text(r'''
fn main() {
    println!("cargo:rerun-if-env-changed=DIAG_CHILD_PID");
    if let Some(pid) = std::env::var_os("DIAG_CHILD_PID") {
        let mut child = std::process::Command::new("sleep").arg("25").spawn().unwrap();
        std::fs::write(pid, child.id().to_string()).unwrap();
        child.wait().unwrap();
    }
}
''')
    src.write_text("pub fn ok() {}")
    env["JATO_DISABLE"] = "1"
    assert run("diag", "--check").returncode == 0
    env["DIAG_CHILD_PID"] = str(root / "pid")
    start_time = time.monotonic()
    r = run("diag", "--check", "--timeout", "3")
    assert r.returncode != 0 and not r.stdout and "timed out" in r.stderr, r
    assert time.monotonic() - start_time < 12
    stat = Path("/proc") / (root / "pid").read_text() / "stat"
    def child_exited():
        try:
            return stat.read_text().rsplit(")", 1)[1].split()[0] in ("Z", "X")
        except FileNotFoundError:
            return True
    wait(child_exited)


if __name__ == "__main__":
    if "DIAG_TEST_STATE" in os.environ and len(sys.argv) <= 2:
        backend(Path(os.environ["DIAG_TEST_STATE"]))
    else:
        locations(sys.argv[1], Path(sys.argv[2]), sys.argv[3])
