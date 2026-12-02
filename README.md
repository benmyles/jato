# Jato

Jato is a Cargo build and test cache with a shared Rust language server for Linux. Use it to check the line you just edited, rerun a suite, or pick up a build in a new checkout.

- **Get an answer from the terminal.** `jato diag` reports errors in edited Rust files. `jato def`, `jato refs`, and `jato hover` use the same running rust-analyzer as your other Jato sessions. An editor and a coding agent can work in separate Git worktrees and share one language server.
- **Bring a build to a new checkout.** `jato build` and `jato check` can restore a whole Cargo command into an empty target directory when its inputs match. After an edit, Cargo can build on the dependencies and compiler state Jato kept.
- **Reuse a passing test.** `jato test` checks the test executable and the files, fixtures, and subprocesses it used. It can replay the recorded pass or run the binary again. `jato why` shows which happened.

On Ruff, asking for a method’s definition from the terminal took **14.0 ms** with a warm analyzer. Checking a saved repair and confirming it with rustc took **812 ms**. [Ruff measurements with Jato 0.20.14](bench/README.md#from-a-saved-edit-to-an-answer)

## Install

With Rust 1.89 or newer and a C compiler, install Jato for your user.

```sh
cargo install --locked --git https://github.com/benmyles/jato
jato --version
```

Prebuilt Linux binaries are available for x86_64 and aarch64. They require glibc 2.35 or newer. Build caching requires Linux kernel 5.5 or newer. [Download the latest release](https://github.com/benmyles/jato/releases/latest)

<details>
<summary>Install the Linux binary and verify its checksum</summary>

Download the archive for the architecture printed by `uname -m` and the release's `SHA256SUMS`. From the download directory, run the following.

```sh
archive="jato-linux-$(uname -m).tar.gz"
dest=$(mktemp -d)
grep -F "  $archive" SHA256SUMS | sha256sum --check - &&
  tar -xzf "$archive" -C "$dest" jato &&
  install -Dm755 "$dest/jato" "$HOME/.local/bin/jato" &&
  "$HOME/.local/bin/jato" --version
```

Add `$HOME/.local/bin` to your `PATH` to run `jato` by name.

</details>

For diagnostics and code navigation, install rust-analyzer and the Rust standard library sources for your project's toolchain. With rustup, run this in the project.

```sh
rustup component add rust-analyzer rust-src
```

## Get feedback on an edit

From a Rust checkout, run `jato diag` to check the Rust files you changed, or pass the path to one file. The first query starts rust-analyzer and loads the project. Later commands can use that same process, even from another terminal.

For example, in Ruff 0.17.6, line 90 of `crates/ruff_source_file/src/lib.rs` calls `line_count`. These commands take you from the call to its definition and the code that uses it.

```sh
file=crates/ruff_source_file/src/lib.rs
jato diag "$file"
jato def "$file:90:20"
jato refs "$file:90:20"
jato hover "$file:90:20"
jato symbols "$file"
```

The definition is in `line_index.rs` at line 222. Changing the call to `false` makes `jato diag "$file"` report that line 90 must return a `usize`. Jato enables rust-analyzer’s experimental diagnostics by default, including unresolved names and missing associated functions. Explicit editor settings take precedence.

**A clean result needs a compiler check.** An empty response from a shared rust-analyzer can mean a worktree file was skipped. When a selected file has no findings, `jato diag FILE` asks rustc to check its Cargo package and verifies that the compiler covered the file. It also checks type-inference errors (E0282, E0283 and E0284). If the analyzer cancels a request or takes more than five seconds on the selected files, Jato switches to rustc for the remaining files. It prints a progress message and keeps the original timeout. If Jato cannot establish coverage, the command exits nonzero and identifies the file. [Inference example](bench/ra-inference/README.md)

**To check a saved edit before an editor is ready**, run `jato diag -p ruff_source_file "$file"`. It runs rustc for all targets of that package and reports errors from the selected file. On Ruff the first correct type error took a median of **1.97 s** from an empty cache and target. Omit the file to see all diagnostics from the check. A compiler error elsewhere in the package or its dependencies still gives a failing exit status. Repeat `-p` to check several packages, or use `jato diag --check` for the whole workspace. JSON output includes the selected packages and the compiler verdict. Use `jato check -p PACKAGE --all-targets` when you need to pass Cargo feature flags.

The terminal commands start the service automatically. Use `jato rust-analyzer shim install` to connect your editor too, or leave `jato watch` running for compiler checks on save. If a large workspace is loading, `jato rust-analyzer status` shows waiting diagnostic requests and load errors. `jato diag --timeout 240 FILE` gives a query up to four minutes. The default for diagnostics is ten minutes, including any compiler verification.

| Ruff edit loop, median time | Jato CLI | Standalone rust-analyzer in an editor |
| --- | ---: | ---: |
| Cold start to the first type error | 7.22 s | 10.64 s |
| Report a saved type error | 363.8 ms | 61.9 ms |
| Confirm a saved repair | 811.9 ms | 54.5 ms |
| Go to definition | 14.0 ms | 0.8 ms |

Each Jato timing includes starting the CLI. Jato also checked the repair with rustc. The editor held one connection to rust-analyzer. [Raw diagnostic timings and commands](bench/README.md#from-a-saved-edit-to-an-answer)

## Compare builds on Ruff

The Ruff benchmark builds the CLI, checks all 55 workspace packages, and reruns the parser tests. Jato, Kache, and sccache each use a private cache and the same number of Cargo jobs. [Run the comparison](bench/README.md#reproduce-the-ruff-runs)

## Try a build restore

From an existing Cargo project, build the same code into two fresh target directories.

```sh
build_dirs=$(mktemp -d)
jato build --target-dir "$build_dirs/first"
jato build --target-dir "$build_dirs/second"
jato why
```

On the first build, Cargo compiles your project and Jato records what the build reads and writes. On the second, Jato checks those inputs again. If it can restore the whole build, `jato why` reports `[cargo] restored the complete build`. For a project with a binary, you'll find it under `$build_dirs/second/debug/`.

## Common commands

Replace `cargo` with `jato` for `build`, `check`, `clippy`, `test`, `bench`, and `run`. Keep your usual Cargo flags and any arguments after `--`.

```sh
jato build --release
jato check --all-targets
jato clippy -- -D warnings
jato test --workspace -- --nocapture
jato run
jato cargo +stable build
```

Use `jato cargo` to choose a toolchain or run another Cargo command. For a quick local run, `jato dev run` uses a separate development profile with less debug information.

If another tool starts Cargo for you, setting `RUSTC_WRAPPER` lets it reuse individual compilations. You can try that setup with `RUSTC_WRAPPER="$(command -v jato)" cargo build`.

## Share builds across checkouts

Separate clones and Git worktrees can use the same local cache. Each checkout keeps its own build directory.

Suppose you edit a library in a new worktree. Jato can bring over compiled dependencies, build-script results, and files the Rust compiler saved for the next edit. Cargo then rebuilds the parts affected by your change. Different commands, such as `jato clippy` and `jato test`, can also share the parts of a build they have in common.

On a shared machine, builds using the same cache share a limit on how many compilers run at once. The default is the number of logical CPUs. Set `JATO_JOBS` to change it.

You can start `jato clippy` and `jato test` together in one checkout. When they share a cache and target directory, the second build waits for the first. Use separate target directories if you want both to compile at once.

## Run tests

Cargo groups tests into executables. `jato test` can run several of them in parallel and remembers passing results for each executable as a group. Rustdoc runs the documentation tests. Pass `--no-fail-fast` to keep running other test executables after a failure.

Before reusing a pass, Jato checks the executable, arguments, environment, and files the tests used. It skips recording a run that contacts an external service, leaves changes on disk, or leaves a child process running.

Jato can replay a pass even for a test that reads the clock or draws a random number. To exercise those tests again, force a fresh run.

```sh
JATO_CACHE_TESTS=0 jato test --workspace
```

This keeps the parallel runner and still records eligible passes. When timing the suite, add `JATO_TEST_EVENT_LIMIT=0` to run the test executables without tracking their file access.

If tests compete for a database or another shared resource, limit concurrency in `Cargo.toml`. This example allows up to four test executables at once and four test threads per executable.

```toml
[workspace.metadata.jato]
parallel-tests = 4
test-threads = 4
```

For a single package, use `[package.metadata.jato]`. To override the settings for one run, set `JATO_PARALLEL_TESTS` or `JATO_TEST_THREADS`.

## Find out what was reused

Run `jato why` in your workspace after a build or test to see which crates compiled, what changed, and why individual test binaries ran again.

Run `jato stats` for totals across the cache, including builds restored, compiler wait time, and space used. If the cache is growing quickly, `jato stats --storage` shows what each workspace stored in the past hour. Use `jato stats --disk` to measure disk use or `jato stats --json` in scripts.

For a detailed log of each decision, run `JATO_LOG=debug jato build`. If a procedural macro reads a variable directly from the environment, name it in `JATO_KEY_ENV` so Jato knows to recompile when its value changes.

## Manage cache storage

Jato normally stores its cache in `~/.cache/jato`, or in `$XDG_CACHE_HOME/jato` if that variable is set. Choose another location with `JATO_CACHE_DIR`. The default budget is 10% of the filesystem size, with a minimum of 10 GiB and a maximum of 100 GiB. Jato makes room automatically as the cache fills.

Run `jato limit` to see the budget or `jato limit 64GiB` to set it to 64 GiB. If multiple machines have access to a shared directory, `jato remote file:///mnt/shared/jato-cache` lets them exchange recorded results.

## Editors and coding agents

Run `jato rust-analyzer status` to see the connected editors and worktrees. Use `jato diag --check FILE` to get rustc diagnostics for a saved file, and add `--json` to semantic queries when another tool needs the result. To run your tests on save, use `jato watch -- test`.

From a Jato checkout, run `./scripts/install-skill` to install the guide for Claude Code, Codex, and Antigravity. [Jato skill](skills/jato/SKILL.md)

## Benchmarks, help, and license

Run `jato --help` for commands and cache settings, or `jato rust-analyzer --help` for editor integration.

Contributors can find the test and release commands in the [development guidelines](AGENTS.md).

Licensed under the [MIT License](LICENSE).
