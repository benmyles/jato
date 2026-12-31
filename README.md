<h1 align="center"><img src="docs/assets/jato-logo.svg" alt="Jato" width="567"></h1>

Jato speeds up Rust builds on Linux. Cargo chooses the packages, runs build
scripts and launches programs and tests. Jato reuses compilations, and can
restore a complete build when its recorded inputs still match.

```sh
jato dev   check|build|test|bench|run|clippy [CARGO_ARGUMENTS...]
jato cargo check|build|test|bench|run|clippy [CARGO_ARGUMENTS...]
```

| | `jato dev` | `jato cargo` |
| --- | --- | --- |
| Use for | Fast feedback while editing | Project checks, CI and releases |
| Compilation | Fast profile by default | Project and Cargo profiles |
| Working files | Private to this checkout | Cargo's configured directories |
| Test execution | Skip previous passes with matching recorded inputs | Run every selected test |
| Programs and benchmarks | Run live | Run live |

**Jato requires file cloning (reflinks).** The workspace, cache and active
target need filesystems that support it. Jato checks by cloning a temporary
file. If it cannot verify support, it warns once and runs plain Cargo.
Both modes then use Cargo's profile, target and live tests. A package
excluded from a parent workspace has its own default Cargo target.
For a standalone Cargo script, Jato checks the script's directory even
when you invoke it from another project.
If Cargo stores intermediate files outside the target, Jato checks that
directory too. Cargo manages freshness there, and Jato can still reuse
individual compilations.

For coding agents, run `jato install-agent-kit` once after installing
Jato and again after upgrades. [Agent setup](#agent-setup) covers the
installation paths and removal.

## While editing

```sh
jato dev
jato dev check -p parser
jato dev test -p parser --lib
jato dev run --bin cli -- --version
jato dev clippy --workspace
```

Bare `jato dev` builds the default selection. Use the same command in the
first checkout and every new Git worktree. Jato gives each checkout a
separate writable target and lock. They can share the same cache, including
when two people or agents edit different branches simultaneously under
the same account.

The `jato-dev` profile inherits `dev`, requests optimization level zero
for workspace code, dependencies and build tools, and disables link-time
optimization. It uses 16 codegen units, keeps workspace line tables in
separate files and omits dependency debug info. Unoptimized code can run
more slowly and use more stack per call. If a thread overflows its stack,
compare the same test with the project's profile. Use
`jato dev build --profile NAME` to select a named profile, or
`jato dev test --cargo-profile` to use Cargo's usual test profile.
An explicit `--release` or `--debug` also selects Cargo's profile on
versions of Cargo that support the flag.
Use `jato cargo` for the project's usual output paths and test behavior.

Use `--timings` to measure the current invocation. In both modes Cargo
writes a fresh timing report. Individual compilers can still get hits.
In a Git checkout Jato keeps the reported path accessible after it exits.
Copy a dev report before the next command replaces the private target.

Both modes accept Cargo's short options, including `run -qp parser` and
`run -m path/to/Cargo.toml` on toolchains that support `-m`. Use `--` before
program flags. Cargo also accepts a positional argument such as `-` first,
and passes everything after it to the program.

Cargo still applies a configured `build.rustc-workspace-wrapper` in both
modes. For example, setting it to `clippy-driver` also lints workspace
crates during ordinary checks and builds.

## Keep executables after a dev build

```sh
jato dev build --export-executables "$PWD/programs" -p server -p helper
jato dev test --no-run --export-executables "$PWD/suites" -p server
```

On success, stdout contains a [JSON list of programs](docs/managed.md#export-executables)
and their persistent absolute paths. On a whole-build hit Jato can
[export just the executables](docs/managed.md#export-executables) and
leave the private target in place. Each export gets a fresh directory.
The next build leaves those copies in place.
Remove the returned directory when finished. Use this option on its own
without `--message-format` to keep the usual shared checkout paths during
compilation. With `-vv`, build-script output goes to stderr so stdout
remains a single JSON object. The test command exports only test executables, with
`kind` and `name` to distinguish library tests, binary tests and
integration tests. It runs no tests.

## What happens on an edit

For an ordinary whole-build hit, Jato restores a fresh target. On Btrfs
it can [verify a snapshot](docs/managed.md#btrfs-snapshots) of the previous
large restore. When an input changes, Cargo plans again. Jato checks each
compiler command Cargo issues. If the application depends on two libraries
and you edit one, the unchanged library can come straight from the cache.
The changed library and the application can compile again. A failed command
leaves the previous successful private build available.

After an install, dev can still restore a whole build recorded with a
previous [leased Jato executable](docs/managed.md#private-and-shared-evidence).
The earlier image must still be available and the recorded inputs must
match. A project that watches `RUSTC_WRAPPER` can require a fresh build.
If an upgrade stopped after a few compilations, retry the same command.
Jato checks for older compiler results even when the new rustc probes
already hit. Keep the cache and the leased executables in place.

The default dev profile enables incremental compilation for workspace
crates. Each checkout keeps finished rustc sessions across edits and
package changes. Cargo starts with an empty target. On a compiler miss,
Jato can give rustc compatible state from a previous compilation.
When a test fails, Jato restores the last successful build. If its test
harness had no previous session, Jato can keep the finished compiler
state for the next edit within the same disk limit.
Rustc checks what it can reuse. Set `CARGO_INCREMENTAL=0` to turn it off.

Cargo may print `Compiling` even on a compiler hit. Dev writes one line
per miss to stderr, for example `jato [app] miss: src/main.rs changed`.
Use `-q` to suppress these lines. Use `JATO_LOG=debug` to see hits and
`gave rustc the previous dev session`. See [miss explanations](docs/managed.md#miss-explanations)
for how Jato compares requests and protects environment values.
If a script lists an external directory, a miss can name a public
directory such as `/usr/lib64` or identify a search path by variable
name. Private directory names stay out of the message.

Dev can share a dependency between a terminal build and a test with
piped output. It gives rustc the same default diagnostic layout in both
cases. Explicit compiler flags and Cargo's color choices still apply.

Cargo can start a consumer before its dependency finishes writing a
library archive. Jato waits when the missing archive is the only
obstacle to a hit. If the dependency's metadata has changed, the miss
names the changed input and compilation can proceed.

When switching between ordinary Cargo and `jato cargo`, rustc can
restore older library metadata from incremental state. If it conflicts
with a cached result and Cargo relies on that file's modification time,
Jato leaves the compilation to rustc. Both the cache entry and the
compiler's saved state remain available.

A whole build can miss on permissions while a Rust library still hits.
For example, dev can reuse unchanged files embedded with `include_bytes!`
or `include_str!` after a checkout changes their modes from `0600` to
`0644`. See [embedded files](docs/managed.md#embedded-files) for the checks.

**Dev cache keys ignore inherited shell variables by default.** This
applies to whole builds, compilers, native tools, build scripts and
test passes. Cargo-generated settings, toolchain settings and explicit
project inputs still count. A custom C or C++ driver can also depend on
inherited settings declared by its build script. See the
[native tool checks](docs/managed.md#build-scripts-and-native-tools).
Use `JATO_KEY_ENV=APP_MODE,REGION` every
time if those variables affect a build or test. Without a declaration,
changing a shell variable can reuse a stale result. A warning lists
changed names when Jato gets a hit. See [environment inputs](docs/managed.md#environment-inputs).

**Changing an unrelated directory on `PATH` can keep dev hits.** For an
inherited absolute search path, Jato checks which executables the command
looked for, including ones it couldn't find. A new `cc` earlier on the
path can rerun a build script. A new directory containing unrelated
programs can leave that script, the compiler and the test pass warm.
Use `JATO_KEY_ENV=PATH` if code reads the text of the path itself.
See [launcher settings](docs/managed.md#launcher-settings) for exceptions
and locale handling. `jato cargo` keeps its existing rules.

Dev omits inherited `CODEX_TOOL_CALL_ID`, `SHLVL`, `JATO_LOG` and
`JATO_RECIPES` from compiler launches. List any of these needed at
compile time in `JATO_KEY_ENV`, separated by commas. Cargo, build scripts
and live tests keep those four variables.

Dev also caches [build-script outputs and native compilations](docs/managed.md#build-scripts-and-native-tools).
With `JATO_LOG=debug`, a `[script:package] hit` means Jato restored the
script's outputs and Cargo instructions. A script that runs again can
still reuse individual NASM and C compilations.
If a relative or empty `PATH` entry comes before the compiler, Jato
leaves the lookup to the script so it uses the right working directory.
Custom compiler drivers can depend on whether their output already exists.
Jato checks that condition before reusing their work.

[Nested Cargo builds](docs/managed.md#nested-cargo-builds) can reuse
individual compilers and workspace rustc sessions even when the enclosing
script runs. A script that builds a helper in a temporary directory under
`OUT_DIR` can also cache just its published files during live dev tests.

This also works with freshly generated compiler and archiver wrappers
that the inner build script runs. Use `JATO_LOG=debug` to see a refusal's
reason and the affected path under `OUT_DIR`.

Changing Rust flags can give a build script a new `OUT_DIR`. Dev can
reuse eligible GCC and NASM objects in the new directory after checking
their inputs. The script still receives the new flags and runs when
they change. See [native object reuse](docs/managed.md#native-object-reuse)
for the limits and upgrade behavior.

Cargo sets `CARGO_PRIMARY_PACKAGE` when a package is selected directly.
Dev keeps separate compiler results for the same package used as a
dependency. A build script can read that distinction at compile time.

Every dev run cleans up replaced private builds and sessions. By default
Jato retains up to 2 GiB of incremental state per checkout for up to
12 hours. Changing `JATO_TARGET_INCREMENTAL_MAX_BYTES` preserves cache
hits unless the project declares the setting as an input. See
[incremental compilation and cleanup](docs/managed.md#incremental-compilation-and-cleanup)
for tuning and rollback.

## What a skipped test means

Cargo still selects the test executables. Jato remembers a successful
execution of a particular binary with its arguments, keyed environment and
observed inputs. When a match is found, it reports the skip on stderr.

```text
jato: skipped parser-abc123 (previously passed)
```

For settings used only when the tests run, use `--test-env` before
`--`. Each combination has its own pass history. The compiler and
build scripts keep the same inputs.

```sh
jato dev test -p editor --lib --test-env APP_LANGUAGE=de --test-env CHECK_WORDS=1
```

This option uses Cargo's native runner. Omit custom runner settings,
`--config`, `--target` and `--no-run`. See [test-only settings](docs/managed.md#test-only-settings)
for live runs and limits. Command-line arguments can be visible to other
processes. Keep secrets off the command line.

The unit is one invocation of a test executable. Changing a unit test
can rerun every test in that library's harness. A filtered pass covers
only that filter. A compile-only run with `--no-run` needs no test runner
and records no passes. Leave `JATO_CACHE_TESTS` alone for these builds.
A changed runtime fixture can force a rerun even if the binary was reused.
Jato checks file identity and timestamps as well as contents because
tests can inspect metadata through a path or an open file.
When a test checks its own executable's metadata, replacing that file
can require a fresh run even if the bytes match. Rustdoc runs doctests
live. Merged Rust 2024 examples run in separate processes, so an early
successful exit in one cannot hide a failure in the next.

An explicit test format, a timing request, a benchmark or an unseeded
shuffle needs a fresh run. For example, `jato dev test -- --format terse`
prints the result every time. A fixed shuffle seed can reuse a matching
pass.

Failed runs, incomplete observations, persistent writes, network activity
and advisory locks prevent recording. A temporary directory created by a
test and removed before exit can be internal to the run. Jato checks that
the original name is still absent. Jato leaves custom runners to Cargo.

To run every selected test with the dev profile and normal output capture,
use `JATO_CACHE_TESTS=0 jato dev test`. Jato neither looks up nor records
passes when the caller or Cargo's `[env]` sets this variable to `0`.
For live test output, use `-- --nocapture` or `RUST_TEST_NOCAPTURE=1`.
The latter also works as a test-only assignment through `--test-env`.
Check for `JATO_CACHE_TESTS=0` in `jato --help`. Older 0.23 builds,
including the 0.23.3 release, ignored this setting. On those builds use
`jato dev test -- --nocapture` for live output or `jato cargo test` for
a live run with the project's profile.

A previous pass is historical evidence. Tests can depend on time,
randomness, races and resources Jato cannot see.

## Validation and release

```sh
jato cargo test --workspace --locked
jato cargo clippy --all-targets -- -D warnings
jato cargo build --release --locked
jato cargo bench -p parser
```

`jato cargo test` runs every test Cargo selects, even after a dev pass.
Supply `--workspace` for all members. Cargo still honors filters,
`--no-run`, ignored tests and the project's runner settings.

If Cargo finishes a build and Jato reports that Cargo did not remake
a file, Jato could not verify a required replacement. It retries the
build automatically. For a recurring retry, capture `JATO_LOG=debug`
on the build before the edit and on the next build. Include the Cargo
and linker versions when reporting the issue.

### Timing and process-sensitive checks

By default Jato checks a warm target before Cargo launches a program.
On Linux, tests and their subprocesses inherit the observer's seccomp
filter and `NoNewPrivs`. File operations can take longer, particularly in
tests that start many processes. A test that needs its own seccomp
listener can fail.

For timing in an unchanged checkout, build first. On the live pass you
can leave freshness decisions to Cargo and still cache compilations.

```sh
jato cargo test --workspace --locked --no-run
JATO_OBSERVE=compilers jato cargo test --workspace --locked
```

Keep the inputs, environment, toolchain, target directory and build
options fixed between passes. Pass test harness arguments to the second
command. Cargo still selects and runs the tests, including doctests,
and may request more compilations. Jato observes those compilers
separately. The setting applies only to live `jato cargo test`, `bench`
and `run`. It leaves `--no-run` builds and all dev commands unchanged.

After edits, use the default checks again. Cargo alone can miss
backdated edits, undeclared build inputs or replaced outputs. For a
fully plain run, use `cargo test` or `JATO_DISABLE=1 jato cargo test`,
which also turns off Jato's compiler cache.

## Install and upgrade

The [Linux releases](https://github.com/benmyles/jato/releases) include
x86_64 and aarch64 archives for glibc 2.35 or newer. Download the archive
matching `uname -m` and `SHA256SUMS` from the same release. In a fresh
directory, run `sha256sum --check --ignore-missing SHA256SUMS`, then extract
the verified archive and put its `jato` executable on your `PATH`.

Building from source requires Rust 1.89 or newer and a C compiler.

```sh
cargo install --locked --git https://github.com/benmyles/jato
```

From this checkout, `just install` or `./scripts/install-bin` installs the
executable. Each installation builds in a fresh directory. If you set
`CARGO_TARGET_DIR`, the installer puts that directory inside it. Check
the installation with `jato --version`.

To follow a trusted `origin/main`, run [`scripts/update-from-origin`](scripts/update-from-origin)
once a minute from a user timer or cron. It waits for a clean `main` tracking
`origin/main`. On a new commit it runs `git pull --ff-only`, `just install`
and `jato install-agent-kit` in order. It retries failed updates on the next
check, even if the pull already succeeded. The timer needs Git, Bash,
`flock`, `just`, Cargo and Cargo's install directory on its `PATH`.

**The command API changed in 0.23.** Update tools, scripts and workflows using
[the migration guide](docs/upgrading.md). See `jato --help` for the
current interface.

Use a private cache on local storage. Its default location is
`$XDG_CACHE_HOME/jato`, usually `~/.cache/jato`. Set `JATO_CACHE_DIR`
to choose another directory. By default Jato lets the shared object
store use up to 25% of the filesystem and aims to keep 25% available.
The minimum budget is 10 GiB. Jato counts existing cache entries
toward the budget and checks available space as it stores new results.

If the cache path contains a space or colon, Jato uses kernel observation
without preloading its helper libraries. The Linux loader treats those
characters as separators between library names.

Set `JATO_MAX_SIZE=200GiB`, for example, to choose a fixed size limit.
Use the same setting for commands sharing a cache. Changing it preserves
ordinary dev cache hits. See [cache limits](docs/managed.md#shared-cache-limits)
for the free-space safeguard and how Jato counts cloned files.
The checkout's incremental sessions have a separate limit. A capacity
miss means a result for that command was evicted. Its inputs could
also have changed since then.
For a trace of a build, set `JATO_LOG=debug`.

### First build with a pinned Rust toolchain

Rustup can install the [project's toolchain](https://rust-lang.github.io/rustup/overrides.html)
when you first run Cargo. Jato disables rustup auto-install for its
internal Cargo version and metadata queries. The visible command keeps
your setting. Jato leaves installation and recovery to rustup, including
when the components come from a local mirror.

If rustup reports a partial installation, wait for other installers to
finish. From the project directory, try `rustup toolchain install --no-self-update`.
If the same component still conflicts, check the affected toolchain
name and make sure no builds are using it. Remove only that toolchain
with `rustup toolchain uninstall NAME`, then repeat the install command
from the project directory. Reinstall any extra components and targets
you had added separately. Leave the project, target and Jato cache intact.

## Agent setup

Run either command from any directory. The [skill](skills/jato/SKILL.md)
is part of the executable. Setup needs no project, Cargo, Python, network
access or filesystem cloning.

```sh
jato install-agent-kit              # Install or update
jato install-agent-kit --uninstall  # Remove
```

| Client | Installed file |
| --- | --- |
| Claude Code | `~/.claude/skills/jato/SKILL.md` |
| Codex and Pi | `~/.agents/skills/jato/SKILL.md` |
| Antigravity CLI | `~/.gemini/antigravity-cli/skills/jato/SKILL.md` |

`CLAUDE_CONFIG_DIR` overrides `~/.claude`. Setup replaces existing Jato
skill files, including local edits. Repeating it leaves identical copies
untouched. Both commands remove duplicate copies identified as Jato in
`~/.codex/skills/jato/` and `~/.pi/agent/skills/jato/`. Other files,
project instructions, agent settings and build caches stay in place.
Skill roots may be shared by symlink, even on first install when Jato
needs to create the shared root. Jato refuses links at the individual
`jato` directory or `SKILL.md` file. Restart or reload a running agent
to pick up the changes.
