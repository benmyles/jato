"""Exercise CLI and editor views of the same file through real rust-analyzer."""
import json
import os
from pathlib import Path
import subprocess
import sys

jato = sys.argv[1]
base = Path(sys.argv[2])
root = base / "project"
(root / "src").mkdir(parents=True)
(root / "Cargo.toml").write_text("[package]\nname='buffers'\nversion='0.1.0'\nedition='2021'\n")
path = root / "src/lib.rs"
uri = path.as_uri()
old = "pub fn old_api() { let _: u32 = false; }\n"
disk = "\n\npub fn disk_api() { let _: bool = 17u32; }\n"
dirty = 'pub fn editor_api() { let _ = "🦀"; let _: u8 = true; let _ = buffer_only(); }\nfn buffer_only() -> u8 { 1 }\n'
path.write_text(old)
env = dict(os.environ, JATO_CACHE_DIR=str(base / "cache"), CARGO_TARGET_DIR=str(base / "target"),
           CARGO_NET_OFFLINE="true", JATO_RA_CHECK_ON_SAVE="0", JATO_RA_IDLE_SECS="120")


def cli(*args):
    return subprocess.run([jato, *args], cwd=root, env=env, capture_output=True, text=True, timeout=90)


class Editor:
    def __init__(self):
        self.p = subprocess.Popen([jato, "rust-analyzer"], cwd=root, env=env,
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        self.id = 0
        self.request("initialize", {"processId": os.getpid(), "rootUri": root.as_uri(),
                                    "workspaceFolders": [{"name": "buffers", "uri": root.as_uri()}],
                                    "capabilities": {}})
        self.send("initialized", {})

    def send(self, method, params, **extra):
        body = json.dumps(dict(jsonrpc="2.0", method=method, params=params, **extra)).encode()
        self.p.stdin.write(f"Content-Length: {len(body)}\r\n\r\n".encode() + body)
        self.p.stdin.flush()

    def request(self, method, params):
        self.id += 1
        self.send(method, params, id=self.id)
        while True:
            headers = {}
            while True:
                line = self.p.stdout.readline()
                assert line, "editor connection closed"
                if line == b"\r\n":
                    break
                key, val = line.decode().split(":", 1)
                headers[key.lower()] = val.strip()
            msg = json.loads(self.p.stdout.read(int(headers["content-length"])))
            if msg.get("id") == self.id and "method" not in msg:
                assert "error" not in msg, msg
                return msg["result"]

    def open(self, text):
        self.send("textDocument/didOpen", {"textDocument": {"uri": uri, "languageId": "rust",
                                                           "version": 1, "text": text}})
        self.symbols()

    def symbols(self):
        return self.request("textDocument/documentSymbol", {"textDocument": {"uri": uri}})

    def change(self, text, version):
        self.send("textDocument/didChange", {"textDocument": {"uri": uri, "version": version},
                                             "contentChanges": [{"text": text}]})
        self.symbols()

    def close(self):
        self.request("shutdown", None)
        self.send("exit", {})
        self.p.stdin.close()
        self.p.wait(timeout=10)


def diagnostics(expected, line, col=None):
    p = cli("diag", "src/lib.rs", "--json")
    assert p.returncode == 1, (p.stdout, p.stderr)
    result = json.loads(p.stdout)
    errors = [d for d in result["diagnostics"] if d["severity"] == "error"]
    assert len(errors) == 1 and expected in errors[0]["message"] and errors[0]["line"] == line, errors
    if col is not None:
        assert errors[0]["col"] == col, errors
    return result


def holder(editor, dirty):
    p = cli("rust-analyzer", "status", "--json")
    assert p.returncode == 0, p.stderr
    clients = json.loads(p.stdout)["clients"]
    client, = [c for c in clients if c["pid"] == editor.p.pid]
    assert client["kind"] == "editor" and client["cwd"] == str(root), client
    assert client["documents"] == [{"uri": uri, "path": str(path), "dirty": dirty}], client


def query(*args):
    p = cli(*args, "--json")
    assert p.returncode == 0, (p.stdout, p.stderr)
    v = json.loads(p.stdout)
    assert v["editor_buffers"] == ["src/lib.rs"], v
    return v


editor = Editor()
try:
    editor.open(old)
    holder(editor, False)
    path.write_text(disk)
    result = diagnostics("expected bool", 3)
    assert not result.get("editor_buffers"), result
    assert "old_api" in str(editor.symbols()), "CLI close must restore the clean editor's own view"
    editor.change(dirty, 2)
    holder(editor, True)
    result = diagnostics("expected u8", 1, dirty.index("true") + 1)
    assert result.get("editor_buffers") == ["src/lib.rs"], result
    text = cli("diag", "src/lib.rs")
    assert text.returncode == 1 and "unsaved editor" in text.stderr and "src/lib.rs" in text.stderr, text
    col = dirty.index("buffer_only()") + 2
    loc = f"src/lib.rs:1:{col}"
    defs = query("def", loc)["results"]
    assert defs[0]["line"] == 2 and defs[0]["preview"] == "fn buffer_only() -> u8 { 1 }", defs
    refs = query("refs", loc, "--no-decl")["results"]
    assert any(r["line"] == 1 and r["col"] == col-1 and r["preview"] == dirty.splitlines()[0] for r in refs), refs
    assert "buffer_only" in query("hover", loc)["contents"]
    assert any(s["name"] == "editor_api" for s in query("symbols", "src/lib.rs")["results"])
    assert any(s["name"] == "buffer_only" for s in query("symbols", "--query", "buffer_only")["results"])
    assert query("symbols", "--query", "unknown_symbol_qxz")["results"] == []
    checked = cli("diag", "--check", "src/lib.rs", "--json")
    check = json.loads(checked.stdout)
    assert checked.returncode == 1 and not check.get("editor_buffers"), check
    assert any(d["line"] == 3 and d["code"] == "E0308" for d in check["diagnostics"]), check

    # A later, clean editor opening the same file cannot hide the dirty one.
    other = Editor()
    try:
        other.open(disk)
        holder(other, False)
        assert diagnostics("expected u8", 1)["editor_buffers"] == ["src/lib.rs"]
    finally:
        other.close()

    # A harness writes disk first, then sends didChange. Subsequent script
    # rewrites must win even if that client never sends didSave.
    path.write_text(dirty)
    editor.change(dirty, 3)
    holder(editor, False)
    path.write_text(disk)
    assert not diagnostics("expected bool", 3).get("editor_buffers")

    # A genuine save makes the editor clean even without text on didSave.
    editor.change(old, 4)
    holder(editor, True)
    path.write_text(old)
    editor.send("textDocument/didSave", {"textDocument": {"uri": uri}})
    editor.symbols()
    holder(editor, False)
    path.write_text(disk)
    assert not diagnostics("expected bool", 3).get("editor_buffers")
finally:
    editor.close()
    cli("rust-analyzer", "stop")

# A warm native pull must cover unresolved names in saved source and its edited siblings.
dep = root / "src/scope.rs"
api = "pub struct Scope; impl Scope { pub fn system() -> u8 { 1 } }\n"
caller = "mod scope;\npub fn run() -> u8 { scope::Scope::system() }\n"
dep.write_text(api)
path.write_text(caller)
for args in (["init", "-q"], ["add", "Cargo.toml", "src"],
             ["-c", "user.name=Test", "-c", "user.email=test@localhost", "commit", "-qm", "initial"]):
    subprocess.run(["git", *args], cwd=root, check=True)
try:
    def pull(code=None):
        reply = cli("diag", "src/lib.rs", "--errors-only", "--json")
        result = json.loads(reply.stdout)
        assert result["compiler_check"] == ("not_run" if code else "passed"), result
        assert reply.returncode == (1 if code else 0), (result, reply.stderr)
        assert code is None or any(d["code"] == code for d in result["diagnostics"]), result
        return result

    pull()
    for expression, code in [("scope::Scope::absent()", "E0599"), ("removed", "E0425"),
                             ("missing()", "E0425"), ("false", "E0308")]:
        path.write_text(caller.replace("scope::Scope::system()", expression))
        pull(code)
    path.write_text(caller)
    dep.write_text(api.replace("system()", "other()"))
    pull("E0599")
    dep.write_text(api)
    pull()
    # A dirty editor holding a sibling may make the caller typecheck. Tell the
    # CLI user which buffer supplied the definition even when the pull is empty.
    dep.write_text(api.replace("system()", "other()"))
    ed = Editor()
    try:
        ed.send("textDocument/didOpen", {"textDocument": {"uri": dep.as_uri(), "languageId": "rust",
                                                         "version": 1, "text": api}})
        ed.request("textDocument/documentSymbol", {"textDocument": {"uri": dep.as_uri()}})
        checked = cli("diag", "src/lib.rs", "--json")
        view = json.loads(checked.stdout)
        assert view["editor_buffers"] == ["src/scope.rs"], view
        if checked.returncode == 2:
            assert view["unverified_files"] == ["src/lib.rs"], view
        else:
            assert checked.returncode == 0 and view["compiler_check"] == "passed", view
    finally:
        ed.close()
    pull("E0599")
    dep.unlink()
    pull("E0583")
    dep.write_text(api)
    pull()
    assert "rust-analyzer + rustc: 0 errors" in cli("diag", "src/lib.rs").stdout
    checked = cli("diag", "--check", "src/lib.rs", "--json")
    assert checked.returncode == 0 and json.loads(checked.stdout)["compiler_check"] == "passed", checked
    # The saved file passes. A compiler confirming an editor inference
    # error must see the editor's text, and leave the real source intact.
    ed = Editor()
    try:
        ed.open(caller + "\nfn ambiguous() { let _ = Vec::new(); }\n")
        res = cli("diag", "src/lib.rs", "--json")
        item = json.loads(res.stdout)
        assert item["editor_buffers"] == ["src/lib.rs"], item
        if res.returncode == 2:
            assert item["unverified_inference"] and item["compiler_check"] == "not_run", item
            import shutil
            unshare = shutil.which("unshare")
            if unshare:
                probe = subprocess.run([unshare, "--user", "--map-current-user", "--mount", "true"], capture_output=True)
                assert probe.returncode != 0, "compiler skipped a supported private namespace"
        else:
            assert res.returncode == 1 and item["compiler_check"] == "failed", (res, item)
            assert any(d["code"] == "E0282" and d["source"] == "rustc" for d in item["diagnostics"]), item
        if res.returncode == 1:
            # A passing compiler result must come from the unsaved buffer.
            # The disk has a real inference error; the editor holds the
            # valid deep-trait example that stock RA can flag incorrectly.
            path.write_text("pub fn disk_error() { let _ = Vec::new(); }\n")
            source = (Path(__file__).resolve().parents[1] / "bench/ra-inference/repro.rs").read_text()
            ed.change(source, 2)
            fixed = cli("diag", "src/lib.rs", "--json")
            view = json.loads(fixed.stdout)
            assert fixed.returncode == 0 and view["errors"] == 0, (fixed, view)
            assert view["editor_buffers"] == ["src/lib.rs"] and not view["unverified_inference"], view
            assert "disk_error" in path.read_text()
            path.write_text(caller)
        assert path.read_text() == caller
    finally:
        ed.close()
finally:
    cli("rust-analyzer", "stop")
