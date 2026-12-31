# How dev builds work

Use `jato dev build` in the original checkout and every worktree. Jato
never counts worktrees to decide whether to change the build environment.
Adding a worktree leaves existing targets and the cache intact.

## Storage check

Before claiming a checkout, Jato tries to clone a temporary file on each
filesystem it will use. A dev target lives beside the cache. The Cargo
mode checks the target selected by Cargo. If cloning is unavailable, both
commands warn and hand the original action and arguments to plain Cargo.
The private target, profile changes and test history below then stay idle.

For `jato cargo`, Cargo resolves build directory templates such as
`{workspace-root}/obj` and command-line overrides of
`CARGO_BUILD_BUILD_DIR`. Jato checks the resolved directory for cloning.
On Cargo versions that ignore this setting, it leaves that path alone.
When it sits outside the target, the target lock cannot protect Cargo's
freshness records. Cargo decides what to rebuild there and Jato leaves
whole-build reuse off for the command.

## One writer per checkout

The canonical workspace and cache paths identify a private directory
beside the cache. Its ownership marker and lock protect the current
generation. A writer moves the previous generation aside, creates an
empty one and runs Cargo or restores a complete matching build. Success
commits the new generation. Failure rolls back. After an interruption,
the next command takes the lock and recovers before doing any work.

A member that sets `package.workspace` shares its workspace's lock and
target even when it lives outside the workspace directory. Cargo mode
checks that workspace's default target for file cloning.

Artifact paths in Cargo's JSON output refer to that generation. The next
dev command can replace it as soon as the lock is released, even if it
only checks a different package. Use `jato dev run` to execute a binary
while the lock is held.

Dev keeps the outer Cargo's build directory in the private target. A
build script can give each nested Cargo a separate `--target-dir` for
its own artifacts, intermediate files and locks. Cargo settings that
explicitly redirect those nested builds still apply.

An earlier writable target supplies no evidence for a cache hit. A whole
build and a compilation each have their own record. On a whole miss,
Cargo plans from scratch and Jato can answer the individual compiler
commands it actually requests. A compiler probe started by a build
script stays in the observation of that script. An unrecordable command
can still succeed.

Cargo can start the next compiler before an upstream library has finished
writing its archive. If that archive is the only missing input and its
writer is active in this build, Jato waits and checks the result again.
This also applies to live tests. If another input already differs,
such as the library's `.rmeta`, Jato reports that change and lets the
compiler start immediately. Any compiler that read the archive still
requires its recorded bytes to match.

Private working files are outside the object cache's budget. Allow space
for the previous build and the one in progress. Keep personal files out
of these directories. Build scripts, programs and tests have normal
access to your machine. Changes outside the private target, including
lockfile updates, are outside rollback.

## Btrfs snapshots

For whole builds with at least 1,024 outputs, Jato can restore the files
from the object cache into a Btrfs subvolume. A repeat can then use a
read-only snapshot of that target. Jato first checks the same command, build record and inputs
as on any whole hit. It checks the snapshot's files, permissions and
directory entries against the record before making the copy writable
and installing it. If these checks fail, Jato restores from the cache.
An edit that misses the whole record still starts Cargo in an empty target.

The previous generation remains available for rollback until the new
one commits. Jato retires the old subvolume at commit and removes an
interrupted snapshot on recovery. If the mount denies subvolume deletion,
Jato empties the directory first. No extra snapshot history accumulates.
Set `JATO_SUBVOLUME=0` to turn off new subvolumes and snapshots or
`JATO_SUBVOLUME=1` to try snapshots even on small restores. This
storage setting can change between dev runs without invalidating builds
unless explicitly declared as an input.

## Export executables

For a launcher that needs programs from several packages, replace
`--message-format=json-render-diagnostics` with `--export-executables DIR`.
Jato can then use the same shared view as a regular dev build. The
destination argument never reaches Cargo or rustc.

```sh
jato dev build --export-executables "$PWD/programs" -p server -p helper
```

A successful command writes one JSON object to stdout. Diagnostics go
to stderr. An example result follows.

```json
{
  "directory": "/home/me/programs/jato-ab1234",
  "executables": [
    {"name": "server", "path": "/home/me/programs/jato-ab1234/0/server"},
    {"name": "helper", "path": "/home/me/programs/jato-ab1234/1/helper"}
  ]
}
```

On an exact whole-build hit, Jato checks the recorded inputs and Cargo's
artifact list. It can publish only the selected executables, leaving the
previous private target and rustc sessions in place. For each program it
tries to clone matching bytes from the previous target, then looks in
the object cache. A missing or changed program cannot authorize an
export. If the list or files cannot be verified directly, the ordinary
restore and build paths still apply. Look for `direct export` in
`JATO_LOG=debug` to see how many files Jato avoided restoring.

Read the returned paths directly. Each `name` is Cargo's target name.
Only executables reported for this build appear. A library-only build
can return an empty array. Check the exit status before reading the
result. A failed build publishes no list. A cache hit still gives the
caller a fresh directory. Its lifetime is the caller's to manage.
Exports contain the executable files alone. Provide any shared libraries,
runtime data or working directory the programs need.

### Test executables

For a separate test launcher, keep the usual package, feature and target
selection. Add `--no-run` and `--export-executables DIR` to `jato dev test`.

```sh
jato dev test --locked --offline -p client --no-run --export-executables "$PWD/suites"
```

Only executables from Cargo artifacts with `profile.test` set to
`true` appear. For example, the library test, binary test and integration
test of one package can all have the same target name.

```json
{
  "directory": "/home/me/suites/jato-abc123",
  "executables": [
    {"kind": "lib", "name": "client", "manifest_path": "client/Cargo.toml", "path": "/home/me/suites/jato-abc123/0/client-a1"},
    {"kind": "bin", "name": "client", "manifest_path": "client/Cargo.toml", "path": "/home/me/suites/jato-abc123/1/client-b2"},
    {"kind": "test", "name": "client", "manifest_path": "client/Cargo.toml", "path": "/home/me/suites/jato-abc123/2/client-c3"}
  ]
}
```

`kind` is Cargo's first target kind. When Cargo reports a package manifest
inside the selected workspace, `manifest_path` is its workspace-relative
path. This also works with `--manifest-path` from another directory.
Use the returned absolute `path`
directly. The order and numbered subdirectories can change.

Ordinary binaries built for integration tests are excluded. Cargo can
include custom test executables with `harness = false`. Doctests do not
produce standalone executables here. A test relying on a compile-time
`CARGO_BIN_EXE_*` path or other files in Cargo's private target may need
to run under `jato dev test` instead. Exporting records no test passes.

The first export can require Cargo to plan the test build. Compiler
requests still use the ordinary shared view, and repeating the export
can restore the entire build into a fresh generation.

Cargo's own `--message-format` option remains available separately with
its normal stream of messages and generation-scoped artifact paths.

## Build scripts and native tools

On GNU/Linux x86-64 and AArch64, dev links a small startup routine into
Cargo's build scripts. It hands the invocation to Jato without loading
a library into live tests or programs. A script can be answered only
when its executable, arguments, directory, keyed environment, umask and observed
inputs match. Passing scripts whose effects can be reproduced inside
`OUT_DIR` can supply generated files, diagnostics and Cargo directives.
Use `JATO_CACHE_SCRIPTS=0` to disable this in dev.

Observation covers the script and its children, including a generator
with an unfamiliar name or one invoked by absolute path. A script hit
can restore work from any such generator. Separate reuse of a child
when the script runs again requires a supported tool on `PATH`.
Unexpected effects or incomplete observation leave the command to run.

The compiler of a script, the script itself and the native tools it
starts have separate records. A change of `CODEX_TOOL_CALL_ID` alone
can reuse all three. A NASM, C or C++ command found
through `PATH` can still hit if its own inputs match. Dev treats
launcher settings for installed compilers the same way it does for rustc.
A script can resolve the compiler link before invoking it. Jato keeps
the tool's name with the leased executable.

A custom C or C++ driver may read an inherited variable that the script
declares only after the driver has finished. For a separate driver hit,
dev also compares a digest of inherited settings outside the ordinary
key, excluding launcher and build controls. A change can make just that
driver run again. Declare project inputs with `JATO_KEY_ENV` or
`cargo:rerun-if-env-changed` so the script itself sees the change.
Set `JATO_TOOLS=0` to disable individual native tool caching. A script
can still use a complete record.

In `jato cargo`, the native compiler wrappers on `PATH` are for commands
that only build, including `test --no-run` and `bench --no-run`.
For live runs, tests and benchmarks, Cargo passes its own search path
to both build scripts and programs. Rust compiler caching stays active.

The first use of an older build-script compiler result can require a
relink to include the startup routine. This happens once per distinct
compiler request while the new record remains available. For example,
Cargo sets `CARGO_PRIMARY_PACKAGE` for an explicitly selected package
and leaves it unset for a dependency. A script can read the marker with
`option_env!` at compile time. Switching roles can therefore require
another relink. If both compilations produce identical executables, the
script itself can still hit when its other inputs match.

### Nested Cargo builds

A build script can build a helper by running the Cargo named in `CARGO`.
Keep `RUSTC_WRAPPER` and give the child a separate `--target-dir` inside
the managed target. Let Cargo put its intermediate files there too.
A script running during a live dev test has its own observer. It now
recognizes the same Cargo executable starting compilers below the script.
The individual compilations can hit even if the script itself has to run.
The first run can still need to compile units Jato never recorded.
With `JATO_LOG=debug`, look for the nested compiler reuse count on the
script line. A script miss can coincide with every compiler hitting.

For workspace crates built with incremental compilation, Jato hands
rustc its own prior session from the matching profile. For a child using
`--release`, the project can set `CARGO_PROFILE_RELEASE_INCREMENTAL=true`
on that command. The ordinary checkout budget, cleanup and rollback
cover these sessions. An explicitly redirected incremental directory
outside the child's profile cannot supply a session.

Cargo can run an inner build script that starts its own generated tools.
For example, the outer script can write compiler and archiver wrappers
into the temporary target. Jato observes the creation of each tool and
checks its file and the launching script at each execution. The tool must
be a newly made, owned, regular executable with one link. Its caller
must match an observed Cargo build script with verified directives.
Files read by the tool outside the temporary tree remain inputs. With
`JATO_LOG=debug`, a refusal identifies the failed check and the path
relative to `OUT_DIR` when available.

On an upgrade, the first nested compiler request can select a previous
launch environment while its leased Jato image and identical tool names
are still available. Jato checks the actual recipe and inputs for each
unit. A script that could not be stored earlier still runs once to make
its record. Look for the nested compiler hit count on the script line
and a script hit on the next unchanged run.

A script that leaves a target beside the outer profile has observable
effects outside `OUT_DIR`. To make just the published files eligible for
a script hit during live dev tests, use one fresh directory immediately
under `OUT_DIR` for the child builds. Copy the products out of it, then
remove the directory before the script succeeds. For example, when the
helper is a separate package in the workspace, a build script can use
the following pattern in a function returning `std::io::Result<()>`.

```rust
use std::{env, fs, io, path::PathBuf, process::Command};

let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
let scratch = out.join("helper-work");
fs::create_dir(&scratch)?;
let status = Command::new(env::var_os("CARGO").unwrap())
    .args(["build", "--locked", "--offline", "--release", "-p", "helper"])
    .arg("--target-dir").arg(&scratch)
    .env_remove("CARGO_TARGET_DIR")
    .env_remove("CARGO_BUILD_TARGET_DIR")
    .env_remove("CARGO_BUILD_BUILD_DIR")
    .env_remove("OUT_DIR")
    .env("CARGO_PROFILE_RELEASE_INCREMENTAL", "true")
    .status()?;
if !status.success() {
    return Err(io::Error::other("helper build failed"));
}
fs::copy(scratch.join("release/helper"), out.join("helper"))?;
fs::remove_dir_all(scratch)?;
```

Use a directory owned exclusively by the script. The example assumes an
unconfigured host target. For `--target TRIPLE` copy from
`TRIPLE/release/helper`. Finish all child builds and copies before
cleanup. Keep the project's own Cargo rerun directives and normal Cargo
workflow. A failed script can leave scratch files in an unmanaged target.

Jato requires the directory to be absent at the start and end. It checks
the other observed inputs of Cargo, compilers and tools, including
environment names declared by inner build scripts. Unverified script
runs, links in the temporary tree, extra writes outside `OUT_DIR` (even
to a tool cache), or incomplete observation can prevent a script hit.
Keep persistent outputs and data needed at runtime outside the scratch
directory. A script hit can restore the helper and Cargo directives
without unpacking the nested target. It does not run any tests.

### Native object reuse

Cargo can change both `CARGO_ENCODED_RUSTFLAGS` and the unit directory
above `OUT_DIR` for a change to Rust linker flags. Dev still checks both
values for the script. A native tool started by that script first looks
for its ordinary exact result. A second key lets one quiet, successful
GCC C compilation or NASM assembly supply a fresh ELF object with the
same filename under a new unit directory in the same target. A qualifying
run stores one record. Old exact records remain usable. An old record
alone cannot establish that the output can move.

This requires the script's original values, a recognized native tool
and helpers, a supported command line and a complete observation. Jato
checks the other arguments and keyed settings, the actual input files
and the contents and mode of the object. NASM can read generated
definitions through a literal relative include. The corresponding file
in the new directory must still match. Uses of NASM environment or path
expansion, custom compiler wrappers, split debug output, additional
products, diagnostics and ambiguous path uses keep exact keys.

With an explicit target, the loader can look for host libraries in
`jato-dev` and `jato-dev/deps`. Jato rechecks those directories and
missing libraries at their original locations when the unit moves.

The current implementation recognizes the system GCC driver and assembler
and system or Linuxbrew NASM on Linux. Use `JATO_KEY_ENV=OUT_DIR` or
`JATO_KEY_ENV=CARGO_ENCODED_RUSTFLAGS` to require exact matching of
those inputs. `JATO_LOG=debug` reports the object hits and the number
of native requests reused by a live script. An unchanged script can
hit without asking for any native command.

## Environment inputs

Dev leaves inherited shell variables out of cache keys by default,
including for cached tests. The same rule applies to a whole build,
a compiler, a build script and the tools it starts. Jato compares the
environment at launch with the one the child received. Cargo-generated
settings, changes made by scripts, Cargo `[env]` names, toolchain inputs
such as `RUSTFLAGS`, `CC` and `LD_PRELOAD`, and names declared
in `JATO_KEY_ENV` remain inputs. If Jato cannot read the Cargo settings
it keeps the full environment. Cargo mode retains its own input rules.

Dev ignores inherited Jato storage, scheduling and reporting controls,
Cargo progress settings and transport retries, and rustup launch metadata.
It keeps settings that select build tools, dependencies, compiler and
linker options, recorded diagnostics or test behavior. A prefix such as
`JATO_` or `CARGO_` alone does not declare a project input.

Jato checks rustc's recorded `env!` and `option_env!` dependencies and
a script's `cargo:rerun-if-env-changed=NAME` declarations. Set
`JATO_KEY_ENV=NAME,OTHER` for other project inputs, including values
queried at runtime by a test, procedural macro, script or helper. Set
it consistently for the project. Otherwise, a change can reuse old
code, generated files or a test pass. Use `JATO_CACHE_TESTS=0` to
require live dev tests. Programs and live tests keep the caller's values.
Changing the inherited `JATO_CACHE_TESTS` setting leaves compiler keys
alone. A `--no-run` command never asks for a test verdict.

When Jato reuses a result after ignored shell settings change, it warns
once on stderr with the changed names and the opt-in syntax. The
comparison is against the preceding dev command in the checkout. It
stores fingerprints and names only, and bounds long lists. Quiet mode
suppresses the warning. A hit does not establish that the project is
independent of every variable.

### Launcher settings

For an inherited `PATH` made up of absolute directories, dev checks
the command's observed searches. A shell can add, drop or reorder
directories without changing the keys of unrelated units. The record
keeps the names the command examined in its search directories and
where each name resolved. On a hit the current search must find the
same executable or still find nothing. The normal checks on the files
the command examined also apply. A helper that appears earlier in the
search can cause `PATH lookup changed (helper)` even when the original
executable still exists.

This applies to whole builds, individual compilers, native tools, build
scripts and recorded test passes. A test that starts a different helper
runs again. Cargo mode keeps its usual rules.

Set `JATO_KEY_ENV=PATH` for code that reads the path string directly or
derives other settings from it. Jato cannot observe an arbitrary call to
`getenv`. Rust's recorded `env!("PATH")` dependencies and a build script's
`cargo:rerun-if-env-changed=PATH` are checked against the value the build
tool received. A Cargo `[env]` entry for `PATH`, a project override, a
relative or empty path component, an unknown configuration or a path
longer than 32 KiB or 256 components keeps the literal setting.

After an upgrade, use the same launcher for the first command when
possible. Earlier compiler and script records can be checked under
their old keys. A previous test pass without recorded tool searches
can require one live run.

Dev remembers how a successful command expressed the inherited tool
search path and locale. The hint is local to the cache and contains
only positions in the caller's settings. The first successful command
after an upgrade can keep the spelling used by earlier builds. Use
the usual launcher for that command. An interrupted first attempt
doesn't establish a preference.

Two absolute search paths can share a spelling when they list the same
directories with different repetition counts. If their first occurrences
change order, Jato checks each pair that switched places. Any common
name, including a broken symlink, keeps the caller's path. So do relative
or empty entries, an unreadable directory and an inconclusive or oversized
comparison. Jato checks at most eight moved directories and 2,048 entries
once per command. An identical path needs no directory scan.

For a uniform locale, `LC_ALL` may override `LANG` with the very same
locale another shell sets through `LANG` alone. Jato can use one form
when all categories agree and any masked language can be expressed
using the caller's `LANGUAGE` preferences and the same encoding.
Different effective locales and translation preferences remain distinct.

The command key and the build tools receive the same settings. Live
programs and tests retain their own Cargo environment. To depend on the
exact spelling, set `JATO_KEY_ENV=PATH,LANG,LC_ALL`. A Cargo `[env]`
entry also keeps the relevant setting literal. Cargo mode is unchanged.

## Test-only settings

Use `jato dev test --test-env LANGUAGE_CODE=de --test-env CHECK_WORDS=1`
for a native test invocation. The option also accepts
`--test-env=NAME=VALUE`. Put it before `--` and quote each assignment as
one argument. Empty values, spaces and additional equals signs work.
The last assignment to a name wins. Order among distinct names has no
effect on reuse.

The supervisor passes the assignments directly to the test runner.
Compilers and build scripts still see their original environment. Jato
checks the effective test settings even for values equal to those in
the caller's shell. The ordinary invocation and each set of overrides
have separate histories. All other pass conditions still apply.

Doctests, `--nocapture` and `JATO_CACHE_TESTS=0` receive the settings
and run live. So does a test with `RUST_TEST_NOCAPTURE` set to any
value except `0`. The value from `--test-env` takes precedence over the
environment that Cargo supplies.

Jato also runs the harness for `--format`, `--report-time`,
`--ensure-time` and `--bench` after Cargo's `--`. A shuffle requested
with `--shuffle` or `RUST_TEST_SHUFFLE` gets a new order on each run
unless `--shuffle-seed` or `RUST_TEST_SHUFFLE_SEED` fixes the order.
Use a toolchain that supports the requested harness options.

Use the native target without a configured runner,
`--target`, `--config`, a custom rustdoc or `--no-run`. Jato declines
conflicts before starting the build. On a plain Cargo fallback, a short
`/bin/sh` runner supplies rustdoc's merged test path when needed, then
passes the assignments as arguments to `/usr/bin/env`. All tests run
live. The same applies when the private target path needs escaping,
for example when the parent of `JATO_CACHE_DIR` contains spaces.
Use UTF-8 values in these cases. Keep secrets out of command lines.

If Cargo's `[env]` sets the host's `CARGO_TARGET_<TRIPLE>_RUNNER`
variable, Jato leaves it for the tests to read. They run live and
`--test-env` is unavailable for that configuration.

For a successful test that keeps running, look for
`[dev test] running again next time` with `JATO_LOG=debug`. Each test
executable can now make up to 1,048,576 observed calls when it repeatedly
visits the same paths. After the first 32,768 events, Jato continues only
while fewer than 32,768 distinct paths are recorded. If a limit stops
observation, Jato discards the pass. Smaller filters can help. Each
filter must cover its intended tests and have its own successful run.
Sockets, locks, persistent writes and other incomplete observations can
still require live execution.

## Miss explanations

When Cargo adds the terminal width to a direct rustc compilation, dev
normally uses the same command as for piped output. Rustc then uses its
default diagnostic layout. This applies to the actual invocation as well
as its key. Existing builds recorded at the current width can still hit
on upgrade. Explicit widths, custom compiler drivers and color settings
keep their usual behavior.

Dev reports each missed request on stderr after waits and retries. The
messages identify the target, a changed input or an observed difference
from a prior missed request for that unit. That request can come from
a different action, such as a `run` before a `test` that uses the same
dependency. For example, changing `-j` can change `NUM_JOBS`
for a script and its native commands. An environment difference names
the variable and omits its value. A cold or unknown miss means Jato
has no more specific evidence. A Cargo miss can still lead to compiler
hits. Use `-q` for quiet output and `JATO_LOG=debug` for the hit trace.

A directory listing records entry names and types. A file's timestamp
alone cannot change the listing. A script or helper can filter those
names in memory, so Jato checks the entire listing even if the tool
ultimately selects the same library. A miss can identify a known
public directory such as `/usr/lib64`, a directory category, or a
location such as `parent of LIBCLANG_PATH` or `PATH entry 2`. Positions
start at one in the command's search path, excluding Jato's tool
wrappers. The label describes the directory the command listed.
It cannot identify which entry changed or why the command listed it.

On a miss, Jato can compare the request with a bounded history kept
under the checkout lock. It records fingerprints of arguments and
values, with variable names for comparison. Up to 4,096 descriptions
fit in a file capped at 8 MiB. A separate small snapshot compares shell settings once per command.
Neither file can authorize reuse.

### Embedded files

Dev first checks all permission bits. On a mismatch, a plain rustc
compilation can still hit when the only mode differences on included
workspace files are group and other read permission. For example,
a checkout can change a file from `0600` to `0644` without changing
what `include_bytes!` or `include_str!` produces.

This requires an observed read and a matching entry in the verified
dependency file. Jato opens the file again, checks that the caller owns
it, checks its bytes and verifies the rest of the command's inputs. The
file must resolve inside the workspace and be a regular file with one
link. Changes to owner permissions or executable bits stay significant.
So do modes for the primary source, build scripts, tests, link steps and
compilations that loaded procedural macros or ran other tools.

Whole builds still check exact permissions. Cargo can plan again and
get a compiler hit. The new build records the permissions in the current
checkout. A path such as `src/../assets/icon` can appear as `assets/icon`
in the miss report when its resolved path agrees.

## Incremental compilation and cleanup

The dev profile lets rustc save incremental state for workspace crates.
Cargo controls incremental compilation for explicit profiles. Setting
`CARGO_INCREMENTAL=0` disables it. An exact compiler hit needs no state.
On a miss, Jato clones a finished session into Cargo's incremental
directory only for a matching compiler command in the same checkout.
Rustc checks the original session against the current sources. Changes
to the compiler, flags or keyed environment require a new session.

The checkout lock covers a small index of private sessions. A successful
generation publishes its index with the target. The index carries forward
sessions for packages Cargo skipped or the command left out. On failure,
Jato restores the previous target and its committed sessions. After an
interruption the next command recovers the last successful generation
and removes abandoned work.

A test can fail after rustc successfully built its harness. When that
harness has no committed session, Jato can keep the completed compiler
state separately for the next edit. It uses only the space left after
retaining committed sessions. The test still failed and must run again.
A failed compilation or interrupted command supplies no new state,
even if an earlier harness in the same command finished compiling.
With `JATO_LOG=debug`, look for `retained completed test compiler session`
or `discarded test compiler session` and the limit that prevented reuse.

Every dev run removes superseded sessions and the retired target, even
on a whole-build hit. The default checkout limits are 2 GiB
(`JATO_TARGET_INCREMENTAL_MAX_BYTES`), 12 hours since a session was saved
(`JATO_INCREMENTAL_MAX_AGE` in seconds) and 4,096 sessions. A zero value
disables the corresponding byte or age limit. These limits apply to
retained state. Allow temporary space for the new build and rollback.
Library and test compilations keep distinct sessions. A compiler hit
updates the session's use without invoking rustc. If a single new
selection exceeds the entire budget, the previous working set gets
priority for one such pass. A subsequent oversized selection can
replace sessions that have stayed idle. No limit is raised.

If the working set is larger, set a limit such as
`JATO_TARGET_INCREMENTAL_MAX_BYTES=8GiB` consistently for dev commands
in that checkout. Export it before starting Jato. Cargo's `[env]` and
workspace metadata cannot set the limit in the parent process.
This reserves no space. A single command with a lower
limit can trim the sessions again. Raising it cannot recover deleted
state. Changing the inherited byte and age limits preserves ordinary
dev build, compiler, script and test keys. Explicit project inputs such
as `JATO_KEY_ENV` still apply.

## Shared cache limits

The shared object store has its own budget. By default Jato allows up
to a quarter of the cache filesystem and tries to keep a quarter free.
The budget stays at least 10 GiB. On a 400 GiB filesystem with 130 GiB
available and 50 GiB already in the cache, the reserve is 100 GiB.
The cache can grow by 30 GiB to 80 GiB. If another program takes
space, Jato can trim the cache as it publishes new results.

Jato reads the filesystem and the cache's byte counter without scanning
the directory. It reserves no blocks. The free-space target is approximate.
Deleting a Btrfs clone can leave its blocks in use by another file.
Private targets, the index and incremental sessions also use disk space
outside the object budget.

`JATO_MAX_SIZE` overrides the automatic size limit. A custom limit
retains the existing low-space safeguard. `JATO_MIN_FREE` sets an
explicit reserve in bytes, KiB, MiB, GiB or TiB. Set it to zero to
disable the reserve. Use consistent settings for all commands sharing
a cache. Lowering a limit can evict entries. Raising it preserves
ordinary dev keys and cannot recover evicted results.

On upgrade, Jato can verify earlier build, script and compiler records
with the current budget values or the old defaults. It still checks
environment dependencies reported by rustc and scripts.

A new dev snapshot supersedes the previous one for the same checkout
and Cargo arguments. A compiler keeps
up to two results per command so an undo can still hit. Files shared with
other results stay in the cache.

## Reuse across worktrees

On supported Linux hosts Jato can give an entire Git checkout and its
private target consistent names in a user and mount namespace. Cargo,
the compiler, scripts and the observer all see those names. The files
are still private to each checkout. Without namespace support the build
can use its own physical paths, which can reduce sharing. Jato also keeps
physical paths for timing reports, explicit manifests, machine-readable
artifact messages and inherited Cargo settings that would change in the
shared view.

Names embedded by `env!("CARGO_MANIFEST_DIR")`, `OUT_DIR` and debug info
can refer to that view. Use `jato dev run` to run a program there. For
projects that depend on paths outside the repository or need real names
at runtime, use `jato cargo`. Use that mode too for workspace-specific
target directories and explicit output overrides.

## Private and shared evidence

A dev recipe includes the actual command, working directory, executable
identity, keyed environment and creation mask. Jato removes the shell's
previous directory from the shared build's environment and sets `PWD`
to the directory Cargo sees. For managed compilations it removes
`CODEX_TOOL_CALL_ID`, `SHLVL`, `JATO_LOG` and `JATO_RECIPES` when their
values match the caller's. Cargo and build scripts can supply different
values. To pass an inherited value through to the compiler, name it in
`JATO_KEY_ENV`, for example `JATO_KEY_ENV=SHLVL,CODEX_TOOL_CALL_ID`.
Cargo, build scripts, programs and tests retain the original values.
Declare any that affect their results. Reuse requires matching observations, including
missing names, directory listings and file contents. A network connection,
an incomplete observation or an output outside the private target rules
out recording the build.

Each Cargo process uses a leased Jato executable so an installation
cannot change its helpers mid-build. On a whole-build miss, dev checks
up to eight recently installed images and eight recently used images
of the same installation, skipping duplicates. Renewing old leases
leaves the most recent installation in the search. These dates only
order the search. The same checks apply to each record. Only Jato's own
`RUSTC_WRAPPER` name can differ in this lookup. Jato holds a lease on
each matching prior image and verifies the record against the original
command key and the current inputs. It never starts the older Jato.
An explicit `JATO_KEY_ENV=RUSTC_WRAPPER` prevents this lookup. A script
watching the wrapper with `cargo:rerun-if-env-changed` still sees the
change. A missing image or a failed check leaves planning to the current
Cargo and its individual compiler results.

New managed compiler requests omit
Jato's private wrapper and test runner names from both the cache key
and the launched compiler. During an upgrade an earlier compiler request
can still match when the earlier executable name belongs to this same
installation, remains available under a lease and reproduces the
compiler environment. The ordinary input checks still apply. If the
earlier name or its original environment is unavailable, Jato may need
to compile again. Old literal keys cannot be recovered from an unknown
random identifier.

The first compiler probe can have both current and earlier records.
This happens, for example, when an upgrade started recompiling dependencies
before the command was interrupted. If a compiler request lacks a current
record, Jato can check the probe against retained images from the same
installation. It does this search once per supervisor, within its scan
of 4,096 directory entries. It holds up to eight matching launches.
Each unit can use its own matching launch. A probe hit cannot authorize
a dependency hit. An explicit wrapper or runner setting stays in force.

After verifying an old hit, Jato can publish its manifest under the
current environment policy without duplicating the output files. This
lets a different shell or tool use the same result. A compiler that
received an older wrapper name still needs that same name.
If a current record fails the input checks, Jato
still examines compatible earlier records. A warm current match incurs
no extra search. Build scripts compiled before the native tool observer require a new link
input when that observer is enabled.

For a script already compiled with the observer, Jato searches the same
two sets of images. It checks the image lease and the names
and destinations of the native tool links. A matching script still has
to pass the checks for its current inputs, environment declarations and
outputs. A verified record can then use the current key without copying
the underlying objects again.

A test pass has a different identity. It starts with the bytes of the
executable Cargo actually launched. A previous pass can save the work
of a development run, subject to the [test policy](../README.md#what-a-skipped-test-means).
It cannot supply the verdict for a `jato cargo test` invocation.
