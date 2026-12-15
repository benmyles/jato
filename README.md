# Jato

**A maintenance-free whole-build cache, parallel test runner, and shared `rust-analyzer` daemon for Rust on Linux.**

Replace `cargo` with `jato` (`jato check`, `jato build`, `jato clippy`, `jato test`, `jato run`) to restore complete Cargo builds in milliseconds across git worktrees, branches, clean targets, and parallel agents — with zero configuration and zero manual cache maintenance.

---

## Publishing while old files are removed in 0.22.141

On Linux, a large group of files to delete can hold up unrelated compilers. After the index commit and any required sync, Jato can let the next writer in while the original process finishes deleting files. It reserves the object names first. A compiler publishing any of those names waits for the deletion to finish and checks its staged files again.

At most two batches of 8 to 8,192 names can run this way. Eight fixed lock files spread the reservations across inodes. A larger batch, a pool with more than 2,048 reservations in one batch, limited descriptors, a failed reservation or an explicit collection keeps the writer through the deletions. Older Jato writers still wait for all the names. There is no background process.

Containers sharing the same cache can open it even when Jato runs as process 1 in both. The kernel assigns exclusive use of each client’s lock byte. A replacement client can reuse an abandoned byte and retire its old snapshots without affecting live readers.

## Generated files and shared libraries in 0.22.140

Jato checks each embedded observer library against its bytes in the executable before use. Concurrent processes sharing a cache stage their copies independently, including processes with the same process ID in separate containers. Jato replaces a damaged copy automatically.

When a script and the enclosing build use the same roots, Jato can reuse file contents the script has already published. The build still checks what each command examined and which outputs survived. In the whole-build recording line, `script_objects` counts outputs matched to those stored bytes. With `JATO_LOG`, look for `script recording` to see how long a script took to record its inputs, stage files, prepare the entry and publish it.

## Cache writes and rebuild explanations in 0.22.139

Queued compiler results can share an index commit even when they replace a few older variants. If one result needs an object another is retiring, Jato retries it separately.

When a warm target fails validation, `jato why` reports the first mismatched output found by a worker. The fields `output_root`, `output_kind`, `output_producer` and `output_change` describe the output without adding its filename. For example, `output_kind=rlib output_change=missing output_producer=compiler` means a compiled library is gone.

For a partial build, the `compilations left out` line groups omissions by the first cause Jato found. These can include direct input changes, build script programs, location changes, borrowed outputs and dependent compilations. The script count is separate. `widest_readers` counts the recorded parts that examined the most widely read changed input. Cargo decides how many compilations actually run.

## File diagnostics and repeated focused tests in 0.22.138

If a passing file diagnostic was your only check of a source shared between targets, repeat it. Older versions could miss an error in another target. For an ordinary file Jato now checks the package's library and binaries as Cargo would. It still limits a request for a specific integration test, example or bench to that target where Cargo allows it. Use `--all-targets` for the full package.

Jato matches a target through a symlink or a custom path in `Cargo.toml`. When a request mixes a named test, example or bench with an ordinary file or package, Jato includes the development targets. If several targets share one source as their root, Jato checks them all.

If a successful check misses a requested file, Jato tries the other targets. This can happen when a parent module loads the file only for tests. A warm check can make this second attempt directly, even with `--no-fallback`.

When a focused test asks for the same compiled program again, Jato can reuse the copy left in its private test directory. It checks the inputs, the cached files and the existing copy before reusing it. Changes, extra files or a busy directory still take the ordinary restore or compilation path. This saves a file copy even with `JATO_CACHE_TESTS=0`, which runs the test every time.

## Package selection for diagnostics in 0.22.137

If you relied on a direct `jato diag` after switching between workspace and package checks, enabling development dependencies, or compiling a test harness alone, repeat the check. A sibling package could have enabled extra features, and a test build could have disabled code or assertions that ordinary builds check.

Jato now verifies Cargo’s package selection before using a compiler plan. If it cannot verify the same feature requests, it asks Cargo to check the requested packages. A changed selection can show `Cargo feature selection changed` in `jato why` and `jato diag --json`. Old diagnostic plans will be learned again. Normal compiler results and build targets stay in place.

An inline test condition can include comments, spaces or nested predicates. File checks now recognize more of these forms. Use `jato diag --all-targets` for explicit coverage of tests, examples and benches. If you used file checks alone for these conditions, repeat them.



## Eviction and compiler misses in 0.22.136

After a burst of small entries, Jato can look beyond the oldest 2,048 results for entries that free more space at lower rebuild cost. It scores at most 8,192 per batch. `jato stats` shows how many extra candidates it examined and how many it removed. In the `counters` object of `jato stats --json`, compare `index_evict_rows`, `index_evict_extra_rows`, `index_evict_extended` and `index_evict_extra_entries` over the same interval. The `[index-trim]` trace also reports the largest number of files scheduled for removal by one retired entry as `max_entry_unlinks`.

If every compiler candidate misses and the first failure is an input, `JATO_LOG` includes a separate line such as `[app] input mismatch root=target kind=rmeta change=contents`. It means a recorded metadata file changed. The three fields use a fixed vocabulary. Other log lines can still contain paths and values.



## Compiler environment changes in 0.22.135

List variables a procedural macro reads outside Cargo’s tracking in `JATO_KEY_ENV`, separated by commas. Jato now compares their exact values, including paths. A changed setting triggers a freshness check even when the source and target directory stay the same. This also applies with `JATO_WHOLE_BUILDS=0`.

Cargo can supply a declared variable through configuration even when it is absent from your shell. Commands with `JATO_KEY_ENV` recheck populated targets on a miss and skip seeds from different commands.

If you relied on a plain `jato diag` after a command with feature switches, a release or custom profile, a different compilation target or temporary `--config` settings, repeat the diagnostic. It could silently use those settings. Jato now learns plans for plain diagnostics only from supervised commands with compatible options. Those other builds keep their regular compiler caching.

Jato checks compiler environment dependencies even after a large list of included files. It recognizes escaped names and declines to cache a compilation if it cannot check the complete dependency list.

A variable declared through `cargo:rerun-if-env-changed` can change when its path moves with the target or workspace. Jato now checks that location even when the build script only used the length of the path. Compiler and script results can still share different library search lists when only the loader used them and it would find the same libraries. Explicit reads of `LD_LIBRARY_PATH` require the same value. The first direct diagnostic or focused test after upgrading or changing `PATH`, `LD_LIBRARY_PATH` or `HOME` can need Cargo to learn a fresh plan.

The first command after upgrading can return to Cargo. This version retires earlier whole builds, including seeds from other selections, because some contain a result from an earlier search path. It keeps target directories and ordinary compiler entries.

A crate using `env!("PATH")` now gets a fresh build if the search string changes, even when it selects the same tools. With whole builds disabled, Cargo can still consider a populated target fresh after only `LD_LIBRARY_PATH` changes. If your sources consume that string, list it in `JATO_KEY_ENV` to request a recheck. A build script overriding a variable for one package no longer hides a change to the caller’s value in another package.

## Edited tests and compiler warnings in 0.22.134

A focused test can now reuse an edited compilation from another worktree when its inputs, artifacts and diagnostics permit it. If the compiler plan requires a library and its metadata, Jato verifies both files before making either available. An edit that adds a location-dependent input or warning keeps the result at the original location.

Direct tests and diagnostics store compiler messages as bytes so a long warning stream costs less to replay. Older direct results are learned again on demand. Cargo’s build cache and your target directories stay in place.

## Recovering a missing dependency plan in 0.22.133

When a local library and its build script both lose their diagnostic records, the next `jato diag` can learn both in one Cargo pass. This covers excluded path patches and libraries with a different name from the package. `--no-fallback` still reports incomplete coverage until an ordinary check supplies the missing observations. Leave build-script caching enabled for Jato to learn these inputs.

For fresh files Jato now checks both the kernel and filesystem. It uses [multigrain timestamps](https://docs.kernel.org/filesystems/multigrain-ts.html) on the identified Btrfs or XFS cache device with Linux 6.13 or later. On other devices it waits until the stamp is at least 50 ms old before caching a file digest. Older versions’ file digests on these devices are learned again on first use.

## Shared index writes in 0.22.132

When Cargo restores several compilers in a new worktree, Jato now groups their diagnostic plans into one index write for up to 16 units and 1 MiB. It inspects each compiler’s files before replying and finishes the writes even if a later compilation fails. Set `JATO_ASYNC_RECORD=0` to publish each refresh before returning to Cargo.

Test programs finishing together can share a cache writer. Each still has its own result and input checks. On Linux before 6.13, workers also skip caching fresh digests for 50 ms to guard against two edits in one clock tick.

## Re-exported libraries and repeated diagnostics in 0.22.131

After you edit a local library that a registry dependency re-exports, direct diagnostics and focused tests can encounter the previous library in Cargo’s target directory. Jato now checks the files the compiler actually opened, including a dependency a new line of code uses for the first time. If Jato cannot verify that library, Cargo rechecks it before reporting a result. With `jato diag --no-fallback`, exit 2 means the check is incomplete. Repeat any earlier direct verdict that depended on this kind of edit.

During a single diagnostic request, plans for different crates can share a source check when the file and the way it was accessed match. In-memory edits are checked separately.

## Compilers waiting for cache space in 0.22.130

When several compilers in one build are waiting to store results, they can now share a commit even while Jato is making room for future builds. Jato still stops adding results when the cache goes over budget or a file is due for removal. A worker whose group could not commit can use its own files to try again.

[Compare edit loops](bench/README.md#rust-and-go-edit-loops) with `bench/loop.py`. It runs paired Rust and Go projects, checks their output and reports separate timings for unchanged commands, edits and diagnostic errors.

## Clippy settings and repeat warnings in 0.22.129

If you relied on a direct Clippy check after changing `--no-deps`, `-A` or `-D`, repeat it with your intended flags. A dependency could keep the earlier setting. Exporting `CARGO_PRIMARY_PACKAGE` between two `--no-deps` checks could also change which crates Clippy lints. This could hide a denied lint or report an error for a lint you had allowed. A full `jato clippy` check with the required flags remains valid.

Direct diagnostics now apply the current lint settings throughout the selected dependency graph. Jato retains the Clippy plan for a package you select even after checking it as a dependency. When an edited dependency produces warnings, a repeat check can show those warnings again, including after an earlier `--errors-only` check.

## Missing library plans and native builds in 0.22.128

If an earlier `jato diag` passed after you restored dependency sources with older timestamps and used `JATO_WHOLE_BUILDS=0`, repeat that check. Cargo could keep an old dependency when Jato lacked its compiler record. Jato now verifies Cargo’s freshness decisions on diagnostic fallbacks and `diag --check`, including in compiler-only mode.

A warm target can have all the outputs it needs but lack a diagnostic plan for a library. On the next fallback Jato asks Cargo to revisit the affected libraries, including excluded path overrides. This also works for a renamed crate. Other verified dependencies can stay fresh. The normal package and feature selection still belongs to Cargo.

Tools such as Zig can open hundreds of small index files for update without changing their contents. Jato can verify more of those files within the same 4 MiB read budget. For a nested Cargo build, a generated header that was missing during the first script probe can stay in place on a repeat of the same command. Jato checks the previous run and the retained files while holding the relevant Cargo profile locks. A changed index or a busy target still prevents that reuse.

## Faster dependency checks in 0.22.127

When Clippy uses a local dependency compiled by rustc, `jato diag --clippy --no-deps` checks the ordinary compiler records for the exact artifacts it needs. It still checks the dependencies of those artifacts and keeps the requested packages under Clippy. An inconsistent artifact name disqualifies a record.

When checking source files on disk, Jato can use the file stamp from its permission check to look up the content digest. Unsaved editor buffers still take precedence. Existing cache entries and target directories can stay in place.

## Sharing the cache writer in 0.22.126

When several compilers in one build are ready to publish, they can share a cache index commit. The first publisher proceeds immediately. Other workers can join only while it waits for the writer, up to 16 publications and 1 MiB of encoded metadata in total. Whole builds and saved incremental sessions still publish individually.

Each worker keeps its own temporary files until the transaction commits. A failed group can retry individually. If a publication retires an object, Jato finishes that transaction before another publication can reuse the name.

`jato stats` now skips a busy compiler or linker queue. A missing sample appears as `null` in JSON. The other queue can still report its counts. A compiler waiting for a slot also avoids reopening every waiting ticket when it cannot take a slot.

## Split debug files in 0.22.125

An edited Rust unit can produce new split debug files even when its compiler result cannot be cached. Jato now checks that the same successful compilation replaced the expected files before accepting the new debug group. This avoids a second Cargo pass that could run a procedural macro twice. The compiler's side effects still prevent caching.

## Procedural macro inputs in 0.22.124

If an edit made a procedural macro read a new file and you later changed that file, repeat any affected direct diagnostics and focused tests from earlier versions. Jato could reuse the first edit’s result even with `JATO_CACHE_TESTS=0`. Also repeat affected builds and tests if a macro, build script or test relies on the destination of a symlink or a directory’s permissions.

If a target was restored or copied between builds, repeat any earlier direct diagnostic that loaded a local procedural macro. Jato now verifies the compiled macro library by digest. A library from another revision could previously pass the check based on when the plans were captured.

Repeat affected checks if a build script uses the presence of a previously generated file to decide its result. Earlier versions could rerun the script on a Rust-only test edit, or remove the file just before the script checked it. Jato now matches the exact run marker Cargo wrote for a custom script, verifies the generated files on a live test edit and preserves the script’s own inputs on a rerun.

Direct compilers now record the files and directories they examine after an edit. Jato checks those observations before reusing diagnostics, dependency metadata or an executable. A compiler that writes outside its outputs, uses the network or cannot be fully observed runs again. Builds and tests also check symbolic links encountered during path resolution and the permissions of observed directories.

Keep the cache and existing targets. The first commands after upgrading refresh compiler, build-script, whole-build and test records. For an independent check of a previous result, run the same Cargo command with a fresh target directory.

## External inputs and build scripts in 0.22.123

If a direct diagnostic or focused test passed after you changed a file included by absolute path outside the checkout, repeat it after upgrading. Earlier versions could reuse a dependency or executable from before that edit, even with test result caching disabled. This includes paths supplied by `include!(env!("TEMPLATE"))`.

Jato now checks the external inputs observed during compilation before using a direct plan. When they change, Cargo takes over. With `jato diag --no-fallback`, exit 2 means the check needs Cargo.

If you restored dependency sources with old timestamps into a checkout with a populated target, repeat any earlier diagnostic that learned a missing plan there. Jato now asks Cargo to recheck dependencies it cannot verify, even when their sources look older than the compiled files.

Tools such as `zig cc` can open a cache index for reading and writing, then leave it untouched. Jato can now save that build when it verifies the same small file before and after the tool runs. It checks the file’s contents, mode, link count and read and write access again before reuse. A tool that changes an index it read still prevents the build from being saved.

Keep the existing target directories and cache. Jato refreshes direct plans, whole builds and build scripts as you use them. Existing compiler results remain available.

One case still needs a fresh Cargo target on this version. If a procedural macro starts reading a new file during a direct check or test, then only that file changes, the direct result can be stale. This can also happen when a macro inspects a path that became a symlink. Use a fresh target for a Cargo check or test before relying on either result.

## Local dependencies in 0.22.122

If you renamed or removed a local dependency’s library target, repeat any direct diagnostics or focused tests you relied on before upgrading. For example, a dependency can keep its package name while changing `[lib].name`. Earlier versions could still accept a caller that used the old library name, even after Cargo rejected it.

Jato now checks the manifest at the declared path, including overrides in Cargo configuration. A focused test can also reuse an unchanged library outside the workspace when the recorded compilation, sources and current files in the original target agree. Jato asks Cargo to handle ambiguous matches and missing files. Keep your existing cache and targets.

## Workspace checks in 0.22.121

The first `jato diag` refreshes Cargo’s list of workspace targets. Later checks can reuse package names and path declarations from manifests whose contents still match that list. Jato resolves their paths again on every check, including links and dependencies outside the checkout. A changed manifest sends the query back to Cargo for a fresh list.

Concurrent compilers now share the result of the first target mount check in each process for that cache. Keep existing targets and caches when upgrading from 0.22.120.

## Repeated builds in 0.22.120

Keep existing targets and the cache. The first invocation of each command may take longer as Jato records compiler, build script, test and whole-build inputs with hard-link counts. If a previous verdict depended on a fixture gaining or losing another name, repeat the check. Use a fresh target when the affected code runs at build time.

If you edited a path dependency or a registry patch, repeat any earlier direct check that could have used its old metadata. This includes overrides in the workspace’s Cargo configuration, a parent directory or Cargo home. Repeat focused tests that relied on an edited sibling dependency outside the workspace. Disabling test result caching alone still allowed an earlier executable to run.

Direct Clippy now checks the compiler record for an upstream dependency that Cargo gave to ordinary rustc. Only Clippy can satisfy the requested lint check. For dependencies outside the workspace, Jato verifies the metadata against the dependency’s own recorded sources or asks Cargo to check again. A focused test goes back to Cargo when it cannot verify an upstream build.

When rustc links a metadata file into its private state, a restore can keep the same link count under `incremental/.jato.metadata`. Jato keeps one name per output independently of rustc’s incremental sessions. A later compiler run can release that name after replacing the metadata.

A build script may ask whether it created a file or directory. A warm test now lets Cargo keep the previous script run when the script markers, recorded inputs, outputs and removals still match. A later `jato run` can start that verified program directly. If the script runs again, it can see its own earlier probes. A fresh target still has to satisfy the original conditions.

Earlier versions could change the result when a script inspected an existing file in `OUT_DIR`, removed and recreated it, or branched on whether it had created a directory. Switching Cargo selections or alternating between copies of Jato could expose the problem. Verify affected output once in a fresh target. Jato checks the original bytes, permissions and link count of small headers and object files probed before replacement.

A restore keeps independent files separate, even if a script wrote the same bytes to both. If the script deliberately created hard links, Cargo can run it again in a fresh target. Check programs that rely on either behavior once in a fresh target.

Cargo can update `.rustc_info.json` when the path to its wrapper changes. If recorded inputs still match, Jato now replaces files and diagnostics together while preserving objects other records need. Workers group optional cache history updates for up to 32 uncacheable commands per transaction. The build log retains the explanation for each command.

### Measuring cache contention

Save `jato why --target-dir DIR` right after the command. The `index leases` line reports summed waiting and holding time in microseconds. Overlapping workers contribute separately. The longest wait and longest hold can describe different operations and neither identifies another process.

Compare two `jato stats --json` snapshots. Subtract each operation's `index_writers` counters to see writes, contended acquisitions, total waiting and holding time, commit time, sync count and duration, and unlink time. These counters start at zero on upgrade. The `tool_declined_*` counters classify native commands that ran successfully but could not be stored. No paths or arguments are collected in these counters. `index_reason_batched` counts explanations grouped by workers, and `index_reason_busy` counts skipped updates.

## Generated runtime data in 0.22.119

A program can read files produced by a build script even when its compiler never opened them. Earlier versions could launch a verified binary while a generated file was missing or contained different data. If you relied on `jato run` after changing or deleting generated files, rerun that command. Jato now verifies the recorded outputs before a live launch. It takes the normal target lock for a restore or a build if verification fails. An intact program can still start during an unrelated build.

## Existing Cargo targets in 0.22.118

After plain Cargo built a target or a checkout switched caches, a source edit with an older timestamp could leave a stale binary or hide a compiler error. Earlier releases could save that result and replay it. If this happened in a check you relied on, repeat it with the new version and default settings.

Jato now checks Cargo’s unverified freshness records while Cargo selects units for a whole build. The first build in a populated target can request more compilers. Later builds can reuse verified outputs. Keep your cache and target. Normal whole builds warm once after this update. If you opt into native edits with `JATO_EDIT_WINDOW` or turn off recording, use a fresh target to check backdated edits that Cargo might miss.

## Concurrent builds in 0.22.117

Compiler and build script workers in one invocation share the cache directory handles and the lock that protects a private cache from retirement. Each worker still records its own pending changes. This leaves more file descriptors available for parallel builds, especially under a low open-file limit.

## Builds inside build scripts in 0.22.116

A build script can use Cargo to build a second program and embed it in the first. When that Cargo runs inside the observed target tree, Jato asks it to revisit existing unit fingerprints. This covers a source restored with a timestamp older than the embedded program. The trace reports `rechecking nested Cargo fingerprints during selection`. Only the Cargo process sees a missing marker during its check. The file stays available to other readers. Text configuration files in that directory keep their ordinary meaning.

An edit to the outer crate need not restart that nested build just because Cargo checked that the outer source file existed. A script that reads the file or examines its size still depends on it. Previously verified whole builds can skip the nested command entirely. The first build after upgrading may need to refresh the records for these decisions.

## Missing diagnostic plans in 0.22.115

A target that passed `cargo check` may still lack the compiler invocation that `jato diag` needs. Cargo can report the package as fresh without starting a compiler. On a normal fallback Jato now asks Cargo to revisit the missing packages during selection, so the next edit can use direct diagnostics. The target report records how many packages Jato requested.

`--no-fallback` still returns 2 when it lacks a plan. Run the same diagnostic once without that option. `JATO_EARLY_RECHECK=0` disables this request. If a source macro reads a changed environment variable or a recorded dependency no longer matches, Jato still needs Cargo.

## Low file limits in 0.22.114

A process with a soft limit of 128 open files used to lose build observation. With a target outside the workspace a compiler could also fail to start. Jato now passes the observation socket on an available descriptor and uses the ordinary target path when its preferred directory descriptor is out of range. You can keep your shell limits.

## Cache object repair in 0.22.113

A cache can hold raw and compressed copies of one file after an interrupted publication. Restores, saved compiler state and remote uploads now follow the format committed in the index. If a file disappears, is truncated or fails verification, a later compilation or verified download can repair the shared copy for all its users. You can keep your cache.

If an earlier Jato restored unexpected bytes from a cache that contained both copies, rerun the affected check with a fresh target and a private cache. A checksum on each file cannot identify which copy the writer committed.

## Target coverage in 0.22.112

Repeat any direct diagnostic you relied on for a tested example, a benchmark, or a target with a custom path or `harness = false`. A warm check could miss a test-only error or use the test version of a binary for an ordinary check. Jato now matches each compiler invocation to Cargo’s target list and accounts for both the test and benchmark switches. It preserves Cargo’s unused-dependency reporting mode without hiding warnings in your code.

A sweep preview now releases its profile and session locks explicitly, including when another thread has just started a child process. Live builds retain their own locks.

## Integration test diagnostics in 0.22.111

Repeat any integration test diagnostic that depended on `CARGO_BIN_EXE_*`, including `option_env!`. Earlier direct checks could report a missing variable or accept code Cargo rejected. A check can receive a placeholder where a test build receives the executable’s path. Jato now keeps Cargo’s actual check value for both rustc and Clippy. After a test build or an upgrade, allow Cargo to run once if the check needs a new plan. Keep the target and cache.

## Faster diagnostic plan recovery in 0.22.110

Keep your existing cache and targets. When Jato restores a compiler result, it can recover the dependency list for `jato diag` from a previous compilation of the same artifact. It now reads each candidate once, skips unrelated metadata early and checks groups of up to 256 dependency records at a time. File checks run outside those index reads.

An edit still needs a compatible compiler plan. If `jato diag --no-fallback` exits 2, run the usual check for that change. See `plan_lookup` in `jato diag --json` or the diagnostic in `jato why` to distinguish an absent plan from one Jato could not verify.

## Build script probes and targeted cleanup in 0.22.109

**Repeat any check that depended on the initial contents of a file replaced or removed by a build script or its compiler.** Earlier versions could miss the input and return a stale answer. For example, a C compiler can test whether a header exists before the script generates that header. Use a fresh, separate target for the affected check so Cargo runs the script. Keep the shared cache. Jato now separates those script and whole-build records while retaining reusable compiler results.

A script can create a private directory, compile a test file there and remove the directory. Jato now recognizes a completed compiler probe in a directory the script created. It can replay the build when the same inputs hold. A script that first checked a file may have to run once more when the file appears, even if the bytes match its previous output.

To inspect idle incremental directories in **one tracked target**, run `jato sweep --only-target ./target --dry-run --json`. Review the target paths, skipped entries and byte estimates. To apply the same scope, omit `--dry-run`. Each invocation checks the live locks and candidates again. Repeat `--only-target DIR` to include more targets. Jato resolves aliases and rejects untracked or missing directories and combinations with `--exclude-target`.

This mode skips unrelated targets, scratch cache expiry, analyzer target retirement and time probe cleanup. Keep other projects and data outside Cargo’s `incremental` directories. Earlier versions could mistake a nested target with a name like `example-12345678` for an idle crate. Both automatic and explicit cleanup now check the contents before removal.

## Target paths and cache history in 0.22.108

**If you repointed a symlink to a target directory, repeat checks that could have depended on its old destination.** Earlier versions could restore a program that still used the previous physical path. Use a fresh target for affected checks. Keep ordinary targets and the cache. The first selection may take longer while Jato records new build and compiler plans.

Repeat path-sensitive direct tests and diagnostics that depended on `OUT_DIR` if the target was linked, set through `CARGO_BUILD_TARGET_DIR` alone or chosen by Cargo configuration. A direct compiler could have seen the physical or default path, even when the link never moved. This could hide an error or report one incorrectly. Jato now preserves the path Cargo gave the compiler alongside the one a build script may have resolved. A moved link can require another Cargo check.

A configured target directory may be a symbolic link, including when its name contains spaces. Jato checks Cargo’s path while holding the lock for the physical target. If the link changes during a lock wait, run the command again. Keep the profile and fingerprint directories below that root as ordinary directories. Jato refuses to invalidate a freshness record through a link inside the target.

With `JATO_WHOLE_BUILDS=0`, a verification retry now completes and reports the final Cargo status and JSON. If you used that setting in a target with `.jato-builds-v18` or `.jato-builds-v18-arm64`, repeat any check that could have used an older executable after a backdated edit. Keep existing targets and caches.

Jato skips updating the cache-wide miss history when the index writer is busy. The current build report still has the reason. Use `jato why --target-dir DIR` immediately after the command. The `index_reason_busy` counter in `jato stats` counts skipped history writes, including test backoff hints. A later command may see an older cache-wide reason or run a test again.

A file diagnostic now shows errors from a macro invoked in the selected file, even when rustc points into the macro definition. For example, a failing constant assertion shows the call in your source with rustc’s message instead of just reporting a failure in another file.

## Analyzer cleanup in 0.22.107

Jato expires only targets with names the analyzer generates in its own directory. Before removing one it checks Cargo’s build locks, including profiles without incremental output and cross builds. A held compiler lock or a recent working session also keeps the target. A busy target can be checked again on a later sweep.

The editor and its separate check command each get their own age and origin checks. A missing checkout permits early removal after an hour. A linked directory or an unreadable origin marker cannot establish that a checkout is gone. Jato checks the files under each profile while counting its bytes, so updating a file in place keeps the target alive. Existing caches and targets need no conversion.

Analyzer state and generated targets must be real directories. The backend skips a linked log. Capability probes use private temporary directories and give a replacement executable a new cache key, even when the size and modification time match. Each shim installation keeps the previous link for its own destination. You can uninstall an individual shim with `jato rust-analyzer shim uninstall --dir DIR`.

## Cache directories in 0.22.106

The configured cache path can still be a symbolic link. Keep `objects`, `locks` and the directories under `objects` as real directories. Jato refuses to open a cache with a link in place of either top-level directory. A link in place of a stored file cannot satisfy a restore. If a shard has become a link, leave its destination intact and point `JATO_CACHE_DIR` at a healthy cache.

Jato keeps staging directories open while it needs the temporary files. A rename during staging can no longer redirect their cleanup. Capacity eviction opens one directory at a time for each group of files in a batch. Restoring a single file with matching bytes also checks its permissions.

## Large restores in 0.22.105

Jato looks up each distinct object once when restoring a large build. It now allocates less memory for the paths and reuses the lookup slot for each copy of a file. Every destination keeps its own path and permissions. The existing cache format and verification settings carry over.

## Temporary files and socket availability in 0.22.104

When a test, compiler or build script checks a missing file and then creates and removes it, that first lookup still matters. Jato checks the name again before reuse. It also distinguishes an exclusive create from a write that can replace an existing file. A file with identical contents can still change the result of an exclusive create.

The same applies to directories. A build script can take a different branch when a directory under `OUT_DIR` already exists. Writing a file inside that directory preserves the condition. Cargo can keep an earlier script run in the same target when its run record and outputs still match. A fresh target needs the original directory condition.

Jato now checks the availability of filesystem and Linux abstract socket names before reusing a passing test. A test that opens an Internet listener or a datagram socket runs live. A service with a name starting with `jato-` receives messages on every run. A test that uses its own temporary Unix stream socket can still replay after cleanup.

Keep existing targets and caches. Expect initial misses as Jato records the additional inputs. Repeat affected tests if an earlier verdict depended on a free name, a failed open or delivery to another process. Use `JATO_CACHE_TESTS=0` whenever the test itself must run.

## Launching the right environment in 0.22.103

Two builds can produce identical programs and still need different values at run time. For example, a program that reads `CARGO_PKG_DESCRIPTION` when it starts sees a metadata edit without a change to its binary. Earlier versions could reuse another build's values. Jato now saves the launch environment with the verified build that supplied it and discards the two together. If Cargo replans the build or reruns a script, Jato needs fresh evidence before launching the executable directly.

For native libraries, Jato checks the paths the build scripts supplied, keeps Cargo's ordering and preserves duplicate and empty entries in the caller's `LD_LIBRARY_PATH`. Ambiguous launches go through Cargo. A compiler search flag alone does not add a runtime directory.

Keep the cache and a dedicated target per checkout. Recheck any run or test whose result depended on package metadata, Cargo environment defaults, script exports or dynamic library search paths that differed between builds. Whole builds and direct launches refresh on first use.

Do not move, retire or replace a target during use. If a target appeared while Jato was staging a restore, a directory link in the new tree could redirect writes outside it. Jato now locks and checks that tree before it publishes files. If this happened on an earlier release, compare the affected external files with a known good copy.

## Existing target files in 0.22.102

A build script can read an existing file under `target` and then replace it, update it in place or append to it. Earlier versions could replay the old program and the old file even after the starting contents changed. Jato now declines to store that result. A script that creates a fresh file and then reads it can still be cached.

Cargo 1.89 can also replace the build script executable just before launching it. A build stays eligible when Cargo alone examined the old executable and the script saw only the new one.

Jato also checks when a test or build tool tried to remove a missing file. That result can change if the file appears, even if the program later writes and removes a temporary file at the same name. An earlier deletion no longer authorizes replay to remove a new file. During retry cleanup Jato opens directories from the target down and skips paths through a parent component or a child directory symlink. The configured target can itself be a symlink.

An unchanged build could also replay a file through a directory that had become a symlink since it was recorded. Jato checks the directories below the target when recording and restoring files. It leaves a changed directory link or a replacement file link to Cargo. A parent component in a target output also prevents reuse.

Keep targets and caches. This update changes which build, compiler, script and test records are eligible. Expect misses the first time. Repeat any check that depended on the prior contents of a rewritten file or the result of removing a file. Use an independent target with the intended starting files. If a script wrote through a parent path or a directory symlink during a retry, or a restore ran after an output directory became a symlink, check the affected external files against a known good copy. Updating Jato cannot recover missing files.

## Understanding a second Cargo pass in 0.22.102

If Cargo leaves out a file that it had to remake or a script that it had to run, Jato prints the name before discarding the starting build. Both `jato why` and `jato why --target-dir DIR` keep that explanation. In the first pass, `verify_ms` covers the checks, `undo_ms` covers cleanup, `undo_files` counts files removed and `undo_workers` includes the caller. Jato still asks Cargo to rebuild when verification fails.

## Warm launches and test passes in 0.22.101

A warm focused test or program can skip asking Cargo for its host when there is no runner to select. Only launches that need Cargo’s binary paths query its version. Configured runners still go through Cargo.

Tests see the caller’s compiler wrapper setting and the full suffix of its library search path, including empty and repeated entries. A changed shell variable such as `PWD` or a different jobserver setting can affect the test without a file access. Jato now checks those values before replaying a pass. Keep the target and cache. Existing test passes run once again. Repeat a previous verdict if it relied on one of these settings.

## Caller settings in 0.22.100

An edit can introduce a new `env!` or `option_env!` read. Direct checks and focused tests now pass the caller’s current variables even when their names resemble tool settings, such as `DEP_CASE` or `RUST_LOG`. Programs and tests receive the workspace’s configured defaults, forced values and build script exports. Cargo resolves settings from a parent directory or Cargo home and overrides of compiler controls. In those cases `jato diag --no-fallback` can exit 2.

Keep existing targets and caches. The first direct check or focused test may need Cargo to refresh its plan. Repeat an earlier check if it depended on an environment value Jato could have missed.

## Publishing large builds in 0.22.99

Jato groups object lookups before taking the shared index writer. If eviction removes many objects while a build finishes, Jato scans the output and staging lists once each to find the missing files. A retry still requires the recorded digest and encoding of every recovered output. Keep existing caches and targets.

## Live test runs in 0.22.98

Use `JATO_CACHE_TESTS=0 jato test` to run every selected test binary live. Jato can still reuse a build and run test binaries in parallel. It skips test observation and leaves no test result to replay. Cargo's `[env]` settings still reach the test program, even when they give it a different value for this switch.

Earlier versions could replay a pass after a change to a `JATO_` setting that a test or helper reads at runtime. Repeat any affected tests. Keep your target and cache. This upgrade retires old test passes while retaining builds.

## Shared checkouts in 0.22.97

When a whole build misses, Jato still reports the first mismatch. During exact lookup, it now skips later records known to require a different checkout or target. A partial restore still considers those builds and checks the records it uses.

In `jato why`, `candidates_checked` counts the records examined during exact lookup. When a location hint rules out other records, `skipped_pinned` gives their count.

## Repeated diagnostics in 0.22.96

**Repeat a direct diagnostic if you relied on it after changing a newly included file inside a Git or target directory.** Through 0.22.95, an edit could introduce an include in a directory named `target`, a directory with `CACHEDIR.TAG`, or `.git`. A subsequent change to just that file could go unnoticed in the selected crate or one of its dependencies. The same applied to external target directories.

Jato now verifies these workspace files and declines to cache results with external inputs outside the verified plan. Existing compiler plans and whole builds stay valid. Diagnostic results and upstream metadata warm up again.

When `jato diag` reuses upstream metadata it now refreshes the small record beside the file. On Btrfs this lets another check reuse the verified digest without reading the entire file again. On other filesystems and with `JATO_VERIFY=1`, Jato checks the bytes of the staged copy before using it.

A fresh compiler result also replaces damaged shared metadata and diagnostic results. Other worktrees can use the repair without clearing their caches.

## Cache eviction in 0.22.95

When the cache fills, Jato considers up to 2,048 older entries and picks up to 64 at a time. The index writer now stops scanning as soon as it can prove that later entries cannot change the selection. The space budget, eviction order and protection for recent entries stay the same.

## Code navigation in 0.22.94

`jato refs`, `def`, `hover` and workspace symbol searches wait for rust-analyzer to finish loading the workspace. If loading fails, Jato shows the error. It retries when a reload invalidates a reply. The first workspace can be ready immediately, even if rust-analyzer sends no preceding busy notification.

The timeout includes startup and workspace analysis. A queued request reports the last stage it reached if it times out. `jato rust-analyzer status --json` shows the number of navigation requests waiting for analysis in `waiting_navigation`. The daemon picks up these changes on its next start.

## Diagnostic plan lookup in 0.22.93

`jato diag` now releases competing compiler plans as soon as it can rank them. When a checkout has a lock file, Jato skips copying the same plan a second time from the repository index. A checkout missing an ignored `Cargo.lock` still checks plans from other worktrees.

## Targets with spaces in 0.22.92

Earlier versions could run an old program or accept a stale build when a target path needed escaping and an edit kept an old file time. This includes a change to a helper’s execute permission. Repeat affected checks after upgrading. The default target inside a checkout with spaces is affected too.

Jato now checks Cargo’s existing freshness records under the target lock, including with `JATO_WHOLE_BUILDS=0`. It can still reuse individual compilations. It skips whole-build lookup and recording when the target path cannot be relocated. Use a simple target path for faster repeats.

## Cache lookups in 0.22.91

When comparing builds from different checkouts, Jato can hold several candidate records at once. It now reserves space for the size of each record within the existing limit. The same change applies to compiler plans, focused tests and saved commands. No cache conversion is needed.

## Cache storage in 0.22.90

When a build script writes both literal bytes and text containing checkout paths, the two files may share one compressed cache object. Jato now decompresses and verifies that object before it restores each file with its own path rules. Existing caches work without a conversion.

Jato also limits reads when a file grows during recording, stops unpacking damaged objects at the expected size and avoids staging duplicate compiler binaries already in memory. It keeps filesystem clones for new objects where available.

## Focused tests in 0.22.89

When selecting a focused test, Jato keeps compact summaries for unrelated compiler plans. It reads the selected plans again by key and checks the full checksum. A change between selection and use sends the request back to Cargo. Existing plans still work.

## Upgrading to 0.22.88

**Repeat any check that relied on a directory entry changing type under the same name.** Through 0.22.87, replacing a file such as `src/bin/tool` with a directory containing `main.rs` could hide a new target in a warm build or diagnostic. A build script or test that uses `DirEntry::file_type` could also reuse the old result. Jato now verifies the types of listed entries. The first whole build after upgrading needs a new record.

A Cargo fallback for a file can now supply the verified target list for the next diagnostic. Jato also reuses that list to identify the owners of files passed to `diag --check`. The requested Cargo check still runs. Jato rechecks the discovery inputs before each use and asks Cargo directly for an explicit `--manifest-path`. Keep the existing cache.

## Upgrading to 0.22.87

**Repeat checks that relied on `jato diag --workspace FILE` or `--all FILE` through 0.22.86.** Those combinations could skip a failing sibling package. A file filter now keeps the requested workspace or package scope. File-specific checks with `-p` or `--check` could also return success for a file outside the selected targets. Repeat them if you relied on file coverage.

When Cargo succeeds but leaves a requested file unchecked, Jato exits 2 and reports `"compiler_check": "incomplete"`. Earlier JSON could say `passed` on exit 2. The `files_checked` count now excludes `unverified_files`. If Cargo metadata fails during selection, `--json` includes an `error` and any fallback reason alongside the incomplete result. A command error still exits 1.

## Upgrading to 0.22.86

**Repeat a file-only diagnostic if you relied on it after changing workspace membership, a sibling manifest or a package’s only target.** A warm `jato diag FILE` through 0.22.85 could report success in a workspace that Cargo would reject.

File checks now verify the selected package and target against Cargo’s workspace even when the compiler result is cached. File and package checks can reuse a target list after checking the inputs Cargo examined during discovery. If Jato cannot confirm the selection, it asks Cargo again. With `--no-fallback`, Jato can query Cargo metadata but skips the build and exits 2 when it cannot complete a direct check. Keep the existing cache and targets.

## Upgrading to 0.22.85

**Repeat a focused test if a workspace member was added, removed or broken since the last Cargo selection.** Through 0.22.84, a direct test could pass while Cargo would reject the workspace. This includes packages added through a wildcard in `workspace.members` and packages that lost their only target.

Jato now observes Cargo’s workspace discovery when it records a focused test. Other selections in that checkout can share the observation after Jato verifies the Cargo command, environment, manifests, file probes and directory listings. Existing test selections need one refresh. Keep the build cache and targets. Direct compilation failures now return Cargo’s exit code 101.

## Upgrading to 0.22.84

**Repeat any check that depended on a custom compiler wrapper configured through Cargo.** Through 0.22.83, Jato could replace `build.rustc-wrapper` and report success even when the driver would have rejected the build. Earlier versions through 0.22.81 also did this with `RUSTC_WRAPPER` and `CARGO_BUILD_RUSTC_WRAPPER`.

Jato leaves custom compiler drivers to Cargo. This includes wrappers configured in a parent directory, Cargo home or a command-line override. Cargo also handles external `--config` files and directory changes. An explicit empty wrapper setting can still disable an inherited wrapper. Jato recognizes its own executable by file identity and can still step around known cache launchers.

## Focused tests in 0.22.83

Jato now reads a small summary of each saved compiler plan when selecting a test. It unpacks the full plans for the requested test, possible companion programs and the libraries they can reach. It still verifies the selected plans and checks their inputs. Older plans remain usable and get summaries as Cargo replaces them. Keep the existing cache.

## Upgrading to 0.22.82

**Rerun focused tests if you added or removed targets without changing the manifest.** Earlier versions could run an old integration test after Cargo would have rejected a newly added library or binary. Jato now checks the package layout before direct test execution. It captures that layout before starting the test, even when the test itself writes files.

**Repeat direct checks or tests if you changed a parent Cargo configuration or the one in Cargo home.** Jato now verifies inherited settings before reusing a plan. Older diagnostic plans need refreshing. If `jato diag --no-fallback` reports an incomplete check, run the affected check through Cargo with Jato. A fresh compilation may be needed. When the caller explicitly sets `RUSTC_WRAPPER` or `CARGO_BUILD_RUSTC_WRAPPER` to a custom driver, Jato leaves the build and execution to Cargo. Recognized cache launchers and Jato itself retain the usual behavior.

If a local dependency raised its Rust version and you used `--ignore-rust-version`, repeat the ordinary focused test without that flag. In 0.22.81 the original selection could still accept a refreshed dependency under the same filename. Direct tests now check the workspace dependency manifests against the selection Cargo verified. The first focused run after upgrading can go through Cargo. Keep your cache.

A focused test skips unrelated harnesses when choosing a plan. Jato checks live sources and artifacts to break ties between candidates, then verifies the selected test and its dependency graph before using them.

## Upgrading to 0.22.81

**Repeat tests that selected multiple default workspace members by a single target name without naming their packages.** If one member used a custom harness, Jato could run only the other member’s test and report success. Disabling pass replay alone did not prevent it. Cargo now handles test dispatch from virtual workspaces and workspaces with explicit default members when the command omits the package. For a single package, use `jato test -p PKG --test NAME`.

**Repeat focused tests that may have reused a different feature set or target.** Even with `-p` and pass replay disabled, running the default test after a build with `--features` could run the feature-enabled executable. A misspelling such as `dry_run` for `dry-run` could also return success. On older versions use plain Cargo or set both `JATO_DIRECT_TEST=0` and `JATO_DIRECT_EXEC=0` for these checks.

Also repeat any test that switched between `--profile dev` and the test profile, dropped `--ignore-rust-version`, or selected multiple targets by a pattern such as `--test 'spec*'`. Cargo now dispatches patterns itself. If the first harness failed, its run alone could previously stand in for the full set on the next edit.

Direct tests now require a matching selection recorded by Cargo, including the original build options and matching manifests, lockfile, Cargo settings and toolchain files. Expect a first visit to Cargo for each selection after upgrading. Changing only the test filter or the arguments after `--` can reuse that selection. A build with `--no-run` alone does not establish which test to execute.

Large compiler results and build-script outputs now compete for cache space at their recorded sizes. An estimate intended for old whole-build records could make them look as small as their metadata. No cache cleanup is needed.

When the shell overrides an unforced default in the workspace's Cargo configuration, `jato diag` can now record a plan. This matters when a job runner sets `TMPDIR` for each build. The plan remembers which overrides it needs. A later edit that starts reading a variable sees the current caller's value. Inputs already read by the compiler or a build script retain their checks. If an override disappears, Jato can ask Cargo to resolve the default. With `--no-fallback`, an incomplete check exits 2.

The first check may still need Cargo to record a plan. Direct test and run plans also require the caller to supply masked settings. A program gets the value from the invocation that launches it. Older Jato versions skip plans that require caller overrides. No cache cleanup is needed.

## Upgrading to 0.22.77

Jato now leaves an in-progress file digest alone even if the writer is invisible from this process. A killed writer can leave one of eight slots in its bucket unavailable. When all are occupied Jato computes the digest directly. The upgrade keeps the entry index and counters. Jato reads file contents again once to populate fresh digest slots.

## Upgrading to 0.22.70

Older versions could replay a passing test after a helper lost execute permission or a regular file’s permission bits changed. Repeat any affected tests. For a build script that depended on a permission-only change, use a fresh target directory. Cargo can otherwise consider the script fresh because changing permission leaves the modification time alone. Keep other targets and the shared cache. New records for builds, compilations, scripts, passes and direct plans can make the first run slower.

Jato checks the permission bits of observed regular files. It checks the exact bytes of observed programs and whether the current account can execute them. This includes helpers inside the target directory. A generated text file can be relocated when read as data. Running the same file may depend on its exact spelling, so Jato checks its original bytes before reusing the result.

### Changes in 0.22.69

Keep your cache and ordinary per-checkout targets. Jato starts new records for builds, compilations, scripts, test passes and direct plans. The first run can take longer. A direct check with `--no-fallback` may need a normal check to record plans first. Existing objects can still save storage.

Older versions could reuse a stale binary when a project read generated text under its target tree that a different project had recorded with other paths. If your targets overlap this way, repeat the affected checks in fresh separate target directories. A binary file containing the literal Jato path markers could also match a text input. Jato now keeps the digest of the bytes on disk separate from the digest used to compare paths between builds.

A change to the link count no longer excuses a change to a file’s status timestamp. Jato verifies the bytes before it adopts a hardlinked output. If another program rewrote a linked artifact while preserving its size and modification time, rebuild the affected target from scratch.

### Changes in 0.22.68

Keep existing caches and dedicated targets. On a warm package or workspace diagnostic, Jato asks Cargo which targets exist while checking the recorded plans. It reads only the package and target fields needed for diagnostics. File-only direct checks still skip that query.

### Changes in 0.22.67

If you previously used `jato diag -p PKG` or `jato diag --workspace` as your only check after a partial build, repeat it. A library plan alone could make Jato report success while missing a binary or another member. Package and workspace checks now ask `cargo metadata --no-deps` for the target list before running direct diagnostics. This includes `--all-targets`. If Jato cannot verify coverage it falls back to Cargo, or exits 2 with `--no-fallback`. Explicit file checks still take the shorter path.

Keep existing caches and dedicated targets. If `jato diag --no-fallback` reports no recorded CheckPlan, a normal `jato diag` can now recover one even when Cargo finds the crate fresh after a lockfile change in another worktree. Jato checks the exact package, compiler, sources, configuration and metadata against an observed plan from the same repository. Without a verified match, a compilation is still needed. Binary and test targets that emit empty metadata now have separate index entries. Whole restores also share checks of common inputs across plans in that restore.

### Changes in 0.22.66

Keep existing caches and dedicated targets. When publishing many outputs, Jato writes each new object's first reference immediately and updates the cache totals once per entry. Only files the manifest references can enter the cache. This applies to local builds and verified remote downloads.

### Changes in 0.22.65

Keep existing caches and dedicated targets. Direct tests now check common build-script inputs once per invocation when several crates recorded the same files or directories. A later invocation checks them again. Diagnostics and direct tests also reject plans filed under a different target or repository variant. Cargo can supply a replacement.

### Changes in 0.22.64

Keep existing caches and dedicated targets. If the index writer is busy after an automatic incremental sweep, Jato can report usage on a later build without scanning the same target again. The original sweep time still determines the next scan. Set `JATO_SWEEP_INTERVAL=0` to check every time.

After recording a build, Jato now releases its own Cargo profile locks before the sweep checks for idle directories. The sweep still skips active profiles and compiler sessions.

### Changes in 0.22.63

**If you used one Cargo target directory for different checkouts, give each checkout a fresh target and repeat affected checks.** A build could silently use the other checkout's library when the returning checkout's sources were older than the library. Keep the shared Jato cache. Worktrees with dedicated targets can keep those targets.

Jato now remembers when a second workspace uses a target, even if that build fails or selects only a few packages. In a shared target Jato asks Cargo to recheck selected units unless a verified build supplies them. An existing external target with no recorded owner gets the same checks. A local target from before the upgrade is assumed to belong to its checkout. Plain Cargo does not update Jato's workspace markers.

### Changes in 0.22.62

Keep existing targets and caches. A successful build script and its diagnostic lookup now share one cache write. When scripts are restored together, Jato can also group their lookup updates while waiting for the index writer. Cargo gets each result after its update finishes.

### Changes in 0.22.61

**Repeat any direct test or diagnostic that depended on `CARGO_PRIMARY_PACKAGE` at compile time.** After an edit, a direct compiler could run without the marker and miss a failure. Direct checks and tests now use the current package selection and preserve a build script's explicit value. Older plans for scripts may need Cargo to refresh them. Direct compiler results warm up again.

When Cargo configuration sets that variable or includes other configuration files, Jato lets Cargo resolve the environment. In that case `jato diag --no-fallback` returns 2. Run the same diagnostic without `--no-fallback`.

Keep existing targets and caches. When several crates read the same build-script inputs, `jato diag` can check those files and directory listings once while choosing plans. Each plan still has to match its own recorded inputs. The next command checks again.

Jato shares a path like `crates/pkg/../../migrations` with `migrations` only after verifying that the walk through the package directories works without crossing a symlink. Missing directories, symlinks and unknown paths keep their original spelling. The optimization uses bounded memory and leaves the files and saved plans unchanged.

### Changes in 0.22.60

**Repeat any required Clippy check that relied on a clean result from an earlier `diag --clippy` or switched packages under `clippy --no-deps`.** Keep the targets and cache. Clippy builds and compiler results warm up again. Other recipes keep their existing keys.

With `--no-deps`, a direct check could silently skip lints or trigger an incremental compiler crash because it lost Cargo's primary package marker. Jato now preserves the marker and uses the current lint flags. A dependency-only plan cannot certify a selected package. If `--no-fallback` reports a missing primary package plan, run `jato clippy -p PKG --no-deps`.

Cargo can also treat a previously unlinted dependency as fresh when you select it directly. On Linux, Jato asks Cargo to recheck Clippy freshness records that the current selection cannot verify. The normal Cargo freshness checks still apply to other crates.

### Changes in 0.22.59

Keep existing targets and caches. When Cargo reports several crates as fresh after a manifest change, `jato diag` can update their verified check plans together. Each group holds up to 16 crates or 1 MiB of keys and values. A larger plan goes through on its own. If a group fails, Jato retries each crate separately.

Jato also checks the compiler mode and metadata digest inside each plan recovered by digest. If either disagrees with the lookup, Jato discards that candidate.

### Changes in 0.22.58

Keep existing targets and caches. After a slow or incomplete `jato diag`, run `jato why` in the same workspace. It shows where direct checking spent time, whether Jato chose Cargo or you requested `--check`, and the reason for a fallback. A completed check includes its mode, elapsed time and incremental retry count. No logging option is required.

A supervised Cargo fallback also saves its reason in `jato why --target-dir DIR` alongside the build timings. Direct checks and refusals with `--no-fallback` leave that target's last build report alone. Plain `jato why` reads the two cache history notes without waiting for compiler admission or inspecting every registered target.

On Linux, `diag` waits for compiler exit through a process descriptor where available. The same soft notice and explicit `--timeout` apply on kernels where Jato has to poll for exit.

### Changes in 0.22.57

Keep existing targets and caches. If the index writer is busy, Jato can use the compiler options it just verified without waiting to save them. The next invocation may run the two small probes again. `jato stats --json` counts these skipped writes in `compiler_mark_busy`.

Compilations, diagnostics and focused tests now wait for every probe they started before removing its files. Jato rejects a cached options mark if the recorded header length disagrees with the compiler's version field. Newly published results start aging for eviction after Jato acquires the index writer.

### Changes in 0.22.56

Keep existing caches and targets. When a build or a focused test falls back to Cargo, counting the reason no longer waits for the cache index writer. Slow diagnostics and scratch cleanup use the same shared counters. `jato stats` includes counts from earlier releases.

When deciding whether to continue an edit in place, Jato verifies the prior record against the command and key before sampling outputs. It reuses that decoded record to check for script inputs and verify the files it will keep.

In `jato why --target-dir DIR`, `left_to_cargo_evicted` means the prior entry was missing from the index. It does not identify what removed it. `left_to_cargo_unreadable` means the record could not be read or verified. `left_to_cargo_no_parts` means it contained no compiler units to continue.

### Changes in 0.22.55

Keep existing caches. On a shared host, use `jato sweep --dry-run --exclude-target ./qa/target` to preview a sweep that leaves a particular target alone. Repeat `--exclude-target DIR` for each target to protect and use the same flags for the live sweep. A running program can outlive its build locks.

The exclusion applies to that invocation's incremental cleanup. Jato resolves each existing directory, including symlink aliases, and skips the exact target before taking any build lock. Text output marks it `[excluded]` and JSON sets `skipped_excluded`. Other targets, scratch cache expiry, overlay cleanup and future commands keep their usual settings.

An explicit sweep releases each target's locks before waiting to record usage. It writes up to 64 measurements together. If a target's recorded usage changed in the meantime, Jato keeps the newer record.

After Cargo exits, Jato saves any incremental usage estimate alongside required bookkeeping. When only recency or usage needs updating and another process owns the writer, Jato skips the update. Look for `maintenance_busy=true` in the `after Cargo` line of `jato why --target-dir DIR`. Cleanup still runs when due. A new target may be missing from `jato stats` and explicit sweeps until a later build registers it.

### Changes in 0.22.54

If a check fails because a generated file disappeared, retry the check. When Jato finds a missing script output in a previous build in that target, it can ask Cargo to recheck the script. Look for `a recorded build script output is missing` in `jato why`. This needs a matching record and an unchanged Cargo run marker. Without them, a fresh target may still be necessary.

Recheck direct diagnostics and tests that depended on the spelling of `OUT_DIR` or a generated path when an input was missing from the target. Earlier versions could pass a temporary directory to rustc. A new include could also fail because the temporary directory hid a sibling file.

Through 0.22.53, a program that computed a value from a compile-time environment path could retain the value from an earlier checkout or target. This includes `env!("OUT_DIR").len()` and paths supplied by the caller. Recheck affected builds after upgrading. Jato now keeps the compilation local to the roots that the variable names. This can also recompile a crate that uses an absolute `OUT_DIR` solely to include generated code. Dependencies with no such inputs remain eligible for reuse.

Keep the cache. Compiler results, whole builds and direct plans will warm up again. The first Git restore skips writes for empty plan migrations. Adopting a matching diagnostic plan from another checkout can still require a write. For a critical build where earlier versions may have left stale files, start with a fresh target.

### Changes in 0.22.53

Earlier versions could reuse an executable containing another checkout’s path or replay a pass when a test inspected its working directory or an environment string without opening a file. Builds and diagnostics could also miss a path dependency if rustc turned a manifest location into a constant, such as its length. Rerun affected checks before relying on those results. For a critical build whose target might already contain files from another checkout, use a fresh target directory.

A direct single-target test could also reuse a stale executable after an edit introduced an include through a symlink or outside the workspace. Redirecting such a link could leave a stale direct diagnostic. Rerun affected checks after upgrading. The direct-test issue concerns executions such as `jato test --lib` or `jato test --test NAME`. A build with `--no-run` goes through Cargo’s build path.

Keep the cache. Jato records compiler results, build scripts, whole builds, diagnostic and direct test plans, and test passes again. A first build can be slower. If `jato diag --no-fallback` reports a missing plan, run the relevant check through Cargo with Jato once.

Portable test executables are still shared across checkouts. Each location runs its tests before reusing passing results. `JATO_CACHE_TESTS=0` forces test execution and still permits build reuse.

Jato leaves direct compilation to Cargo when the workspace or target name requires escaping. In that case `jato diag --no-fallback` reports an incomplete check.

## Upgrading to 0.22.50

Keep your target and cache. Jato records build scripts, whole builds and target histories anew because earlier records could omit a script’s check for an empty directory inside the target, including a subdirectory of `OUT_DIR`. Individual compiler records remain eligible. The first test selection in a populated target may ask Cargo to recheck many units.

When a build embeds its checkout path, other checkouts can share the libraries and generated files but need their own build records. Jato tries the latest matching record from the current target first. When the history is missing or no longer points to a candidate, it first tries a build whose recorded location matches here. This keeps that build among the four considered for partial reuse even after other worktrees used the cache. An unchanged hit leaves the target history file in place. When the order changes, Jato replaces the file atomically. For large checkout-specific builds, Jato can raise the number of records kept for one command to 16 when the additional storage fits its budget. A location hint lets Jato skip older builds that belong to another checkout while leaving the first four available for partial reuse. Every hit still requires verification. The overall cache limit still applies.

## Upgrading to 0.22.41

This release reduces shared index writes, stages fewer duplicate outputs and reuses the build index when running tests. Existing cache records remain usable. If a Cargo target runner was configured with dotted keys, quoted target names or the legacy configuration filename, Jato now leaves execution to that runner. A rejection from the runner can surface even when a previous Jato version replayed a pass.

## Upgrading to 0.22.34

When `jato test --no-run` rebuilds a recorded test, Jato keeps the previous executable at the path Cargo reported and invalidates the test’s Cargo fingerprint. A compile error before linking leaves the previous executable runnable. A cache hit replaces an executable by atomic rename. On a fresh compilation, Cargo and the configured linker control the final replacement. To run one specific revision throughout a scenario, keep a per-run copy.

## Upgrading to 0.22.30

When a build script and a procedural macro list the same directory, adding or removing a file can make Cargo rerun both. Earlier releases could finish that build successfully and then decline to cache it with `inconsistent directory observations`. Version 0.22.30 records the new observations so the next matching build can be restored. Keep the existing cache and the build script's directory inputs.

## Upgrading to 0.22.29

When several Cargo commands share a target, a narrower build or test now leaves previously built helper executables available to running tests. In 0.22.28 a shared-library edit could make those helpers disappear. Replaying a cached build could also replace a helper built with different features. If either happened, rebuild the helper once with its usual package and features. Existing 0.22.28 cache records work with this release.

## Upgrading to 0.22.28

An older whole-build record for one Cargo selection could restore an executable from another selection after its library changed. For example, repeating an unrelated test build in the same target could replace a newly built server with the previous binary. Version 0.22.28 records which intermediate outputs each compiler examined and follows those dependencies when reusing a build after an edit. It starts a new whole-build cache generation. Existing compiler-unit results remain eligible under their original input checks.

After upgrading, rebuild any affected executable with its usual `jato build` command before using it. In targets with a v18 whole-build history, Jato verifies Cargo's existing freshness records for the selected units and asks Cargo to rebuild when their provenance is unknown. A process or copy already running from an older executable needs the rebuilt file. The cache budget and analyzer settings require no adjustment.

## Upgrading to 0.22.24

Earlier versions could reuse an executable that omitted files added to a directory enumerated by a procedural macro or build script. A direct compiler plan could also reuse an environment value after the file its build script read changed. Version 0.22.24 records new whole builds, build scripts and direct compiler plans. It retains eligible single-compiler results. Keep the existing Jato cache.

For a target that may already contain an affected binary, build once with 0.22.24 in an empty target directory. To repair a known affected package in place, run `jato cargo clean -p PACKAGE` in that target and repeat the original build or test. Cargo can consider old artifacts fresh after an executable upgrade. Recheck affected test results before relying on them.

## Why Jato?

- **Whole-build and near-build restores.** Jato caches entire Cargo commands as well as individual compiler runs. In a fresh git worktree or after `cargo clean`, it restores the whole target directly (zero-copy reflinks on Btrfs/XFS, or single-pass SIMD BLAKE3 decompression on ext4). If sources, manifests, or build-script inputs changed slightly, Jato starts from the nearest recorded build and compiles only the affected crates.
- **Observed soundness — no hand-maintained rules.** Using Linux seccomp and a lightweight read-note preload shim, Jato records every file, directory listing, symlink, environment variable, ELF loader, and `PATH` lookup that Cargo, `rustc`, proc macros, build scripts, C/C++ compilers, and test binaries actually examine. Hidden inputs (fixtures, SQL files, C headers, generated code) are tracked automatically.
- **Cached & parallel test execution (`jato test`).** Jato can reuse a passing hermetic test run when the executable, its path, working directory, arguments, filtered environment and observed inputs match. Workspace test binaries run in parallel across cores with automatic CPU budgeting. Tests that touch the network, mutate external state, or leave surviving children are automatically run live and never cached.
- **Direct incremental `rustc` diagnostics (`jato diag`).** `jato diag` (and `jato diag --clippy`) runs `rustc` / `clippy-driver` directly from automatically recorded `CheckPlan`s in an isolated per-worktree overlay — completely decoupled from `rust-analyzer` with zero idle RAM, zero `.cargo-lock` contention, cold-worktree CAS reflinking, automatic fallback to targeted `jato check`/`jato clippy` whenever manifests or build scripts change, and a non-destructive 600 s reporting goal by default (letting active compilers finish under heavy load unless an explicit `--timeout SECS` hard limit is passed).
- **Shared `rust-analyzer` for editors & navigation.** Editors, AI agents, and sibling git worktrees share cache-backed, auto-sharded `rust-analyzer` backends (auto-tuned to host RAM/CPUs with fair-share eviction across repos) — cutting memory usage by more than half while powering instant terminal `jato def`, `jato refs`, `jato hover`, and `jato symbols`.
- **Direct Cargo-free single-target `jato test` (`BuildPlan`) + fair compiler scheduling.** Single-target `jato test --test <name>` / `--lib` / `--bin <name>` / `--example <name>` compiles only dirty workspace crates on a dynamic DAG ready-queue with Cargo-style metadata pipelining (`--error-format=json --json=artifacts` hands off finalized `.rmeta` files so downstream pure libraries start before upstream LLVM codegen finishes, while linking targets wait for all transitive dirty `.rlib`s) inside an isolated per-worktree overlay from recorded `BuildPlan`s — skipping Cargo, `.package-cache`, and `.cargo-lock` on `.rs`-only edits, executing unchanged/restored red-green states in `<5 ms`, verifying both `.rlib` and `.rmeta` digests across workspace and vendored local crates (never reusing pinned crates across checkouts or materializing unverified workspace deps from downstream plans, tracked via `unverified_ws_dep_fallback`), reusing a path-scanned content-addressed unit cache (`<cache>/direct-test/shared/`), and falling back transparently to Cargo on manifest/lock/build-script changes. Unambiguous `jato run` binaries also skip the second Cargo launch — and when the built binary is already verified fresh on disk (matching all recorded inputs and exact BLAKE3 digests), `jato run` starts immediately without waiting on `targets.lock` or `.cargo-lock` while another command compiles in the same target directory. Machine-wide compiler slots (`JATO_JOBS`) enforce fair sharing across concurrent builds, optionally scale normal & heavy-link slots plus `mold` thread counts down under Linux CPU/I/O/memory PSI stall pressure (`JATO_LOAD_AWARE=1`, guaranteed floor), and keep a bounded metadata fast-lane open for `jato diag` — with instant `SIGKILL` release.
- **Zero tuning, zero maintenance by design.** Auto-tunes itself out of the box for dedicated Rust dev hardware: vendored `libmdbx` (`index-v3.mdbx`) with cross-process steady sync, dead-reader reclamation, cost-density (`cost_ms / MiB`) eviction, and capacity-scaled per-recipe variant caps so giant one-off binaries never evict shared dependencies while large caches retain branch variants of heavy workspace crates; RAM-scaled lock-free mmap stamp & atomic counter cache (`stamps-v3.cache`, 128–512 MiB; cache hits are 100% read-only against the index); cross-worktree `.rlib` digest caching; single-file OFD range locks; and automatic pruning of excess `incremental/` dirs and deleted-repo analyzer targets — no cron jobs, no `VACUUM`, no manual tuning.

---

## Benchmarks (Ruff 0.17.6)

Measured on [Ruff 0.17.6](https://github.com/astral-sh/ruff/tree/a7ba68b4919e56b6af949a42b2da38fe4eec67a9) (55 workspace crates, 314 CLI compilations) on a shared 64-thread AMD EPYC 9354 server (256 GiB RAM, Btrfs, Rust 1.100.0) across three synchronized parallel trials with 8 Cargo jobs and private 40 GiB caches per tool. Full methodology, load averages, raw JSON samples, and reproduction scripts are in [bench/README.md](bench/README.md).

### Building the Ruff CLI (`build --locked -p ruff`)

| Task (median seconds) | Jato | Kache 2.4.0 | sccache 0.20.1 |
| --- | ---: | ---: | ---: |
| Empty cache and target | 138.11 | 120.03 | 96.31 |
| Delete and recreate target | **0.94** | 13.52 | 35.59 |
| New target outside checkout | **1.71** | 65.59 | 75.14 |
| First build in a fresh checkout | **1.90** | 38.35 | 69.72 |
| Fresh checkout with a manifest-only edit | **2.01** | 31.45 | 58.49 |
| Edit a fresh checkout before its first build | **9.27** | 44.20 | 66.21 |
| Undo edits and rebuild | **0.52** | 2.38 | 1.51 |

### Checking a workspace & single crate in linked git worktrees

| Task (median seconds) | Jato | Kache 2.4.0 | sccache 0.20.1 |
| --- | ---: | ---: | ---: |
| `check -p ruff_python_parser` — fresh worktree | **0.15** | 4.24 | 6.62 |
| `check -p ruff_python_parser` — edit in fresh worktree | **1.01** | 5.54 | 7.65 |
| `check -p ruff_python_parser` — undo edits | **0.05** | 0.91 | 0.29 |
| `check --workspace` (55 crates) — fresh worktree | **9.91** | 40.73 | 81.92 |
| `check --workspace` (55 crates) — undo edits | **1.15** | 23.90 | 9.25 |

### Shared `rust-analyzer` & terminal queries

| Metric (median across 3 trials on Ruff) | Jato | Standalone `rust-analyzer` |
| --- | ---: | ---: |
| Total memory (PSS) for 2 editors in 2 worktrees | **1.00 GiB** | 2.43 GiB |
| Warm terminal navigation (`jato def` / `hover` / `symbols`) | **10–14 ms** | — |
| `jato diag` on saved edit (E0308) | **364 ms** | — |

*(Measured with Jato 0.20.14; 0.21.0–0.22.0 further add `libmdbx` + lock-free mmap stamps/counters, direct incremental `rustc` `jato diag`, single-Cargo `run`/`test`, metadata fast-lane scheduling, and `libjato_fast.so` incremental-write fast-pathing.)*

---

## Installation

### Prebuilt Linux binaries (`x86_64` & `aarch64`, glibc 2.35+)

Download the latest release archive and verify its SHA-256 checksum:

```bash
ARCH=$(uname -m) # x86_64 or aarch64
curl -fsSLO "https://github.com/benmyles/jato/releases/latest/download/jato-linux-${ARCH}.tar.gz"
curl -fsSLO "https://github.com/benmyles/jato/releases/latest/download/SHA256SUMS"
grep "jato-linux-${ARCH}.tar.gz" SHA256SUMS | sha256sum -c -
tar -xzf "jato-linux-${ARCH}.tar.gz" -C ~/.local/bin
jato --version
```

### Build from source

Requires **Rust 1.89+** and a C compiler (`cc`). All dependencies — including `libmdbx` — are vendored with zero external system libraries required:

```bash
cargo install --locked --git https://github.com/benmyles/jato
```

Or from a local checkout:

```bash
cargo install --locked --path .
```

Or install both `jato` and the coding-agent skills together with [`just`](https://github.com/casey/just):

```bash
just install
```

### Upgrading a shared installation

Use `just install` (binary and skills), `just install-bin`, or `./scripts/install-bin` for shared-account source upgrades. These installers create `~/.local/state/jato/install.lock`, log when they wait, and log the UTC time when they acquire the exclusive lock and start Cargo. Cargo keeps the lock through publication. Direct archive copies and bare `cargo install` bypass this coordination.

Starting with 0.22.36, Cargo commands and diagnostics open the same file and hold a shared lock. The first such command creates the file if needed. For read-only home mounts, provision the file in the shared home before starting builds. Builds can overlap each other, including builds using separate targets or caches. A native Cargo handoff keeps the lock through test execution. Idle watchers and analyzer daemons can stay running. For the first upgrade from an older release, arrange a quiet interval with users of that installation.

A gate that samples the executable identity outside a Jato command needs to cover the gap between commands as well. Hold a shared **POSIX record lock** on the same file in the gate owner, from before the first sample until after the final check.

```python
import fcntl
from pathlib import Path

lock = Path.home() / ".local/state/jato/install.lock"
lock.parent.mkdir(parents=True, exist_ok=True)
with lock.open("a+b") as handle:
    fcntl.lockf(handle, fcntl.LOCK_SH)
    before = toolchain_identity()
    run_gate()
    check_toolchain_identity(before)
```

Keep the lock file at its original path and inode. Python’s `lockf` uses the POSIX protocol. The Linux `flock` command uses a separate protocol by default.

### Coding agent skill

To teach Claude Code, Codex, Pi, or Antigravity how to use Jato in your repositories:

```bash
./scripts/install-skill
# or:
just install-agent-skills
```

---

## Quick Start

### 1. Drop-in Cargo commands

Use `jato` anywhere you would run `cargo`. Keep all your flags, features, package selectors, and `--` arguments:

| Cargo command | Jato command |
| --- | --- |
| `cargo check --workspace --locked` | `jato check --workspace --locked` |
| `cargo build --release` | `jato build --release` |
| `cargo clippy --all-targets -- -D warnings` | `jato clippy --all-targets -- -D warnings` |
| `cargo test -p parser -- --nocapture` | `jato test -p parser -- --nocapture` |
| `cargo run --bin app -- --port 8080` | `jato run --bin app -- --port 8080` |
| `cargo +nightly check` | `jato cargo +nightly check` |
| Continuous check on save | `jato watch` (or `jato watch -- test -p parser`) |
| Fast, slim local dev profile (unpacked split-debuginfo) | `jato dev build` / `jato dev test` |

For automatic checks, `jato watch` keeps the cache open between saves so the next check can reuse the initialized index. While idle it holds no database transaction, target lock or installation lock. The watcher closes the cache on exit. Custom commands after `--` and `JATO_DISABLE=1` skip this optimization.

When `jato test` builds tests before running them, the observed test runner reuses the open cache index, even across multiple test binaries. The handoff retains no transaction or target lock. Jato releases the handle before handing execution to a custom Cargo runner.

If you configure a target runner, Cargo runs it even when Jato has a cached pass or a ready executable. Jato checks both `.cargo/config` and `.cargo/config.toml`, including quoted target names, dotted keys and argument arrays. The extensionless file takes precedence in the same directory. Jato leaves runner selection to Cargo for configuration includes, external `--config` files and configured build targets. Recognized cache launchers can still be bypassed.

> **Tip:** To record a reusable whole build for the first time, start from a clean target directory (or a new worktree). If Cargo already populated `target/`, Jato will still cache newly compiled crates and warn in `jato stats` if the build is pinned to that directory.

### 2. Compiler-wrapper mode (for tools that invoke Cargo directly)

A standalone `jato rustc -vV` can answer from the cache. On a miss with a busy index writer, Jato runs the compiler directly and leaves the result for a later call to cache. A supervised Cargo build keeps recording compiler queries with the rest of the build.

If another tool launches `cargo` for you, set `RUSTC_WRAPPER`:

```bash
RUSTC_WRAPPER="$(command -v jato)" cargo build
```

Or globally in `~/.cargo/config.toml`:

```toml
[build]
rustc-wrapper = "jato"
```

Wrapper mode caches individual `rustc` invocations; running `jato <cmd>` directly unlocks whole-build restores, near-build starts, build-script caching, test caching, and shared CPU slots.

From 0.22.54, diagnostic and direct-test workspaces can release temporary search directories after `JATO_INCREMENTAL_GRACE` (one hour by default). Periodic cleanup does this for at most one additional idle workspace per pass and skips locked workspaces. The cached outputs and compiler state have separate retention limits.

### 3. Shared `rust-analyzer` & instant CLI semantic queries

Install the transparent `PATH` shim once so your editors share a single cache-backed `rust-analyzer` daemon across sessions and git worktrees:

```bash
jato rust-analyzer shim install
jato rust-analyzer status
```

Use direct incremental compiler diagnostics (`jato diag`) and the warm shared daemon (`jato def`/`refs`/`hover`/`symbols`) from your terminal or coding agent between full builds:

```bash
jato diag                                # Direct incremental rustc check on git-edited Rust files
jato diag src/lib.rs --json              # Structured compiler diagnostics for specific files
jato diag --no-fallback src/lib.rs       # Between edits, skip the Cargo fallback
jato diag --clippy src/lib.rs            # Direct incremental clippy-driver diagnostics
jato diag --clippy --no-deps -p my-crate --all-targets -- -D warnings  # Direct clippy lint gate
jato diag -p my-crate                    # Direct package check (lib + bins; add --all-targets for tests)
jato def src/lib.rs:42:12                # Go to definition (--type / --impl)
jato refs src/lib.rs:42:12               # Find all references across the workspace
jato hover src/lib.rs:42:12              # Type signature & doc comments
jato symbols src/lib.rs                  # File outline (<15 ms warm)
jato symbols --query ParseError          # Workspace symbol search
```

Use `--no-fallback` when a between-edits check must leave Cargo builds to your gate. It works with both rustc and `--clippy`. If a direct check cannot give a verdict, Jato skips the Cargo fallback and exits 2. Text output gives the reason. With `--json`, look for `"compiler_check": "incomplete"` and `fallback_reason`. A direct check that finds a compiler error exits 1, and a complete clean check exits 0.

Starting with 0.22.53, `jato diag` skips a second copy of the same diagnostic plan when it can read `Cargo.lock` and the complete workspace and repository records have matching digests. Without that lockfile, the repository record can still qualify independently. Jato compares output availability only when more than one plan represents a target. Every selected plan still has to pass its input checks.

Starting in 0.22.50, a direct check or test can pick up a new `env!` or `option_env!` after an edit. Jato passes ordinary variables from the current caller and records settings supplied by the workspace’s Cargo configuration and build scripts. Direct runs and tests let the caller override an unforced `[env]` default. A forced value or `cargo:rustc-env` export still wins.

An edit can introduce a read of any caller variable. Jato includes a digest of the forwarded environment when caching a direct compiler result. Changing an unrelated variable can cause another check. If the compiler saw a caller override instead of the configured default, Jato can leave that compilation to Cargo. After upgrading to 0.22.53, crates may need a new compilation before `diag --no-fallback` can answer.

In 0.22.49, if rustc reports an internal incremental compilation error during `jato diag`, Jato retries the affected direct compilation once with an empty incremental directory. A successful retry leaves fresh state for the next edit. If source errors remain, Jato checks the next edit without importing the rejected session. Cargo's original session stays intact.

If the error comes from Cargo, Jato retries that check or Clippy selection once with fresh private directories for incremental compilations. Both paths keep the original time limit and the caller’s `CARGO_INCREMENTAL` setting. A direct retry works with `--no-fallback`. JSON includes `incremental_retries` when Jato retried.

Direct checks and direct tests also compare `CARGO_INCREMENTAL` with the recorded compiler environment. A changed setting or an older plan missing an explicit setting may require Cargo to compile the crate again.

Starting with 0.22.48, a direct check requires the same Cargo build environment as the recorded compilation. Jato compares the caller's Rust flags (including encoded, build and target-specific flags), profile overrides, build target, `RUSTC` and `RUSTUP_TOOLCHAIN`. A change can affect the compiler command even if the crate's own files are unchanged. If direct rustc reports colliding crate identities, Jato asks Cargo to confirm the result. With `--no-fallback` it reports an incomplete check and includes the compiler message.

Older diagnostic plans lack this information. You can keep your Cargo target and cache. Until Jato records a compatible compilation, `diag --no-fallback` can report `no recorded CheckPlan`. Run `diag` without that option when you need a Cargo verdict. Cargo can verify an unchanged crate without invoking rustc, so the direct check may become available only after the next edit and compilation.

From 0.22.47, if direct rustc reports missing or incompatible metadata, `direct_compiler_error` in JSON gives the target, optional error code and first relevant compiler message. The message can also identify a generated file. With `--no-fallback`, the same detail appears in the text report. If Cargo runs, its diagnostics determine the final verdict.

From 0.22.75 a file check recognizes a workspace declared with spaced, quoted or dotted TOML keys. A sample manifest inside a package description cannot move the workspace root.

If `diag --json` reports `no recorded CheckPlan`, read `plan_lookup`. The same counts appear in `jato why`. The `local` and `repo` counts show rows found for this mode before Cargo ran. The repository search covers the matching lockfile (`matching_lock`), all lockfiles when the digest is unavailable (`all_locks`), or no repository (`none`). `rejected` counts incompatible, unreadable or misfiled records. `expired` counts old plans and `absent` counts sibling plans whose source root or manifest is missing here. A nonzero `read_errors` means an index scan failed.

For a slow direct check, set `JATO_LOG` to a private absolute filename. The `[diag]` lines time plan loading, target selection and verification, dependency preparation and the compiler waves. Each compiler that runs reports its permit wait and execution time. Parallel compilations overlap. A direct check does not run Cargo in its private directory, so `jato why --target-dir` there may have no build to report.

When a direct check or test restores a missing generated file, Jato verifies the recorded inputs from that `OUT_DIR` in a private directory. A private mount shows rustc those files at Cargo’s original path. Both `OUT_DIR` and `cargo:rustc-env` keep their original values. This leaves the live target untouched. If the private view would hide a live file, the original directory does not exist yet, or mounts are unavailable (including with `JATO_MOUNT=0`), Jato asks Cargo to build. In a fresh worktree, tests that need generated files can therefore require Cargo on their first run. With `diag --no-fallback`, it reports why and exits 2.

`missing upstream workspace CheckPlan` means Jato could not verify a workspace dependency for this check. An existing metadata file may describe an older revision. When Jato can identify the crate, the incomplete text report names it and JSON includes `upstream_crate` alongside the same `fallback_reason`, including when a Cargo fallback runs. The `upstream_reason` field identifies the failing check. For missing library plans, `upstream_count` counts the distinct requested libraries. To obtain a verdict and let Jato record the required compilation, repeat the same diagnostic command without `--no-fallback` when Cargo and its build scripts may run. A compatible verified plan from another worktree can also supply the dependency.

Jato 0.22.44 also names the package and target whose diagnostic plan failed verification. JSON includes `guard_package`, `guard_crate` and `guard_target_kind` alongside `guard_path`. The plan can belong to a dependency. A clean `Cargo.lock` can differ from the one that plan recorded, even after a successful build of another target.

When Cargo replans the same test selection after a lockfile change, it can keep a library without invoking rustc. After Jato records the build, it can refresh the local diagnostic plan for that library. The old and new lockfile contents must match what Cargo read. The retained compiler metadata, source files, compiler, environment and other guards must still verify. A package outside the selection may still need a targeted check.

Starting with 0.22.43, `structural guard file changed` includes `guard_path` in JSON. The path identifies the first file, directory or link Jato could not verify for a required plan. Workspace paths are relative to the workspace root. A build script can also observe an absolute path outside the workspace. The message for `--no-fallback` names the same input. A compiler or environment mismatch has its own reason, `compiler stamp changed` or `watched environment changed`. All three reasons count toward `diag_fb_guard` when Jato falls back to Cargo.

For `missing dependency object in CAS`, the JSON field `missing_dependency` names the file relative to the target directory. Jato can verify a live dependency against its recorded digest when the cached file stamp has expired. A changed file of the same size cannot substitute for it. If neither the target nor the cache has a verified copy, run the corresponding `jato check` or `jato clippy` with your project's usual flags to rebuild it.

---

## How It Works

### Observation & portability
- **Kernel-backed observation:** On Linux (kernel 5.5+, `x86_64` and `aarch64`), Jato supervises builds with seccomp user notifications paired with a zero-allocation read-note `LD_PRELOAD` library (`JATO_NOTES=0` disables preloading). Every read, write, directory listing, symlink, and executed program is captured accurately.
- **Path relocation & incremental state:** Stored outputs are normalized relative to workspace and target roots (including Cargo binary `dep-*` files, generated source text, and session-independent incremental `.rlib` hashes). Where unprivileged Linux mount namespaces are permitted (`JATO_MOUNT=0` disables), Jato bind-mounts the target at a canonical path so `rustc` preserves zero-copy CGU hardlinking and shares incremental state across checkouts.
- **Build scripts & native code:** Hermetic Cargo build scripts whose writes remain inside `OUT_DIR` are cached directly (`JATO_CACHE_SCRIPTS=0` disables). C, C++, and assembly compilers invoked by build scripts (`cc`, `gcc`, `clang`, `nasm`, etc.) are also cached individually (`JATO_TOOLS=0` disables).

### Opt-in acceleration for diverging worktrees

Run `JATO_ACCELERATE=1 jato build`, `JATO_ACCELERATE=1 jato test`, or prefix your usual Jato command. Use the prefix while building the revisions that will supply compiler state and when returning to an edited worktree. Omitting it selects the standard policy. Snapshot selection applies to profiles with rustc incremental compilation enabled. Existing Cargo targets and caches can be used as they stand. Checkout and target names that require Cargo escaping, such as paths with spaces, keep their location-specific reuse. Cross-worktree snapshots require relocatable roots.

1. When a compiler lacks its own incremental session, Jato can choose among up to three sessions for its exact recipe. It compares observed workspace files and generated sources or libraries on which the sessions disagree, with a bounded hashing budget. Files edited differently on all branches contribute a tie. Starting in 0.22.27, a warm target can also receive a newer session beside its own when observations strictly favor the newer one. Jato must recognize the exact current session and find the crate's incremental directory idle. Rustc chooses and validates its state. A tie or an unknown local session gives the existing session priority. On a filesystem that supports reflinks, Jato can clone large tables from a live checkout and verify their BLAKE3 digests. The object store supplies missing or changed tables. In 0.22.26, retries and ordinary maintenance reclaim interrupted restores from the new staging directory. Cargo target cleanup also releases any staging left by 0.22.25.
2. For an empty target with a previous record of the requested command, Jato can recognize a build of another command that covers more of the same compiler outputs. Cargo plans the build with its actual features, profile, flags and target. Metadata checks and Clippy diagnostics retain their own compiler options.
3. Build scripts can reuse the results of GNU assembler invocations, versioned or target-prefixed C/C++ compiler names selected through the incoming `CC` or `CXX` environment, and the built-in `protoc --descriptor_set_out` operation writing inside `OUT_DIR`. The observer follows imported schemas and include search paths. Protobuf plugins, encode/decode operations and arbitrary application commands execute normally.

Compare elapsed time and output on the same revisions in independent targets and caches. `jato stats --json` reports `state_variant_saved`, older sessions handed to ordinary compiler runs in `state_older_given`, offers alongside native state in `state_warm_given`, and verified table bytes cloned in `state_clone_bytes`. `build_seeded` counts cross-command seeds and `tool_hit` counts native tool hits. A session handed to rustc is a starting point for a real compilation. [Branch benchmark and results](bench/README.md#diverging-worktrees)

### Maintenance-free NVMe-native storage
Every part of Jato's cache is bounded and self-cleaning during normal builds:

| Component | File | Design |
| --- | --- | --- |
| Metadata index | `index-v3.mdbx` | Vendored `libmdbx` copy-on-write B+tree: wait-free mmap reads, cross-process steady sync & dead-reader cleanup, O(1) inline object refcounting and byte aggregates, `CheckPlan` & direct-exec records, automatic page recycling & tail shrinking, zero `VACUUM`. |
| File digest & counter cache | `stamps-v3.cache` | Auto-sized (128–512 MiB from host RAM) lock-free 8-way set-associative mmap seqlock cache + lock-free atomic telemetry counters (~30 ns lookups, cross-worktree `.rlib` digest caching, inline LRU eviction, zero GC, read-only cache hits). |
| Concurrency locks | `locks/*.lock` | Fixed pool of single-file Linux OFD byte-range locks (`index-writer`, `targets`, `recipes`, `probes`, `env-init`) + kernel-reclaimed `locks/jobs/` compiler slots with a metadata/diag fast-lane overflow pool and a fair-shared parallel linker gate (`link-*`) + dynamic `mold` thread scaling. Zero per-key lock files ever accumulate. |
| Object store | `objects/<hh>/` | Content-addressed BLAKE3 store: zero-copy reflinks on Btrfs/XFS, zstd-compressed (or uncompressed hot RAM tier via `jato memory`) on ext4. Inline rotating shard sweeps reclaim crashed staging temps, legacy v1/v2 files, and orphaned pre-v2 `JATOROOT` `store/` pack dirs automatically. |
| Target hygiene | `target/*/incremental` | Lock-safe opportunistic sweeper keeps the newest `JATO_KEEP_INCREMENTAL` (default `1`) `<crate>-<hash>` session per crate past a 1-hour grace window, expires idle crate sessions older than `JATO_INCREMENTAL_MAX_AGE` (default `12h`), enforces per-target `JATO_TARGET_INCREMENTAL_MAX_BYTES` (default `2GiB`) and shared-analyzer `JATO_RA_INCREMENTAL_MAX_BYTES` (default `1GiB`) caps, skips locked sessions and protects `-working` sessions for at least six hours, prunes deleted-repo `<cache>-ra-targets/` after 1 h, and expires idle ones after 3 days. From 0.22.79 the sweeper must acquire both the session's flock and its record lock. A held lock, an unreadable lock or a different file at that path leaves the session alone. |

---

## Inspection, Tuning & Remote Caching

### Everyday inspection commands

```bash
jato stats                  # Cache hits, saved time, budget, free space, tracked incremental dirs
jato stats --storage        # Recent new bytes charged + per-target exclusive/shared bytes (btrfs fi du)
jato stats --target-dir DIR # Measure one Cargo target, including an untracked or external target
jato stats --json           # Machine-readable counters and permit pool status
jato why                    # Explain the last build, test run or diagnostic in this workspace
jato why --target-dir DIR   # Read the last whole-build lookup and its timings for this target
jato limit [SIZE|--unset]   # View or set the cache budget (e.g. `jato limit 100GiB`)
jato memory [SIZE|--unset]  # Set uncompressed hot-tier RAM budget on non-cloning filesystems (ext4)
jato remote [URL|--unset]   # Configure a shared remote cache (`file://` or `http://`)
jato gc [SIZE]              # Optional manual trim to a smaller size (not required for normal operation)
jato sweep [--dry-run] [--exclude-target DIR]...  # Preview or reclaim idle incremental directories and scratch cache objects
```

The cache budget applies to indexed objects and their records. Diagnostic and direct-test overlays, the index files themselves, and Cargo targets also use disk space. A directory total from `du` can count cloned data more than once.

Use `jato stats --target-dir target --json` for one checkout. This implies `--storage` and limits target measurements to the specified directory. Cache counters and the last hour of admissions remain cache-wide. Without a directory, `--storage` measures all tracked targets. Jato releases the index snapshot before walking directories.

On Btrfs, `targets_storage[].exclusive_bytes` is the exclusive column of `btrfs fi du -s --raw`. It estimates file data unique to that target. Compression, snapshots, hard links and concurrent writes affect how much space removal would free. If the measurement is unavailable or incomplete, Jato reports allocated file blocks in `total_bytes`, counting hard links once per target. In 0.22.45 and later, `exclusive_bytes` and `shared_bytes` are then JSON `null` and the text report says `unknown`.

Jato checks for idle diagnostic and direct-test work directories and shared artifacts at most once per pool per `JATO_SWEEP_INTERVAL` (default 300 seconds, capped by that pool's maximum age). Set the interval to zero to check on every request. Explicit `jato sweep` and `jato gc` can check sooner. Concurrent requests for the same worktree use temporary directories protected by file locks, even across PID namespaces. Older temporary directories identified only by PID have no verifiable lock, so automatic cleanup leaves them alone.

Direct diagnostics and tests keep empty dependency directories. They clear old dependency files and materialized targets under the overlay lock before using the compiler. Failure to clear a search path stops that fast path.

On Linux Btrfs, Jato writes the temporary lock header back asynchronously when reopening an idle index. A steady close leaves an empty lock file. Starting in 0.22.51, a normal last close with pending database pages leaves a hint valid only for this boot. The next exclusive opener clears it before sharing the index. Creation and recovery without a valid hint still use the full lock-header flush. Database commits, recovery and steady syncs follow the same rules in all cases.

Incremental Rust builds with unpacked split debug info can accumulate many `.dwo` filenames. A linked program can still refer to a previous session's filename for unchanged code. Avoid deleting companions by timestamp or session suffix. If you can discard a target, first arrange exclusive access across all its users. A Cargo profile lock alone cannot protect removal of the entire target.

When a compiler succeeds but cannot be cached, Jato can still check which split debug files it replaced. For example, a procedural macro that updates a file it read makes the compilation ineligible for storage. Starting in 0.22.125, Jato can verify a replacement session without repeating that macro. The same compiler must have made all the original primary outputs and a companion in the same directory with the same crate identifier. Jato still repeats Cargo if that evidence is incomplete.

### Reading a build report

Quiet builds keep this report too. Give `--target-dir` the Cargo target root, such as `target` or `.ci/gate/target`. The command reads the report from the same Jato cache as the build. A later build using another target in the same workspace has its own report. The header gives the workspace, target, command and lookup time. Reports start with 0.22.31 and have bounded retention. A running or interrupted build shows the last phase it reached.

An exact hit says `restored the complete build`. Its elapsed milliseconds cover setup, the target lock, checking the matched record’s inputs, other lookup work, preparing destinations, writing files, publishing them, and finishing the lookup and build. `files` counts outputs needing placement against all recorded outputs. `logical_bytes` counts their recorded sizes before duplicate files share storage. Partial restores say whether the earlier build used the same Cargo command. When Cargo runs under Jato, `cargo_ms` measures elapsed time through its exit and `record_ms` measures the subsequent attempt to store the whole build.

On a partial restore, the first mismatch can describe a different candidate from the one Jato selected. Look for `starting from an earlier build` or `seeding empty target` in `jato why --target-dir DIR` to see how many compilations Jato left to Cargo. Cargo decides which ones to run. For a populated target, even a small repair can require resetting timestamps on many files. `retouch_files` counts attempted timestamp updates and `retouch_ms` measures that pass, including refreshing cached file stamps. This time is included in `publish_ms`.

For large builds Jato checks inputs in parallel. When comparing directory listings it indexes output names only for directories the original command listed. This keeps thousands of generated files from slowing down a check of a source directory elsewhere. A failed verification worker prevents the cache hit. A failed recording worker prevents publication.

A complete restore takes no compiler or linker permit. On Btrfs the default restore can clone a raw cached file after checking its length. Packed objects and objects containing relocatable paths are hashed as they are read. Verifying an existing destination can also require hashing it.

Starting with 0.22.32, each successful whole-build recording reports `target_files`, the number of pre-existing files the record requires in the target. A positive count includes a sample path. A new empty target lacks those files. A populated target can qualify when the recorded files and other inputs match. A separate `whole-build location requires` line identifies any workspace or target path the exact replay also requires. These lines belong to the individual invocation, including after another workspace updates the cache-wide history.

Starting with 0.22.33, a build whose build script starts a Cargo of its own, with a target directory inside this one, is put back in the target that made it. Such a Cargo looks for what it keeps there before it writes it, so the build is recorded as needing those files missing. The record now also holds where each such file is exactly the one the build wrote; a file there with other contents still makes Jato run Cargo. A stop (Ctrl-C, SIGTERM) during a command that runs Cargo twice now reaches the Cargo that is running.

When a test build misses in a populated target, Cargo can call an existing library fresh even after a backdated source edit. Jato looks for the previous build of the same command in this target. Under Cargo’s profile locks, it removes matching fingerprints for previously selected units that need verification. Cargo requests those units on its first pass. Jato can then observe the compilation or serve a verified compiler-cache hit.

Starting with 0.22.37, this also works when the test starts from another command’s verified build. For example, a server build can supply shared libraries while Cargo rechecks libraries used only by the integration test. When a recorded build includes borrowed units, Jato saves which fingerprints that Cargo invocation examined. Older mixed records and records whose selection information has expired can still require a second pass. A changed selection may also require Cargo to refresh a fingerprint on its next use.

Jato 0.22.44 keeps a compressed list of the fingerprint files Cargo examined, bound to the command and build key. The list can survive eviction of the whole build. It has a 128 KiB payload limit and shares the 4,096-entry auxiliary table. Larger selections still need their original build record. Before removing a fingerprint Jato checks the file’s location, bytes and permissions under Cargo’s profile lock. Fingerprints protected by the starting build stay in place. If the hint is missing or damaged, the usual checks after Cargo still apply.

In 0.22.49, trimming that table preserves up to 256 recent compressed test selections. If the newest selection is unavailable, Jato checks for an older list for the same command among the target’s last 16 builds. The list can only ask Cargo to recheck matching files. The checks after Cargo still catch unverified units, including new dependencies.

A test in a populated target can recheck dependencies during Cargo’s first pass. Since 0.22.71 this includes starting from an earlier run of the same test command. Since 0.22.76 a starting build that depends on inherited Cargo freshness decisions triggers an early check of all selected units. No fingerprint from such a build can vouch for the current selection. For example, editing a manifest can enable an optional dependency previously built with another feature selection. Jato protects the verified outputs actually in place. When the main Cargo process opens an unverified binary dep-info file for reading, Jato reports it missing to Cargo. Cargo selects the unit again. The file stays on disk and build scripts still see its contents. This handles a missing selection list and cases where Cargo changed the order of paths inside a fingerprint. Jato still checks the selected units after Cargo finishes. Set `JATO_EARLY_RECHECK=0` to disable the in-pass request while keeping both the earlier selection list and the final verification.

Starting with 0.22.38, a build script that probes and replaces an ordinary file in its `OUT_DIR` can leave a partial test-build record. Cargo reruns each script and compilation whose result depended on the previous file. The first invocation of a selection after upgrading creates a new test-build record.

A build script can copy a compiled program into `OUT_DIR` and pass the path to `include_bytes!`. During a partial restore Jato keeps that copy with the script that wrote it, even if its bytes match a compiler output Cargo needs to rebuild. Whole builds and test builds recorded before this fix start cold once. Individual compiler records remain usable.

Cargo sometimes looks for a different test unit’s fingerprint and finds no file. Jato checks that absence with the other recorded inputs. A failed lookup alone leaves the verified fingerprints of the restored units usable. If Cargo relies on an actual pre-existing fingerprint that Jato cannot verify, the second pass still runs.

When only a build script reads another unit’s fingerprint as an ordinary file, Jato still checks the file as an input of that script. On a repeat of the same test selection with no borrowed units, this lets Cargo keep the other verified units. If a second pass is necessary, `rechecking Cargo freshness because` in the target report distinguishes a missing starting build, a dependency on an existing fingerprint, and a fingerprint omitted from or absent from the restored build.

`jato why --target-dir DIR` reports when Jato uses another command’s verified files and how many fingerprints it removed before Cargo ran. If Cargo accepts a fingerprint whose provenance Jato still cannot verify, the report and stderr give its path. Jato then rechecks the selected units. Each `Cargo ran cargo_ms=` line gives one pass’s elapsed time. `jato stats` counts these retries as `test_build_rechecked`.

A whole-build miss reports the first mismatch encountered while trying cached records. For example, `config.toml now exists` means a candidate recorded the path as absent and the current lookup found it. Comparing two commits or landings requires their own records or source trees.

### Shared cache writer delays

The **Grouped** line reports how many publications joined another worker's commit (`index_publish_joined`) and how many retried individually (`index_publish_retry`). The first publication in a group counts as a writer. For example, eight units published in one transaction add one commit and seven joins. A wait recorded on the writer covers the group's wait for the lock. Compare changes in the counters over the same workload and keep the host load with your measurements.

Starting with 0.22.40, the **Writers** line in `jato stats` sums the time spent waiting for the cache index writer and the time spent holding it. Concurrent waits overlap, so these totals can exceed elapsed time. Compare two samples of `jato stats --json` for the same cache. The `counters` object includes `index_writes` (committed transactions), `index_wait_us`, `index_held_us`, and the counts of waits and holds of at least one second (`index_long_waits`, `index_long_holds`). Within the hold time, `index_publish_us` covers local and remote publication, while `index_commit_us` and `index_sync_us` measure commit and steady sync across operations. These measurements overlap.

Starting with 0.22.72, the JSON counters also sum the phases shown by the writer trace. The counters `index_begin_us`, `index_claim_us`, `index_check_us`, `index_insert_us`, `index_link_us` and `index_storage_us` cover transactions that report those phases. When an incoming result and an outgoing result share an object, the new result can take over the old reference in the same transaction. Each such transfer avoids two updates to the object row. `index_transferred` counts those transfers.

The **Removal** line shows the number of file removal attempts (`index_unlinks`), time spent unlinking under the writer (`index_unlink_us`), the count and duration of attempts after passing the writer on (`index_deferred_unlinks`, `index_deferred_unlink_us`) and time spent closing files after release (`index_close_us`). The JSON counter `index_trim_us` measures the remaining work to retire entries, excluding unlink time. In the per-command trace, `variants_us` and `capacity_us` include unlink time.

The **Sync** line counts attempts, forced attempts and failures. The corresponding JSON counters are `index_syncs`, `index_forced_syncs` and `index_sync_failures`. Zero counters can be absent. A failed steady sync leaves the committed transaction in place and makes the next writer retry the sync. The normal schedule is 128 commits or five seconds since the previous successful sync, whichever comes first on a commit.

To isolate one build, give it a private, absolute `JATO_LOG` file. Look for `[index-writer]` lines with `operation`, `wait_us`, `held_us`, `commit_us`, `sync_us` and `committed`. The workspace report from `jato why` also records waits or holds of at least a second. Capture it before the next build. Nested compiler wrappers inside an observed build leave file logging to the supervisor. The `target_lock_ms` field in `jato why --target-dir DIR` measures the separate lock protecting that Cargo target.

On a whole-build hit, `jato why --target-dir DIR` splits `after_lookup_ms` into replay or executable selection (`reply_ms`), incremental cleanup (`sweep_ms`) and index bookkeeping (`settle_ms`). Starting with 0.22.53 the last step uses a single transaction for the target usage estimate and recency. If another process owns the writer, `maintenance_busy=true` means Jato skipped that update. The next hit can refresh the estimate and recency. Cleanup still runs when due, and the hit still counts.

Starting with 0.22.52, the target report includes an `index leases=` line when the supervisor used the writer under the target lock. The count includes aborted transactions. The longest wait (`max_wait_us`, `waiter`) and the longest hold (`max_held_us`, `holder`) can come from different transactions. All other times on that line describe the longest hold. The report also covers supervised `check` and `clippy` commands with `JATO_WHOLE_BUILDS=0`.

The phase times include starting the database transaction (`begin_us`), committing it, unlinking old objects and syncing. Local publication also measures claiming staged objects (`claim_us`), checking the entry and its size (`check_us`), adding the entry and objects (`insert_us`), linking output records in the index (`link_us`) and updating storage accounting (`storage_us`). These are partial measurements. A zero can mean the operation skipped a phase or returned before reaching its end. The separate `[state-links]` trace measures file preparation outside the lock.

Each steady sync also produces an `[index-sync]` line in the trace. The total `sync_us` includes the stale-reader check (`reader_check_us`, with `readers_cleared` slots reclaimed) and MDBX environment sync (`env_sync_us`). The `reason` field distinguishes an explicit request (`forced`), a previous attempt without confirmed success (`retry`), the commit limit (`commits`) and the time limit (`elapsed`). Environment sync includes lock acquisition and database work as well as storage I/O.

Starting with 0.22.53, `jato stats` gets the explanation of any required pre-existing target files in the transaction publishing the whole build. If a successful command could not be recorded, the recipe and the last skipped build get their explanations together. An overlapping Cargo command can still cause a separate `build_note` write.

A whole build publishes its executable metadata and any test selection hint in the same transaction as its manifest and cross-command seed. A test selection hint lets Jato identify Cargo fingerprints to recheck. It never establishes freshness on its own.

Jato tries a compiler and its wrappers before using a directory on a descriptor. It also probes C compiler path mapping options. Starting with 0.22.81, those answers follow the request's working directory and executable search path. Replacing a wrapper in place can cause a new probe even when the file size and modification time are unchanged. No cache cleanup is necessary.

The auxiliary table reserves up to 64 of its 4,096 entries for recently recorded compiler capability probes, alongside the existing 256 test selections. Look for `compiler_probe`, `compiler_mark`, `script_inputs` and `script_invalidate` in index writer timings to distinguish these operations.

Compiler plan refreshes, build script lookup updates and invalidations can share a write while a request from the same Cargo supervisor waits for the same index writer. The first request starts immediately. Each batch accepts up to 16 units and 1 MiB of encoded values and keys. Once a batch fills, the next request starts another batch immediately. An individual request over 1 MiB proceeds independently. A `[diag-rec]` line reports how many units shared a successful write. If a combined write fails, each worker retries its own updates independently.

Starting with 0.22.81, a repeated build-script hit can leave the previous diagnostic lookup in place. Jato verifies the script and matches the output directory, recipe, manifest key and relocated standard output. A different script record clears the previous association before restoring files. An actual script run still invalidates it before execution.

For publication, retirement and explicit garbage collection, `[index-trim]` breaks out time spent removing old variants of the same command (`variants_us`) and enforcing cache capacity (`capacity_us`). The two counts are `trimmed` and `evicted`. Those phases include all `unlinks` attempts. The `unlink_us` time counts only removals under the writer. The subset `deferred_unlinks` takes `deferred_unlink_us` outside the writer, excluded from `held_us`.

Starting with 0.22.78, `jato stats --json | jq .churn` groups capacity statistics by the same producers used in storage reports. Plain `jato stats` shows producers with evictions or repeat publications. Compare snapshots over the same interval. Each row has four cumulative counters.

| Field | What it counts |
|---|---|
| `published` | New entries inserted by that producer. An existing entry used again adds nothing. Remote imports have their own row. |
| `reasked_1h` | Local publications whose exact key was evicted for capacity at most an hour earlier. Each marker counts once. |
| `evicted` | Entries removed to enforce capacity, including explicit size trims. Older unlabelled entries appear under `unknown`. |
| `evicted_bytes` | Index charge released, including metadata. Shared objects count only when their last reference goes away. |

For a producer’s repeat fraction, divide the change in `reasked_1h` by the change in `published` when that denominator is positive. The one hour is the maximum age of the eviction at publication. The counters themselves accumulate across hours. Each of 65,536 marker buckets holds one full key. Another key in the same bucket can replace a marker and cause an undercount. Discarded variants and skipped lookups contribute no capacity eviction. A repeated command can have a new key even when its outputs are identical. For example, a linker may probe for libraries under a different temporary directory on each run. The older `counters.evicted_reasked_1h` combines all entries outside whole builds, including compiler probes, native tools and saved state. `counters.build_evicted_reasked_1h` covers whole builds. `counters.stored` covers Rust compilations only.

Compare `stored_bytes` with `limit_bytes`. The `artifact_bytes` field is the logical size before compression.

A publication that exceeds the budget reclaims enough space to fit. Jato then aims for 90% of the budget in batches of 64 entries. Starting with 0.22.73, `contended=true` means another writer held the lock when this command tried to acquire it. In that case, capacity trimming can also stop at an entry boundary once it has scheduled at least 64 files for removal. One entry can own hundreds of files. A large new entry or a smaller budget can also require more work to meet the hard limit. With `pending=true`, later publications continue toward 90%.

Explicit `jato gc` finishes the requested trim in one invocation and forces a sync. Automatic trims that remove fewer than 64 entries and attempt fewer than 64 unlinks in a single batch share the normal sync schedule. Larger trims and trims spread over multiple batches force a sync when they finish.

When Jato replaces a saved compiler session, it publishes the new session and retires the old one in one write. It checks the cache budget after accounting for files the two share and bytes the replacement frees. Ranked sessions keep their history and publish their source directory hint with the session.

Jato waits for the index transaction to commit before deleting files whose last reference went away. A rollback preserves the previous files. The writer keeps its lock until the names are gone so another build cannot claim the same file in the meantime.

On Linux, Jato keeps a bounded number of old files open until it releases the writer lock. Other builds can publish while the kernel reclaims those files. With a soft limit of at least 1,024 descriptors, Jato keeps up to 64 files per write and stops at descriptor 512. With 256 to 1,023 descriptors, it keeps up to 16 and stops at descriptor 128. It skips this step below 256 and stops at the first open error. In `[index-trim]`, `deferred_closes` counts the handles and `close_us` measures their closing time after the lock was released. That time is separate from `held_us`, `unlink_us` and `deferred_unlink_us`.

A whole build and the lookup that lets a different Cargo command start from it are published in the same transaction. Retiring the build also removes its lookup. This saves a second wait for the writer and closes a race in which a concurrent eviction could leave a lookup for a missing build.

For an edit that Jato can continue in place, the target report now separates work before Cargo starts. The `continuing in-place` line times input comparison, selection, profile locking, target prerequisites, retained output checks, stale output cleanup and diagnostic plan adoption. `outputs` includes the outputs being left out. `output_hashed_bytes` is the number of bytes Jato hashed to verify retained outputs. Hard links to the same large file share a cold read. Each path must still match its expected permissions and digest. If an output check fails, look for `in-place validation failed`.

An `incremental sweep` line shows when automatic target cleanup ran. `scan_ms` covers discovery, size estimates and candidate selection. `reclaim_ms` covers checking session locks, measuring candidates during removal and deleting idle state. The reclaimed and remaining sizes count allocated file blocks. Cloned files can share extents, so the change in free space can be smaller.

Starting with 0.22.80 a periodic sweep can leave eligible sessions for the next interval. After 250 ms spent on reclamation and at least one removal it finishes the current crate and checks free space on the target filesystem. If the reserve is satisfied it can report `deferred=true`. All remaining directories still count towards usage. One slow crate or the scan itself can take longer. Low or unknown free space, `JATO_SWEEP_INTERVAL=0` and explicit `jato sweep` keep the full pass. During a busy Cargo build, a session can only be removed if its own lock still names a file the sweep has locked. A locked directory that exceeds both age and size limits counts once in the sweep report.

If a build takes a long time to return after Cargo prints `Finished`, save `jato why --target-dir DIR` immediately. Each supervised Cargo pass has an `after Cargo` line in the report and in `JATO_LOG`. The interval `post_cargo_ms` starts when Jato collects Cargo’s exit status. It excludes any time between the printed message and that point. An exact restore skips Cargo and has no such line.

The phase times in milliseconds are consecutive. `join_recorders_ms` includes waiting for unfinished compiler requests, `observer_ms` closes observation and `profile_lock_ms` covers acquiring Cargo’s profile locks. `verify_ms` covers checking the result and releasing buffered output. `flush_stores_ms` closes the compiler stores. `prepare_exec_ms` prepares direct execution and `publish_build_ms` includes recording the whole build. `sweep_ms` and `settle_ms` cover target cleanup and final cache bookkeeping. A pass can end early or skip phases. Writer timings can overlap these intervals and one another.

Starting with 0.22.46, compiler stores with pending bookkeeping for the same index share a writer transaction when a Cargo pass ends. A batch holds up to 64 stores and 1,024 queued updates. A larger individual store flushes alone. The target report gives the number of stores with pending work (`flush_pending`), batches attempted (`flush_batches`), time acquiring their writers (`flush_wait_ms`) and failed batches (`flush_failed_batches`). Failed batches keep their updates for individual retries. Writer acquisition time is included in `flush_stores_ms`, which also covers commits, retries and closing the stores.

Starting with 0.22.56, `flush_skipped_recency_batches` counts batches that only needed to refresh last-use times and found the writer busy. A later hit can refresh those times. Until then the entry can look older for eviction. Batches with run markers or other required updates still wait for the writer.

Since 0.22.77 a busy machine can keep the previous compiler session when an optional renewal would wait for another index writer. The default 600-second interval allows this between 10 and 20 minutes of age. Later eligible compilations try again. The first save, ranked sessions and immediate renewals still run as before. `jato stats --json` counts these deferrals in `counters.state_renewal_deferred`. The current target keeps rustc’s local incremental state throughout.

When `join_recorders_ms` is large, look in `JATO_LOG` for the last `unit recording` and `state recording` lines. A compiler can finish recording its outputs and still be saving incremental state for another checkout. Recorders overlap, so adding their times can overstate the wait.

One checkout at a time saves incremental state for a given compiler recipe by default. Other checkouts finish without waiting for it. Each still records its own compilation result. With accelerated variants, distinct observations can be saved independently. A failed save leaves a later compilation free to try again.

For saved state, `[state-links]` counts distinct temporary objects, successful links and workers. Its `link_us` is the time in microseconds spent preparing links before requesting the writer, included in `publish_ms` on the `state recording` line. Jato uses up to four workers for large batches. It removes the private names during `cleanup_ms`, after releasing the writer.

For a saved session, `lookup_ms` covers checking earlier records and `scan_ms` covers finding the session and its files. `tables_ms` measures staging compressed compiler tables and `work_products_ms` measures staging the other files. `files` and `bytes` describe the whole session before compression, `read` counts files sent to staging and `temps` counts private files retained for publication. The remaining phases cover preparing the manifest, publishing it and releasing staging files.

When `publish_build_ms` is large, look for `whole-build recording record_ms=` in the target report or `JATO_LOG`. The log also gives `unit recording` times for individual compiler jobs. The fields run in order and stop at the last phase reached.

| Field | Work measured |
| --- | --- |
| `inputs_ms` | Check observations and decide which inputs and outputs belong to the record. |
| `output_lookup_ms` | Find outputs already covered by a compiler and names that share an inode. |
| `stage_ms` | Read remaining files, scan their contents for paths, and prepare missing objects. |
| `prepare_ms` | Assemble the manifest and prepare diagnostic and test plans. |
| `publish_ms` | Encode and publish the record, including writer waits and any retries after eviction. |
| `cleanup_ms` | Save local build hints and release staging files. |

`outputs` counts output paths under consideration. Of those, `read` needed a file read and `temps` needed a private staging file on the first attempt. An existing raw or compressed object can satisfy a read without creating a temporary file. When several outputs have identical bytes, workers can share a staging file once they know the digest. The cache limit charges each new object once, even if another command staged the same bytes. Each output retains its own path, encoding and permissions. A retry after eviction still takes a new copy and verifies it against the recorded digest.

Staging workers spread temporary files across up to 256 directories so concurrent builders can create and remove files independently. The rotating cache sweep checks these directories for temporary files left behind for two hours. Disk samples count published object directories only.

Local publishers can hard-link complete staging files into vacant object paths before requesting the writer. Under the lock, Jato checks whether another writer adopted the object and verifies the file identity before indexing it. A missing link or a filesystem without hard links falls back to a locked rename. Normal publication reserves a rotating cleanup scan at most once per second per cache by default. The scan runs outside the writer lock. Cleanup rechecks at most 64 deletion candidates under the lock and defers if another writer is busy.

### Private scratch caches on Linux

When you set `JATO_CACHE_DIR` inside your own private `TMPDIR`, Jato registers that cache the next time it opens it. The default idle lifetime is seven days. Set `JATO_SCRATCH_MAX_AGE` in seconds on first use to choose a different lifetime, or `0` to keep this cache out of idle expiry. The cache directory must belong to you and share a filesystem with your private `TMPDIR`. The filesystem must support hard links.

Supervised builds sharing that `TMPDIR` check for expired caches at most once every five minutes. Each pass evicts up to 64 entries from one idle cache and unlinks the indexed objects whose last reference it removed. Jato checks the identities of the cache index and object directory and requires exclusive use of the index. User files, cache settings, Cargo target directories and their executables stay in place.

Run `jato sweep --dry-run --json` from your usual cache to see candidate paths and their last recorded object sizes in `scratch_caches`. A preview reads registration records, so an interrupted writer can leave an older estimate. A live `jato sweep` checks the current index and finishes the outstanding batches. The **Scratch** line in `jato stats` for the cache that ran maintenance reports entries retired and object bytes unlinked. Filesystem space recovered depends on hard links, shared extents and compression.

### Build servers & remote caches

- **Filesystem choice:** Keep `JATO_CACHE_DIR` and your checkouts on **Btrfs** or **XFS** with reflinks enabled for instant zero-copy restores and shared disk extents. On **ext4** servers with plenty of RAM, set `jato memory 64GiB` to keep hot objects uncompressed in the Linux page cache for multi-GB/s restores.
- **Remote / shared cache:** Share verified builds across CI runners or build machines via `file:///mnt/shared-cache` or `http://cache.internal:8080/jato` (`jato remote <URL>` or `JATO_REMOTE`). Every fetched manifest, detail, input, and object stream is cryptographically verified with BLAKE3 before local adoption; network errors fall back transparently to local builds.

### Key environment variables

| Variable | Default | Purpose |
| --- | --- | --- |
| `JATO_CACHE_DIR` | `$XDG_CACHE_HOME/jato` | Local cache directory |
| `JATO_MAX_SIZE` | Auto (disk-scaled) | Cache budget when unset via `jato limit` |
| `JATO_MIN_FREE` | `5%` (up to `50GiB`) | Filesystem free-space headroom preserved during eviction (`0` disables) |
| `JATO_STAMPS_MB` | Auto (`128`–`512`) | Size in MiB of fixed lock-free `stamps-v3.cache` (auto-scaled from host RAM) |
| `JATO_ACCELERATE` | Off | Set `1` for observed incremental variants, cross-command seed selection and additional native tools |
| `JATO_STATE_MIN_MS` | `500` | Min compile time (ms) to save incremental state (external `CARGO_HOME` crates always skip) |
| `JATO_KEEP_FOR` | `600` | Seconds to keep the default incremental session before renewing it. A busy host can defer a contested renewal for up to one additional interval, capped at 600 seconds. Set `0` to save every eligible compilation, including concurrent ones |
| `JATO_RA_MAX_WORKTREES` | `6` | Max worktrees per shared `rust-analyzer` backend before sharding (`0` = unlimited) |
| `JATO_MEMORY` | `0` | Uncompressed hot-object RAM budget on non-cloning filesystems |
| `JATO_JOBS` | CPU count | Machine-wide concurrent compiler slot cap (`0` = unlimited) |
| `JATO_LOAD_AWARE` | `0` (opt-in) | Set `1` on Linux to scale compiler & linker slots + `mold` threads under 10 s CPU/I/O/memory PSI stall pressure (floor `(limit/4).clamp(2, 16)`) |
| `JATO_DIRECT_TEST` | Enabled | Set `0` to disable direct Cargo-free single-target `jato test` (`BuildPlan`) |
| `JATO_KEEP_INCREMENTAL` | `1` | Newest `<crate>-<hash>` incremental dirs kept per crate past grace (`0` disables) |
| `JATO_INCREMENTAL_GRACE` | `3600` | Minimum age (seconds) before an excess incremental dir may be swept |
| `JATO_INCREMENTAL_MAX_AGE` | `43200` (12 h) | Max idle seconds before even a crate's newest incremental dir is reclaimed (`0` disables) |
| `JATO_TARGET_INCREMENTAL_MAX_BYTES` | `2GiB` | Per-target byte budget for `incremental/` across profiles (`0` disables) |
| `JATO_RA_INCREMENTAL_MAX_BYTES` | `1GiB` | Per-target byte budget for `incremental/` inside `<cache>-ra-targets/` (`0` disables) |
| `JATO_DIAG_VERDICT_CACHE` | Enabled | Set `0` to re-run direct `rustc`/`clippy` on selected crates without reusing cached verdicts |
| `JATO_TEST_BACKOFF` | `86400` (24 h) | Seconds to skip observation after a structural miss (`0` disables). A transient side effect has a separate ten-minute hint for the exact recipe. |
| `JATO_RA_TARGET_MAX_AGE` | `259200` (3 d) | Idle expiry (seconds) for abandoned shared analyzer targets (`0` disables) |
| `JATO_RA_IDLE_SECS` | `1800` | Idle timeout before hibernating a shared `rust-analyzer` backend |
| `JATO_RA_CHECK_ON_SAVE` | Enabled | Set `0` to disable background Cargo check-on-save in shared analyzer clients |
| `JATO_CACHE_TESTS` | Enabled | Set `0` to run test binaries live without observing or caching test results. Keeps build reuse and parallel execution. |
| `JATO_PARALLEL_TESTS` | Auto | Max concurrent test binaries (`0`/`1` runs serially; also configurable in `[workspace.metadata.jato]`) |
| `JATO_CACHE_SCRIPTS` | Enabled | Set `0` to disable build-script caching |
| `JATO_TOOLS` | Enabled | Set `0` to disable C/C++/asm compiler caching inside build scripts |
| `JATO_WHOLE_BUILDS` | Enabled | Set `0` to reuse single compilations only |
| `JATO_SAVED_STATE` | Enabled | Set `0` to skip storing/restoring `rustc` incremental state snapshots |
| `JATO_MOUNT` | Enabled | Set `0` to disable mount-namespace target canonicalization |
| `JATO_EARLY_RECHECK` | Enabled | Set `0` to disable rechecking unverified fingerprints during Cargo test selection. Final checks still apply. |
| `JATO_NOTES` | Enabled | Set `0` to observe every file call via kernel only (no `LD_PRELOAD` shim) |
| `JATO_KEY_ENV` | — | Comma-separated env vars that a proc macro reads outside normal Cargo tracking |
| `JATO_REMOTE` | — | Remote cache URL (`file://...` or `http://...`) |
| `JATO_REMOTE_READONLY` | `0` | Set `1` to pull from remote cache without pushing |
| `JATO_REMOTE_TOKEN` | — | Bearer token for HTTP remote caches |
| `JATO_LOG` | — | `debug` (stderr) or `/abs/path` to trace every cache hit, miss, and invalidation |
| `JATO_DISABLE` | `0` | Set `1` to bypass Jato and invoke Cargo / `rustc` directly |

Run `jato --help` for the complete list of commands and options.

---

## Platform Support & License

- **Linux (`x86_64`, `aarch64`, kernel 5.5+):** Full observation, whole-build caching, build-script & test caching, mount canonicalization, and shared `rust-analyzer` daemon.
- **macOS / other platforms:** Commands pass straight through to Cargo unchanged.
- **License:** MIT (vendored `libmdbx` under `third_party/libmdbx/` is licensed under Apache-2.0).
