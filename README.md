# Jato

Jato is a build and test cache for Rust projects that use Cargo. If you built a branch yesterday and open a second checkout of the same code today, Jato can restore the compiled files directly into the new `target/` directory.

## Install

On Linux (`x86_64` or `aarch64`, kernel 5.5 or newer), install Jato with Cargo. You'll need Rust 1.89 or newer and a C compiler.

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
