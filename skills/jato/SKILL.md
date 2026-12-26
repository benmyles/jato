---
name: jato
description: Build, check, run and test Rust projects with Jato. Use jato dev during development and jato cargo for validation and releases.
---

# Jato

**Use `jato dev` for the edit loop.** It prioritizes compile speed over
runtime speed. Use exactly the same command in the main checkout and in
Git worktrees. Jato handles private build files and shares verified
compilations across checkouts.

Check `jato --help` when starting work. The CLI has two modes and six
actions. The old top-level commands have been removed. If a script uses
one, update the script and its instructions. Use plain Cargo for other
actions, or when Jato is unavailable.

If Jato warns that it cannot verify file cloning, it runs plain Cargo
with your arguments. Expect Cargo's own profile, target and live tests.
The build has already run. Check its exit status before retrying.

## Choose the next command

| Need | Command |
| --- | --- |
| Build during development | `jato dev build` or `jato dev` |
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

## Profiles and tests

Dev builds request optimization level zero for workspace code, dependencies
and build tools. They disable link-time optimization and reduce debug info.
Use `--cargo-profile` on a dev action to use Cargo's normal profile, or
`--profile NAME` for a specific profile. Use `jato cargo` for the project's
usual target layout and settings.

**A dev skip means previously passed.** Jato records successful test
executable invocations separately from compiled code. It can skip a match
with the same binary, arguments, environment and observed inputs. A
filtered pass covers its filter only. A build with `--no-run` supplies no
pass. Time, randomness and other external state can defeat this shortcut.

For a fresh verdict, release checks, CI or suspected flaky tests, use
`jato cargo test` with the required selection. Report skipped executables
as skipped. Keep test-harness and program arguments after `--`.

For an unexpected build, rerun with `JATO_LOG=debug` to see cache decisions.
Use a separate `JATO_CACHE_DIR` and an isolated target for clean comparisons.
