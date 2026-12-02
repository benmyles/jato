---
name: jato
description: Use Jato in Rust Cargo projects to restore builds that were made before (in this checkout, another worktree or after a clean), keep several builds from overloading the machine, share cache-backed rust-analyzer across sessions and worktrees to save RAM and speed up startup/LSP queries, query diagnostics, definitions, references, hover and symbols from the terminal between compiler checks, check edits on save, or find out why something was compiled again. Use when setting up Jato or when building, testing, running, typechecking, navigating code, or using rust-analyzer in a Cargo project where Jato is available.
---

# Use Jato in a Cargo project

Start in the directory where the project runs Cargo. Check `jato --version` when first setting up. For Linux with glibc 2.35 or newer, download the archive matching `uname -m` from the [GitHub releases](https://github.com/benmyles/jato/releases/latest) and verify it against `SHA256SUMS`. To build from source, run `cargo install --locked --path /path/to/jato` with the path to the **Jato source checkout**. Building it requires Rust 1.89+ and a C toolchain. If Jato is unavailable and the task is to check or test code, run the project's original Cargo command.

## Run the project's command

Keep the project's toolchain, features, target, profile, package selections, lockfile flags and the arguments after `--`. Replace the leading `cargo` with `jato` for build, check, clippy, test, bench and run, or with `jato cargo` for anything else, including a `+toolchain` selector.

| Project command | Jato invocation |
| --- | --- |
| `cargo check --workspace --locked` | `jato check --workspace --locked` |
| `cargo test -p parser parses_numbers -- --nocapture` | `jato test -p parser parses_numbers -- --nocapture` |
| `cargo clippy --all-targets -- -D warnings` | `jato clippy --all-targets -- -D warnings` |
| `cargo +stable build --release` | `jato cargo +stable build --release` |

Run through `jato`, a build that was made before with the same sources, settings and toolchain is put back whole without starting Cargo: in a new worktree, in another target directory, or after `cargo clean`. A build that has to be made is recorded as it runs. Use the same command each time; `jato build -p a` and `jato build -p b` are different builds.

Keep the project’s `[build] target-dir` setting in its Cargo config. Jato uses Cargo’s resolved directory for restores and locking. After upgrading to 0.20.7, run the usual build or test command. Earlier records could omit the executable’s loader, so the first run records fresh results and can reuse existing object data.

A normal `jato test -p PACKAGE` runs the package’s doctests within rustdoc’s lifetime. Its unit and integration tests still use the parallel runner.

For a tool that starts Cargo itself, prefix its command with `RUSTC_WRAPPER="$(command -v jato)"`. Single compilations are then reused, which is slower for a large restored build than `jato build` but needs no other change. If the task calls for persistent project integration, merge `rustc-wrapper = "jato"` into `[build]` in `.cargo/config.toml`. Check the role of any existing wrapper before replacing it. Every developer and CI runner using that config needs `jato` on `PATH`.

## What to expect

- Jato 0.20.11 can restore the C libraries that parallel build scripts make in another checkout. Run your usual build. On upgrade from 0.20.10, Jato records whole builds and build scripts again. Ordinary compiler results and eligible passing tests can carry over. Keep your existing target and cache.
- A project's first build with Jato has to be made in an empty target directory to be of use anywhere else: run `cargo clean` first, or build in a new worktree. In a target directory that Cargo or another cache filled, Cargo finds everything up to date and Jato has nothing to keep; `jato stats` then says that the last build is only put back where it was made.
- The first build of a state compiles and records. Later builds of that state, anywhere on the machine that shares the cache, are restored: in another git worktree or clone, on another branch, after a commit that left the built files alone.
- In a new worktree, build with `jato` before or after editing, as suits the task. A first build of sources that differ from ones built before starts from that earlier build: Cargo compiles what changed and what depends on it, plans the build again where a manifest or the lock file changed, and runs again the build scripts whose inputs changed. `jato stats` counts these as `build_near`. Running a new command in an empty target directory (such as `jato test -p foo` or `jato clippy` after `jato build --workspace`) seeds the target from a compatible recorded build and prunes unused parts when done (`build_seeded`). Changed settings of Cargo's (`.cargo/config.toml`, `rust-toolchain.toml`) have Cargo carry out the whole build, with each compiler answered from the cache.
- `jato test` restores/builds test binaries (or the library ahead of `jato test --doc`), caches passing hermetic test runs across re-runs and worktrees by observing every file/fixture/subprocess touched (`test_hit`/`test_miss`), and runs workspace test binaries in parallel across cores (cap with `[workspace.metadata.jato]` `parallel-tests` / `test-threads` in `Cargo.toml`, or override per run with `JATO_PARALLEL_TESTS=<N>` / `JATO_TEST_THREADS=<N>`, or force every test binary to run with `JATO_CACHE_TESTS=0` (it replays no cached pass and stays parallel), or disable the parallel runner with `JATO_PARALLEL_TESTS=0`). By default the runner divides available CPUs among its parallel binary slots for libtest. Use `JATO_TEST_EVENT_LIMIT=0 JATO_CACHE_TESTS=0 jato test` to time a forced parallel suite with observation disabled for test binaries. The default budget is 32,768 events per miss. `jato stats --json` and `JATO_LOG=debug` report why test runs could not be stored.
- When a test exits with a service still holding its stdout or stderr, Jato reports the test status after a short output drain. The message names the test and any writer PIDs Jato found. The test owns the service's cleanup. Use `jato test --workspace --no-fail-fast` to continue after a failing binary.
- Jato records consecutive edits by default. It can verify the existing target and record the edited result for other worktrees. Set `JATO_EDIT_WINDOW=600` to opt into the ten-minute unwatched edit window, or `JATO_RECORD_EDITS=0` to skip in-place whole-build recording.
- Run `jato check`, `jato clippy` and `jato test` normally. Check and Clippy can share existing dependency metadata. Tests need linkable libraries and can share compatible build-script and proc-macro artifacts. Cargo can print “Compiling” on a wrapper cache hit.
- New builds share numbered compiler slots. The kernel frees a slot when its compiler dies. Running tests use zero compiler slots. On contention, freed slots go first to the waiting build with the fewest live compilers. `jato stats --json` reports `permits.minted`, `in_pipe` (zero for global slots), `held`, `available` and `waiting`. Read these counters to diagnose a queue.
- In a target that was restored, the first edit of a crate is compiled incrementally all the same: Jato hands rustc the state it saved where the crate was last compiled under watch. `jato stats` counts this as `state_given`. Where unprivileged Linux mount namespaces are allowed, Jato also bind-mounts the target directory at a canonical path (`JATO_MOUNT=0` disables it) rewriting `--out-dir`, `--extern`, `-L`, and `-C incremental=` onto one mountpoint so `rustc` preserves zero-copy CGU hardlinking and sees identical target paths across checkouts and out-of-tree target directories.
- Cargo build scripts whose surviving writes stay inside `OUT_DIR` are cached directly (`script_hit`/`script_miss`, `JATO_CACHE_SCRIPTS=0` disables), replaying non-deterministic generators deterministically across checkouts and clean builds while relocating `OUT_DIR`/`WORK` paths. C, C++ and assembly that build scripts compile are also remembered individually like Rust, through the names `cc`, `gcc`, `clang`, `nasm` and their relatives at the head of `PATH` (`tool_hit`/`tool_miss`, `JATO_TOOLS=0` disables).
- Projects using Cargo’s `split-debuginfo = "unpacked"` keep their normal profile settings. Compiler and whole-build restores include the original split-debug filenames. A changed Rust unit can finish in one pass even when rustc changes its session suffix.
- A program that embeds where it was built, with `env!("CARGO_MANIFEST_DIR")` for one, is compiled again in each checkout. The rest of the build is put back around it.
- A `build` after a `check`, or the reverse, takes the C and assembly that build scripts compiled from the other.
- A checkout with a different crate beside it (`path = "../shared"`), or with Cargo settings in a directory above it, gets a build of its own.
- You can run `jato clippy` and `jato test` together in one checkout. With the same cache and target directory, their build phases wait for each other. Use distinct `CARGO_TARGET_DIR` values when builds should compile independently. Jato also respects Cargo’s native target lock during restores and retry cleanup. If test-build verification stops because a program changed its filesystem view, the error names the executable and system call. Cache writers queue automatically. A pin naming a pre-existing build-script file means Jato checks the file in that target before reusing the build.
- Builds started at the same time through Jato take turns at the processors. A build that seems to wait is queued behind others; `jato stats` shows `queued`.
- Jato records on Linux (x86-64 and aarch64, kernel 5.5 or later). Elsewhere its commands run Cargo unchanged.
- Programs in a recorded build run with `LD_PRELOAD` naming a small library of Jato's, through which they say which files they read. If a program misbehaves under it, `JATO_NOTES=0` leaves it out.
- With every processor in use, compilations in a target that is already built are not recorded (`continued` in the stats). A build made from nothing always is.

## On a build server

- Keep the cache and the checkouts on a filesystem that clones files, Btrfs or XFS: a build is then put back without copying anything, and target directories share their room with the cache. `jato stats` says which the cache directory is on.
- On a high-RAM server without reflinks (such as ext4), set a memory budget (`jato memory 64GiB` or `JATO_MEMORY=64GiB`) so hot objects stay uncompressed in the Linux page cache and restore via single-pass SIMD BLAKE3 at memory bandwidth (~0.7–1.3 s for 21 GiB on ext4) while scaling SQLite's index cache.

- To share verified builds and tests across machines or CI runners, set `JATO_REMOTE=file:///shared/dir` or `JATO_REMOTE=http://host:port/prefix` (or persist with `jato remote <URL>`); use `JATO_REMOTE_READONLY=1` for read-only pulls and `JATO_REMOTE_TOKEN` for Bearer auth.

## Share `rust-analyzer` & run instant CLI semantic queries

Compatible editors and CLI sessions can share a running rust-analyzer across Git worktrees. The first query loads the workspace.

- Run `jato rust-analyzer shim install` once to transparently intercept `rust-analyzer` on `PATH` (or configure an editor/LSP client to invoke `jato rust-analyzer` directly). Non-LSP flags and subcommands (`--version`, `analysis-stats`, `parse`, etc.) pass straight through to the real binary; check status with `jato rust-analyzer shim status` (`--help` for usage) and remove with `jato rust-analyzer shim uninstall` (which restores any previous `rustup` symlink).
- Concurrent sessions and sibling git worktrees of the same repository share one cache-backed, tuned `rust-analyzer` backend (`sysroot`, dependencies, proc-macro server, and a shared per-repo `cargo.targetDir`), with:
  - **Jato build-cache integration** (enabled by default): wires `RUSTC_WRAPPER=jato` and `JATO_CACHE_DIR` into `rust-analyzer`'s Cargo env (sharing unit cache hits and CPU slots), asynchronously pre-seeds an empty shared `cargo.targetDir` from a compatible recorded Jato whole build (cutting cold startup by ~2–3×), and routes default `checkOnSave` through `jato check --workspace --all-targets --message-format=json` in an isolated sibling `-check` target directory (backing off automatically when a client customizes `check.*`, `cargo.features`/`target`, or disables `checkOnSave`).
  - **Low RAM & fast sharing**: lazy startup (`0 B` RAM and ~1.5 ms warm `initialize` until the first `.rs` file open or query), batched worktree loading, singleflight coalescing of concurrent identical queries, a sound content/stat-fingerprinted cache for single-file syntax requests (`documentSymbol`, `foldingRange`, `selectionRange`), strict per-worktree URI filtering, automatic hibernation with buffer-preserving auto-wake, and crash recovery.
- **CLI semantic queries between compiler checks**: all 5 commands connect directly to the same warm `jato rust-analyzer` daemon (keeping it warm across queries up to `JATO_RA_IDLE_SECS`), support `--json` for structured agent output, and use 1-based `FILE:LINE:COL` (or `FILE LINE COL`):

| Task | Command | Notes |
| --- | --- | --- |
| Native rust-analyzer diagnostics | `jato diag [FILE...] [--workspace] [--json]` | Exit 0 means the analyzer reported no errors for the selected files. No arguments selects edited Rust files, falling back to the current crate. |
| Compiler verdict on saved files | `jato diag -p PACKAGE [FILE...] [--json]` | Starts rustc directly through Jato, including on a cold workspace. Repeat `-p` for several packages. `jato diag --check` checks the whole workspace. Use `jato check -p PACKAGE --all-targets` for custom Cargo features. |
| Go to definition / type / implementations | `jato def <FILE:LINE:COL> [--type\|--impl] [--json]` | Prints `file:line:col: <preview>` |
| Find all references | `jato refs <FILE:LINE:COL> [--no-decl] [--limit N] [--json]` | Sorted across workspace; `--json` defaults to unlimited |
| Type signature & docs at position | `jato hover <FILE:LINE:COL> [--json]` | Prints resolved type signature and doc comments |
| File outline or workspace symbol search | `jato symbols <FILE>` or `jato symbols --query <Q> [--json]` | File outline hits the daemon's <3 ms syntax cache |

- Jato 0.20.10 enables rust-analyzer’s experimental diagnostics by default, including E0425 for unknown names and E0599 for missing associated items. An editor can explicitly configure `diagnostics.experimental.enable`. Use the compiler for coverage of macros, borrowing, target selection and features. Diagnostic JSON gives `compiler_check` as `not_run`, `passed` or `failed`.
- Since 0.20.12, `jato diag FILE` automatically verifies inference diagnostics E0282–E0284 with rustc. Use the stock toolchain and the usual command. JSON reports `rust-analyzer+check` when the compiler ran. An unresolved verification is listed under `unverified_inference` and exits nonzero. For a compiler verdict on every run, `jato diag -p PACKAGE FILE` checks the saved source. [Reproduction](https://github.com/benmyles/jato/blob/main/bench/ra-inference/README.md)
- A native diagnostic query sends saved text for selected and Git-edited Rust files. A workspace reload waits up to the requested deadline (default 600 seconds). A timeout, failed workspace load, missing full report or edit detected during analysis exits nonzero. Use `jato rust-analyzer status` to see requests waiting on workspace analysis and reported load failures. For a large cold project, `jato diag --timeout 240 FILE` allows more time.
- An external rewrite takes effect in CLI queries when the open editor copy is clean. If the editor has unsaved changes, text output names the buffer and JSON includes its path in `editor_buffers`. Positions and previews follow that text. Affected `def`, `refs` and `symbols` JSON results use an object with `results` and `editor_buffers`, including for an empty result. Use `jato diag --check FILE` for compiler diagnostics on saved files. `jato rust-analyzer status --json` lists each client's PID, cwd, kind and documents with dirty flags.
- Inspect live sharing, seeding, CLI queries, cache hits, coalescing, and RSS with `jato rust-analyzer status` (or `--json`), stop all shared backends cleanly with `jato rust-analyzer stop`, and tune or disable pieces with `JATO_RA_CACHE=0`, `JATO_RA_SEED=0`, `JATO_RA_CHECK_JATO=0`, `JATO_RA_MEMORY`, `JATO_RA_MAX_BACKENDS`, `JATO_RA_IDLE_SECS`, `JATO_RA_SHARE_WORKTREES=0`, `JATO_RA_LAZY=0`, `JATO_RUST_ANALYZER`, or `JATO_RA_PASSTHROUGH=1`.

## Choose an edit loop

- For a quick local executable or test, use `jato dev run` or `jato dev test`. These select a separate `jato-dev` profile with workspace line tables and its own target outputs. Use the project's normal profile for CI parity or to inspect local variables in a debugger.
- For feedback on save, run `jato watch`. It routes through `jato` itself (for whole-build hits on undo, in-place whole-build recording, seeding, and test caching), checks the workspace, then after each save the edited package first and the workspace after it. To run package tests on every save, use `jato watch -- test -p parser`. Stop the watcher you started with Ctrl-C when the session is done.

## Explain cache behavior

Compare `jato stats --json` before and after a command: `build_hit` counts builds put back whole, `hit` single compilations reused, `miss` compilations run and recorded, `continued` compilations left to rustc during a run of edits, `uncacheable` those that could not be stored. `JATO_LOG=debug jato build` says for each command whether it was reused and, if not, which file, variable or setting had changed, and for a build that was not recorded which program did what. Give `JATO_LOG` an absolute path to collect this in a file.

When a command was compiled that should have been found, run both builds with `JATO_RECIPES=/some/dir/a` and `JATO_RECIPES=/some/dir/b` (two empty directories) and compare them: each file says what one command is known by, a line for each thing, and the lines that differ are why.

A procedural macro that reads an environment variable needs it named: `JATO_KEY_ENV=NAME,OTHER`. Files and directories a macro or build script reads are seen without help. A compilation that uses the network is never stored.

Use `jato stats --storage` to see which workspaces, compilers, test runs and incremental-state files charged new bytes over the last hour. `jato stats --storage --json` gives their byte counts together. Hits and extra references to existing content add zero object bytes. The budget is shared by every checkout. `jato stats` also shows filesystem free space and the age of the last physical object-data sample. To refresh it on a Btrfs host where tree search needs privileges, run `jato stats --disk -- sudo /usr/bin/compsize`. The compressed extents can also belong to targets or snapshots. `JATO_SAVED_STATE=0` on one builder disables export and import of incremental snapshots while keeping its local rustc state and ordinary Jato result cache.

Run `jato why` in the workspace to see the last command’s per-crate misses, stored outputs, and per-binary test decisions, including the original reason during test-observation backoff. A matching recipe can report a prior eviction when the bounded history still contains it. To inspect the cache budget, run `jato limit`; to set it for every project using that cache, `jato limit 32GiB`. `jato memory 64GiB` sets the hot uncompressed RAM tier; `jato gc 10GiB` evicts older low-value results down to a size.
