# Jato benchmarks

## Rust and Go edit loops

Use `python3 bench/loop.py --jato /path/to/jato --go /path/to/go --runs 6` to compare a Rust development build with a Go build on the same machine. The script creates two small Git projects under `--scratch` or the system temporary directory. Each has a main program, one test and 12 local libraries by default. Both builds use private caches, two jobs and no third-party dependencies. Use `--libs` and `--jobs` to vary the shape of the project and the concurrency.

The JSON report includes first commands in a new project, medians for unchanged repeats, a type error and its repair, a further edit to the program and a change to one library. It alternates which tool goes first on successive repetitions. Each pair runs in sequence. The script checks the output of each built program, the expected compiler error and the test result. The build timer ends before the output check.

Rust uses the standard library supplied with the compiler. Preparing Go's standard library and test tools takes a separate, reported step. The diagnostic comparison uses `jato diag --json` and `go build`, which includes linking when the Go code is valid. The next edit changes the program again before timing `run`. For edits made while a watcher is running, use `bench/feedback.py`.

## Concurrent builds

Use `--command check` to measure concurrent checks. The default is `--command build`. Only a build produces a program for `--verify`. With `--post-cargo`, `index_writers` reports each active writer’s cumulative counters for the full group. Compare the wait and hold times in microseconds with the per-target phases in milliseconds. Waits in separate processes can overlap.

Each target’s `recordings` array breaks down attempts to record a whole build, including attempts that stopped before publication. The time in `record_ms` is already part of `publish_build_ms`. A pass can skip recording, so the two arrays can differ in length. A small `join_sync_ms` means little time was left to wait for the worker at that point. Check `index_writers` for sync time while the worker held the lock and other writers could have waited.

Use each target’s `index_leases` to find the longest wait and the longest time holding the index lock in microseconds. The two can be from different writes. The commit and sync timings here describe the longest hold. Use `index_writers` for totals across all holds in the group.

Run `python3 bench/concurrent.py --project /path/to/project --verify program --tools jato jato-unlimited --builds 4 --runs 2 --post-cargo`. Each group starts with a private empty cache shared by all four builds. Each checkout gets a distinct compiler setting. The two modes use Jato's default compiler limit and `JATO_JOBS=0`, respectively. Add `--jato-max-size 16MiB` to limit each private cache. Check `evicted` to see whether it actually filled. A budget smaller than twice the size of an entry can cause Jato to skip storing it.

The benchmark drains stderr independently and reports completion times in ascending order in `each`. With `--post-cargo`, `targets` gives each checkout's elapsed seconds in launch order and the consecutive phases from its `jato why --target-dir` report in milliseconds. Reports are read outside the timed interval. An empty `passes` array means the report contained no phase timings. A retry can have more than one pass. Index counters cover the entire shared cache, so waits from different processes can overlap.

Add `--same-flags` to run the same command in every checkout and allow concurrent builds to share results. Compare `hit` and `miss` for compiler requests in each group. The `coalesce_waits` counter counts requests that waited for a matching command, `coalesce_wait_ms` sums their wait times and `coalesced` counts requests that found a usable result on a later lookup. A publication just before locking can also produce a hit without a wait. The waits can overlap.

## Diverging worktrees

Jato 0.22.25 can retain more than one incremental snapshot of a compiler command. The comparison builds the real `regex-syntax` crate at two revisions across its Unicode table update. It revisits each revision in a fresh worktree with a one-function edit. Each executable checks every Unicode scalar and prints the number of word characters and the edit marker. All three contenders produced 144,667 on the earlier tables and 162,226 on the later ones, with the correct marker at every step. [Earlier revision](https://github.com/rust-lang/regex/commit/4226f214c56e584304520adb9080bcc4c792390e) · [Unicode update](https://github.com/rust-lang/regex/commit/fde4946d4a3cb367338a21493ec91ec7106a12b4)

Median wall-clock seconds over three repetitions on December 4, 2026. The host ran Rust 1.100.0 on Btrfs with an AMD EPYC 9354, 32 physical cores and 64 hardware threads. One-minute load ranged from 76 to 85. All three contenders ran concurrently with private stores and targets, Cargo jobs set to three, incremental compilation enabled, and an optimized development profile (`opt-level=2`). Whole-build reuse was disabled, state could be replaced immediately, and each compiler was observed to isolate the effect of incremental sessions.

| Step | Stock Cargo | Jato 0.22.24 | Opt-in candidate |
| --- | ---: | ---: | ---: |
| Cold build of the first revision | 5.21 | 5.56 | 5.89 |
| Build the Unicode update in a new worktree | 4.77 | 2.22 | 2.28 |
| Return to the earlier tables with an edit | 4.76 | 2.28 | 1.69 |
| Return to the updated tables with an edit | 6.24 | 4.07 | 2.48 |

On the last two steps, median user plus system CPU time fell from 3.56 to 2.10 seconds and from 3.71 to 2.25 seconds against 0.22.24. On the cold build the candidate took 0.33 seconds longer. After all four steps, median reported cache storage was 185.9 MiB for the candidate and 155.6 MiB for 0.22.24.

A second three-repetition run used the normal whole-build and state retention policies. Host load ranged from 153 to 244. On return to the earlier tables the medians were 6.41 s for Cargo, 1.86 s for 0.22.24 and 1.81 s with the opt-in. On return to the updated tables they were 4.91 s, 2.40 s and 1.78 s. The opt-in cold medians were 10.49 s against 10.36 s for 0.22.24 and 8.06 s for Cargo.

The 0.22.26 cancellation fix was also compared with opt-in 0.22.25 under the normal policies, with three repetitions at load 88–104. Returning to the earlier revision took 4.20 s versus 3.05 s, with 2.33 CPU seconds in both. Returning to the later revision took 3.99 s versus 4.21 s, with 2.27 versus 2.30 CPU seconds. A separate cancellation test verified complete reclamation on retry with both tree and packed storage.

Run `python3 bench/regex-branches.py --regex /path/to/regex --baseline /path/to/old/jato --candidate /path/to/new/jato`. The clone must contain both revisions and Cargo must have cached their registry resolution for offline use. Add `--defaults` to include whole-build reuse and the normal recording policy. [Benchmark source](regex-branches.py)

### Merging into an already-populated target

The warm merge builds the original Unicode tables in one worktree and the updated tables in a sibling. It then checks out the updated tables plus a one-function edit in the first worktree, preserving its Cargo target and native incremental session. The expected executable output includes the count of 162,226 word characters and the new edit marker. The 0.22.27 compiler can receive a newer, better matching session alongside its existing one. All three opt-in runs in each configuration recorded one `state_warm_given`. A separate pinned-nightly test verifies reuse of a donor-only object in the newly completed session.

On the same machine and toolchain, with three repetitions and two opt-in Jato versions, the merge step gave these medians. Values show wall seconds followed by user plus system CPU seconds.

| Configuration | Stock Cargo | Jato 0.22.26 | Jato 0.22.27 |
| --- | ---: | ---: | ---: |
| Normal recording policies, load 107–114 | 3.93 / 3.35 | 4.50 / 3.58 | 3.28 / 2.21 |
| Unit recording in isolation, load 80–112 | 4.56 / 3.23 | 5.49 / 3.50 | 5.27 / 2.14 |

Add `--warm-merge --baseline-opt-in` to the branch benchmark command above, with 0.22.26 as the baseline and 0.22.27 as the candidate. Add `--defaults` for the normal-policy comparison.

### Build-script descriptor sets

A separate local stress fixture generated a Protobuf descriptor set from 48 imported source files containing 26,400 messages. The parent build script also reads a setting that changes on each build. Four changes to that setting kept the schemas identical. The opt-in recorded four tool hits. Each resulting executable reported the same descriptor digest as stock Cargo and the current setting. On the same host, at load 146–185, median entire-build wall times were 1.59 s for stock Cargo, 2.79 s for 0.22.24 and 2.30 s with the opt-in. Median user plus system CPU was 0.86 s, 1.01 s and 0.40 s respectively. Observing a small build can still cost more wall time than regenerating its descriptor set.

## Ruff

On December 2, 2026, we measured Jato 0.20.14, Kache 2.4.0 and sccache 0.20.1 on Ruff 0.17.6. The full CLI workload builds a working linter and formatter. The parser workload checks a single package and runs its unit, integration and documentation tests. The workspace workload checks all 55 packages. [Ruff source at the measured commit](https://github.com/astral-sh/ruff/tree/a7ba68b4919e56b6af949a42b2da38fe4eec67a9)

As a December 4 control on the same Ruff revision, paired 0.22.24 and opt-in 0.22.25 runs first checked `ruff_python_parser` and then ran its package tests. Both builds compiled 95 units and passed 811 tests. At load 88 the first test took 85.72 s versus 85.10 s, with 129.14 versus 127.52 CPU seconds. This is one paired run.

### How the builds were measured

The host is a shared Fedora 44 server with an AMD EPYC 9354, 32 cores, 64 hardware threads, 251.6 GiB of RAM, and a Btrfs filesystem with Zstandard compression. The runs use Rust 1.100.0 and Ruff's development profile, which enables incremental compilation, optimization level 1 and line-table debug information. [Ruff development profile](https://github.com/astral-sh/ruff/blob/a7ba68b4919e56b6af949a42b2da38fe4eec67a9/Cargo.toml#L346)

Each tool got its own Git checkout, targets, local build cache, and daemon where applicable. The build comparison gave Cargo eight jobs per tool and started all three tools together at each step. Each of the three trials started with empty targets and empty build caches. Cargo used a pre-fetched registry offline. Linux managed its filesystem page cache throughout. The diagnostic and editor measurements overlapped part of the CLI build comparison on this shared host.

The Jato release executable used for the measurements was built from the tagged source. The environment record includes its SHA-256. Kache used its Cargo shim, compiler wrapper and new-target seeding. sccache was configured to cache incremental crates and recognize all four checkout roots. All three tools could cache C compilations. Each cache had a 40 GiB budget. [Kache setup](https://github.com/kunobi-ninja/kache/blob/v2.4.0/docs/getting-started/worktrees.mdx) · [sccache Rust settings](https://github.com/mozilla/sccache/blob/v0.20.1/docs/Rust.md)

The build and test tables report median elapsed seconds. Each build or check row has three samples per tool. The further-edits row takes the median of three edits within each trial, then the median across trials. Each repeated-test row has nine samples per tool. The load figures are Linux one-minute load averages at the start of each command. [Measurement environment and UTC times](ruff-0.20.14/environment.json)

### Build the Ruff CLI

`build --locked -p ruff` built the Ruff executable in the development profile. Cargo printed 314 compilation lines per cold build. The checkout steps used independent copies of the clean Git clone. The harness ran `ruff version` after each build and required the exact changed output after each source edit and the original output after undo. The one-minute load averages at the start of the steps were 63.8–125.7. [Raw samples](ruff-0.20.14/cli-build.json)

| Task (median seconds) | Jato 0.20.14 | Kache 2.4.0 | sccache 0.20.1 |
| --- | ---: | ---: | ---: |
| Empty cache and target | 138.11 | 120.03 | 96.31 |
| Repeat in the populated target | 0.411 | 0.390 | 0.362 |
| Delete and recreate the original target | 0.943 | 13.52 | 35.59 |
| New target outside the same checkout | 1.71 | 65.59 | 75.14 |
| First command in another checkout | 1.90 | 38.35 | 69.72 |
| Edit in that checkout and run again | 8.89 | 8.18 | 2.88 |
| Edit another checkout before its first command | 9.27 | 44.20 | 66.21 |
| Fresh checkout with a manifest-only edit | 2.01 | 31.45 | 58.49 |
| First source edit in the restored target | 4.62 | 4.03 | 7.26 |
| Further source edits in that target | 2.52 | 2.83 | 2.27 |
| Undo the edits and run again | 0.517 | 2.38 | 1.51 |
| First run of 235 parser library tests | 21.20 | 20.07 | 17.96 |
| Repeat those 235 tests | 0.257 | 0.257 | 0.267 |

### Check and test the parser

`check --locked -p ruff_python_parser` ran in linked Git worktrees. Each edit added a public function to the parser. The test step ran the full package, including integration tests and doctests. The one-minute load averages at the start of the steps were 51.1–102.1. [Raw samples](ruff-0.20.14/parser-check.json)

| Task (median seconds) | Jato 0.20.14 | Kache 2.4.0 | sccache 0.20.1 |
| --- | ---: | ---: | ---: |
| Empty cache and target | 11.50 | 14.18 | 11.74 |
| Repeat in the populated target | 0.029 | 0.159 | 0.134 |
| Delete and recreate the original target | 0.090 | 1.19 | 2.03 |
| New target outside the same checkout | 0.139 | 3.10 | 6.58 |
| First command in another checkout | 0.153 | 4.24 | 6.62 |
| Edit in that checkout and run again | 0.934 | 1.72 | 0.864 |
| Edit another checkout before its first command | 1.01 | 5.54 | 7.65 |
| Fresh checkout with a manifest-only edit | 0.425 | 3.99 | 6.41 |
| First source edit in the restored target | 0.689 | 0.869 | 1.01 |
| Further source edits in that target | 0.757 | 0.673 | 0.662 |
| Undo the edits and run again | 0.053 | 0.909 | 0.294 |
| First run of 811 parser tests | 20.27 | 20.69 | 19.18 |
| Repeat those 811 tests | 0.625 | 0.940 | 0.958 |

In each parser trial Jato stored 3 passing test-binary runs and served 9 test-binary hits across the three repeats. Cargo reported 811 individual passes per invocation.

### Check the entire workspace

`check --locked --workspace` covered all 55 workspace packages. The checkout steps used linked Git worktrees. The source edit added a public function in `ruff_source_file`. After the final check, each tool ran that package’s tests. The one-minute load averages at the start of the steps were 65.4–114.8. [Raw samples](ruff-0.20.14/workspace-check.json)

| Task (median seconds) | Jato 0.20.14 | Kache 2.4.0 | sccache 0.20.1 |
| --- | ---: | ---: | ---: |
| Empty cache and target | 116.26 | 109.20 | 117.45 |
| Repeat in the populated target | 0.714 | 0.628 | 0.444 |
| Delete and recreate the original target | 1.68 | 12.59 | 33.89 |
| New target outside the same checkout | 3.78 | 68.87 | 85.07 |
| First command in another checkout | 9.91 | 40.73 | 81.92 |
| Edit in that checkout and run again | 24.45 | 63.83 | 31.47 |
| Edit another checkout before its first command | 36.39 | 67.43 | 84.51 |
| Fresh checkout with a manifest-only edit | 7.79 | 50.15 | 82.41 |
| First source edit in the restored target | 22.20 | 25.82 | 63.65 |
| Further source edits in that target | 19.02 | 23.23 | 24.72 |
| Undo the edits and run again | 1.15 | 23.90 | 9.25 |
| First run of 33 source-file tests | 2.44 | 3.20 | 2.23 |
| Repeat those 33 tests | 0.523 | 0.488 | 0.498 |

### From a saved edit to an answer

In `crates/ruff_source_file/src/lib.rs`, the harness replaced `self.index.line_count()` with `false`. The answer had to report E0308 at line 90, and the repair had to clear the error. Navigation had to return the correct definition, reference, hover text and symbols. The load averages across these samples were 75.2–159.6. [Raw samples](ruff-0.20.14/feedback.json)

| Median milliseconds | Jato CLI | Standalone editor | Jato package diagnostic | Cargo package check | Jato watch |
| --- | ---: | ---: | ---: | ---: | ---: |
| First correct E0308, cold start | 7224.56 | 10636.52 | 1972.17 | 845.74 | 1438.06 |
| Save the edit and report E0308 | 363.75 | 61.89 | 749.45 | 374.19 | 371.07 |
| Save the repair and report a clean result | 811.91 | 54.47 | 38.85 | 335.01 | 25.35 |
| Ask for the same error again | 385.11 | 5.53 | 722.61 | 360.06 | — |

| Warm navigation, median milliseconds | Jato CLI | Standalone editor |
| --- | ---: | ---: |
| Go to definition | 13.97 | 0.84 |
| Find references | 112.65 | 88.90 |
| Show hover text | 10.60 | 1.96 |
| List file symbols | 10.28 | 4.10 |

The five configurations ran one at a time, rotating their order across three trials. Each started with an empty target and cache and timed five edits and repairs. For the clean repair, Jato checked the owning package with rustc before returning. The editor held an LSP connection to the toolchain’s rust-analyzer. Each Jato CLI sample started a new process. Both analyzers used four worker threads, with eager cache priming and their background check-on-save disabled. The Jato package diagnostic used rustc on all package targets. Cargo and the watcher ran a package check. Watch timing includes its debounce.

For the first type error after a cold start, Jato switched to rustc in all three trials. The five-second wait for analyzer diagnostics is included in those timings. Rust-analyzer supplied the error on all 15 warm edits. The CLI required rustc coverage for all 15 clean repairs.

For the inference case, the ordinary `jato diag FILE` command had to return a rustc E0282 at the newly edited line. The analyzer and the compiler target were warm after the repair checks. The first E0282 check in each trial took a median of **1.41 s**. The next four edits per trial took a median of **1177.5 ms** across 12 saves.

### Two editors in two worktrees

Two live clients opened linked worktrees of the same revision with the type error at different lines. Both had to report their own line while connected. Once both editors were ready, the harness summed Linux proportional set size (PSS) across their processes and descendants. PSS divides the cost of shared pages among the processes that use them. The Jato total includes both editor shims, the daemon and the backend. Three trials per configuration started at load averages of 79.4–114.1. [Raw samples](ruff-0.20.14/editors.json)

| Median across three trials | Jato shared analyzer | Two standalone analyzers |
| --- | ---: | ---: |
| Memory with both editors ready | 1.00 GiB | 2.43 GiB |
| Open second worktree to correct diagnostic | 7.46 s | 8.76 s |

### A test pass after a fixture changes

Ruff’s `valid_syntax::other/atom.py` passed and was replayed on the next invocation. Adding invalid Python to `crates/ruff_python_parser/resources/valid/other/atom.py` made Jato run it again and return exit 101. Restoring the fixture bytes replayed the original pass. All four invocations used the same Rust test source. [Exit codes and cache-counter deltas](ruff-0.20.14/fixture.json)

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
