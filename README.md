# Jato

Jato is a build and test cache for Rust projects that use Cargo. If you built a branch yesterday and open a second checkout of the same code today, Jato can restore the compiled files directly into the new `target/` directory.

## Why choose Jato over kache or sccache?

With kache or sccache, you run Cargo as usual and it asks the cache for each compilation. Both support Linux, macOS, and Windows. Kache can also reuse eligible build-script runs. [Kache guide](https://github.com/kunobi-ninja/kache#why-use-kache) · [sccache guide](https://github.com/mozilla/sccache#usage)

Choose Jato if you often repeat a whole build or test suite on Linux. When the inputs match, `jato build` can restore the finished build without starting Cargo. If a test reads a fixture file, `jato test` can reuse its passing result and run it again when that file changes.

Here's one comparison for ripgrep 14.1.1. Times are seconds, measured on a 16-CPU Linux machine with Btrfs using Rust 1.100's default development profile. Each value is the median of three runs at load averages of 21–30. [Benchmark and raw samples](bench/README.md#ripgrep)

| Build | Jato 0.12.0 | kache 2.3.0 | sccache 0.19.0 |
| --- | ---: | ---: | ---: |
| First build with an empty cache | 10.93 | 7.33 | 8.53 |
| Same sources in an unused target directory | 0.34 | 0.61 | 8.09 |
| Further edits to one source file | 0.52 | 0.53 | 0.47 |

## Install

### Download the Linux binary

Run `uname -m` and download the matching archive (`x86_64` or `aarch64`) and `SHA256SUMS` from the [latest GitHub release](https://github.com/benmyles/jato/releases/latest). The binaries are built on Ubuntu 22.04 for systems with glibc 2.35 or newer. Jato's build cache requires Linux kernel 5.5 or newer.

From the directory containing the downloads, verify the archive, install Jato for your user, and check the version.

```sh
archive="jato-linux-$(uname -m).tar.gz"
dest=$(mktemp -d)
grep -F "  $archive" SHA256SUMS | sha256sum --check - &&
  tar -xzf "$archive" -C "$dest" jato &&
  install -Dm755 "$dest/jato" "$HOME/.local/bin/jato" &&
  "$HOME/.local/bin/jato" --version
```

Add `$HOME/.local/bin` to your `PATH` to run `jato` by name.

### Build from source

With Rust 1.89 or newer and a C compiler installed, you can also build Jato with Cargo.

```sh
cargo install --locked --git https://github.com/benmyles/jato
```

If you've already cloned Jato, run `cargo install --locked --path .` from the Jato checkout.

Check the installation and see where Jato stores your builds.

```sh
jato --version
jato stats
```

## Try it

From an existing Cargo project, build the same code into two fresh target directories.

```sh
build_dirs=$(mktemp -d)
jato build --target-dir "$build_dirs/first"
jato build --target-dir "$build_dirs/second"
jato why
```

On the first build, Cargo compiles your project and Jato records what the build reads and writes. On the second, Jato checks those inputs again. If it can reuse the whole build, `jato why` reports `[cargo] restored the complete build`. For a project with a binary, you'll find it under `$build_dirs/second/debug/`.

The fresh directories matter on a first run. If Cargo already considers a crate up to date, Jato has no compilation to observe. A build first recorded in a populated `target/` may only be reusable there.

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

## Watch, editors, and coding agents

- **Check on save.** Run `jato watch` to check the edited package first and then the workspace. To run tests on save, use `jato watch -- test`.
- **Share an editor service.** If you use `rust-analyzer`, run `jato rust-analyzer shim install` to let editors and worktrees share one Rust language server per repository. Run `jato rust-analyzer status` to see connected editors or `jato rust-analyzer shim uninstall` to remove the wrapper.
- **Look up code from the terminal.** Run `jato diag src/lib.rs` for diagnostics or `jato def src/lib.rs:42:9` to find the definition at a line and column. Use `jato diag --check` for compiler diagnostics on saved files.
- **Set up coding agents.** From a Jato checkout, run `./scripts/install-skill` to install the guide for Claude Code, Codex, and Antigravity. [Jato skill](skills/jato/SKILL.md)

## Benchmarks, help, and license

Run `jato --help` for commands and cache settings, or `jato rust-analyzer --help` for editor integration.

On a 32-CPU Linux server with ext4, Jato 0.19 built Olo's 121-package workspace in 257 seconds and restored it to a fresh target in 1.25 seconds. These were single development-profile runs at load averages of 15 and 28, respectively. [Measurements and reproduction steps](bench/README.md#the-whole-olo-workspace-on-a-build-server-0190-vs-0180)

Contributors can find the test and release commands in the [development guidelines](AGENTS.md).

Licensed under the [MIT License](LICENSE).
