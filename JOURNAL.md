# Work journal

## 2026-12-31 · Cargo inputs, test isolation and compiler paths

At edcfdbc, one Rust 2024 doctest could exit successfully before the
next ran. The runner now gives rustdoc the executable path it needs to
isolate merged examples. Tests that inspect their own executable track
its metadata. A failed compilation rolls back earlier harnesses too.

A changed manifest can supply new package settings to every build script,
including through workspace inheritance. Ask for those scripts again
when Cargo replans the manifest, except where a digest of the parsed
file confirms the settings stayed the same. Custom C and C++ drivers
now account for inherited settings before a script has announced its
inputs. A resolved compiler link keeps its name for the lease's lifetime.
The supervisor makes those links before a script runs, even for names
Cargo supplied. The first compile-only test build after installation
can then be recorded and used after another install.

Checked staged packages, script workspaces, paths containing braces,
runs from outside the checkout, example artifacts, diagnostic source
lines, terminal colors and first installation through shared skills roots.
Seed 1798749845 exposed a failure switching between Cargo and Jato.
A cached library replaced Rust metadata that rustc could later put back
with its old modification time. Cargo then kept a dependent library
compiled against different bytes. Let rustc rebuild on that conflict
and leave its saved sessions alone. Cargo versions with a separate
timestamp for the library already notice the rebuild and can keep the
hit. The observation epoch stays at v66.

## 2026-12-31 · Test reports and timing paths

At 0e81209, a second request for JSON or JUnit results returned empty
stdout. A benchmark lost its measurement and a shuffle ran just once.
Dev now runs libtest when it needs to print an explicit report, check
timings, measure a benchmark or choose a new shuffle seed. A fixed
seed can still reuse its own pass.

Cargo printed a timing report path inside the private Git mount.
The file was unreachable after Jato exited. A command with `--timings`
now uses the checkout's own paths.

A private target under a directory with spaces left `--test-env`
without a supervisor. Cargo now passes the test settings to the live
runner in that case. Existing records keep their keys and observation
epoch v66.

## 2026-12-30 · Live Cargo output and executable reports

At d0f56e8, repeated `--timings` builds printed the same report name
and contents. Cargo now runs for each timing request. Rust compiler
hits still count toward the measured time. Cargo 1.89 also ignored a
build directory that Jato tried to check on tmpfs. The selected Cargo
now decides whether that setting applies.

An export launched outside the workspace lost the member manifest in
its report. The report now uses the workspace spelling Cargo saw, even
through a symlink. At `-vv`, Cargo interleaves build-script lines with
artifact messages. Jato sends those lines to stderr.

Live Cargo programs could see Jato's native compiler wrappers on
`PATH`. Only build-only commands now receive those wrappers in Cargo
mode. Dev tests also retain the host runner variable when Cargo sets
it through `[env]`. These changes leave observation epoch v66 and the
stored records intact.

With `JATO_NOTES=0`, a build script reading a Git pack sometimes
prevented the build from being stored. Git could touch the pack
between Jato checking its metadata and reading its bytes. Recording
now retries a failed read when the timestamp changes on the same
pack. Each attempt still verifies the bytes it read.

The slow-library replay test sometimes depended on an unchanged
`app.d` left by a build it had deliberately left unrecorded. The test
now removes that one Make rule before measuring the rebuild. It keeps
the earlier libraries and still requires a hit in an empty target.

## 2026-12-30 · Explicit workspaces and dev test passes

At f1758e4 a sibling member with `workspace = "../ws"` used a second
checkout lock. Jato now resolves the workspace relative to the member
manifest as Cargo does. The workspace and member share a dev target.

Changing just a fixture's modification time left a dev test marked as
passing. Running it live returned 101. Test passes now check metadata
on opened files, directories and symlinks. Observation epoch v66 retires
earlier records. A test that asks for uncaptured output through
`RUST_TEST_NOCAPTURE` runs live on every invocation.

The dynamic loader probes the private profile directory each time a
test or one of its helpers starts. The directory has a new inode on
every run. Jato checks where those calls came from and keeps the
directory's stamp if the test also asked about it.

Cargo expanded `{workspace-root}/obj` onto tmpfs while Jato checked a
literal directory name. A command-line override of the build directory
could cause the same mistake. Jato now asks Cargo which directory it
will use. When the directory is outside the locked target, Cargo owns
freshness there. This also fixes the error on an unchanged project that
plain Cargo had built first.

In randomized history 1798698034, Cargo stopped at a denied warning
before a broken nested crate could report its error. Three steps
reproduced the same result with plain Cargo. The comparison now
accepts either expected failure when they compete.

## 2026-12-30 · Cargo profiles, workspace exclusions and native tools

At 56851e8, Cargo accepted `build --debug` on nightly but Jato added a
conflicting profile. An excluded package with its own target on tmpfs
also missed the plain Cargo fallback. The profile now goes through to
Cargo and the storage check follows the package's workspace membership.

A build script found the system compiler ahead of a relative PATH entry.
Another driver checked whether its output existed and Jato replayed the
answer after the file disappeared. Stand-ins now stop at the first
working-directory-dependent entry. Only known installed C and C++
compilers can omit the probe of a single object they replace. Observation
epoch v65 retires results that could contain either mistake.

## 2026-12-30 · Cargo nightly and preload paths

Cargo 1.103 nightly omitted the host library search on a leaf crate and
moved a script's start time into its fingerprint directory. The test now
compares the search with Cargo's compiler invocation. Jato recognizes
the new timestamp alongside the two older locations. The Make rule
check also handles rustc's new escaping of spaces in output paths.

On the same nightly, rustc added `-main` after the crate hash in its
incremental directory names. The sweeper left both old sessions behind
with a one-byte budget. It and the dev session store now accept the new
spelling when the hash has all 13 lowercase base36 digits.

Split-debug cleanup missed a new session in that layout when it arrived
during a scan. Cleanup now rechecks the session before removing any
debug file it references. Cargo also removed a marker while leaving old
debug files behind. The regression checks those files directly.

A quiet build with a space or colon in the cache directory printed 48
loader errors. In those directories Jato leaves both preload libraries
out and uses kernel observation. The object linked into dev build
scripts still works independently of the loader's search syntax.

## 2026-12-30 · Native object reuse on Rust 1.89

With an explicit target, Cargo 1.89 put the host profile and its
`deps` directory on the loader's search path. Changing a Rust linker
flag moved the script's output directory and caused both GCC and NASM
to miss. The loader queries stay at the same paths and are checked
again there. The objects can move if those checks pass. Backdating a
header edit and changing a generated include still forced recompilation.

The Rust 1.89 nested feature test intermittently reused the outer
`app.d` from an earlier build. Removing the target then took away a
real input. The fixture now starts its measured run without that
depfile and leaves all the nested Cargo files in place.

On b73fdde the managed history matched 51 Cargo commands with seed
808550. Four runs of 100 randomized steps used interruptions,
`--no-locks` and `--plain 5`. Seeds 745809, 290031, 615810 and 387104
passed on 1.89, 1.98, nightly-2026-11-14 and the current nightly.

## 2026-12-28 · Interrupted rustup installation

Rustup 1.29.3 installed nine tiny local components in a private home.
Leaving the first rust-src file without its component record reproduced
the same conflict with plain Cargo and Jato. Reinstalling the affected
nightly from the project's toolchain file after uninstalling it restored
all nine components.

With a configured target directory, 036ef1a tried recovery twice. The
hidden metadata query ran the first attempt. Only the visible command
now requests installation. An offline installation had also left a
whole-build record of 26 files that Jato restored after an uninstall.
Jato now refuses those destinations before placement and declines new
records of installation writes. The next ordinary build still hit.

## 2026-12-28 · Tool searches across launcher changes

With 7a749b6, swapping two empty directories on the inherited PATH
missed both distinct probes, a script compiler, its script and the
test compiler. Dev now verifies observed program searches, including
unsuccessful ones. Recorded test passes keep these checks too. The new
dev key has a separate observation epoch. Older compiler and script
records can still be verified with their original path.

In a private project, removing one launcher directory and inserting
another kept all six requests warm. A newly shadowed generator and a
newly installed optional helper both reran the script. A different
runtime helper reran the test. A changed script input reused its C
object, then an earlier cc rebuilt it with a different result. Literal
PATH inputs through Rust, Cargo settings, a script declaration and
JATO_KEY_ENV all invalidated as expected.

## 2026-12-28 · Compiler hits after a partial upgrade

In a private checkout warmed by 365315b, twelve later image slots left
146b315 unable to find the original compiler environment. It missed
two probes, hit the repeated probe and recompiled both unchanged crates.
After warming only a different test target, the probes hit but both
crates still missed. The first probe had selected one environment for
every compiler in the command.

The compiler supervisor now keeps the first probe for a deferred search
of retained installations. It checks the launch for each unit when
several can apply. Both original crates hit with their previous
`option_env!("RUSTC_WRAPPER")` values. Editing the leaf rebuilt it
and its consumer, and the following command hit. No recipe format or
input validation changed.

## 2026-12-28 · Live tests and upgrade lookups

Five private PTYs started forty shell and move commands and made 8,000
file probes. On e4811af the workload took 0.30–0.59 s under Jato and
0.044 s with Jato disabled. Cargo's children inherited the observer.
`JATO_OBSERVE=compilers` on a live Cargo action keeps the compiler
supervisor and leaves freshness to Cargo. A test and its subprocess
retained the caller's seccomp and privilege settings. The live pass ran
the doctest, reused a warm target and hit the compiler cache after the
target was removed. A deliberate test failure still returned 101.
An optimized two-package workspace ran both doctest suites without a
package rebuild. A subsequent default command caught a backdated edit.

Renewing eight older leases hid the latest build script record on
e4811af. One unchanged script reported an archive change against an
older record. Another reported different wrapper paths. Both hit
after the lookup considered recent installations independently of
lease renewals. Editing the archive and changing the job count still
reran the script. The recipe keys and recorded input checks are unchanged.
Parallel fixtures now share the Cargo tests' bounded retry for a copied
executable that Linux still sees open for writing. Only a launch refused
with `ETXTBSY` can retry.

## 2026-12-28 · External directory misses

A private clang-sys 1.9.1 script listed both the directory named by
`LIBCLANG_PATH` and its parent. Adding a file in either caused a refresh.
An extra versioned library name changed the selection. The script hit
on unchanged repeats. Jato now identifies the listing on a miss using
the environment and paths of that lookup. It keeps the same checks on
all entry names and types.

## 2026-12-28 · Shared cache limits and dev inputs

On 6fb362a, setting only `JATO_MAX_SIZE=200GiB` missed a warm build,
rustc probes, a script and its C compilation. Dev had keyed operational
controls by prefix. A private upgrade with the larger budget now hits
that build. Changing to 150 GiB and back to the default kept previous
test passes. A source edit reused the rustc session. A changed script
input ran the script again and reused its native object. Explicit
inputs through `option_env!`, `rerun-if-env-changed` and `JATO_KEY_ENV`
still invalidated the corresponding results.

The automatic object budget uses the indexed byte count and available
filesystem space. It caps the store at a quarter of the filesystem
and aims to leave a quarter available, with a 10 GiB minimum budget.
Workers share the opening limit. Publication checks disk pressure
again. Synthetic index rows exercised a 101 GiB cache under two levels
of disk pressure without writing large objects.

Both package roles hit across the upgrade from 6fb362a. A second
upgrade from e72d6b5 kept the whole build, script and compiler hits.
The first run with the new shell comparison establishes a baseline
so newly ignored controls do not appear to have changed. Seed
28193524 matched Cargo on 51 commands.

## 2026-12-28 · A terminal run followed by piped tests

Cargo added only `--diagnostic-width=80` to the shared library's
compiler arguments in the terminal run. On 5524a7b the first piped
test recompiled three shared units. With the same default layout at
both launches, all three hit. Only the test package and its extra
dependency still needed compilation.

A procedural macro checked the actual arguments. A requested width
of 73 and a replacement compiler's terminal width of 93 survived.
Private upgrades from 6fb362a and 5524a7b each kept all eight hits
on the same terminal. The terminal test also stopped leaking two
descriptors that changed Cargo's jobserver numbers.

Seed 281226190906 matched Cargo on 51 commands. Stable, nightly
2026-11-14 and Rust 1.89 passed 45 randomized steps each with seeds
28122619433517, 28122619518333 and 28122619227678 respectively.

## 2026-12-28 · Changing the shared cache budget

On 6fb362a, changing only `JATO_MAX_SIZE` from 256 GiB to 512 GiB
missed every compiler in a five-package workspace. Changing the checkout
limit, test capture or shell metadata separately kept all the hits.
With server stderr on a terminal and test stderr piped, the test step
compared shared crates with the preceding server misses and reported
changed arguments.

Dev now treats inherited `JATO_MAX_SIZE` and `JATO_MIN_FREE` like the
checkout limits. The same sequence hit every warm compiler and script.
A private upgrade from 6fb362a reused a whole test build, compilers and
script at the existing budget. Explicit and observed inputs still count.
Seed 281226195744 matched Cargo on 51 commands.

## 2026-12-28 · A dependency still writing its archive

In a four-crate workspace, d2de6ab waited and hit when only the
archive was late. After a source edit, a live test and an exported
build, Jato reported the missing archive even though the second check
had found changed metadata. It now reports the metadata and starts
the consumer without waiting. The exported program printed 7 after
the edit and 6 before it. If the archive arrives between a parallel
check and its serial recheck, the original pending path still triggers
a fresh lookup.

## 2026-12-28 · Incremental compilation after a failed test

On bee2157 a library build followed by two failing edits and a fix
gave the test compiler no previous session on any edit. The successful
compiler had staged a session each time, then Cargo's failure rolled
it back. The library still had its earlier committed session.

Jato now keeps finished harness state separately when no committed
session matches and there is room. Both failures still returned 101.
On the second edit and the fix, nightly rustc accepted the session
with incremental verification enabled. Pausing rustc after restoration
showed both reused and newly written objects. With only enough space
for the committed library, the harness state was discarded.

Reducing the limit during a failure also exposed an old index entry
for a deleted session. Jato now records the trim before cleanup. After
raising the limit, the next two failing edits saved and reused state.

A private upgrade from bee2157 with the limit raised to 8 GiB reused
the whole build, compiler and build script. Replacing the executable
changed the test's `RUSTC_WRAPPER` and ran the test once. Changing
the limit alone reused its pass. A fixture that explicitly read the
limit with `option_env!` recompiled when it changed.

## 2026-12-28 · Generated tools in a temporary target

A private two-target musl build with Zig reproduced the refusal on
947487a. Both build-script runs matched their directives. The four
generated compiler and archiver wrappers were also executed. Jato now
checks each tool's creation, type, links and launching script. A symlink
substitution refused the script record and named the driver.

Replacing Jato changed two names visible to nested rustc. The first
request can select a matching, leased earlier environment. In the
fixture using the cc crate, all eleven nested requests hit across the
upgrade. The script stored two executables with 973 inputs, then hit.
A backdated C edit rebuilt both affected archives in the direct Zig
fixture and changed the value printed by the x86-64 program.

## 2026-12-28 · A build script running Cargo

A private three-package dev test built the same release helper twice.
The script observer declined the inner Rust compilers, then refused the
script's writes to its sibling target. The fix recognizes the Cargo
executable that launched the script, verifies its compiler requests and
passes new workspace sessions back to the checkout for publication.

The unchanged helper and library hit. On the pinned nightly, a library
edit preserved two object files and compiled one anew with incremental
verification enabled. A failed outer build left the old sessions and
helper intact. With a temporary target the script kept one output.
A backdated edit and a variable declared only by the inner script each
changed the helper. A script writing its own `.global-cache` stayed live.

A second fixture built both x86-64 and AArch64 musl helpers. With the
sibling target, all ten nested compiler requests hit on repeat. With
a temporary target, one script record covered 671 inputs and just the
two published binaries. An edit reused six compiler requests and handed
the four changed compilations their prior sessions.

## 2026-12-27 · Export and Btrfs restores

On a whole hit, dev can now export just the executables named by Cargo.
A previous target can lend extents even if the object cache packed the
program. Changing the program in place and resetting its date caused the
export to take the recorded bytes instead. A separate three-suite project
exported and ran the library, binary and integration tests.

For repeated full restores, Jato can check a read-only Btrfs snapshot
before installing it. The previous generation still provides rollback.
This mount denied deletion of nonempty subvolumes. The timings include
emptying and removing those trees.

Median of seven warm commands on a private 1,032-output build with one
executable and 558 observed inputs, comparing 50a6589 with the optimized
development build. Output blocks are the process accounting counts.

| Command | Wall ms | CPU ms | Output blocks |
| --- | ---: | ---: | ---: |
| Earlier export | 261 | 124 | 45,304 |
| Direct export | 94 | 39 | 1,184 |
| Earlier full restore | 230 | 121 | 45,376 |
| Snapshot restore | 157 | 68 | 13,040 |

The 161-output fixture took 108 ms with file restoration and 138 ms with
snapshots. Automatic snapshots start at 1,024 outputs. A storage toggle
initially changed compiler keys. An inherited `JATO_SUBVOLUME` now keeps
the hit, while declaring it with `JATO_KEY_ENV` still invalidates it.

## 2026-12-27 · Exporting test executables

In a private Git checkout, switching from a warm test to public Cargo
JSON changed the build paths and missed the probes. A build with
`--tests` and executable export hit the compilers but included the
ordinary binary beside three test executables with the same name.

`dev test --no-run --export-executables DIR` now uses the shared view
and selects Cargo artifacts with `profile.test`. The library, binary and
integration tests remained distinct. A custom test with `harness = false`
was included. The first export reused the warm compilers and script.
The repeat restored all 135 outputs and published new paths. Two packages
with a test of the same name had distinct relative manifest paths.

## 2026-12-27 · Permissions of embedded files

A five-file library built on 0513b4b missed after a checkout changed
the mode of its embedded data from 0600 to 0644. A path through
`src/..` could also be reported as external while still inside the
repository.

The dev compiler lookup now rechecks eligible observed reads on a
permission mismatch. A private copy with changed permissions hit the
library. The whole build recorded the new modes and hit on the repeat.
A backdated edit rebuilt the library. A macro reading the same file's
permissions ran again and rejected a newly public file.

The restored object code and metadata matched two fresh compilations.
The incremental archive differed only in rustc's session suffix, which
also changed between the two fresh runs. With incremental compilation
off the entire archive matched.

## 2026-12-27 · Dev across shell launches

A private test moved from a checkout with a Git file to a copy with
a Git directory. The same command hit nine times, including all three
probes. Changing or omitting `CARGO_TARGET_DIR` still hit. Starting a
shell in the destination changed the order and repetition of 22 search
directories and the way `LANG` and `LC_ALL` selected the same locale.
Each change alone missed on 72be0c6.

Dev can now supply one spelling to both the build and its lookup. The
two launches hit all nine requests after upgrading, and a whole build
restored 32 files. A new helper with the same name in the other directory
changed the script's answer. A forced compile saw the same settings as
its key. The live test kept the settings of the shell that started it.

## 2026-12-27 · Native objects after a Rust flag change

Changing a Rust linker flag on 81eb4d8 missed all four native commands
in a private fixture. Cargo changed the encoded flags and the script's
output directory. Two NASM sources read those values and really did
produce different bytes. A C object and an assembly with a generated
include were identical.

Dev now keeps one separate key for eligible GCC and NASM objects. The
script still ran on the flag change, both sensitive objects rebuilt
and the two unchanged ones hit. Backdated edits to the C header and
assembly definitions invalidated both. Exact script and native results
from 81eb4d8 still hit.

In a second one-job fixture a linker thread cap change from six to
eight reused all four objects from libspa, aws-lc-sys and rav1d. Each
matched an independent compile with script and tool caching off.

## 2026-12-27 · Complete dev builds across an install

An unchanged one-job workspace test with `--locked --no-run --workspace
--tests` missed on `RUSTC_WRAPPER` after replacing ad256bd with 6f413b9.
Both executables used verified private images, but only compiler and
script lookups considered the previous name.

Dev now checks recent names from the same installation after a whole
miss. In private upgrades from ad256bd the complete test build hit with
and without a build script. The JSON run restored 38 outputs and marked
the same artifacts fresh. An edit to a file the script read made Cargo
plan again. Watching `RUSTC_WRAPPER` or including it in `JATO_KEY_ENV`
also prevented reuse.

## 2026-12-27 · Test environments and returning to an earlier selection

The native test runner receives `--test-env` settings over the supervisor
connection. In a one-package test the default run and two sets of
assignments kept separate passes. Reordering assignments hit. A bad
value failed. The compiler and script miss counts stayed flat. Doctests
ran live with the requested settings on stable and 1.89.

A test that examined the same file 34,000 times used to exhaust the
event budget. With separate limits for paths and events its second run
skipped. Editing a different file read at the very end made it fail.

An earlier test command hit until a different selection supplied a
different library archive. The new result then hid an older matching
one. On return to the first selection the compiler now checks both
sets of records and hits. A Python launcher also missed probes after a
shell launch because the old literal environment included `_`. Publishing
the verified manifest under the current key kept all three hits with
Python's normal environment and piped export output.

## 2026-12-27 · Compile-only tests and package selection

Changing `JATO_CACHE_TESTS` on `test --no-run` added or removed Jato's
private runner from the build request. The compilers hit, but Cargo had
to plan again. Jato now offers the runner only when tests can run.
The same compile-only command hit the whole build on stable and 1.89.

A two-package fixture compiled a build script first as a primary package
and then as a dependency. Reading `CARGO_PRIMARY_PACKAGE` with `option_env!`
produced different output. After upgrading from 365315b each compiler
request needed one relink for native caching. Repeating either selection
hit both the compiler and the script. A script with fixed output hit even
on the second relink when its binary stayed identical.

## 2026-12-27 · Live library archives and build-script upgrades

The live compiler wrapper sent metadata before Jato registered the
unfinished library archive. In a four-crate fixture, a downstream
compiler reported the archive missing. The live path now registers the
writer before launch. The same fixture waited 996 ms for the delayed
archive and hit. A changed archive made the final linker run again.

The new environment comparison had reported a long list of changes
when reading the previous format. Jato now discards that explanation
history. A private upgrade from cbf9420 reused the build scripts for
proc-macro2, libc, quote and a C and NASM fixture, then reused all four
with a new call ID. A watched setting and an edited input still reran
the affected script.

Switching from a running example to a JSON test build changed the
paths. Switching back to the shared view with `JATO_CACHE_TESTS=0`
had also changed the compiler request. That setting controls test
passes. All three probes now hit on return to the shared view.

## 2026-12-27 · Shell changes and test capture

The same dev test asked for a new proc-macro2, quote and libc script
result on every agent call. Dev now compares the environment Cargo
supplies with the caller's. Inherited shell settings stay outside the
new dev keys. Toolchain settings, Cargo inputs, environment dependencies
in dep-info and script output, and names in `JATO_KEY_ENV` still count.
One warning on a hit lists changed shell names. Old compiler keys can
still supply results when the original inputs are available.

The old wrapper lookup also expected the private test runner on a
captured run. A compiler first used with `--nocapture` had no such
setting. The upgrade test now switches between the two. A separate
two-package fixture switched live, captured, captured again and live
while varying shell depth, call and invocation IDs and diagnostic
settings. The three warm runs had zero misses. A one-job JSON build
repeated with another invocation ID returned 25 valid Cargo messages.

## 2026-12-27 · Reuse across installs and large selections

In a one-job workspace, the focused and workspace Cargo JSON reports
agreed on all 11 registry artifacts. Replacing 365315b with 6d5e579
still missed all eight registry library requests. A new leased wrapper
name reached the compiler. Dev also changed the script setting and when
it counted the observer flag. With the earlier launch environment and
its checks preserved, all three probes and eight libraries hit in both
live tests and JSON builds with `--no-run`. Four script compilers had
a new link input. An edited test reused the previous rustc session.

Two 1,495,040-byte sessions in one selection could evict both the
library and test sessions of a smaller package with a 1,500 KiB limit.
The next edit now gets both back. An exact unit hit counts as use.
Oversized selections spare the preceding working set once. The byte,
age and count limits still apply on each run.

Dev now reports the observed input or a request difference at the
final miss. The comparison file is private to the checkout. Real tests
cover an arbitrary generator, a backdated input, a C header, a secret
value that must stay out of the explanation, quiet output and Cargo
JSON. Synthetic slot sizes exercise capacity without large builds.
Jato's own tests default to two test threads and smaller debug data.

## 2026-12-27 · Native builds and persistent executables

Dev cached the compiler of a build script but disabled observation of
the script. A small constructor now hands a managed build script to
Jato. A live test keeps its own loader and can start its own observer.
The script can hit as a unit. If its environment changes, NASM and C
commands can still hit individually.

An isolated fixture used the published rav1d 1.1.0 build script and
assembly sources with a stub Rust library, nasm-rs 0.3.2 and a static
liblzma-sys 0.4.9. A narrower test selection and a fresh agent call
each reused 45 assembly commands, the NASM version query and 77 C
commands. The rav1d script took 50.1 seconds cold and 0.75 seconds on
the new call. Changing a NASM include or C header in the small fixture
invalidated just its own native object. The installed executable took
0.36 seconds for the narrower test on two complete script hits and
2.39 seconds with a new call ID. The hashes of all 45 assembly objects
matched. The parallel driver sometimes put them in a different archive
order, invalidating the Rust consumer.

Public Cargo JSON needs real paths. A launcher can now ask for copies
of the executables instead. The export keeps the shared view, including
on a whole hit. Opening the capture file before the checkout lock
changed Cargo's jobserver descriptors. The spool now opens afterwards.
Dev also accounts for the observer flag at compiler launch when going
from live tests to a build. Both transitions kept the dependency hits.

## 2026-12-27 · Dev edits from separate agent calls

Changing only `CODEX_TOOL_CALL_ID` caused 14 compiler misses in a
two-package reproduction. The sole hit was a repeated rustc probe. With
inherited launch metadata removed from dev compilers, all 15 requests
hit on a repeat. Editing one library left 12 hits. Changing a dependency
to give the wrong answer failed the live test. Cargo and build scripts
still saw the caller's values.

The checkout now commits a list of finished rustc sessions with the
target and reclaims discarded sessions each run. Nightly verified reuse
of an unchanged object across a package switch and a backdated edit.
Seed 9271241 matched fresh Cargo for 51 commands. A failed program and a
killed program both left the preceding session available.

Five warm edits with `bench/dev_edits.py` on nightly-2026-11-14 gave
these medians on the shared host. Block output is Linux process accounting.

| Live library test | Wall seconds | CPU seconds | Output MiB |
| --- | ---: | ---: | ---: |
| Previous dev | 2.11 | 1.06 | 14.1 |
| Incremental dev | 1.09 | 0.50 | 22.5 |
| Warm Cargo | 0.67 | 0.36 | 19.6 |

With `quote`, `proc_macro2`, `libc` and an integration test, five warm
edits fell from 3.75 to 1.48 seconds and from 3.04 to 0.57 CPU seconds.
Block output fell from 19.7 to 15.5 MiB. Disabling large-file compression
cut writes further at the cost of more reads and larger cached files.

## 2026-12-27 · Local checks

The standalone umask test put Jato ahead of Fedora's ccache links.
ccache wrote its statistics, so Jato correctly declined to save that
run. The test now puts the system compiler directly after Jato, as
the build setup does. The three tests that locate the compiler this
way passed with the original PATH.

Two local 0.23.3 executables differed on `JATO_CACHE_TESTS=0`. The
command help now advertises the setting and the bundled skill tells
agents how to recognize support for it.

## 2026-12-27 · The dynamic loader's index

On Fedora, a repeat build in a different target recompiled a program
that included a header from a build script. glibc had kept
`/etc/ld.so.cache` mapped. The `.so.` in the name made Jato count it
as a compiler plugin that might have read the target path. Jato now
excludes only the loader’s read-only private mapping of that index.
The repeat build reused every compilation. An executable mapping of
the same name and a library elsewhere still count as possible plugins.

## 2026-12-27 · Live tests under the dev profile

The 0.23.3 runner skipped a repeated pass with `JATO_CACHE_TESTS=0`.
The switch had lost its effect when dev took over test selection. Jato
now checks it before offering a runner and again after Cargo sets the
test environment. Either opt-out prevents both lookup and recording.

In a filtered library test the original binary and the fix both caught
a changed assertion and a changed runtime fixture. Each failure agreed
with `jato cargo test`. With the fix, two forced runs executed even with
the old passes in the cache. The reported gallery abort happened during
a live run. The window thread exhausted its stack rendering nested
controls in the unoptimized build.

## 2026-12-27 · Nested Cargo builds

Two builds from the same build script used different `--target-dir`
arguments. Their artifacts went to the requested directories, but both
took the outer target's `release/.cargo-build-lock`. Dev now gives only
the outer command a `build.build-dir` override. The two nested builds
kept separate intermediate directories and locks. A configured build
directory outside the private target stayed untouched.

## 2026-12-27 · Doctests in a dev test run

Cargo handed its test runner to rustdoc. Jato rejected the call because
it expected Cargo to be the parent. This failed with individual examples
and the 2024 edition's merged harness. Jato now checks the selected
toolchain's rustdoc by file identity and runs those programs live.
Changing a file read only by a doctest failed the second run while Jato
skipped the unchanged unit test. Direct runner calls still fail.

## 2026-12-27 · A test relinked by mold

Two packages had a test named `evals`. After a change to JSON embedded
in one of them, Cargo recompiled the right test. Jato then discarded
the starting build and asked Cargo to compile everything again. The host's
mold 2.40.4 had moved the old executable aside, called `fchmod` on it,
rewritten it and moved it back. Jato could not account for the mode change.

The compiler observer now follows the same single-link file back to
its original name and checks the rewrite and final permissions. In the
two-package reproduction only the changed test recompiled after each
edit. The next build reused the result. No cache format or lookup
condition changed.

## 2026-12-27 · Verifying a test executable after linking

When a procedural macro changed a file it read, Jato correctly declined
to save its compilation. That also discarded the evidence that rustc
had replaced a test executable. Cargo ran again and the macro wrote
twice. A live build now checks the observed creation against the
previous file and rechecks the replacement under Cargo's profile locks.
The macro ran once on stable, nightly and Rust 1.89. The compilation and
the whole build remain uncacheable.

## 2026-12-26 · Workspace tests after an edit

With 0.23.1, a two-library workspace recompiled both libraries for each
`jato cargo test --workspace` after an edit to one of them. The trace on
stable showed Cargo removing the previous archive. The pinned nightly
also cleared its output directory. In both cases rustdoc then called
`readlink` on the new paths. Jato counted those calls against the old
files and declined to keep the new Cargo fingerprints.

Live verification now distinguishes those calls when the compiler
supplied the replacement. An earlier lookup, another kind of access or a
merged observation leaves the old restriction in place. This evidence
stays with the live supervisor. It authorizes no build or test replay.
On stable a backdated edit changed which test ran, and neither of the
next two runs recompiled a crate. On nightly three repeats with
`--no-fail-fast -- -Z unstable-options --report-time` also compiled nothing.

In a separate test, 20,000 metadata calls took 324–332 ms while observed
and 27 ms under ordinary Cargo after a compile-only build. The latter
compiled no crates. The README covers latency and process-sensitive checks.

## 2026-12-26 · 0.23.1 checks

The optimized binary at 5bfa8db matched Cargo for 51 commands with seed
43720615586714. The random runs with stops, lockfile changes and plain
Cargo steps passed on stable, nightly-2026-11-14 and Rust 1.89.0 with
seeds 4759417071284, 4759417159918 and 4759429093182. Both modes passed
the mixed-filesystem checks. The Rust 1.89 toolchain needed its matching
Clippy component, installed in a private copy.

One scratch-directory test gave the first compiler and the second
compiler a shared minute. The build succeeded after 76 seconds on the
busy server. The test now waits separately for the first compiler's
directory and the second compiler's library. It checks both events before
accepting the result and reports which one it missed.

## 2026-12-26 · Workspace drivers under rustup

With `rustc-workspace-wrapper = "clippy-driver"`, Cargo's target probe
ran before it exported `CARGO`. The executable on `PATH` was rustup.
Jato rejected the probe even though the real Cargo was its parent.
The regression starts Jato with `CARGO` unset and checks for the driver's
lint in both `dev check` and `cargo build`. Jato checks the parent against
the Cargo executable in rustup's selected toolchain too.

## 2026-12-26 · Cargo run arguments

Both 0.23.0 modes split `-qp demo` and `-m example/Cargo.toml` before the
value. Cargo accepted both commands on its own. The 0.23.1 regression
runs a program from outside its package, checks the target selected by
each manifest spelling and verifies that a lone `-` and the flags after
it reach the program. It failed before the fix and passed in both modes.

## 2026-12-26 · Automatic updates

Tested `scripts/update-from-origin` with a local Git remote. It installed
once per new tip, including after a manual pull, and retried both install
steps after failures. A dirty checkout, another branch, a concurrent run
and diverged history all left the installation alone.

## 2026-12-26 · Two build modes

The build interface for 0.23.0 has two modes and six actions. Cargo selects and runs
programs, tests and benchmarks. Removed the editor and watcher, direct
diagnostic and program launch paths, and the maintenance interface.

A development test executable can be skipped after a successful observed invocation.
A two-crate trial skipped both executables, then reran just the edited
crate. Cargo mode ran both twice. A runtime fixture changed without a
compiler miss and the executable reported the failure. Advisory locks
and reads from stdin are observed separately for development tests.

In an Olo color conversion example, the cold Cargo build with the inherited
development optimization levels used 56.0 CPU seconds. At optimization
level zero it used 13.6. Median CPU time for two million conversions went
from 28.5 to 36.9 ms, with identical output. This is one workload. The
four edits reused 14 compiler invocations apiece. Keeping one Btrfs tree
per checkout and omitting throwaway incremental state reduced the median
private build CPU per edit from 3.0 to 2.3 s. A warm ordinary target took
1.8 s. Host load varied substantially.

An image change on admission can start Jato a second time. Taking the
installation lease before setting the dev environment fixed the shared
view in that case. The first CLI preview passed the 51-command comparison
with fresh Cargo (seed 810811). The first suite on the new CLI also found
old command expectations and missing pre-execution checks in warm targets.

On the same two Olo crates, the new dev test mode ran 21 tests in 24.02 s.
Unchanged repeats took 3.25 and 4.92 s. Each had 16 compiler hits and
skipped two previously passing executables. One suite creates scratch
directories and removes them before it exits. Their absence remains a
condition of a skip. Replacing an existing file still requires a live run.

## 2026-12-26 · Managed builds

An earlier Jato let an in-place compiler change give a script one answer
and the crate another. All four initial reproductions failed on 0.22.339.
The new compiler checks passed them and the PATH and run cases. Both
upgrade tests changed a source formerly mistaken for a lock or cache.
A new observation generation leaves the old results for eviction.

The first managed build passed all six tests of ownership, damage, failure,
interruption and concurrent writers on the build server. A 39-command
history (seed 211) agreed with fresh Cargo. In a separate 15-command trial
the six repeats and undos hit whole builds. Two backdated edits reused the
procedural macro and recompiled the program.

All 117 commands in the three optimized histories agreed with fresh Cargo
on stable, 1.89 and nightly (seeds 21861, 43819, 61829). A shared check of
Olo's `olo-color` and `olo-agent-context` at 82e0b4009 restored 123 files
after checking 10,534 inputs in another checkout. Changing the latter
crate to 0d8c30ab5 with the old date kept 15 compiler hits including
`olo_color`. The repeat and undo each hit the whole build. Cargo's own
compilers are the only units here. A probe that a build script compiles
and removes belongs to the observation of that script.

## 2026-12-26 · Cargo comparisons

Three histories of 51 actions matched fresh Cargo on stable, Rust 1.89
and nightly-2026-11-14 (seeds 169824, 367043 and 826041). A backdated edit
of `olo-agent-context` expanded its suite to 15 tests. Jato ran those,
reused 15 compiler invocations and skipped only the unchanged `olo-color`
executable. On the repeat it skipped both.

Nine randomized histories of 45 steps combined interrupted builds,
lockfile changes and direct Cargo invocations. Seven exposed a misplaced
profile option. Putting profile settings after the action let Clippy see
them. All seven saved histories passed on replay.

| Toolchain | Stops | No locks | Stops, no locks and `--plain 5` |
| --- | --- | --- | --- |
| Stable | 234480471992746 | 233036551866015 | 162206745502464 |
| 1.89 | 191389481418718 | 277416921682862 | 198256885430597 |
| Nightly | 71657138777323 | 208980364233349 | 256319922816052 |

The compiler and build-script tests exposed a permission problem. Writing
over an existing file can retain the old mode even after a change of umask.
Generation 64 excludes those results from reuse. Both toolchains produced
0600 in an empty target after a 0644 file was rewritten under umask 0077.

## 2026-12-26 · Storage and cleanup

Both modes now test file cloning before taking over a target or enabling
the fast profile. On an ext4 image they gave Cargo its normal settings,
ran the selected tests twice and left the cache empty. The same comparison
passed with just the cache, workspace or Cargo target on ext4.

Retired the reporting history, minute counters, stored backend settings
and obsolete benchmark snapshots. Debug logging remains available. The
development pass history stays local. The recovery tests check that
a failed replacement preserves the previous file and saved compiler state
has private inodes.

## 2026-12-26 · Adding a worktree

Tested the first checkout of Olo at 82e0b4009 before adding a linked
worktree. Selected four libraries with `--lib` on the pinned nightly.
The first dev invocation ran 54 tests. Its repeat and the first invocation
in the new worktree each reused 30 compiler results and four previous
passes. Replacing the source of `olo-agent-context` with its version from
0d8c30ab5 and preserving the file time left 29 compiler hits. Jato ran
the 11 tests in that executable and skipped `olo-color`, `olo-complete`
and `olo-theme`. Plain Cargo and two successive `jato cargo test` runs
each ran all 50 tests. An undo and a return to the original checkout
each reused all four previous passes.

A configuration with a workspace compiler driver exposed a Cargo probe
before Cargo exports its own path. Jato now checks the parent against
the selected Cargo, including the one found on PATH. A failure to read
a configuration file goes to Cargo for diagnosis. The cloning warning
belongs to the filesystem check. In the secondary storage tests, wait
for the lock after a child inherits its descriptor during a fork.

## 2026-12-26 · Output formats in random histories

Another 153 commands matched fresh Cargo on stable, 1.89 and the pinned
nightly (seeds 7795288200798, 29980400460881 and 37372307072895). Nine
more 45-step histories passed, one on replay after correcting the
harness. At step 15 of 67267911326424, both plain Cargo and Jato
reported two warnings and succeeded with JSON output. With text output
and the same warning policy, Cargo returned 101. The harness now asks
each toolchain how it handles each format. It still checks the warning
messages, exit code and program output.

| Toolchain | Stops | No locks | Stops, no locks and `--plain 5` |
| --- | --- | --- | --- |
| Stable | 56133001924595 | 67267911326424 | 20874198371961 |
| 1.89 | 42295685511286 | 53573733968637 | 2791136507966 |
| Nightly | 69555584020363 | 4662208608676 | 46514683393734 |

## 2026-12-26 · Agent setup

The executable now embeds the skill. `jato install-agent-kit` updates the
three client locations and removes recognized duplicate Codex and Pi
skills. `--uninstall` removes the kit. A copied binary passed eight tests
with an empty PATH, including repeat installs and removals, shared roots,
custom Claude settings, protection against substituted links and preservation
of unrelated files. Cargo's package manifest includes both the installer
and its embedded skill.

Four background test processes inherited an ignored SIGINT from their
shell. The interrupt test now starts its child with the foreground signal
disposition. In foreground and background reruns the command returned
130 and the test executable never ran.

## 2026-12-26 · Install from an archive

A Cargo package carries normalized timestamps. Extracted over a warm
build location, the new package appeared older than the previous binary.
Cargo returned the previous executable in 0.06 seconds. An isolated
package build passed the agent kit tests. The same mistake in the binary
installer was reproducible even with a backdated compile error. Each
installation now builds and publishes from its own temporary directory.
The regression on stable and 1.89 confirms a failed build never reaches
publication.

## 2026-12-26 · Qualification

The locked suite at d91bd4e passed on the build server, including 624
unit tests, 647 Cargo integration cases and the separate CLI, worktree,
test history, toolchain, permissions, signal and upgrade cases. The suite
enabled upstream mold and nightly-2026-11-14. The four configuration
runs covered stable, Rust 1.89, kernel observation and packed storage.
The affected cases passed targeted reruns after the Cargo probe,
configuration diagnostic, writer lock and interrupt fixes.

From 9e29b12, `just install` in a private account installed 0.23.0 and
created no agent files. The executable matched a clean build of the Cargo
source package byte for byte. Its setup command installed the bundled
skill at all three destinations. Removal left the executable installed.

The full locked suite at ba92605, including the embedded agent kit, passed
1,316 tests. The ignored item is a manual compiler-slot measurement.
The separate mount harness passed too. Formatting and all-target Clippy
with warnings denied passed. The binary installer change in 9e29b12
left the executable sources unchanged. The updated installation test
passed on stable and 1.89.
