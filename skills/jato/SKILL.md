---
name: jato
description: Build, check, run and test Rust projects with Jato. Use jato dev during development and jato cargo for validation and releases.
---

# Jato

**Use `jato dev` for the edit loop.** It prioritizes compile speed over
runtime speed. Use exactly the same command in the main checkout and in
Git worktrees. Jato handles private build files and shares verified
compilations across checkouts.

Check `jato --version` and `jato --help` when starting work. The two-mode
API starts with 0.23. Older installations can accept similar commands
with different behavior. Update scripts and instructions that use removed
commands. Use plain Cargo for other actions or if the installed version
cannot provide the required behavior.

If Jato warns that it cannot verify file cloning, it runs plain Cargo
with your arguments. Expect Cargo's own profile, target and live tests.
The build has already run. Check its exit status before retrying.

## Agent setup

When asked to install or refresh Jato instructions, run
`jato install-agent-kit`. It replaces old Jato skills with the version
bundled in the binary. Use `jato install-agent-kit --uninstall` to remove
them. Both commands work outside a checkout. Installing the executable
alone leaves agent instructions unchanged.

## Choose the next command

| Need | Command |
| --- | --- |
| Build during development | `jato dev build` or `jato dev` |
| Keep programs across later builds | `jato dev build --export-executables DIR -p PKG` |
| Export test executables for a separate runner | `jato dev test --no-run --export-executables DIR -p PKG` |
| Check types without linking | `jato dev check -p PKG` |
| Run a binary | `jato dev run -p PKG --bin NAME -- ARGS...` |
| Run a focused test | `jato dev test -p PKG --lib FILTER` |
| Run a specific integration suite | `jato dev test -p PKG --test NAME` |
| Lint while editing | `jato dev clippy -p PKG` |
| Run every selected test live | `jato cargo test` |
| Validate all workspace members | `jato cargo test --workspace --locked` |
| Check project lint rules | `jato cargo clippy --all-targets -- -D warnings` |
| Measure runtime performance | `jato cargo bench -p PKG` |
| Build for release | `jato cargo build --release` |

Start where the project runs Cargo. Preserve its toolchain, package,
features, target triple, lockfile policy, environment and arguments.
Run the needed command directly. A warm-up build adds work. Skip
unnecessary workspace-wide checks during editing. Keep the full scope
and exact flags for required checks.

If rustup reports a partial installation or a component conflict, wait
for active installers to finish. Check the pinned toolchain from the
project directory with `rustup toolchain install --no-self-update`.
Keep the Jato cache and build target intact. Removing a damaged toolchain
also removes separately installed components and targets for that version.

## Profiles and tests

Dev builds request optimization level zero for workspace code, dependencies
and build tools. They disable link-time optimization and reduce debug info.
Use `--cargo-profile` on a dev action to use Cargo's normal profile, or
`--profile NAME` for a specific profile. Use `jato cargo` for the project's
usual target layout and settings.

Dev keeps rustc incremental state for workspace crates across edits
and package switches in one checkout. Use `CARGO_INCREMENTAL=0` to
disable it. Jato cleans up superseded builds and state on each run.
Leave the private target and cache in place between edits.

After a failed test, Jato restores the last successful build. A harness
with no previous session can keep its finished compiler state in the
remaining space. Look for `discarded test compiler session` with
`JATO_LOG=debug`. If the checkout needs more than the default 2 GiB,
export `JATO_TARGET_INCREMENTAL_MAX_BYTES` before starting Jato for
each dev command in that checkout. Cargo's `[env]` cannot set this limit.
Lowering it can remove sessions immediately.

The shared object cache has a separate budget. By default Jato allows
up to 25% of its filesystem and aims to keep 25% available, with a
10 GiB minimum budget. Use consistent `JATO_MAX_SIZE` and `JATO_MIN_FREE`
settings across agents when the user chooses a custom limit. Adjusting
storage limits preserves ordinary dev cache hits.

For a launcher that needs persistent programs, check that `jato --help`
lists `--export-executables`. Use that option without `--message-format`.
After success read the single JSON object on stdout. Each entry in
`executables` has a Cargo target `name` and an absolute `path`. Keep the
returned `directory` until the programs are no longer needed. The caller
owns it. A whole-build hit can export just the executables and leave
the previous private target untouched. Use only the returned paths.
Look for `direct export` in `JATO_LOG=debug` when checking reuse.
A failed command supplies no usable list. Ordinary Cargo JSON
can refer to a target replaced by the next dev command.

For test suites use `dev test --no-run --export-executables DIR` without
`--message-format`. The same JSON list includes only test executables.
Use `kind` (`lib`, `bin`, `test` for integration tests), `name`, and the
workspace-relative `manifest_path` when present to distinguish suites.
Run the absolute `path` with the required fixtures. The export contains
no ordinary helper binaries. Report a compile-only result separately
from actual test results.

**A dev skip means previously passed.** Jato records successful test
executable invocations separately from compiled code. It can skip a match
with the same binary, arguments, keyed environment and observed inputs. A
filtered pass covers its filter only. A build with `--no-run` supplies no
pass and needs no change to `JATO_CACHE_TESTS`. Time, randomness and other
external state can defeat this shortcut.

For a fresh verdict, release checks, CI or suspected flaky tests, use
`jato cargo test` with the required selection. Report skipped executables
as skipped. Keep test-harness and program arguments after `--`.

For timing or tests that need their own seccomp listener, first run
`jato cargo test --no-run` with the required build options. If help lists
`JATO_OBSERVE=compilers`, use it only on the live `jato cargo test` pass
with the same selection, inputs, toolchain and target. Tests and their
children run outside Jato's observer. Jato still caches compilers. Cargo
alone decides what is fresh on that pass. Use the default checks again
after edits, especially for generated inputs or backdated files.

To repeat a dev test live with normal output capture, use
`JATO_CACHE_TESTS=0 jato dev test` when `jato --help` lists the setting.
This bypasses both lookup and recording of test passes. Older 0.23
builds ignore the setting. Use `jato dev test -- --nocapture` there.

For a runtime setting such as a language, check that `jato --help` lists
`--test-env`. Use `jato dev test --test-env APP_LANGUAGE=de` and repeat
the option before `--` for other settings. This keys only test passes.
It needs the native runner without `--config`, `--target` or `--no-run`.
Keep secrets out of command lines. Doctests and uncaptured tests still
run live. If debug output reports a test observation limit, split the
selection into smaller filters and account for every test.

Unoptimized code can use more stack per call. For a stack overflow,
repeat the same selection live with and without `--cargo-profile`.
Keep the source, toolchain and thread count fixed for the comparison.

Cargo can print `Compiling` even when Jato supplies the result. Use
`JATO_LOG=debug` and check `jato [crate] hit` or `miss` for each compiler
request. On a miss, `gave rustc the previous dev session` means rustc
can check its saved work. Keep the same build environment. Use a separate
`JATO_CACHE_DIR` and an isolated target for clean comparisons.

Cargo can start a consumer while an upstream archive is being written.
Jato waits if that archive alone prevents a hit. A changed `.rmeta`
can require a consumer rebuild even while the archive is still pending.

For `external input directory entries changed`, check the reported
system directory or search location. An added, removed or renamed
entry can change tool discovery. A timestamp change alone is insufficient.
An unchanged repeat should hit once the script stores its new result.

**Dev ignores inherited shell variables in cache keys by default.**
This includes Jato's storage and reporting controls, Cargo progress
settings and rustup launch metadata. Cargo-generated settings,
toolchain settings, Cargo `[env]`, compiler environment
dependencies and `cargo:rerun-if-env-changed` still count. For other
inputs that affect builds, use `JATO_KEY_ENV=APP_MODE,REGION`
consistently. Without a declaration a hit can reuse an old result despite
a changed value. A warning names changed shell keys once per command.

Keep the usual launcher for the first dev command after an upgrade
so Jato can find earlier keys. A new shell can add or remove unrelated
absolute directories on `PATH`. Dev checks which tools the command looked
for and whether an absent tool appeared. For `PATH lookup changed (cc)`,
check which `cc` each launcher selects. If a script or test reads the
path string itself, use `JATO_KEY_ENV=PATH` consistently. Add `LANG,LC_ALL`
if those exact strings also matter. A worktree has its own miss history
even when it shares compiler results. A first cold report there can also
mean the package changed between primary and dependency.

On a permissions miss after switching checkouts, check the compiler
line separately. A whole build can miss while a library embedding
unchanged, readable data hits. A procedural macro can read permissions,
so a compilation using one still checks the exact mode.

Dev leaves inherited `CODEX_TOOL_CALL_ID`, `SHLVL`, `JATO_LOG` and
`JATO_RECIPES` out of managed compiler launches. Cargo, build scripts
and live tests keep them. If code needs one during compilation, include
its name in the comma-separated `JATO_KEY_ENV` list.

Dev writes one line per cache miss to stderr. Read the named input or
variable before retrying. A cold or unknown miss means Jato has no
verified explanation. Keep stdout for Cargo JSON, executable exports or
program output. Use `-q` for quiet builds. Use `JATO_LOG=debug` to check
hits and offers of saved rustc state.

Cargo sets `CARGO_PRIMARY_PACKAGE` for a directly selected package.
The same crate used as a dependency can need a separate compilation.
For nested Cargo, keep the inherited `RUSTC_WRAPPER`, use `CARGO` and
give the child its own target inside the managed target. On live dev
tests a script can reuse nested compilations despite a script miss.
To cache only published files, create one fresh child of `OUT_DIR` for
the nested target, copy out the products and remove that child before
success. A nested build script can run freshly generated regular tools
in that directory. Keep their external inputs observable. A refusal
can name the affected path relative to `OUT_DIR`. Writes outside
`OUT_DIR` can still prevent a script hit. Never delete a user-supplied
target. See Jato's `docs/managed.md` for the
nested helper example.

After a native caching upgrade, each old build-script compiler request
can need one relink. Check for a hit on the next use of that selection.

A `[build_script_build] hit` reuses the compiled script. A
`[script:PACKAGE] hit` restores its outputs and Cargo directives. A new
tool-call ID alone can reuse both. When the script runs again, its C
and NASM commands can still hit. Check the native reuse count with `JATO_LOG=debug`.
Keep the same Cargo jobs setting across invocations when possible.
Changing it changes `NUM_JOBS` for scripts and their tools.
Keep project Rust and linker flags intact. A change can rerun a script
in a new `OUT_DIR` while eligible GCC and NASM objects still hit. A
first native build recorded by an older Jato can require one run in
the new directory. Leave the existing cache in place.

After a Jato update, keep the same command and cache. Dev can reuse
whole builds from recent verified installations. If Cargo has to plan
again, check the individual compiler hits before assuming a cold build.
After an interrupted upgrade, retry with the same settings. New rustc
probe results can coexist with older dependency results. Leave Jato's
leased executables and wrapper settings in place so it can verify both.
