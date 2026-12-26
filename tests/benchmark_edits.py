"""An unmodified project lint policy must accept the benchmark's public edit."""
import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile

repo = Path(__file__).resolve().parents[1]
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--jato", help="exercise both public Jato modes alongside Cargo")
args = parser.parse_args()
tools = ["cargo", "jato", "jato-dev"] if args.jato else ["cargo"]
with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    project = root / "crate"
    src = project / "src"
    src.mkdir(parents=True)
    (project / "Cargo.toml").write_text(
        '[package]\nname="bench_edit_probe"\nversion="0.1.0"\nedition="2021"\n'
    )
    (src / "lib.rs").write_text(
        '//! Benchmark fixture.\n#![deny(missing_docs)]\n'
        '/// Answer used by the executable.\npub fn answer() -> u8 { 42 }\n'
    )
    (src / "main.rs").write_text('fn main() { println!("{}", bench_edit_probe::answer()); }\n')
    subprocess.run(["cargo", "generate-lockfile", "--offline"], cwd=project, check=True)
    output = subprocess.check_output(
        [sys.executable, repo / "bench/compare.py", "--project", project, "--edit", "src/lib.rs",
         "--verify", "bench_edit_probe", "--tools", *tools, "--no-rebuilds", *tools,
         "--runs", "1", "--edits", "1", "--offline", "--scratch", root,
         *(["--jato", args.jato] if args.jato else [])],
    )
    result = json.loads(output)
    assert result["verified_stdout_sha256"] == hashlib.sha256(b"42\n").hexdigest()
    assert result["verified_exit_code"] == 0
    for tool in tools:
        assert set(result["median"][tool]) == {"cold", "fresh", "edit_first", "edit", "undo"}
