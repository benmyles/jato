"""Exercise lint-safe edits, program verification and repeated test measurements."""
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
        '#[test] fn known() { assert_eq!(answer(), 42); }\n'
    )
    (src / "main.rs").write_text('fn main() { println!("{}", bench_edit_probe::answer()); }\n')
    subprocess.run(["cargo", "generate-lockfile", "--offline"], cwd=project, check=True)
    output = subprocess.check_output(
        [sys.executable, repo / "bench/compare.py", "--project", project, "--edit", "src/lib.rs",
         "--verify", "bench_edit_probe", "--tools", *tools, "--no-rebuilds", *tools,
         "--test-lib", "bench_edit_probe",
         "--runs", "1", "--edits", "1", "--offline", "--scratch", root,
         *(["--jato", args.jato] if args.jato else [])],
    )
    result = json.loads(output)
    assert result["verified_stdout_sha256"] == hashlib.sha256(b"42\n").hexdigest()
    assert result["verified_exit_code"] == 0
    for tool in tools:
        assert set(result["median"][tool]) == {
            "cold", "fresh", "edit_first", "edit", "undo", "test_first", "test_repeat"
        }
        first, = result["samples"][tool]["test_first"]
        assert first["tests_passed"] == 1 and first["test_binaries_skipped"] == 0
        repeats = result["samples"][tool]["test_repeat"]
        assert len(repeats) == 3
        for sample in repeats:
            assert sample["tests_passed"] + sample["test_binaries_skipped"] == 1
            if tool != "jato-dev":
                assert sample["tests_passed"] == 1
