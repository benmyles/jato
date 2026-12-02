# Jato

Jato is a Cargo build and test cache with a shared Rust language server for Linux. Use it to check the line you just edited, rerun a suite, or pick up a build in a new checkout.

- **Get an answer from the terminal.** `jato diag` reports errors in edited Rust files. `jato def`, `jato refs`, and `jato hover` use the same running rust-analyzer as your other Jato sessions. An editor and a coding agent can work in separate Git worktrees and share one language server.
- **Bring a build to a new checkout.** `jato build` and `jato check` can restore a whole Cargo command into an empty target directory when its inputs match. After an edit, Cargo can build on the dependencies and compiler state Jato kept.
- **Reuse a passing test.** `jato test` checks the test executable and the files, fixtures, and subprocesses it used. It can replay the recorded pass or run the binary again. `jato why` shows which happened.

After a first check of **Ruff’s parser**, repeating it in a fresh Git worktree took **79 ms** with Jato, **3.60 s** with Kache, and **5.93 s** with sccache. In the same Jato 0.20.9 benchmark, the terminal reported a newly saved type error in **72 ms** and found a method’s definition in **5.6 ms** once rust-analyzer was warm. [Measurements on Ruff 0.17.6](bench/README.md#ruff)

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

If `jato diag` reports an unexpected error inside a macro, confirm it with `jato check -p PACKAGE` using your usual features and target. For example, rust-analyzer 1.100.0 reported `E0282` (“type annotations needed”) on an Axum route whose application state contained deeply nested types. Rustc accepted the route. An optional analyzer build with a higher trait-solver depth limit cleared the false positive and still caught a genuine missing annotation. [Reproduction and how to use the fix](bench/ra-inference/README.md)

**To check a saved edit before an editor is ready**, run `jato diag -p ruff_source_file "$file"`. It runs rustc for all targets of that package and reports errors from the selected file. On Ruff the first correct type error took a median of **1.29 s** from an empty cache and target. Omit the file to see all diagnostics from the check. A compiler error elsewhere in the package or its dependencies still gives a failing exit status. Repeat `-p` to check several packages, or use `jato diag --check` for the whole workspace. JSON output includes the selected packages and the compiler verdict. Use `jato check -p PACKAGE --all-targets` when you need to pass Cargo feature flags.

The terminal commands start the service automatically. Use `jato rust-analyzer shim install` to connect your editor too, or leave `jato watch` running for compiler checks on save. If a large workspace is loading, `jato rust-analyzer status` shows waiting diagnostic requests and load errors. `jato diag --timeout 240 FILE` gives a query up to four minutes. The default is two minutes.

A standalone editor with a warm rust-analyzer answered the same go-to-definition request in 0.95 ms. Starting from an empty cache, the first correct type error took 37.7 s through Jato and 8.0 s in the standalone editor. Two editors working in separate Ruff worktrees used **0.96 GiB** with Jato’s shared analyzer and **2.43 GiB** with separate analyzers. Both reported the error from their own worktree. [Diagnostic and memory measurements](bench/README.md#from-a-saved-edit-to-an-answer)

## Jato, Kache, and sccache on Ruff

Ruff is a Python linter and formatter written in Rust. Its CLI took 314 compilations to build from scratch. These are median wall times with Rust 1.100 on a shared 64-thread Linux server, using Ruff’s development profile, private local caches, and eight Cargo jobs per tool. [Pinned Ruff source](https://github.com/astral-sh/ruff/tree/a7ba68b4919e56b6af949a42b2da38fe4eec67a9)

| Median seconds | Jato 0.20.9 | Kache 2.4.0 | sccache 0.20.1 |
| --- | ---: | ---: | ---: |
| Check the parser in a worktree edited before its first build | 0.76 | 4.18 | 6.11 |
| Check the parser after undoing an edit | 0.05 | 0.63 | 0.28 |
| Rerun all 811 parser tests | 0.57 | 0.80 | 0.76 |
| Build the CLI after deleting its target | 4.08 | 4.54 | 19.76 |
| Build the CLI in another checkout | 31.25 | 30.14 | 55.71 |
| Build after further edits to the CLI | 2.03 | 2.07 | 2.00 |
| First CLI build, empty cache and target | 82.86 | 79.10 | 64.48 |

**Building the full CLI in a new checkout now takes 2.83 s with Jato 0.20.11**, compared with 42.26 s on 0.20.10 and 33.04 s on Kache in the same three-round follow-up. Jato can now restore Ruff's compiled allocator along with the Rust code. Each executable passed lint and formatting checks. The earlier table also shows the cost of a cold build and edits to an existing checkout. [Native build timings and raw samples](bench/README.md#native-dependencies-in-a-new-checkout)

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

On Ruff, changing only the Python input of a previously cached parser test made that test run and fail. Restoring the input brought back its original pass. [Four runs with the same Rust test binary](bench/README.md#a-test-pass-after-a-fixture-changes)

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
