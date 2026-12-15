<h1 align="center"><img src="docs/assets/jato-logo.svg" alt="Jato" width="567"></h1>

<p align="center"><strong>Reuse whole Rust builds across Git worktrees on Linux.</strong></p>

Run `jato check` in one worktree, then run it in a fresh worktree at the same commit. If the inputs match, Jato can restore the build files and replay the warnings without starting Cargo. Each worktree keeps its own `target/`.

## When is Jato useful?

If you usually work in one checkout, [Cargo](https://doc.rust-lang.org/cargo/reference/build-cache.html) already reuses what’s in `target/`. A fresh checkout starts without those files.

[Kache](https://github.com/kunobi-ninja/kache) shares compiler results across checkouts and can bring prebuilt dependencies into a new `target/`. Cargo still works out what to build.

Jato also saves the result of the whole Cargo command. It tracks the files each step reads, including C headers and inputs to build scripts. If you’ve already edited a crate in the new checkout, Jato can restore the parts that still match and let Cargo decide what to rebuild.

If you run several coding agents, Jato limits how many compilers can run at once across all builds using the same local cache. Two builds that need the same crate can share the result of one compilation.

## Install

Building from source requires Rust 1.89 or newer and a C compiler.

```sh
cargo install --locked --git https://github.com/benmyles/jato
```

[Linux binaries](https://github.com/benmyles/jato/releases/latest) are available for x86_64 and ARM64 with glibc 2.35 or newer. Verify the archive against `SHA256SUMS`, then put the `jato` executable on your `PATH`.

## Usage

Replace `cargo` with `jato` and keep your usual flags.

```sh
jato check --workspace
jato build --release
jato test
jato clippy --all-targets -- -D warnings
jato run
```

Run `jato why` to see what Jato reused or why it had to rebuild. For a full restore, look for `restored the complete build`.

| Command | What it does |
| --- | --- |
| `jato watch` | On save, checks the edited package first, then the workspace. |
| `jato diag src/lib.rs` | Checks a saved edit directly with rustc when possible. Add `--clippy` for lints. |
| `jato test` | Can run test binaries in parallel and reuse passing results. Change a file the test reads and Jato runs it again. Use `JATO_CACHE_TESTS=0 jato test` to run them all again. |
| `jato run` | Can launch an up-to-date executable directly. Your program still runs every time. |
| `jato rust-analyzer` | Set this as your editor’s language server so worktrees can share one rust-analyzer process. Terminal queries like `jato def src/lib.rs:42:12` use the same server. |
| `jato stats` | Shows cache hits and disk usage. Jato cleans up old entries automatically. |

See `jato --help` for cache limits, remote caching and other commands.
