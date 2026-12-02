# Jato benchmarks

## Ruff

On December 2, 2026, we measured Jato 0.20.13, Kache 2.4.0 and sccache 0.20.1 on Ruff 0.17.6. The full CLI workload builds a working linter and formatter. The parser workload checks a single package and runs its unit, integration and documentation tests. The workspace workload checks all 55 packages. [Ruff source at the measured commit](https://github.com/astral-sh/ruff/tree/a7ba68b4919e56b6af949a42b2da38fe4eec67a9)

### How the builds were measured

The host is a shared Fedora 44 server with an AMD EPYC 9354, 32 cores, 64 hardware threads, 251.6 GiB of RAM, and a Btrfs filesystem with Zstandard compression. The runs use Rust 1.100.0 and Ruff's development profile, which enables incremental compilation, optimization level 1 and line-table debug information. [Ruff development profile](https://github.com/astral-sh/ruff/blob/a7ba68b4919e56b6af949a42b2da38fe4eec67a9/Cargo.toml#L346)

Each tool got its own Git checkout, targets, local build cache, and daemon where applicable. The build comparison gave Cargo eight jobs per tool and started all three tools together at each step. Each of the three trials started with empty targets and empty build caches. Cargo used a pre-fetched registry offline. Linux managed its filesystem page cache throughout.

The Jato release executable used for the measurements was built from the tagged source. The environment record includes its SHA-256. Kache used its Cargo shim, compiler wrapper and new-target seeding. sccache was configured to cache incremental crates and recognize all four checkout roots. All three tools could cache C compilations. Each cache had a 40 GiB budget. [Kache setup](https://github.com/kunobi-ninja/kache/blob/v2.4.0/docs/getting-started/worktrees.mdx) · [sccache Rust settings](https://github.com/mozilla/sccache/blob/v0.20.1/docs/Rust.md)

The build and test tables report median elapsed seconds. Each build or check row has three samples per tool. The further-edits row takes the median of three edits within each trial, then the median across trials. Each repeated-test row has nine samples per tool. The load figures are Linux one-minute load averages at the start of each command. [Measurement environment and UTC times](ruff-0.20.13/environment.json)

### Build the Ruff CLI

`build --locked -p ruff` built the Ruff executable in the development profile. Cargo printed 314 compilation lines per cold build. The checkout steps used independent copies of the clean Git clone. The harness ran `ruff version` after each build and required the exact changed output after each source edit and the original output after undo. The one-minute load averages at the start of the steps were 66.8–141.7. [Raw samples](ruff-0.20.13/cli-build.json)

| Task (median seconds) | Jato 0.20.13 | Kache 2.4.0 | sccache 0.20.1 |
| --- | ---: | ---: | ---: |
| Empty cache and target | 144.52 | 150.96 | 104.03 |
| Repeat in the populated target | 0.369 | 0.323 | 0.315 |
| Delete and recreate the original target | 1.50 | 10.27 | 32.40 |
| New target outside the same checkout | 2.41 | 63.22 | 72.60 |
| First command in another checkout | 1.90 | 33.39 | 63.19 |
| Edit in that checkout and run again | 4.24 | 7.31 | 2.87 |
| Edit another checkout before its first command | 10.14 | 44.03 | 68.10 |
| Fresh checkout with a manifest-only edit | 3.59 | 36.30 | 70.76 |
| First source edit in the restored target | 4.04 | 4.70 | 7.34 |
| Further source edits in that target | 2.86 | 3.73 | 2.69 |
| Undo the edits and run again | 0.530 | 2.55 | 1.59 |
| First run of 235 parser library tests | 23.42 | 27.20 | 20.78 |
| Repeat those 235 tests | 0.262 | 0.281 | 0.280 |

### Check and test the parser

`check --locked -p ruff_python_parser` ran in linked Git worktrees. Each edit added a public function to the parser. The test step ran the full package, including integration tests and doctests. The one-minute load averages at the start of the steps were 83.0–160.0. [Raw samples](ruff-0.20.13/parser-check.json)

| Task (median seconds) | Jato 0.20.13 | Kache 2.4.0 | sccache 0.20.1 |
| --- | ---: | ---: | ---: |
| Empty cache and target | 12.84 | 13.07 | 13.33 |
| Repeat in the populated target | 0.038 | 0.143 | 0.168 |
| Delete and recreate the original target | 0.197 | 3.97 | 3.92 |
| New target outside the same checkout | 0.280 | 5.45 | 12.03 |
| First command in another checkout | 0.242 | 5.93 | 9.99 |
| Edit in that checkout and run again | 1.21 | 4.29 | 1.03 |
| Edit another checkout before its first command | 1.99 | 7.05 | 10.88 |
| Fresh checkout with a manifest-only edit | 1.17 | 5.96 | 10.09 |
| First source edit in the restored target | 1.24 | 1.35 | 1.55 |
| Further source edits in that target | 0.900 | 1.01 | 0.797 |
| Undo the edits and run again | 0.062 | 1.13 | 0.352 |
| First run of 811 parser tests | 25.78 | 26.81 | 24.57 |
| Repeat those 811 tests | 0.721 | 1.10 | 1.09 |

In each parser trial Jato stored 3 passing test-binary runs and served 9 test-binary hits across the three repeats. Cargo reported 811 individual passes per invocation.

### Check the entire workspace

`check --locked --workspace` covered all 55 workspace packages. The checkout steps used linked Git worktrees. The source edit added a public function in `ruff_source_file`. After the final check, each tool ran that package’s tests. The one-minute load averages at the start of the steps were 51.1–156.7. [Raw samples](ruff-0.20.13/workspace-check.json)

| Task (median seconds) | Jato 0.20.13 | Kache 2.4.0 | sccache 0.20.1 |
| --- | ---: | ---: | ---: |
| Empty cache and target | 95.09 | 91.15 | 96.12 |
| Repeat in the populated target | 0.424 | 0.412 | 0.433 |
| Delete and recreate the original target | 0.598 | 6.02 | 23.74 |
| New target outside the same checkout | 1.15 | 61.50 | 75.29 |
| First command in another checkout | 7.25 | 32.09 | 65.44 |
| Edit in that checkout and run again | 47.08 | 47.79 | 22.91 |
| Edit another checkout before its first command | 23.43 | 53.04 | 60.55 |
| Fresh checkout with a manifest-only edit | 3.81 | 32.53 | 61.88 |
| First source edit in the restored target | 23.45 | 26.58 | 56.52 |
| Further source edits in that target | 19.15 | 22.57 | 22.86 |
| Undo the edits and run again | 1.32 | 23.52 | 8.87 |
| First run of 33 source-file tests | 1.98 | 1.98 | 1.73 |
| Repeat those 33 tests | 0.499 | 0.473 | 0.490 |

### From a saved edit to an answer

In `crates/ruff_source_file/src/lib.rs`, the harness replaced `self.index.line_count()` with `false`. The answer had to report E0308 at line 90, and the repair had to clear the error. Navigation had to return the correct definition, reference, hover text and symbols. The load averages across these samples were 58.2–100.7. [Raw samples](ruff-0.20.13/feedback.json)

| Median milliseconds | Jato CLI | Standalone editor | Jato package diagnostic | Cargo package check | Jato watch |
| --- | ---: | ---: | ---: | ---: | ---: |
| First correct E0308, cold start | 40150.64 | 7286.44 | 1483.00 | 639.83 | 932.18 |
| Save the edit and report E0308 | 433.80 | 42.89 | 330.05 | 253.84 | 245.03 |
| Save the repair and report a clean result | 752.88 | 39.06 | 28.61 | 237.65 | 17.31 |
| Ask for the same error again | 325.50 | 7.05 | 330.31 | 253.66 | — |

| Warm navigation, median milliseconds | Jato CLI | Standalone editor |
| --- | ---: | ---: |
| Go to definition | 5.63 | 0.92 |
| Find references | 118.32 | 87.78 |
| Show hover text | 8.79 | 2.65 |
| List file symbols | 7.04 | 3.27 |

The five configurations ran one at a time, rotating their order across three trials. Each started with an empty target and cache and timed five edits and repairs. For the clean repair, Jato checked the owning package with rustc before returning. The editor held an LSP connection to the toolchain’s rust-analyzer. Each Jato CLI sample started a new process. Both analyzers used four worker threads, with eager cache priming and their background check-on-save disabled. The Jato package diagnostic used rustc on all package targets. Cargo and the watcher ran a package check. Watch timing includes its debounce.

For the inference case, the ordinary `jato diag FILE` command had to return a rustc E0282 at the newly edited line. The analyzer and the compiler target were warm after the repair checks. The first E0282 check in each trial took a median of **1.22 s**. The next four edits per trial took a median of **969.2 ms** across 12 saves.

### Two editors in two worktrees

Two live clients opened linked worktrees of the same revision with the type error at different lines. Both had to report their own line while connected. Once both editors were ready, the harness summed Linux proportional set size (PSS) across their processes and descendants. PSS divides the cost of shared pages among the processes that use them. The Jato total includes both editor shims, the daemon and the backend. Three trials per configuration started at load averages of 49.5–117.8. [Raw samples](ruff-0.20.13/editors.json)

| Median across three trials | Jato shared analyzer | Two standalone analyzers |
| --- | ---: | ---: |
| Memory with both editors ready | 1.02 GiB | 2.43 GiB |
| Open second worktree to correct diagnostic | 6.64 s | 7.31 s |

### A test pass after a fixture changes

Ruff’s `valid_syntax::other/atom.py` passed and was replayed on the next invocation. Adding invalid Python to `crates/ruff_python_parser/resources/valid/other/atom.py` made Jato run it again and return exit 101. Restoring the fixture bytes replayed the original pass. All four invocations used the same Rust test source. [Exit codes and cache-counter deltas](ruff-0.20.13/fixture.json)

### Reproduce the Ruff runs

Use Linux with Git, Python 3, a C toolchain, and the versions of Jato, Kache and sccache listed above on `PATH`. Kache needs its matching `kache-engine`. Run these commands in Bash from the Jato checkout.

```bash
work=$(mktemp -d /var/tmp/jb.XXXXXXXX)
git clone --depth 1 --branch 0.17.6 https://github.com/astral-sh/ruff.git "$work/ruff"
test "$(git -C "$work/ruff" rev-parse HEAD)" = a7ba68b4919e56b6af949a42b2da38fe4eec67a9
rustup toolchain install 1.100.0 --profile minimal --component rust-analyzer --component rust-src
export RUSTUP_TOOLCHAIN=1.100.0 RUST_TEST_THREADS=8
export CARGO_HOME="$work/cargo-home"
cargo fetch --locked --manifest-path "$work/ruff/Cargo.toml"

cache_args=(--offline --parallel --project "$work/ruff" --scratch "$work"
  --tools jato kache-shim sccache --sccache-worktrees --c-compilers own
  --jobs 8 --cache-gib 40 --runs 3)

python3 -B bench/compare.py "${cache_args[@]}" --package ruff \
  --edit crates/ruff/src/commands/version.rs --edit-output 'ruff ' \
  --verify 'ruff version' --test-lib ruff_python_parser > "$work/cli-build.json"

python3 -B bench/compare.py "${cache_args[@]}" --git-worktrees --command check \
  --package ruff_python_parser --edit crates/ruff_python_parser/src/lib.rs \
  --test-package ruff_python_parser > "$work/parser-check.json"

feedback_args=(--project "$work/ruff" --scratch "$work")
python3 -B bench/ruff-feedback.py "${feedback_args[@]}" \
  --modes jato editor diag-package cargo watch --runs 3 --cycles 5 > "$work/feedback.json"
python3 -B bench/ruff-feedback.py "${feedback_args[@]}" \
  --modes shared-editors standalone-editors --runs 3 > "$work/editors.json"
python3 -B bench/ruff-feedback.py "${feedback_args[@]}" \
  --modes fixture --runs 1 > "$work/fixture.json"

python3 -B bench/compare.py "${cache_args[@]}" --git-worktrees --command check \
  --edit crates/ruff_source_file/src/lib.rs --test-package ruff_source_file \
  --cargo-args --workspace > "$work/workspace-check.json"
```
