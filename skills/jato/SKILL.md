---
name: jato
description: Use jato dev for fast Cargo development in any checkout or Git worktree. Run, check, test, lint, diagnose cache decisions and share rust-analyzer.
---

# Use Jato in a Cargo project

**Agents and builders should use `jato dev` for the edit loop.** It builds
the default members and prioritizes compilation speed over runtime speed.
Reserve `jato build` for an explicit request for the project's usual build.
Use the same commands in the original checkout and every Git worktree.
Do not count worktrees, switch modes, choose a shared target or run a
warm-up build.

Start in the directory where the project runs Cargo. Check `jato dev --help`
on first use. Keep the requested toolchain, package selection, features,
lockfile policy, environment and arguments. Use the original Cargo command
when Jato is unavailable.

## Choose the next command

| Task | Command |
| --- | --- |
| Build while editing | `jato dev` or `jato dev -p PKG` |
| Run a program | `jato dev run -p PKG --bin NAME -- PROGRAM_ARGS...` |
| Check types without linking | `jato dev check -p PKG` |
| Run a unit test | `jato dev test -p PKG --lib FILTER` |
| Run an integration test | `jato dev test -p PKG --test TARGET FILTER -- --nocapture` |
| Lint the code under development | `jato dev clippy -p PKG` |
| Recheck files on save | `jato dev watch` |
| Find the private target | `jato dev path` |
| Use Cargo's default profile for a test | `jato dev --cargo-profile test -p PKG` |
| Build with a named project profile | `jato dev --profile NAME` |
| Make an optimized release build | `jato build --release` |
| Run the project's required validation | Keep its exact flags and profile, e.g. `jato clippy --all-targets -- -D warnings` |

The fast profile requests optimization level 0 for workspace code,
dependencies and build tools, disables link-time optimization and reduces
debug info. Use `--cargo-profile` to keep Cargo's settings for the action,
including the test profile for tests. Keep arguments for a program or
test after `--`. A release or CI check must use the project's requested
profile. On older installations that lack `--cargo-profile`, leave out
`dev` for the project's usual profile.

## Targets and worktrees

When `jato dev --help` lists `path`, Jato manages a private target per
checkout. A repeat can restore an entire build. On an edit Cargo plans
afresh and Jato reuses matching compiler results crate by crate. Run
programs with `jato dev run` and tests with `jato dev test` so they see the
same paths as the build. Both run live. `jato dev path` prints the target
root. The next successful command can replace its contents. Use
`jato dev clean` only to discard that checkout's private outputs.

On older versions, `jato dev` builds into `target/jato-dev`. Keep one
target per checkout. Use an isolated target and `JATO_CACHE_DIR` for
clean comparisons or when the project requires them.

When checking a compiler’s `.d` file, compare the names to the left of `: ` with the files in Cargo’s target directory. After a compilation error, rustc can leave a rule for a file it never finished. Report a private mount name in a rule head with the command and target location. A source name or environment value can legitimately contain the same text.

If a target has already served another checkout, leave it intact. Cargo can confirm a build script’s current output once. On an unchanged repeat, `verified previously applied script outputs in place` in the log means Jato kept that result. A switch from check to build can supply the confirmation if Cargo keeps the same script. A newly run script still needs Cargo on the next pass when the files it looked for are now present.

- For tools that launch Cargo themselves, `RUSTC_WRAPPER="$(command -v jato)" COMMAND` enables compilation reuse. Keep an existing custom wrapper intact. Prefer the top-level Jato command for whole-build reuse.
- You can set `RUST_LOG` after `jato test --no-run`. Runtime logging alone can reuse the build. A compiler or build script that depends on the value still needs a matching environment.
- If prebuild and test flags differ, look for `using verified files from another Cargo command` in `jato why`. The `package_selection` count covers compilations Cargo needs to reconsider because they may depend on which packages you selected. From 0.22.293 `package_selection_kept` counts those Jato left as they were because the earlier command is known to have told them the same. Use the same words for check, Clippy, build and test (`--workspace` on all or on none, no `-p` on one of them) to keep them: the second command of another kind in a target then costs about what Cargo’s own freshness check costs.
- If `.cargo/config.toml` says `rustc-workspace-wrapper = "clippy-driver"`, every build, check and test lints the workspace’s crates, and `jato diag` checks by Clippy (0.22.338). For the verdict of a Clippy run, repeat the build with `CARGO_BUILD_WARNINGS=deny`: it fails on any warning and compiles nothing again. A separate `jato clippy` would compile every crate once more. Release builds and a merge gate’s tests go without the driver: `RUSTC_WORKSPACE_WRAPPER=`.
- For settings that only one checkout has, let `.cargo/config.toml` take in a file that need not be there: `include = [{ path = "lane.toml", optional = true }]`, with `.cargo/lane.toml` kept out of git. Cargo follows it from 1.94 on (an older one fails on this form), and Jato from 0.22.339. An earlier Jato leaves every build with an `include` to Cargo, uncached, so add the line only once 0.22.339 is installed everywhere. Keep such files beside `config.toml`: Jato leaves a build that takes in one from elsewhere to Cargo.
- For a procedural macro reading caller environment variables, name them in `JATO_KEY_ENV=NAME,OTHER`. Jato observes files and directories that macros and scripts examine.

## Read a diagnostic result

If a direct Clippy check disagrees with the full run, record whether a local dependency was patched or renamed and whether another package uses the same library name. Keep the selected package names and target flags with the report.

`jato diag` uses recorded compiler commands in an isolated overlay. Without file or package arguments, Jato checks Rust edits from Git. If Git reports a deleted Rust file, rename or changed symlink, Jato checks all targets of the affected packages. Repeat any earlier bare diagnostic you relied on after a deletion, move, symlink edit or change under a source directory named `target`. A directory argument must contain Rust files. For a symlinked module, pass the importing package’s path and recheck earlier results for that path. Pass explicit paths for file coverage. `-p PKG` and `--workspace` select libraries and binaries by default. Use `--all-targets` for tests, examples and benches. Keep workspace scope separate from a file selection.

- For quick feedback use `jato diag --no-fallback --errors-only FILE...`. Exit 2 means the check is incomplete. Follow it once with `jato diag FILE...` or the corresponding Cargo-backed command. A missing CheckPlan means Jato lacks a verified compiler invocation for the requested scope.
- From 0.22.334, `jato diag FILE...` checks files with the features the last command compiled them with, and `jato diag --clippy FILE...` lints them with the options they were last linted with. `--json` says so (`"features": "recorded"`, `"recorded_lints"`). With `-D warnings` on record a warning fails the check and stops the crates above it, as in the full run. End the command with `--` for Clippy’s own levels, or name others behind it. `-p PKG` checks a package by itself, as Cargo would.
- A direct check needs one earlier build, check, test or Clippy run of the same crates in this target directory. From 0.22.334 it may have been started anywhere: from another shell, by another agent or as a job, as long as its `PATH` found the same programs. If `jato why` still says `Cargo fallback` after such a run, report the whole line. It names the first thing that differed.
- For machine-readable output use `--json`. Check the exit status, `compiler_check`, `source`, `fallback_reason`, `targets_checked`, `targets_unchecked` and `targets_skipped`. A short error list alone cannot establish coverage.
- After changing a local non-member dependency or path override, run the corresponding Cargo-backed check or Clippy command. Use it as the reference if direct diagnostics disagree. For required lint coverage run `jato clippy` with the project's flags.
- Before 0.22.129, a direct Clippy check could use a dependency’s earlier lint settings. If you relied on one after changing `--no-deps`, `-A` or `-D`, repeat it with the intended flags. An earlier `--errors-only` check could also hide a dependency warning on a repeat.
- If `missing upstream workspace CheckPlan` recurs, save `upstream_crate`, `upstream_reason` and `upstream_count` from `diag --json` when present. On 0.22.128 or later one normal fallback can recover several missing library plans.
- Jato can retry a compiler crash with fresh incremental state. Save the toolchain version, command, affected crate, crash report and `direct_compiler_error` if present. Keep the target and cache for diagnosis. From 0.22.292 a compiler that `jato diag` starts itself writes its `rustc-ice-*.txt` to `<cache>/diag/<overlay>/ice/` and not into your checkout, unless you set `RUSTC_ICE`; a compiler Cargo starts still writes it where Cargo runs it.

## Reuse and upgrades

From 0.22.278, whole builds recheck the names that compilers and procedural macros listed in another crate’s output directory or in `OUT_DIR`. If a macro used such a listing and the names changed, repeat any affected earlier command with a fresh target. Keep the Jato cache. Older whole-build records retire automatically.

If a command run before 0.22.272 depended on a changed native archive, generated source, or a directory listing in a library search path, repeat it in a fresh target directory after upgrading. Keep the same Jato cache. With `JATO_WHOLE_BUILDS=0`, Cargo can still consider a stale library in the old target fresh.

With 0.22.128, repeat an earlier diagnostic that passed with `JATO_WHOLE_BUILDS=0` if a dependency had changed while retaining an old timestamp. Cargo could have reused an old artifact.

If a build script checks whether its own generated header or another output already exists, repeat checks that depended on that answer on 0.22.123 or earlier. Jato could remove the file before the script inspected it.

For a second Cargo pass after a message about a missing `.rcgu.dwo`, keep the first compiler storage refusal with the reason for the retry. Starting in 0.22.125 Jato verifies replacement split debug files even when a successful compiler changed an input. That build remains ineligible for storage. A retry can repeat compiler side effects.

On 0.22.124, repeat any direct diagnostics or focused tests that passed on an earlier version after an edit redirected a procedural macro to a new file and that file changed. Disabling test replay alone did not protect against an outdated executable. Also repeat affected checks after a symlink or directory permission change observed by a macro, script or test. For an independent comparison, use plain Cargo with a fresh target directory.

If you restored or copied compiled outputs between builds, repeat earlier direct diagnostics that loaded a local procedural macro. Jato now verifies the macro library against the compiler’s recorded output. Keep existing targets and caches when upgrading. Compiler, build-script, whole-build and test records refresh on first use. Measure that first run separately from later edits.

On 0.22.123, repeat any direct diagnostic or focused test that passed on an older version after a file included by absolute path outside the checkout changed. Include files used by dependencies and paths from `env!`. Disabling test result caching alone did not prevent reuse of an older executable.

Also repeat a diagnostic that reported `no recorded CheckPlan` on an older version after dependency sources were restored with older file times. When learning a plan in an existing target, Jato now rechecks the selected packages and any unverified dependencies.

From 0.22.290 a compiler can list a directory under `OUT_DIR` that one script just filled with regular files. A restore distinguishes an empty directory the script found from one it had to create. If `jato why` still says `a compiler listed` for that directory, include whether it existed before the command and which tools wrote there.

From 0.22.291 a build is stored where rustc lists a build script’s whole `OUT_DIR`: with a directory in it such as `include`, with the `cc` crate’s `flag_check` object, and with a `flag_check.c` left by an earlier run. In a target that was built before, the first command stores the build and the next one or two are put back in place; an empty target or a new worktree gets a build that is put back whole. If `jato why` still says `a compiler listed … without a single prior writer for <entry>: <reason>` or `listed other entries in …: <name> is there, and the build neither wrote it nor examined it as a file`, report the entry, the reason and which build script owns the directory. A name two build scripts write, an empty directory and a link are expected to keep a build from being stored.

From 0.22.291 a compiler result made in a checkout or target directory with other group and world permissions answers yours too, so `changed permissions` for a compilation in `jato why` now means the owner’s bits or the file’s owner differ. Build scripts, tests and whole builds still compare every bit. In 0.22.291 a build that took such a result beside one compiled in place was not recorded, with `changed while the build ran (… directory -> directory)` for a directory of the target in `jato why`, and every command asked for every compilation again. 0.22.292 records it. Nothing was built wrongly. From 0.22.302, compilers (`rustc`, `clippy-driver`, C/C++ compilers, and assemblers) also share results across process umasks (`022`, `077`, `002`, `027`, and other masks that keep owner permissions), restoring outputs with the caller’s mask wherever the recorded outputs used standard creation modes (`JATO_SHARE_UMASK=0` disables this). Build scripts, tests, whole builds, and archivers stay separate by mask. Compilers also ignore hard-link count changes on library `.rmeta` files in the target directory while build scripts, tests, and whole builds keep exact link-count checks. From 0.22.303, compilers and native tools drop ephemeral `TMPDIR` scratch directories (and their unlisted, non-symlink ancestors) when `TMPDIR` was used only for temporary files created and removed during the run, so retiring an old session's `TMPDIR` no longer invalidates compiler cache hits. Plain `rustc` compilations with procedural macros also prove and share results across `CARGO_PRIMARY_PACKAGE=1` and unset when deterministic outputs and diagnostics match (`JATO_SHARE_PRIMARY=0` disables this; Clippy, `option_env!("CARGO_PRIMARY_PACKAGE")`, and macros whose code or warnings differ stay separate). From 0.22.304, plain `rustc` dependencies and native tools (`cc`, `c++`, assemblers) omit `RUST_RECURSION_COUNT`, `RUSTUP_TOOLCHAIN_SOURCE`, `CLIPPY_ARGS`, and `CLIPPY_TERMINAL_WIDTH` from canonical unit recipes (with pre-0.22.304 legacy recipe fallback so existing caches stay warm), sharing dependency builds across `check`, `build`, `test`, `clippy`, and different `clippy -- <flags>` runs while keeping `clippy-driver`, `option_env!("CLIPPY_ARGS")`, and `JATO_KEY_ENV=CLIPPY_ARGS` separate. C/C++ compilers (with `-ffile-prefix-map=`) and assemblers (`nasm`/`yasm` without `-g`/`-F`) also run inside the canonical target bind mount (`JATO_MOUNT != 0`), so generated `OUT_DIR` headers and deleted-checkout target directories no longer pin or invalidate cached C/C++/NASM objects across worktrees; escaping `../` includes retry unmounted automatically. From 0.22.305, C/C++ compilers invoked with `-c` and a single explicit `-o <file>` omit that object file from recorded inputs once observation confirms a fresh single-link write (never for archivers, reads, in-place updates, `O_EXCL`, symlinks, or hard links), so populated-target script reruns and first repeats after clean C builds no longer miss on `<obj>.o now exists`; large-cache trims also cap their cushion at 2% / 8 GiB instead of 10%. From 0.22.306, `CheckPlan`, `BuildPlan`, and `DirectTestBinding` writers skip encoding and `check_plans` index writes for 6 hours when an equivalent record is already stored, and sibling worktrees skip rewriting shared repository and artifact rows when a live unpinned sibling plan covers them; `jato diag` and direct tests also decide transitive `!only_local_edges` `compiler_read` fallbacks before compiling waves and keep `.rlib` -> `.rmeta` rewrites direct. From 0.22.307, per-recipe variant limits and lookup candidate caps adapt in `[0.5x, 4x]` around 24 (up to 96 variants and 4% of the cache limit) from learned regrets and reuse, and empty-lookup misses in `jato why` report remembered ghosts directly on the miss line even if the command fails and never stores. From 0.22.308, changing how `CARGO_TARGET_DIR` is named in the same checkout (unset, relative, or full path) measures against the earlier told compilation and promotes portable results across all three spellings, proof lookups prefer candidates with matching `CARGO_TARGET_DIR` presence, and whole builds whose place-carrying compilations proved `JATO_WORK_AT` restore whole in other checkouts without starting Cargo (while keeping independent `JATO_WORK_AT` crates intact when a build script reruns). Keep existing caches; pre-0.22.308 entries remain directly reusable.

From 0.22.291 the diagnostic and test plans in the index have a share of the cache limit (`Plans` in `jato stats`, `JATO_PLANS_MAX`), and the ones written longest ago are removed. If `jato diag` or a single test goes through Cargo once in a checkout that was idle for days, that is why, and the run writes the plans again. Report it if it happens in a checkout that built within the last day.

If an archiver reads its old file and replaces it in `OUT_DIR`, check `jato why` for the archive path. An unchanged archive can be verified in place. A changed file can require the script to run again. Include the `owner`, `capture` and `proof` fields when reporting a refusal.

From 0.22.290, when a command takes time to return after Cargo finishes, include the `after Cargo` line of `jato why`. Compare `join_recorders_ms`, `flush_plans_ms`, `join_sync_ms` and `publish_build_ms`. The sync wait measures only time left after other work.

If different build scripts change the same Zig cache, first check `jato why` for the path. For a busy multi-worktree project, try distinct `ZIG_GLOBAL_CACHE_DIR` and `ZIG_LOCAL_CACHE_DIR` directories for each worktree, package and Zig target outside both the checkout and Cargo target. Create any shared parent before starting Jato and declare cache-root variables the script reads with `cargo:rerun-if-env-changed`. Check a repeat after editing C in another worktree. A build that embeds local paths still needs its original location.

If `jato why` says a tool such as `zig cc` changed its own index after reading it, let the build finish normally. An unchanged index opened for update can now be verified. Leave the tool’s cache intact. From 0.22.252 a line `a build script runs again wherever a build starts from this one` means the build was stored: one build script changed a file only it had examined, and the next build there runs that script once more before builds are put back whole again. From 0.22.253 a new worktree whose build script starts a Cargo in a directory it makes under `target` starts from a recorded build instead of reporting `nothing to start from: … a restored output would change a script input`. From 0.22.254 `jato test` after a change to something a build script reads says `continuing in-place from recorded build`, also where the script has a Cargo of its own in a directory under `target`. If it still says `nothing to start from` in a built target, send the whole `jato why`. From 0.22.258 an edit to a crate that such a Cargo builds has that Cargo compile the changed crate and what is made from it, and nothing else, where `check`, `build` or `clippy` goes on in the target directory it was made in. If the same edit is much slower with `jato` than with `cargo`, the build script does not name that crate in `cargo:rerun-if-changed`: Cargo alone then leaves what the script builds stale, and Jato runs the script. Add the crate to what the script watches. The first two builds in each built target after the upgrade are slow once.

From 0.22.259 a line `N compilations of another command are no part of this build` means the smaller record leaves them out. From 0.22.275, when a script input changes, Jato can leave their verified files in the existing target for the workspace command. Expect the first run of each whole build to record it again. Keep the cache.

In `jato why`, `unused files already missing count=N` means a package build could leave those files out. They belonged to another command. Run the workspace command when you need them again.

Keep the same target when narrowing a workspace check or build to one package. When Cargo finds it fresh, Jato can leave unrelated compilations out of the package record. From 0.22.264 this also works when Jato can identify each script’s run and verify which directives Cargo used. Expect the first run after this upgrade to learn whole builds again. Keep your cache. If `jato why` says `written by a different build script`, the build relies on a file in another script’s output. Cargo runs again and individual compiler results remain available. To investigate a miss after an edit elsewhere, distinguish a module from a library root that Cargo still checks when discovering packages.

From 0.22.261, keep the target when editing Rust after a build script generated a native library. If `JATO_LOG` shows `Cargo kept the same build script outputs during the edit`, the next identical command can reuse that build. If it still runs Cargo, include `jato why` and the command sequence in your report. There is no need for an extra build before the edit. To test a watched file, change its contents because `touch` alone can leave a Jato hit intact even when Cargo would rerun the script.

From 0.22.260, `rechecking in-place with replaced outputs` in `jato why` means Cargo can rebuild a library another command replaced and the crates that read it. Keep the target. If a small edit after Clippy still recompiles most of the workspace, include the command order, the `compilations left out` line and any `aligned verified dependency times` line in the report.

On 0.22.122, repeat any direct checks and focused tests that passed on an older version after a path dependency changed its library name or removed its library. Include local registry patches and overrides in Cargo configuration. Keep the cache and targets. Cargo may run once to refresh the plans.

When upgrading from 0.22.120 to 0.22.121, keep the cache and targets. The next diagnostic refreshes Cargo’s target list. Later diagnostics verify the same manifests before reusing package declarations. Keep using the original command after a dependency moves.

On 0.22.120 keep existing caches and targets. The first commands can take longer as compiler, test, build-script and whole-build records refresh. Repeat affected verdicts if code inspected hard-link counts. Verify build-time results once in a fresh target if a script distinguished existing files from new ones, deliberately made hard links, or wrote identical files that must change independently.

Repeat direct diagnostics affected by a path dependency or registry patch edited on older versions. Include overrides from Cargo configuration. Repeat focused tests affected by changes to sibling dependencies outside the workspace, even if `JATO_CACHE_TESTS=0` was set. A direct diagnostic can now use the matching rustc record for a dependency Clippy did not lint. If Jato cannot verify a local dependency, let Cargo run.

A program that embeds a real checkout or target path may require rebuilding in another worktree. After an edit or a switch of Cargo selections, Jato may verify and retain only part of a build. Cargo still decides which units to compile. Network activity, incomplete observations or changes to files already read can prevent storage.

| One-command setting | Effect |
| --- | --- |
| `JATO_CACHE_TESTS=0` | Require live test execution. This is the default with managed-capable versions. Use `1` only for explicitly deterministic ordinary tests. |
| `JATO_DIRECT_TEST=0 JATO_DIRECT_EXEC=0` | Disable direct test compilation and direct executable launches. Whole-build and compiler reuse remain available. |
| `JATO_WHOLE_BUILDS=0` | Disable whole-build reuse for a compiler-level comparison. |
| `JATO_SAME_SELECTION=0` | Have every compiler that saw the package selection told again after another command, and start from the newest build after an edit, as before 0.22.293. |
| `JATO_SHARE_PRIMARY=0` | Keep what a compiler made for a package the command names apart from what it made for a dependency. Try it if a crate’s generated code seems to be another selection’s. If that helps, a macro asks for `CARGO_PRIMARY_PACKAGE` in a way Jato can’t see: set `JATO_KEY_ENV=CARGO_PRIMARY_PACKAGE` for good, which does the same (0.22.339). |
| `JATO_CACHE_SCRIPTS=0` | Disable individual build-script result caching. |
| `JATO_ACCELERATE=1` | Opt into additional incremental variants, seed selection and native tools. Use consistently across the edits being compared. |

Keep default settings for ordinary development. For a correctness comparison, run plain Cargo in a fresh separate target. Avoid switching between wrappers in a target used for timings. Keep tests that depend on live services or other external effects live.

## Explain a slow or surprising result

Right after the command finishes, in the same checkout with the same cache, save both reports before another command replaces them. If commands overlap in a checkout, the workspace report belongs to the last command started. Use the target report to identify the build in each directory.

```sh
jato why --target-dir DIR
jato why
jato stats --json
```

Use the actual Cargo target in place of DIR. The first report includes quiet builds and target-specific phases. The second includes compiler, script, diagnostic and test decisions. If necessary, set `JATO_LOG` to a private file for the next normal invocation. Logs can include private paths or arguments. Share only relevant, redacted lines.

1. Separate external queue time, `target_lock_ms`, lookup, restore, Cargo and `post_cargo_ms`. A complete restore can write zero files. Compare `inputs_ms` with `prepare_ms`, `write_ms` and `publish_ms` on the `whole restore` line. Even a hit with no writes checks recorded inputs. When `jato why` reports that a build with script outputs was verified in one pass, `inputs_ms` includes the input checks under Cargo’s profile locks. From 0.22.266 this check can run in parallel from 512 inputs. From 0.22.269 a Linux Btrfs target also avoids a temporary file to sample the restore time. If an edit appears to be missed, keep the order of the restore and the edit, the target filesystem type and the next freshness decision. Replayed Cargo progress text alone does not establish that compilers ran.
2. Count `Cargo ran cargo_ms=` lines. Save the exact freshness reason and preceding selection lines for a second pass. A first mismatch describes one candidate. Read the later decision to see what Jato actually did.
3. For a slow return keep the `after Cargo` and `index leases=` lines. `index_plan_joined` counts restored units whose diagnostic plans fit in a result publication, including part of a full queue from 0.22.281. Compare `join_recorders_ms`, `verify_ms`, `flush_stores_ms`, `publish_build_ms`, `sweep_ms` and `settle_ms`. Workers overlap. The longest wait and longest hold may be different transactions. `retire_slot_wait_us` is the part of `retire_wait_us` spent waiting for a cleanup slot. File removal after releasing the writer appears in `deferred_unlink_us`. On Linux since 0.22.274, a reserved batch of at least 128 files can use up to four workers in one slot. Include `close_us` when comparing cleanup times.
4. Compare snapshots of `jato stats --json` before and after a workload. On 0.22.120, `index_writers` groups cumulative microseconds by operation and `tool_declined_*` counts reasons native commands could not be stored. `churn` separates publications, evictions and republications within one hour by kind. Shared counters include other builds.
5. Since 0.22.126 several publications can share a commit. Count additional publications with `index_publish_joined` and separate retries with `index_publish_retry`. A `null` permit count means that the queue could not be sampled. Check again before inferring that a queue is empty.
6. For concurrent builds, compare `coalesce_waits` and `coalesce_wait_ms` with `coalesced` in the counters. From 0.22.268, several Linux builds waiting for a compilation can check the result together. Their waits overlap. A build can also reuse a result published during its first lookup without waiting. From 0.22.281, native tools can run separately when lookup found different contents for a workspace input such as a C header.

Look for `metadata captured before index publication` on check or Clippy and `linked outputs captured before index publication` on small linked compilations. Up to 16 of these results per build can wait for the writer without occupying hashing workers. On a worktree restore, look for `refreshed hit plans`. Compare elapsed time and `join_recorders_ms` with the combined `publish` and `check_plans` waits. Those waits can overlap other compilations. You can run `jato diag` as soon as the command returns.

When investigating a long index sync, compare `index_worker_syncs` with `index_syncs` in the counters. From 0.22.276 a worker can finish a scheduled sync for a build script or saved state. From 0.22.277 this includes small cache trims. The transaction has committed. Other writers still wait for the sync, and the build waits for the worker before exiting. Check the waits on later publications as well as the time Cargo saved.

## Navigate without starting a build by hand

Use `jato def FILE:LINE:COL` (optionally `--type` or `--impl`), `jato refs FILE:LINE:COL`, `jato hover FILE:LINE:COL`, `jato symbols FILE` or `jato symbols --query NAME`. These share rust-analyzer. The first query can load the workspace. Unsaved editor buffers take precedence over disk, and affected JSON results name them in `editor_buffers`.

Inspect `jato rust-analyzer status --json` for the backend, sharing and memory. For an editor, configure `jato rust-analyzer` directly. Install its PATH shim only if requested. A shared daemon can serve other clients. Coordinate before stopping it.

## Cache and installation

When results you expected are missing after eviction, `jato stats --retention` shows what the cache learned to keep and which commands were evicted and made again, `jato stats --victims` shows what would be evicted next, and `jato stats --holdings` shows what holds the stored bytes. All three are read-only. Use `jato stats --target-dir DIR --json` for one target and `jato limit` to read the cache budget. Do not clear caches, change shared settings or delete incremental or split-debug files as a routine response to misses. For requested targeted cleanup, preview `jato sweep --only-target DIR --dry-run --json` and inspect the scope. Repeat `--only-target` for additional targets. Applying the same command without `--dry-run` rechecks locks and eligibility. Other targets and registered scratch caches stay outside this scope.

From 0.22.290 a second worktree or target directory takes dependency crates from the cache even when they use a procedural macro or include a file their build script generated. From 0.22.291 your own crates that use a macro are shared too, from the third worktree on: the first compiles as before, the second is compiled with its workspace shown at a fixed place and compared with the first, and if both made the same every later worktree takes the crate from the cache. A crate that keeps `env!("CARGO_MANIFEST_DIR")`, includes a file from above the workspace or whose macro makes anything of where it is, is still compiled once per checkout: `jato why` says `it is tied to … which is not where this build is`. From 0.22.299 a crate that the second worktree had to compile twice because its metadata differed from the first worktree’s is shared from the next worktree on when its own two runs agreed: `jato why` says `what it made there is every checkout’s`, and `jato stats` counts `place_proved_here`. That is the usual case for a crate that logs with `tracing` on Rust 1.100 or later. With `JATO_LOG=debug` a compilation says `its compiler is shown its workspace elsewhere: …` or `its compiler is told where its workspace is: …` with the reason. `JATO_HIDE_LIBRARIES=0` leaves libraries with code out, and `JATO_HIDE=target` restores 0.22.290’s behaviour for the workspace. If the line names a target directory for a downloaded crate more than once in the same checkout, send it with the crate name. `JATO_HIDE=0` restores the earlier behaviour for one command.

From 0.22.329 a target directory that Jato has to make on Btrfs is a subvolume, so builds stop waiting for each other’s files. `rm -r` and `cargo clean` remove it as before. A hard link or a rename between the workspace and the target directory fails with “Invalid cross-device link”, so copy instead of `cp -al`, and `du -x` and `find -xdev` pass over it. An existing target directory stays as it is: remove it once to get this. `JATO_SUBVOLUME=0` turns it off.

From 0.22.330 a target directory keeps the record of its newest build of each command (`.jato-kept-…`), so a worktree goes on from its own files after the cache has given the record up. `jato why` then says that the cache has no record of the last build here and that this target directory kept one. It also says why a command did not start from another command’s build in the same target directory. A build tied to its checkout is given to the cache about once an hour. `JATO_PUBLISH_EDITS=0` gives it every one. A process with another umask is another command to Jato: run the parts of one workflow under the same umask.

From 0.22.331 the cache stores files of 4 MB and more compressed if they shrink to half, so the same limit (`jato limit`) holds about three times as many debug builds. A large file that is put back takes room of its own on the disk instead of sharing it with the cache. On Btrfs, archives and programs of 64 MB and more in a target directory are written uncompressed while a fifth of the filesystem is free. `JATO_PACK_LARGE=0` and `JATO_FEW_PIECES=0` turn these off.

From 0.22.332 a cache can have an attic, a second directory that keeps results the cache has given up (`jato attic` shows it, `jato attic DIR SIZE` sets one). `jato why` says `took back what took … ms to make` when a command was answered from it. Setting or clearing it is a shared setting: ask the owner of the host. A compiler without incremental state of its own now starts from another checkout’s target directory, which `jato why` calls `its compiler starts from what one of … saved`. `JATO_STATE_FROM_CHECKOUTS=0` turns that off for one command. If a build fails or its output looks wrong and only that variable changes it, report it with the crate name.

From 0.22.333 a build removes debug files (`.dwo`, from `split-debuginfo = "unpacked"`) that no library, program or saved state in its target directory names once they are two hours old, and on a Btrfs filesystem that compresses and is more than two thirds full it compresses large programs in their place. `jato stats` counts both. Don’t remove `.dwo` files by hand while a build runs: a compiler takes over old ones and fails when they go. `JATO_DEBUG_LEFTOVERS=0` and `JATO_PACK_PROGRAMS=0` turn these off.

On Linux with glibc 2.35 or newer, verify the matching architecture archive against [release checksums](https://github.com/benmyles/jato/releases/latest). Building from source requires Rust 1.89+ and a C toolchain. Use `just install` or `./scripts/install-bin` in the Jato checkout for a coordinated shared installation. Running Linux builds keep their Jato executable while Cargo publishes the new one. Older commands and commands unable to pin their executable can still delay publication. A multi-command gate requiring a stable Jato version can hold a shared POSIX record lock on `~/.local/state/jato/install.lock` across the commands. Coordinate upgrades with users of the account.

When upgrading from 0.22.141 or earlier, repeat checks that depended on an absolute path into another checkout. Use the default whole-build settings or a fresh target for that repeat. See the [upgrade notes](https://github.com/benmyles/jato/blob/main/docs/upgrading.md).

The [0.22.141 reference](https://github.com/benmyles/jato/blob/v0.22.141/README.md) covers older upgrade notes, cache settings and diagnostic reports for that release.
