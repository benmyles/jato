"""An unmodified project lint policy must accept the benchmark's public edit."""
from pathlib import Path
import subprocess
import sys
import tempfile

repo = Path(__file__).resolve().parents[1]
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
    subprocess.run(
        [sys.executable, repo / "bench/compare.py", "--project", project, "--edit", "src/lib.rs",
         "--verify", "bench_edit_probe", "--tools", "cargo", "--no-rebuilds", "cargo",
         "--runs", "1", "--edits", "1", "--offline", "--scratch", root],
        check=True, stdout=subprocess.DEVNULL,
    )
