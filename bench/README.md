# Jato benchmarks

Run the scripts from the repository root on Linux. Use a project with a
`Cargo.lock` and a scratch directory with room for its copies. Each script
except `dev_edits.py` prints JSON on stdout. Use `--jato /path/to/jato` to select a binary in
`compare.py`, `concurrent.py` or `loop.py`.

## Warm edits with live tests

```bash
python3 bench/dev_edits.py --before /path/to/old/jato --jato /path/to/new/jato
```

This comparison generates three isolated copies of a dependency-free
crate. It runs the old and new dev profiles and Cargo with equivalent
optimization, debug and incremental settings to the new profile. Each
round changes one of 25 modules, assigns a fresh tool-call ID and checks
the edited value in a live test. The table reports elapsed seconds, CPU
seconds and Linux block output in MiB. The medians exclude the first run.
Block output measures writes charged to the process tree. Compression
and filesystem sharing affect the space the files eventually occupy.

## Compare builds and edits

```bash
python3 bench/compare.py --project /path/to/project --edit src/lib.rs \
  --verify 'my-program --version' --tools cargo jato jato-dev \
  --git-worktrees --parallel --offline --runs 3 > builds.json
```

| Tool | Command and settings |
| --- | --- |
| `cargo` | Plain Cargo with the project's settings |
| `jato` | `jato cargo` with the project's settings and target layout |
| `jato-dev` | `jato dev` with its compile-speed profile and private target |
| `jato-unlimited` | `JATO_JOBS=0 jato cargo` in the concurrency benchmark |

Each contender gets a copy of the project, its own build cache and separate
targets. With `--git-worktrees`, the first copy is a clone of committed HEAD
and later copies are linked worktrees. Without that flag the script copies
the working files. Use `--offline` after fetching dependencies. Add
`--package NAME` to select a package and `--jobs N` to set Cargo's job count.

The script measures the first command, a repeat, new checkouts, an edit to
a manifest, source edits and an undo. It also removes the original target
and selects a new one when every tool uses ordinary targets. When a run
includes `jato-dev`, it omits these two steps for every contender.
`--parallel` starts each timed step together. The report includes elapsed
seconds, CPU seconds, system load and tool versions. `--extents` also syncs
the scratch filesystem and measures shared Btrfs extents outside the timer.

With `--verify`, the script runs the executable immediately after each
build, outside the timer. Each invocation must succeed and print the
expected output. To check a visible change, pass `--edit-output TEXT` with
a string that appears once in both the edited file and the output. The
script inserts a different marker for each edit and checks for it.

For private builds, verification requests Cargo's JSON artifact paths.
This keeps paths usable after the command exits and can prevent automatic
path sharing across worktrees. To measure sharing with ordinary command
output, use `--command check` or leave off `--verify`.

```bash
python3 bench/compare.py --project /path/to/project --edit src/lib.rs \
  --command check --package parser --test-package parser \
  --tools cargo jato --git-worktrees --offline --runs 3 > checks.json
```

`--test-package` times the package's tests once and three more times.
`--test-lib` selects just the library tests. Use `jato` for full execution
with `jato cargo test`. The benchmark compares test counts on full runs.
For `jato-dev`, `tests_passed` counts fresh passes and
`test_binaries_skipped` counts executables skipped after a previous pass.
Other available comparison tools are `kache`, `kache-shim` and `sccache`.
Use `--help` for their compiler and cache options.

## Concurrent builds

```bash
python3 bench/concurrent.py --project /path/to/project --builds 4 \
  --tools cargo jato jato-dev jato-unlimited --command check \
  --same-flags --offline --runs 2 > concurrent.json
```

Each group starts with a fresh cache shared by its checkouts. The default
uses different compiler flags in each checkout. `--same-flags` gives all
of them the same command. Use `--command build --verify 'my-program --version'`
to check every executable. `--jato-max-size 16MiB` limits each Jato cache.

`each` lists completion times in ascending order, measured from group
start. `seconds` is the last completion. The script samples runnable
processes, concurrent compilers and total resident memory every 200 ms.
Short runs can finish between samples. Shared pages count once per process.

## Rust and Go edit loops

```bash
python3 bench/loop.py --mode cargo --runs 6 --libs 12 --jobs 2 > loop.json
```

The script generates two small Git projects with local libraries, a
program and a test. It alternates which language runs first. It checks
each executable's output, introduces and fixes a type error, edits the
program and changes a library. Rust uses `check` for the type error. Go
uses `build`, which also links successful programs. The report separates
the time Go takes to prepare its standard library and test tools. Use
`--mode dev` to measure the private development profile.

## Unicode table changes across worktrees

```bash
python3 bench/regex-branches.py --regex /path/to/regex \
  --baseline /path/to/baseline/jato --candidate /path/to/candidate/jato \
  --mode cargo --runs 3 > branches.json
```

The local regex repository must contain the [earlier revision](https://github.com/rust-lang/regex/commit/4226f214c56e584304520adb9080bcc4c792390e)
and the [Unicode update](https://github.com/rust-lang/regex/commit/fde4946d4a3cb367338a21493ec91ec7106a12b4).
Cargo needs their registry data offline. The benchmark times `run`,
including execution of a program that checks every Unicode scalar. It
verifies the expected word-character count and edit marker after each
change. Both Jato binaries must support the chosen mode. `--warm-merge`
returns to the original checkout for the edited update.
