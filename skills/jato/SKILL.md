---
name: jato
description: Use Jato to build, check, test, lint and run Cargo projects, check edits on save, share rust-analyzer across Git worktrees, navigate Rust code from a terminal and explain cache decisions.
---

# Use Jato in a Cargo project

Start where the project runs Cargo. Check `jato --version` on first use. Preserve the project's pinned toolchain, working directory, package selection, feature and profile flags, lockfile policy, environment and test arguments. If Jato is unavailable, run the project's original Cargo command.

## Choose the next check

| Need | Command |
| --- | --- |
| Check types in a cold target | `jato check -p PKG` |
| Check an edit in a warm target | `jato diag --no-fallback --errors-only FILE...` |
| Check Clippy lints while editing | `jato diag --clippy --no-deps FILE...` |
| Run one unit test | `jato test -p PKG --lib FILTER` |
| Run an integration test | `jato test -p PKG --test TARGET FILTER -- --nocapture` |
| Run a program | `jato run -p PKG --bin NAME -- PROGRAM_ARGS...` |
| Check the workspace | `jato check --workspace --locked` |
| Run the full requested Clippy check | `jato clippy --all-targets -- -D warnings` |
| Select a toolchain | `jato cargo +stable build --release` |

Use the command the project needs next. A warm-up build, workspace check or `test --no-run` adds work before a single test. A harness that pins the binaries and environment may build once for several shards. Specify `-p` for a focused test. Keep the full scope for required tests, Clippy, examples, benches, doctests, harness registration and migrations.

Keep one target per active checkout, including any project `[build] target-dir` setting. Keep that target across edits. Run one build command at a time per target. Separate worktrees can share the cache. Use an isolated target and `JATO_CACHE_DIR` for a clean comparison or when the project requires isolation. Repeating the same command with the same options gives Jato the best opportunity to reuse the whole result.

When checking a compiler’s `.d` file, compare the names to the left of `: ` with the files in Cargo’s target directory. After a compilation error, rustc can leave a rule for a file it never finished. Report a private mount name in a rule head with the command and target location. A source name or environment value can legitimately contain the same text.

If a target has already served another checkout, leave it intact. Cargo can confirm a build script’s current output once. On an unchanged repeat, `verified previously applied script outputs in place` in the log means Jato kept that result. A switch from check to build can supply the confirmation if Cargo keeps the same script. A newly run script still needs Cargo on the next pass when the files it looked for are now present.

- `jato watch` checks on save. Use `jato watch --help` for file selection and custom checks.
- `jato dev run` and `jato dev test` use a separate `jato-dev` profile with workspace line tables. This changes the profile, so keep the project's required checks in their usual profile.
- For tools that launch Cargo themselves, `RUSTC_WRAPPER="$(command -v jato)" COMMAND` enables compilation reuse. Keep an existing custom wrapper intact. Prefer the top-level Jato command for whole-build reuse.
- You can set `RUST_LOG` after `jato test --no-run`. Runtime logging alone can reuse the build. A compiler or build script that depends on the value still needs a matching environment.
- If prebuild and test flags differ, look for `using verified files from another Cargo command` in `jato why`. The `package_selection` count covers compilations Cargo needs to reconsider because they may depend on which packages you selected. From 0.22.293 `package_selection_kept` counts those Jato left as they were because the earlier command is known to have told them the same. Use the same words for check, Clippy, build and test (`--workspace` on all or on none, no `-p` on one of them) to keep them: the second command of another kind in a target then costs about what Cargo’s own freshness check costs.
- For a procedural macro reading caller environment variables, name them in `JATO_KEY_ENV=NAME,OTHER`. Jato observes files and directories that macros and scripts examine.

## Read a diagnostic result

If a direct Clippy check disagrees with the full run, record whether a local dependency was patched or renamed and whether another package uses the same library name. Keep the selected package names and target flags with the report.

`jato diag` uses recorded compiler commands in an isolated overlay. Without file or package arguments, Jato checks Rust edits from Git. If Git reports a deleted Rust file, rename or changed symlink, Jato checks all targets of the affected packages. Repeat any earlier bare diagnostic you relied on after a deletion, move, symlink edit or change under a source directory named `target`. A directory argument must contain Rust files. For a symlinked module, pass the importing package’s path and recheck earlier results for that path. Pass explicit paths for file coverage. `-p PKG` and `--workspace` select libraries and binaries by default. Use `--all-targets` for tests, examples and benches. Keep workspace scope separate from a file selection.

- For quick feedback use `jato diag --no-fallback --errors-only FILE...`. Exit 2 means the check is incomplete. Follow it once with `jato diag FILE...` or the corresponding Cargo-backed command. A missing CheckPlan means Jato lacks a verified compiler invocation for the requested scope.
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

From 0.22.291 a compiler result made in a checkout or target directory with other group and world permissions answers yours too, so `changed permissions` for a compilation in `jato why` now means the owner’s bits or the file’s owner differ. Build scripts, tests and whole builds still compare every bit. In 0.22.291 a build that took such a result beside one compiled in place was not recorded, with `changed while the build ran (… directory -> directory)` for a directory of the target in `jato why`, and every command asked for every compilation again. 0.22.292 records it. Nothing was built wrongly. From 0.22.302, compilers (`rustc`, `clippy-driver`, C/C++ compilers, and assemblers) also share results across process umasks (`022`, `077`, `002`, `027`, and other masks that keep owner permissions), restoring outputs with the caller’s mask wherever the recorded outputs used standard creation modes (`JATO_SHARE_UMASK=0` disables this). Build scripts, tests, whole builds, and archivers stay separate by mask. Compilers also ignore hard-link count changes on library `.rmeta` files in the target directory while build scripts, tests, and whole builds keep exact link-count checks. From 0.22.303, compilers and native tools drop ephemeral `TMPDIR` scratch directories (and their unlisted, non-symlink ancestors) when `TMPDIR` was used only for temporary files created and removed during the run, so retiring an old session's `TMPDIR` no longer invalidates compiler cache hits. Plain `rustc` compilations with procedural macros also prove and share results across `CARGO_PRIMARY_PACKAGE=1` and unset when deterministic outputs and diagnostics match (`JATO_SHARE_PRIMARY=0` disables this; Clippy, `option_env!("CARGO_PRIMARY_PACKAGE")`, and macros whose code or warnings differ stay separate). From 0.22.304, plain `rustc` dependencies and native tools (`cc`, `c++`, assemblers) omit `RUST_RECURSION_COUNT`, `RUSTUP_TOOLCHAIN_SOURCE`, `CLIPPY_ARGS`, and `CLIPPY_TERMINAL_WIDTH` from canonical unit recipes (with pre-0.22.304 legacy recipe fallback so existing caches stay warm), sharing dependency builds across `check`, `build`, `test`, `clippy`, and different `clippy -- <flags>` runs while keeping `clippy-driver`, `option_env!("CLIPPY_ARGS")`, and `JATO_KEY_ENV=CLIPPY_ARGS` separate. C/C++ compilers (with `-ffile-prefix-map=`) and assemblers (`nasm`/`yasm` without `-g`/`-F`) also run inside the canonical target bind mount (`JATO_MOUNT != 0`), so generated `OUT_DIR` headers and deleted-checkout target directories no longer pin or invalidate cached C/C++/NASM objects across worktrees; escaping `../` includes retry unmounted automatically. From 0.22.305, C/C++ compilers invoked with `-c` and a single explicit `-o <file>` omit that object file from recorded inputs once observation confirms a fresh single-link write (never for archivers, reads, in-place updates, `O_EXCL`, symlinks, or hard links), so populated-target script reruns and first repeats after clean C builds no longer miss on `<obj>.o now exists`; large-cache trims also cap their cushion at 2% / 8 GiB instead of 10%. From 0.22.306, `CheckPlan`, `BuildPlan`, and `DirectTestBinding` writers skip encoding and `check_plans` index writes for 6 hours when an equivalent record is already stored, and sibling worktrees skip rewriting shared repository and artifact rows when a live unpinned sibling plan covers them; `jato diag` and direct tests also decide transitive `!only_local_edges` `compiler_read` fallbacks before compiling waves and keep `.rlib` -> `.rmeta` rewrites direct. From 0.22.307, per-recipe variant limits and lookup candidate caps adapt in `[0.5x, 4x]` around 24 (up to 96 variants and 4% of the cache limit) from learned regrets and reuse, and empty-lookup misses in `jato why` report remembered ghosts directly on the miss line even if the command fails and never stores. Keep existing caches; pre-0.22.307 entries remain directly reusable.

From 0.22.291 the diagnostic and test plans in the index have a share of the cache limit (`Plans` in `jato stats`, `JATO_PLANS_MAX`), and the ones written longest ago are removed. If `jato diag` or a single test goes through Cargo once in a checkout that was idle for days, that is why, and the run writes the plans again. Report it if it happens in a checkout that built within the last day.

If an archiver reads its old file and replaces it in `OUT_DIR`, check `jato why` for the archive path. An unchanged archive can be verified in place. A changed file can require the script to run again. Include the `owner`, `capture` and `proof` fields when reporting a refusal.

From 0.22.290, when a command takes time to return after Cargo finishes, include the `after Cargo` line of `jato why`. Compare `join_recorders_ms`, `flush_plans_ms`, `join_sync_ms` and `publish_build_ms`. The sync wait measures only time left after other work.

If different build scripts change the same Zig cache, first check `jato why` for the path. For a busy multi-worktree project, try distinct `ZIG_GLOBAL_CACHE_DIR` and `ZIG_LOCAL_CACHE_DIR` directories for each worktree, package and Zig target outside both the checkout and Cargo target. Create any shared parent before starting Jato and declare cache-root variables the script reads with `cargo:rerun-if-env-changed`. Check a repeat after editing C in another worktree. A build that embeds local paths still needs its original location.

If `jato why` says a tool such as `zig cc` changed its own index after reading it, let the build finish normally. An unchanged index opened for update can now be verified. Leave the tool’s cache intact. From 0.22.252 a line `a build script runs again wherever a build starts from this one` means the build was stored: one build script changed a file only it had examined, and the next build there runs that script once more before builds are put back whole again. From 0.22.253 a new worktree whose build script starts a Cargo in a directory it makes under `target` starts from a recorded build instead of reporting `nothing to start from: … a restored output would change a script input`. From 0.22.254 `jato test` after a change to something a build script reads says `continuing in-place from recorded build`, also where the script has a Cargo of its own in a directory under `target`. If it still says `nothing to start from` in a built target, send the whole `jato why`. From 0.22.258 an edit to a crate that such a Cargo builds has that Cargo compile the changed crate and what is made from it, and nothing else, where `check`, `build` or `clippy` goes on in the target directory it was made in. If the same edit is much slower with `jato` than with `cargo`, the build script does not name that crate in `cargo:rerun-if-changed`: Cargo alone then leaves what the script builds stale, and Jato runs the script. Add the crate to what the script watches. The first two builds in each built target after the upgrade are slow once.

From 0.22.259 a line `N compilations of another command are no part of this build` means the smaller record leaves them out. From 0.22.275, when a script input changes, Jato can leave their verified files in the existing target for the workspace command. Expect the first run of each whole build to record it again. Keep the cache.

In `jato why`, `unused files already missing count=N` means a package build could leave those files out. They belonged to another command. Run the workspace command when you need them again.

Keep the same target when narrowing a workspace check or build to one package. When Cargo finds it fresh, Jato can leave unrelated compilations out of the package record. From 0.22.264 this also works when Jato can identify each script’s run and verify which directives Cargo used. Expect the first run after this upgrade to learn whole builds again. Keep your cache. If `jato why` says `written by a different build script`, the build relies on a file in another script’s output. Cargo runs again and individual compiler results remain available. To investigate a miss after an edit elsewhere, distinguish a module from a library root that Cargo still checks when discovering packages.

From 0.22.261, keep the target when editing Rust after a build script generated a native library. If `JATO_LOG` shows `Cargo kept the same build script outputs during the edit`, the next identical command can reuse that build. If it still runs Cargo, include `jato why` and the command sequence in your report. There is no need for an extra build before the edit.

From 0.22.260, `rechecking in-place with replaced outputs` in `jato why` means Cargo can rebuild a library another command replaced and the crates that read it. Keep the target. If a small edit after Clippy still recompiles most of the workspace, include the command order, the `compilations left out` line and any `aligned verified dependency times` line in the report.

On 0.22.122, repeat any direct checks and focused tests that passed on an older version after a path dependency changed its library name or removed its library. Include local registry patches and overrides in Cargo configuration. Keep the cache and targets. Cargo may run once to refresh the plans.

When upgrading from 0.22.120 to 0.22.121, keep the cache and targets. The next diagnostic refreshes Cargo’s target list. Later diagnostics verify the same manifests before reusing package declarations. Keep using the original command after a dependency moves.

On 0.22.120 keep existing caches and targets. The first commands can take longer as compiler, test, build-script and whole-build records refresh. Repeat affected verdicts if code inspected hard-link counts. Verify build-time results once in a fresh target if a script distinguished existing files from new ones, deliberately made hard links, or wrote identical files that must change independently.

Repeat direct diagnostics affected by a path dependency or registry patch edited on older versions. Include overrides from Cargo configuration. Repeat focused tests affected by changes to sibling dependencies outside the workspace, even if `JATO_CACHE_TESTS=0` was set. A direct diagnostic can now use the matching rustc record for a dependency Clippy did not lint. If Jato cannot verify a local dependency, let Cargo run.

A program that embeds a real checkout or target path may require rebuilding in another worktree. After an edit or a switch of Cargo selections, Jato may verify and retain only part of a build. Cargo still decides which units to compile. Network activity, incomplete observations or changes to files already read can prevent storage.

| One-command setting | Effect |
| --- | --- |
| `JATO_CACHE_TESTS=0` | Run test binaries live. The build and executable can still be reused. |
| `JATO_DIRECT_TEST=0 JATO_DIRECT_EXEC=0` | Disable direct test compilation and direct executable launches. Whole-build and compiler reuse remain available. |
| `JATO_WHOLE_BUILDS=0` | Disable whole-build reuse for a compiler-level comparison. |
| `JATO_SAME_SELECTION=0` | Have every compiler that saw the package selection told again after another command, and start from the newest build after an edit, as before 0.22.293. |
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

On Linux with glibc 2.35 or newer, verify the matching architecture archive against [release checksums](https://github.com/benmyles/jato/releases/latest). Building from source requires Rust 1.89+ and a C toolchain. Use `just install` or `./scripts/install-bin` in the Jato checkout for a coordinated shared installation. Running Linux builds keep their Jato executable while Cargo publishes the new one. Older commands and commands unable to pin their executable can still delay publication. A multi-command gate requiring a stable Jato version can hold a shared POSIX record lock on `~/.local/state/jato/install.lock` across the commands. Coordinate upgrades with users of the account.

When upgrading from 0.22.141 or earlier, repeat checks that depended on an absolute path into another checkout. Use the default whole-build settings or a fresh target for that repeat. See the [upgrade notes](https://github.com/benmyles/jato/blob/main/docs/upgrading.md).

The [0.22.141 reference](https://github.com/benmyles/jato/blob/v0.22.141/README.md) covers older upgrade notes, cache settings and diagnostic reports for that release.
