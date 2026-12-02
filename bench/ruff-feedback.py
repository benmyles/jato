#!/usr/bin/env python3
"""Measure diagnostics, navigation, shared editor memory and test replay on a pinned Ruff checkout."""
import argparse
import contextlib
import json
import os
from pathlib import Path
import platform
import queue
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time

from feedback import idle_tree_pss

FILE = Path("crates/ruff_source_file/src/lib.rs")
DEFINITION = FILE.with_name("line_index.rs")
PACKAGE = "ruff_source_file"
CALL = "self.index.line_count()"
TIMEOUT = 300


def now():
    return time.perf_counter()


def rust_tool(name):
    root = subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip()
    return str(Path(root) / "bin" / name)


def command(argv, cwd, env, allowed=(0,)):
    run = subprocess.run(argv, cwd=cwd, env=env, capture_output=True, text=True, timeout=TIMEOUT)
    if run.returncode not in allowed:
        raise RuntimeError(f"{argv} exited {run.returncode}: {run.stderr[-3000:]}")
    return run


class Editor:
    """A persistent editor connection to the real rust-analyzer, over stdio."""
    def __init__(self, argv, project, env, settings):
        self.project = project
        self.uri = (project / FILE).as_uri()
        self.version = 1
        self.id = 0
        self.idle = threading.Event()
        self.inbox = queue.Queue()
        self.child = subprocess.Popen(argv, cwd=project, env=env, stdin=subprocess.PIPE,
                                      stdout=subprocess.PIPE, stderr=sys.stderr, start_new_session=True)
        threading.Thread(target=self.read, daemon=True).start()
        try:
            self.request("initialize", {"processId": os.getpid(), "rootUri": project.as_uri(),
                         "workspaceFolders": [{"uri": project.as_uri(), "name": project.name}],
                         "capabilities": {"experimental": {"serverStatusNotification": True},
                                          "textDocument": {"diagnostic": {}, "hover": {"contentFormat": ["markdown"]}}},
                         "initializationOptions": settings})
            self.notify("initialized", {})
            self.notify("textDocument/didOpen", {"textDocument": {"uri": self.uri, "languageId": "rust",
                        "version": self.version, "text": (project / FILE).read_text()}})
        except BaseException:
            self.kill()
            raise

    def kill(self):
        # Cargo can still be finishing a build script after the LSP process exits.
        with contextlib.suppress(ProcessLookupError):
            os.killpg(self.child.pid, signal.SIGKILL)
        self.child.wait()

    def close(self):
        try:
            self.request("shutdown", None)
            self.notify("exit", None)
            self.child.stdin.close()
            self.child.wait(timeout=30)
        finally:
            self.kill()

    def read(self):
        stream = self.child.stdout
        try:
            while True:
                headers = {}
                while (line := stream.readline()) != b"\r\n":
                    if not line:
                        return
                    key, value = line.split(b":", 1)
                    headers[key.lower()] = value.strip()
                msg = json.loads(stream.read(int(headers[b"content-length"])))
                if msg.get("method") == "experimental/serverStatus":
                    if msg["params"]["quiescent"]:
                        self.idle.set()
                    else:
                        self.idle.clear()
                self.inbox.put(msg)
        finally:
            self.inbox.put(None)

    def send(self, message):
        data = json.dumps({"jsonrpc": "2.0", **message}).encode()
        self.child.stdin.write(f"Content-Length: {len(data)}\r\n\r\n".encode() + data)
        self.child.stdin.flush()

    def notify(self, method, params):
        self.send({"method": method, "params": params})

    def request(self, method, params):
        self.id += 1
        self.send({"id": self.id, "method": method, "params": params})
        end = now() + TIMEOUT
        while True:
            msg = self.inbox.get(timeout=max(0, end - now()))
            if msg is None:
                raise RuntimeError("rust-analyzer closed its connection")
            if "method" in msg:
                if "id" in msg:
                    self.send({"id": msg["id"], "result": None})
            elif msg.get("id") == self.id:
                if msg.get("error", {}).get("code") in (-32800, -32801, -32802):
                    return None  # The project is loading. The caller retries.
                if "error" in msg:
                    raise RuntimeError(msg["error"])
                return msg["result"]

    def change(self, text):
        self.version += 1
        self.notify("textDocument/didChange", {"textDocument": {"uri": self.uri, "version": self.version},
                    "contentChanges": [{"text": text}]})

    def query(self, method, **params):
        return self.request("textDocument/" + method, {"textDocument": {"uri": self.uri}, **params})


def editor_settings():
    return {"numThreads": 4, "cachePriming": {"enable": False}, "procMacro": {"processes": 1},
            "lru": {"capacity": 128}, "checkOnSave": False}


def fixture_replay(project, env, jato):
    """Change only a Python fixture used by Ruff's real Rust integration test."""
    path = project / "crates/ruff_python_parser/resources/valid/other/atom.py"
    original = path.read_bytes()
    test = "valid_syntax::other/atom.py"
    args = [jato, "test", "--locked", "--offline", "-p", "ruff_python_parser", "--test", "fixtures", "--", "--exact", test]
    counters = ("test_hit", "test_miss", "test_stored")
    before = dict.fromkeys(counters, 0)
    samples = []
    try:
        for action, code, hit in [("record", 0, False), ("repeat", 0, True),
                                  ("break_fixture", 101, False), ("restore_fixture", 0, True)]:
            if action == "break_fixture":
                path.write_bytes(original + b"\ndef invalid_python(\n")
            elif action == "restore_fixture":
                path.write_bytes(original)
            run = command(args, project, env, allowed=(code,))
            assert f"test {test} ... " + ("FAILED" if code else "ok") in run.stdout, run.stdout
            after = json.loads(command([jato, "stats", "--json"], project, env).stdout)["counters"]
            delta = {key: after.get(key, 0) - before.get(key, 0) for key in counters}
            assert delta == {"test_hit": int(hit), "test_miss": int(not hit),
                             "test_stored": int(action == "record")}, delta
            samples.append({"step": action, "status": code, **delta})
            before = after
        return {"fixture": str(path.relative_to(project)), "test": test, "runs": samples}
    finally:
        path.write_bytes(original)


def ready_status(jato, project, env, clients=0):
    end = now() + TIMEOUT
    while now() < end:
        status = json.loads(command([jato, "rust-analyzer", "status", "--json"], project, env).stdout)
        backends = status["backends"]
        if len(backends) == 1 and backends[0]["quiescent"] and backends[0]["active_clients"] == clients:
            return status
        time.sleep(0.1)
    raise RuntimeError(f"expected one ready backend with {clients} editors: {status}")


def two_editors(shared, project, env, jato, analyzer):
    """Check that each editor sees its own worktree before counting the live processes."""
    second = project.parent / "sibling"
    command(["git", "worktree", "add", "--quiet", "--detach", second, "HEAD"], project, env)
    editors = []
    answers = []
    times = []
    try:
        with contextlib.ExitStack() as stack:
            for i, tree in enumerate((project, second)):
                path = tree / FILE
                disk = path.read_text().replace(CALL, "\n" * i + "false")
                line = disk[:disk.index("false", disk.index("pub fn line_count("))].count("\n")
                path.write_text(disk)
                load, start = os.getloadavg()[0], now()
                editor = Editor([jato, "rust-analyzer"] if shared else [analyzer], tree,
                                env if shared else dict(env, CARGO_TARGET_DIR=str(tree.parent / f"target-{i}")),
                                {} if shared else editor_settings())
                stack.callback(editor.close)
                editors.append(editor)

                def check(editor=editor, line=line):
                    report = editor.query("diagnostic")
                    errors = [d for d in (report or {}).get("items", []) if d.get("severity") == 1]
                    return len(errors) == 1 and errors[0].get("code") == "E0308" and errors[0]["range"]["start"]["line"] == line

                while not check():
                    if now() - start > TIMEOUT:
                        raise RuntimeError(f"no matching E0308 in {tree} at line {line + 1}")
                    time.sleep(0.1)
                times.append({"ms": round(1000 * (now() - start), 2), "load": round(load, 2), "line": line + 1})
                answers.append(check)
                if shared:
                    ready_status(jato, project, env, i + 1)
                elif not editor.idle.wait(TIMEOUT):
                    raise RuntimeError("standalone analyzer never became ready")
            if not all(answer() for answer in answers):
                raise RuntimeError("an editor showed its sibling's diagnostics")
            roots = [e.child.pid for e in editors]
            if shared:
                status = ready_status(jato, project, env, 2)
                assert set(status["backends"][0]["workspaces"]) == {str(project), str(second)}, status
                roots.append(status["pid"])  # supervisor, backend and children, plus both editor shims
            pss = idle_tree_pss(*roots)
            if pss is None:
                raise RuntimeError("could not measure live editor processes")
            return {"answers": times, "backends": 1 if shared else 2, "editors": len(editors),
                    "pss_kib": pss}
    finally:
        if shared:
            command([jato, "rust-analyzer", "stop"], project, env)


def trial(mode, project, env, jato, analyzer, cycles):
    path = project / FILE
    good = path.read_text()
    assert good.count(CALL) == 1
    line = good[:good.index(CALL)].count("\n") + 1
    col = good.splitlines()[line - 1].index("line_count") + 1
    definition_line = next(i for i, s in enumerate((project / DEFINITION).read_text().splitlines(), 1)
                           if "pub fn line_count(" in s)
    bad = lambda i: good.replace(CALL, f"false /* edit {i} */")
    path.write_text(bad(0))
    samples = []
    check = ["check", "--offline", "--locked", "-p", PACKAGE]
    editor = None
    watcher = None
    events = queue.Queue()
    verifies_inference = False
    last_diagnostic = {}

    def cli(name, arg):
        run = command([jato, name, str(arg), "--json", "--timeout", str(TIMEOUT)],
                      project, env, allowed=(0, 1) if name == "diag" else (0,))
        return json.loads(run.stdout)

    def correct(broken):
        nonlocal verifies_inference
        if mode == "watch":
            out = []
            end = now() + TIMEOUT
            while True:
                msg = events.get(timeout=max(0, end - now()))
                if msg is None:
                    raise RuntimeError("watch stopped: " + "".join(out[-20:]))
                out.append(msg)
                if "jato watch: finished" in msg:
                    text = "".join(out)
                    if broken:
                        return "(exit 101)" in msg and "error[E0308]" in text and f"{FILE}:{line}:" in text
                    return "(exit 0)" in msg
        if mode == "cargo":
            run = command([env["CARGO"], *check, "--message-format=json"], project, env, allowed=(0, 101))
            messages = [json.loads(l) for l in run.stdout.splitlines()]
            errors = [m["message"] for m in messages if m["reason"] == "compiler-message"
                      and m["message"]["level"] == "error"]
            return (run.returncode == 0 and not errors) if not broken else (run.returncode == 101 and any(
                (e.get("code") or {}).get("code") == "E0308" and any(s["line_start"] == line and
                s["file_name"].endswith(str(FILE)) for s in e["spans"]) for e in errors))
        if mode == "diag-package":
            run = command([jato, "diag", "-p", PACKAGE, str(FILE), "--json", "--timeout", str(TIMEOUT)],
                          project, env, allowed=(0, 1))
            result = json.loads(run.stdout)
            expected = "failed" if broken else "passed"
            if result["compiler_check"] != expected or result["packages"] != [PACKAGE]:
                return False
            errors = [d for d in result["diagnostics"] if d["severity"] == "error"]
            return not errors if not broken else any(
                d["code"] == "E0308" and d["line"] == line and d["file"] == str(FILE) for d in errors)
        if mode == "jato":
            result = cli("diag", FILE)
            verifies_inference = "unverified_inference" in result
            last_diagnostic.update(
                compiler_check=result["compiler_check"],
                error_sources=sorted({d["source"] for d in result["diagnostics"] if d["severity"] == "error"}),
                analyzer_fallback=result.get("analyzer_fallback"),
            )
            if not broken and "unverified_files" in result:
                if result["compiler_check"] != "passed" or result["unverified_files"]:
                    raise RuntimeError(f"repair was not compiler-verified: {result}")
            if broken and result["compiler_check"] == "failed" and any(
                d["severity"] == "error" and d["source"] == "rustc" and d["code"] == "E0308"
                and d["file"] == str(FILE) and d["line"] == line for d in result["diagnostics"]
            ):
                # Rustc puts the expected and actual types in span labels. Its
                # primary E0308 message at this exact edit is "mismatched types".
                return True
            errors = [(d["line"], d["code"], d["message"]) for d in result["diagnostics"] if d["severity"] == "error"]
        else:
            report = editor.query("diagnostic")
            if report is None:
                return False
            errors = [(d["range"]["start"]["line"] + 1, d.get("code"), d["message"])
                      for d in report["items"] if d.get("severity") == 1]
        return (not errors) if not broken else any(n == line and code == "E0308" and
            "usize" in message and "bool" in message for n, code, message in errors)

    def navigation(kind):
        if mode == "jato":
            result = cli(kind, FILE if kind == "symbols" else f"{FILE}:{line}:{col}")
            if kind == "def":
                return any(r["file"] == str(DEFINITION) and r["line"] == definition_line for r in result)
            if kind == "refs":
                return any(r["file"] == str(FILE) and r["line"] == line for r in result)
        else:
            pos = {"position": {"line": line - 1, "character": col - 1}}
            method = {"def": "definition", "refs": "references", "hover": "hover", "symbols": "documentSymbol"}[kind]
            if kind == "refs":
                pos["context"] = {"includeDeclaration": True}
            result = editor.query(method, **({} if kind == "symbols" else pos))
            if kind in ("def", "refs"):
                want_file, want_line = (DEFINITION, definition_line) if kind == "def" else (FILE, line)
                locations = result if isinstance(result, list) else [result] if result else []
                return any(r["uri"] == (project / want_file).as_uri() and
                           r["range"]["start"]["line"] + 1 == want_line for r in locations)
        return ("SourceCode" if kind == "symbols" else "line_count") in json.dumps(result)

    def measure(name, valid, start=None, load=None):
        start = now() if start is None else start
        load = os.getloadavg()[0] if load is None else load
        attempts = 1
        while not valid():
            if mode in ("watch", "cargo", "diag-package") or now() - start >= TIMEOUT:
                raise RuntimeError(f"{mode} did not return the expected {name} for {FILE}:{line}")
            attempts += 1
            time.sleep(0.1)
        sample = dict(task=name, ms=round((now() - start) * 1000, 2), attempts=attempts, load=round(load, 2))
        if mode == "jato" and name in ("cold_error", "edit_error", "repeat_error", "repair"):
            sample.update(last_diagnostic)
        samples.append(sample)

    try:
        load, start = os.getloadavg()[0], now()
        if mode == "editor":
            editor = Editor([analyzer], project, env, editor_settings())
        if mode == "watch":
            watcher = subprocess.Popen([jato, "watch", "--", *check], cwd=project, env=env,
                                       stderr=subprocess.PIPE, stdout=subprocess.DEVNULL, text=True)
            def read_events():
                for msg in watcher.stderr:
                    events.put(msg)
                events.put(None)
            threading.Thread(target=read_events, daemon=True).start()
        measure("cold_error", lambda: correct(True), start, load)
        print(mode, samples[-1], file=sys.stderr, flush=True)
        if mode == "jato":
            ready_status(jato, project, env)
        elif editor and not editor.idle.wait(TIMEOUT):
            raise RuntimeError("standalone analyzer never became ready")
        for i in range(cycles):
            if mode != "watch":
                measure("repeat_error", lambda: correct(True))
            for broken, text in [(False, good), (True, bad(i + 1))]:
                load, start = os.getloadavg()[0], now()
                path.write_text(text)
                if editor:
                    editor.change(text)
                measure("edit_error" if broken else "repair", lambda: correct(broken), start, load)
                if not broken and mode in ("jato", "editor"):
                    for kind in ("def", "refs", "hover", "symbols"):
                        measure(kind, lambda: navigation(kind))
        if verifies_inference:
            # Inference diagnostics also run rustc. Move the error with each
            # save so a response from the previous edit cannot pass the check.
            for i in range(cycles):
                text = good.replace(CALL, "\n" * i + "let _ = Vec::new();\n        " + CALL)
                start, load = now(), os.getloadavg()[0]
                path.write_text(text)
                run = command([jato, "diag", str(FILE), "--json", "--timeout", str(TIMEOUT)],
                              project, env, allowed=(1,))
                result = json.loads(run.stdout)
                errors = [(d["source"], d["code"], d["file"], d["line"])
                          for d in result["diagnostics"] if d["severity"] == "error"]
                if (result["compiler_check"] != "failed" or result["unverified_inference"]
                        or errors != [("rustc", "E0282", str(FILE), line + i)]):
                    raise RuntimeError(f"wrong inference verdict for {FILE}:{line + i}: {result}")
                samples.append(dict(task="inference_first" if i == 0 else "inference_edit",
                                    ms=round((now() - start) * 1000, 2), attempts=1, load=round(load, 2),
                                    line=line + i, code="E0282", source="rustc", exit_code=run.returncode))
            path.write_text(good)
            if not correct(False):
                raise RuntimeError("inference diagnostic survived its repair")
        print(mode, "verified", len(samples), "answers", file=sys.stderr, flush=True)
        return samples
    finally:
        if editor:
            editor.close()
        if watcher:
            watcher.terminate()
            watcher.wait(timeout=30)
        if mode == "jato":
            command([jato, "rust-analyzer", "stop"], project, env)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--project", type=Path, required=True)
    parser.add_argument("--scratch", type=Path, default=Path("/var/tmp"))
    modes = ["jato", "editor", "diag-package", "cargo", "watch", "shared-editors", "standalone-editors", "fixture"]
    parser.add_argument("--modes", nargs="+", choices=modes, default=modes)
    parser.add_argument("--runs", type=int, default=3)
    parser.add_argument("--cycles", type=int, default=5)
    parser.add_argument("--jato", default="jato")
    args = parser.parse_args()
    if args.runs < 1 or args.cycles < 1:
        parser.error("runs and cycles must be positive")
    jato, analyzer = shutil.which(args.jato), rust_tool("rust-analyzer")
    cargo_home = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo"))
    project = args.project.resolve(strict=True)
    revision = subprocess.check_output(["git", "-C", project, "rev-parse", "HEAD"], text=True).strip()
    result = {"revision": revision, "kernel": platform.release(), "cpu_count": os.cpu_count(),
              "file": str(FILE), "cycles": args.cycles, "analyzer_threads": 4, "cargo_jobs": 8,
              "versions": {name: subprocess.check_output([exe, "--version"], text=True).strip()
                           for name, exe in [("jato", jato), ("rust-analyzer", analyzer), ("rustc", rust_tool("rustc"))]},
              "samples": {m: [] for m in args.modes}}
    for i in range(args.runs):
        for mode in args.modes[i % len(args.modes):] + args.modes[:i % len(args.modes)]:
            with tempfile.TemporaryDirectory(dir=args.scratch, prefix="ruff-feedback-") as tmp:
                root = Path(tmp).resolve()
                clone = root / "ruff"
                subprocess.run(["git", "clone", "-q", "-c", "advice.detachedHead=false", "--no-local",
                                project.as_uri(), clone], check=True)
                home = root / "cargo-home"
                home.mkdir()
                for name in ("registry", "git"):
                    if (cargo_home / name).exists():
                        (home / name).symlink_to((cargo_home / name).resolve())
                env = {k: v for k, v in os.environ.items() if not k.startswith(
                    ("JATO_", "CARGO_", "RUSTC_", "SCCACHE_", "KACHE_", "RUSTFLAGS"))}
                env.update(CARGO=rust_tool("cargo"), RUSTC=rust_tool("rustc"), RUSTDOC=rust_tool("rustdoc"),
                           PATH=str(Path(analyzer).parent) + os.pathsep + env["PATH"], CARGO_HOME=str(home),
                           CARGO_NET_OFFLINE="true", CARGO_BUILD_JOBS="8", CARGO_TARGET_DIR=str(root / "target"),
                           JATO_CACHE_DIR=str(root / "jato"), JATO_RUST_ANALYZER=analyzer, JATO_RA_THREADS="4",
                           JATO_RA_PRIME="0", JATO_RA_CHECK_ON_SAVE="0", RUSTC_WRAPPER="")
                if mode == "fixture":
                    sample = fixture_replay(clone, env, jato)
                elif mode.endswith("-editors"):
                    sample = two_editors(mode == "shared-editors", clone, env, jato, analyzer)
                    print(mode, sample, file=sys.stderr, flush=True)
                else:
                    sample = trial(mode, clone, env, jato, analyzer, args.cycles)
                result["samples"][mode].append(sample)
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
