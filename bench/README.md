# Jato benchmarks

## Ruff

On December 2, 2026, we measured Jato 0.20.14, Kache 2.4.0 and sccache 0.20.1 on Ruff 0.17.6. The full CLI workload builds a working linter and formatter. The parser workload checks a single package and runs its unit, integration and documentation tests. The workspace workload checks all 55 packages. [Ruff source at the measured commit](https://github.com/astral-sh/ruff/tree/a7ba68b4919e56b6af949a42b2da38fe4eec67a9)

### How the builds were measured

The host is a shared Fedora 44 server with an AMD EPYC 9354, 32 cores, 64 hardware threads, 251.6 GiB of RAM, and a Btrfs filesystem with Zstandard compression. The runs use Rust 1.100.0 and Ruff's development profile, which enables incremental compilation, optimization level 1 and line-table debug information. [Ruff development profile](https://github.com/astral-sh/ruff/blob/a7ba68b4919e56b6af949a42b2da38fe4eec67a9/Cargo.toml#L346)

Each tool got its own Git checkout, targets, local build cache, and daemon where applicable. The build comparison gave Cargo eight jobs per tool and started all three tools together at each step. Each of the three trials started with empty targets and empty build caches. Cargo used a pre-fetched registry offline. Linux managed its filesystem page cache throughout. The diagnostic and editor measurements overlapped part of the CLI build comparison on this shared host.

The Jato release executable used for the measurements was built from the tagged source. Kache used its Cargo shim, compiler wrapper and new-target seeding. sccache was configured to cache incremental crates and recognize all four checkout roots. All three tools could cache C compilations. Each cache had a 40 GiB budget. [Kache setup](https://github.com/kunobi-ninja/kache/blob/v2.4.0/docs/getting-started/worktrees.mdx) · [sccache Rust settings](https://github.com/mozilla/sccache/blob/v0.20.1/docs/Rust.md)

### From a saved edit to an answer

We measured Jato 0.20.14 and a standalone editor on the same type mismatch in Ruff. The harness required E0308 on the edited line, then checked that the repair cleared the error. Each of three cold starts was followed by five edits and repairs. Jato verified each clean repair with rustc. The one-minute load averages were 75.2–159.6. [All diagnostic samples](ruff-0.20.14/feedback.json)

| Ruff edit loop, median time | Jato CLI | Standalone rust-analyzer in an editor |
| --- | ---: | ---: |
| Cold start to the first type error | 7.22 s | 10.64 s |
| Report a saved type error | 363.8 ms | 61.9 ms |
| Confirm a saved repair | 811.9 ms | 54.5 ms |
| Go to definition | 14.0 ms | 0.8 ms |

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
