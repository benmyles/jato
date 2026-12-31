# Jato engineering checklist

[The reliability checklist](docs/reliability.md) tracks the implementation,
qualification and delivery of both build modes and the agent kit. The [work journal](JOURNAL.md)
records measurements and reproducible seeds.

## Development feedback

- [x] Alternate plain Cargo and Jato on a warm incremental library across checkouts and feature changes.
- [x] Keep merged doctests isolated, track executable metadata and roll back completed harnesses on later compiler failures.
- [x] Exercise package staging, workspace scripts, custom C drivers, literal build paths and freshly selected example artifacts.
- [x] Keep paths in quoted source intact and restore terminal styling for short warnings and executable lists.
- [x] Apply changed Cargo package metadata to build scripts and keep absolute includes usable when running outside the workspace.
- [x] Install through a shared skills link on the first run, and retain the name of a compiler reached through a resolved link.
- [x] Apply test-only settings when the cache parent needs escaping.
- [x] Run explicit test reports, benchmarks and unseeded shuffles live. Preserve reuse for a fixed shuffle seed and ordinary invocations.
- [x] Open the reported timing files from the caller after Git and non-Git builds, checks and compile-only tests.
- [x] Keep verbose build-script output out of export JSON and resolve test manifest paths from outside a workspace and through a symlink.
- [x] Leave Cargo's configured runner variable visible to tests and keep native compiler wrappers off live programs' search paths.
- [x] Share a checkout lock and target with members that name their workspace outside the package tree.
- [x] Check runtime metadata through paths, links and open files before skipping a test. Honor live output requests from Cargo and test-only settings.
- [x] Reproduce per-call compiler misses with isolated live tests. Check reuse after an edit and a change of package selection.
- [x] Reproduce launcher changes across checkouts, check compiler and script values, and keep tool conflicts and actual locale differences distinct.
- [x] Check compiler reuse across checkout read-permission changes on embedded files and keep mode-sensitive procedural macros exact.
- [x] Verify incremental object reuse, rollback, session limits and routine retirement of superseded dev builds.
- [x] Recognize rustc's new incremental directories ending in `-main` during dev session retention and cleanup.
- [x] Keep split debug files named by a new session that arrives during cleanup and remove only unreferenced leftovers.
- [x] Keep dev results across shared cache budget changes and verify earlier records with the same limits on upgrade.
- [x] Reuse dev compilations across terminal widths and pipes. Check compiler arguments with a macro and a custom driver.
- [x] Preserve completed test compiler work across failing edits within the checkout limit. Exercise changing that limit on warm builds and test passes.
- [x] Size the shared cache by filesystem capacity and available space. Preserve dev hits across changes to operational settings and check declared inputs.
- [x] Exercise NASM includes, C headers, script replay and native hits across package selections and agent calls.
- [x] Compare GCC and NASM objects after Cargo changes the output directory and encoded Rust flags. Keep environment-dependent NASM results exact.
- [x] Preserve host library lookups when reusing objects across Rust linker flag changes with Cargo 1.89.
- [ ] Measure eligibility on more compiler installations and investigate Clang and additional object formats.
- [x] Export the programs Cargo selected without changing the shared workspace or the compiler jobserver descriptors.
- [x] Export only test executables for dev test --no-run and distinguish same-named suites across a whole hit, an edit and a later build.
- [x] Check reuse across Jato replacements and keep the previous set of sessions through one oversized selection.
- [x] Report dev misses with input names, quiet mode and evidence for changes to the compiler environment.
- [x] Separate inherited shell changes from project inputs, including tests, script helpers and a change of test capture mode across an upgrade.
- [x] Recheck earlier script results across installation and delay live compiler misses for unfinished upstream archives.
- [x] Report changed metadata ahead of a pending library archive and retry when the archive arrives during verification.
- [x] Identify changed external listings by public directory or search location while protecting private path components.
- [x] Check build-script results in both package roles and keep test history settings out of compile-only builds.
- [x] Reuse a verified older compiler result after a launcher change or an intervening build with a different dependency.
- [x] Try complete dev builds across installs and respect project inputs that watch the wrapper.
- [x] Keep runtime assignments in test history and bound repeated file observations separately from distinct paths.
- [x] Verify generated compiler drivers in temporary nested targets and preserve eligible compiler hits from earlier installations.
- [ ] Measure how often a second oversized selection displaces recently edited crates under the checkout limit.
- [ ] Measure an entire large workspace across consecutive edits and worktrees.
  - [ ] Repeat the warm edit comparison in `bench/dev_edits.py` on a real application. Separate rustc's state writes from unpacking cached programs.
  - [ ] Separate compilation CPU, test execution, input verification and cache I/O.
  - [ ] Measure repeated work in build scripts that start a nested Cargo.
  - [ ] Compare first builds, edits, undo and test selection against ordinary Cargo.
  - [ ] Measure missed compiler hits caused by checkout paths, locale and toolchain changes.
- [ ] Compare the tests skipped in development with periodic live runs of the same selection.
  - [ ] Track differences caused by clocks, randomness, races and external state.
  - [ ] Repeat the selection with `JATO_CACHE_TESTS=0` under the same profile before comparing with the project's test profile.
  - [ ] Include runtime fixtures, custom runners and generated source files.

## Space and contention

- [ ] Measure nested cross-build compiler hits and temporary target cleanup on large dependency graphs. Include two target triples, nested native compilers and an external tool cache that prevents script replay.
- [ ] Measure private target storage left by removed worktrees.
  - [ ] Track the peak space used by a rollback generation and an in-progress build.
  - [ ] Evaluate reclamation without touching a checkout in use or an unowned directory.
- [ ] Measure index writer waits, sync time and cache churn during simultaneous builds.
  - [ ] Compare the cost of packing large archives with cloning them.
  - [ ] Check the ratio of reused bytes to evicted bytes across repeated builds.
  - [ ] Time each of the five possible restaging rounds after concurrent eviction. Measure how much work a short-lived hold on those objects would save.
  - [ ] Compare shared and private Btrfs subvolumes for target setup and cache publication under the same load.
  - [ ] Compare whole-restore snapshot latency on busy Btrfs mounts with and without permission to delete nonempty subvolumes. Track wall time, CPU and writes against file restoration at several target sizes.
  - [ ] Measure verification cost under memory pressure and slow storage.

## Cargo targets

- [x] Retry a checked read when Git touches a pack during whole-build recording. Keep the ordinary checks for changed or replaced files.
- [x] Request a fresh timing report in both modes and skip build-directory checks for settings the selected Cargo ignores.
- [x] Compare concurrent compilation failures with Cargo when one crate has a denied warning and another contains an error.
- [x] Check the intermediate directory selected by Cargo after template expansion and command-line overrides. Exercise a separate directory populated by plain Cargo.
- [x] Check the host search paths Cargo passes to a leaf and the newer build-script timestamp under the unit's fingerprint directory.
- [x] Verify rustc's literal and escaped Make rule outputs against the files in the requested target directory.
- [x] Keep quiet builds free of loader errors with spaces or colons in the cache path.
- [x] Check explicit debug profiles and the default target of an excluded workspace package on a non-cloning filesystem.
- [x] Preserve compiler selection across relative and empty PATH entries and recheck output probes made by custom C drivers.
- [x] Keep automatic Rust installation out of hidden Cargo queries and prevent whole builds from restoring rustup installation files.
- [x] Recheck tool resolution across inherited dev PATH changes, including missing helpers, native compilation, whole builds and test passes.
- [x] Compare live tests under the default observer, compiler-only observation and Cargo with a private multi-process terminal fixture.
- [x] Keep recently installed images eligible for build, compiler and script lookups after older leases are renewed.
- [x] Recover older compiler launches when a partial upgrade has already cached the probes. Exercise an edited dependency and repeated installations.
- [ ] Investigate how to keep the pre-launch freshness checks without observing the program itself. Compare live benchmarks as well as test workloads.
- [ ] Capture a trace of a large package's repeated `jato cargo test --lib` builds. Check why Cargo asks for each compiler again, separately from workspace doctests.
- [ ] Measure the cost of revalidating an existing target when switching Cargo actions.
- [ ] Profile compiler state reuse and split debug files across different target layouts.
- [ ] Compare first builds after a compiler upgrade with clean Cargo builds on a large project.
