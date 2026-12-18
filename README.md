<h1 align="center"><img src="docs/assets/jato-logo.svg" alt="Jato" width="567"></h1>

<p align="center"><strong>Cache whole Rust builds, run tests in parallel, and share rust-analyzer.</strong></p>

Jato works with Cargo on Linux. Each Git worktree keeps its own `target/`, but you can reuse builds across worktrees. Editors and coding agents can also share one rust-analyzer process for the same repository.

## When is Jato useful?

[Cargo](https://doc.rust-lang.org/cargo/reference/build-cache.html) already reuses what’s in `target/`. A fresh checkout starts without those files. [Kache](https://github.com/kunobi-ninja/kache) shares compiler results across checkouts and can bring prebuilt dependencies into a new `target/`. Cargo still works out what to build.

Jato also remembers **the whole Cargo command**. Run `jato check` in one worktree, then repeat it in another. If the inputs match, Jato can restore the files and replay the warnings without starting Cargo.

If the build for `run`, `test` or `bench` fails, Jato reports the complete diagnostics, including Cargo JSON output. Long streams spill to a private temporary file. The cache keeps up to 8 MiB of combined stdout and stderr for a build, compiler or build script.

A direct `run` or single-target `test` shows compiler warnings from the verified build, even with `-q`. Jato follows Cargo’s `--color`, `CARGO_TERM_COLOR` and `term.color` settings when displaying saved diagnostics. If a change in quiet mode would add or suppress a message, or a plain warning needs colour, Jato keeps the verified files and lets Cargo report the build again.

If you’ve edited a crate, Jato can restore the parts that still match and let Cargo decide what to rebuild. It tracks what each step reads, including files opened by procedural macros and C headers used by build scripts. The observation library also reports symbolic link lookups, including ones that fail. This lets the program keep running while Jato checks the names. If a file note is incomplete, Jato skips caching each command that could have relied on it. If a warm build is missing a library, Jato can verify the rest of the target and ask Cargo to remake just the affected units. Two compilers can try to create the same temporary directory. Jato keeps the build when it sees one create and remove the directory and the other try the same name while it exists. A later build still checks that the name is absent, including both spellings when a temporary directory sits above the workspace.

If an object is missing before that restore starts, Jato checks for another usable build of the same command.

On Linux, Jato keeps the compiler’s original paths when a target-relative argument contains `..`. A search such as `-Lnative=/work/target/../native` then finds the same libraries as plain Cargo, even with target mounting enabled. This also keeps a relative `--out-dir target/../dest` in the same place as a standalone rustc invocation.

The same applies when a relative symbolic link below the target leads above it. That covers a linked search or output directory, a chain of links, a dangling link, an `--extern` path, and a library link inside a searched directory, such as one a build script creates in `OUT_DIR`. Jato follows each such path one component at a time and lists each searched or written directory once per compilation. A link that stays inside the target, such as `libfoo.so -> libfoo.so.1`, still allows mounting.

Where Jato can mount the target directory for a compiler, the compiler is not told where the directory really is. A crate that includes a file its build script generated, or that uses a procedural macro, then gives the same result in every checkout and target directory, and a second worktree takes it from the cache. This covers the crates Cargo downloads; a crate of your own checkout that runs a macro is still compiled once per checkout. A crate whose output keeps the directory’s name, such as one that stores `env!("OUT_DIR")` in a constant, is compiled a second time where the directory is, once, and at its real location from then on. Such a crate’s first compilation holds back what the compiler says until its output has been examined, so crates that depend on it start later than under plain Cargo. Results recorded by earlier versions, or with the directory’s real name, stay tied to the target directory they were made in and are used there. `JATO_HIDE=0` restores the earlier behaviour, as does `JATO_MOUNT=0`.

When you switch Cargo commands in one target directory, Jato can keep verified files from the previous command. If its latest cache entry was evicted, Jato checks the target’s recent history for an earlier result that still matches.

From 0.22.260, if another command replaced a library in that target, Jato can ask Cargo to remake the library and the units that read it. Jato checks the rest of the build in place. When a dependency has the same bytes and a later timestamp, Jato can also keep Cargo from recompiling a chain of verified libraries just because the dependency now looks newer. See [the upgrade notes](docs/upgrading.md) for a measured example and the messages in `jato why`.

When a check of the existing target fails, `jato why` identifies Cargo’s saved build-script output as `script_stdout`, `script_stderr`, `script_root` or `script_timestamp`. `output_change=marked_contents` means the file still differed after substituting paths for the current checkout.

From 0.22.266, Jato can check the inputs of a whole build in parallel from 512 recorded inputs. It checks the workspace first so an edit can rule out a hit early. Below 2,048 inputs it uses at most four readers including the calling thread. Larger builds can use up to 24. If a helper cannot start, the remaining readers still check every range needed for a hit.

From 0.22.269, when the target directory is on Linux Btrfs, Jato reads the kernel’s coarse clock instead of creating a temporary file to get the restore time. It sets the files it restores to one nanosecond before that tick, sampled before it checks inputs. Cargo can then see an edit made during the restore or immediately afterwards.

For builds that read thousands of files, Jato classifies each observed path once. It reuses that classification when checking inputs in parallel and when writing the final record. It reuses a buffer for file names reported by the kernel and checks every path, including repeated link probes.

A watched program waits its turn for every file call the kernel reports to Jato, and tells Jato of the rest itself without waiting. From 0.22.255 three kinds of call that were reported are told instead: the names rustc asks about on the way to each library it is given, the length Cargo and rustc ask of a file they have just opened, and Cargo’s repeated reads of a crate’s freshness record. A compilation with 150 libraries is asked about 390 calls instead of 3,300, and Cargo’s check of a 159-crate workspace about 440 instead of 24,000. `jato stats` shows both counts under `Watching`.

Cargo keeps a freshness record for every unit it builds, and trusts it by its time. From 0.22.256 a recorded build holds such a record only together with what the unit’s compiler wrote. Before, a check that had rested on Clippy’s build could keep Cargo’s records of Clippy’s compilations after dropping the compilations, and put them back later with a new time: `jato clippy` could then stay silent about an edit that only `jato check` had seen. Whole builds recorded by earlier versions are not used again; compilations are still answered from the cache. Check, build, Clippy and a test build that follow one another now also rest on each other where a build script made a directory in the target for a Cargo of its own, so that each is recorded and found again.

From 0.22.275, a package test can leave another command’s library and its Cargo freshness records in place after a build script input changes. This requires a verified target and a library that needs no rebuilding. Putting the test back in an empty target still leaves out unrelated libraries. If the test depends on a library, it gets the compiler output it used. The workspace’s extra copy beside the final programs and the corresponding `.d` file stay out unless the command used them. Jato learns whole builds again after this upgrade.

If a test needs to rerun a build script and up to 16 files are missing from an earlier command, Jato checks which packages need them. It can leave an unused library out and keep the other verified files in place. A missing compiler output also rules out the units that consumed it. A changed file, a symlink or a dependency of the test prevents this shortcut.

Commands that follow one another in one target directory rest on each other’s builds. From 0.22.259 a build script that has to run again no longer has everything made again that the command took over from another: Cargo makes again what the script has a say in, and what it did not ask about of the other command’s goes out of the record. On a workspace of 158 packages, a one-file edit after tests, Clippy and other packages’ tests in one target had 508 of 680 compilations made again and 103 build scripts run again, for one script whose archive was no longer the one the record held: 4 and one now. The record written after an edit to a file that another command’s build script reads holds now, where the same command again used to build again.

After `jato check --workspace`, a `jato check -p app` can keep a smaller record when Cargo finds the package fresh. The same applies to build, Clippy and test. An edit to a module used only by another package can then leave the app’s record valid. The workspace keeps its files on disk. Restoring the app in an empty target leaves out the other package’s files and freshness records. The app still gets its dependencies, including any files it uses under a second name. Jato still checks files Cargo asked about for the app, including other packages’ library roots. This shortcut needs a complete build with no recorded removals. From 0.22.264 it also works with build scripts when Jato can match each program and its generated files to one run and see which saved directives Cargo used. If a script started its own Cargo, or only printed directives, Jato can keep the larger record.

If a script reads a file from a different script’s output directory, the smaller build could once restore an answer after the file was gone. Jato now declines to store a whole build when it sees that dependency. The individual compiler results are still usable. After upgrading to 0.22.264, keep your target and cache. Jato learns whole builds again as you use them.

A build script may start a Cargo of its own in the target directory. From 0.22.257 a build is recorded where such Cargos link several large programs: one build may read 2 GiB of files they remove before writing them again, where it was 128 MiB. A record made after a script ran again holds in its own target, and a script that runs again no longer has compilations made again that read another script’s file with the same bytes. On a workspace of 158 packages with four such scripts, a repeated `jato check --workspace` with nothing changed takes 0.4 s where every one took 100 to 133 s, and an edit to a crate the nested builds compile has nine units of the outer build compiled instead of 515. From 0.22.258 a script that runs again because a crate its Cargo compiles has changed finds what that Cargo compiled before, where the build goes on in the target directory it was made in: the Cargo compiles the changed crate and what is made from it. An edit to a crate the nested builds compile takes 130 s there against Cargo’s 127 s at the same time, where 0.22.257 took 265 s against 113 s. That holds straight after the first build in a new target directory too, and where several scripts each start a Cargo in a directory of their own. A test build, an empty target and another checkout still have that Cargo ask for all of its compilations again, answered from the cache.

For small files opened for update, such as Zig’s native compiler indexes, Jato shares a 32 MiB read allowance across the build. Each file must be at most 128 KiB and stay unchanged for the build to be put back whole later. Scripts can share the initial digest of a file larger than 4 KiB. Jato reopens it without following links, checks its identity each time and reads its contents again after the tool finishes. `shared_initial` counts saved reads.

If a final whole-build comparison of a file larger than 4 KiB no longer fits, Jato can charge the entire read to a separate 16 MiB reserve. Initial reads and script checks use only the shared allowance. `jato why` reports usage separately as `reserved_bytes` and `overflow_bytes`. Failed attempts count too.

If a build script reads an archive in `OUT_DIR` and then renames a replacement over it or truncates it, Jato checks the old and new contents and permissions. When the archive changes, Jato can keep unrelated compilations and have the script run again with the file in place. Another reader or a second link to the file can prevent recording. When switching from check to Clippy with `--no-deps`, Jato can keep verified rustc dependencies and still recheck which packages need linting. If Cargo rebuilds a library and skips a test that used its old contents, Jato can record the new build and leave the old test executable on disk. When using a previous build to start an empty target, Jato leaves a file absent if a build script checked for it before creating it. A partial restore cannot replace an unexpected file at a path the script originally found missing.

In an unchanged target, Cargo can keep the script’s result after Jato verifies its run marker and replacement file. Once Cargo has accepted those files, Jato can answer an identical command in place while all inputs and outputs still match. When switching between Clippy and check, it can replace Cargo’s own compiler cache if that file alone differs and its contents match the last recorded build here. A script or compiler that uses this file as an input rules that out. If only the published executable disappears, Cargo can publish the compiler’s intact copy again.

Cargo runs a build script again after a change of workspace or target location. A script can turn a directory name into a feature flag without printing the name itself. Jato can still reuse unrelated compilations.

With a recent Cargo, each library has an output directory of its own. rustc lists the directory of every transitive dependency before it reads the source, often while that dependency is still compiling. From 0.22.290, Jato no longer treats that scan as an input, as it already did for Cargo’s shared `deps` directory. Versions from 0.22.272 could decline to store such a build with “changed while the build ran (… listing -> listing)” or “a compiler listed an uncertain output directory”, and could miss a compilation with “the entries of … changed”. Jato still checks every library the compiler opens and the names a procedural macro lists. You can keep the cache.

From 0.22.278, a whole build rechecks the names a compiler or procedural macro listed in a dependency’s output directory or in `OUT_DIR`. Jato can restore a missing directory when the recorded outputs supply the entire listing. If you relied on a macro that lists compiler outputs and files there changed, repeat the command in a fresh target. Earlier whole builds are retired automatically. You can keep the cache.

When a build script runs Cargo inside its target, the nested Cargo can clear an output directory and fill it again. Jato checks which compiler supplied the files and whether it finished before the next one listed them. If the nested Cargo replaces a warning file without reading it, Jato can keep the rest of the build and run that script again.

Jato 0.22.272 checks files that rustc and procedural macros read in library search directories (`-L`). Older versions could reuse a Rust library after its bundled static archive or included source changed. They could also miss a change in the names a macro listed. If earlier builds may have produced stale output, repeat the affected commands in a fresh target directory after upgrading. You can keep your Jato cache. This matters especially with `JATO_WHOLE_BUILDS=0`, where Cargo may consider the old files fresh.

In the dependency files (`.d`) that rustc writes beside its outputs, the Make rules now name the files in Cargo’s target directory. This includes rules rustc leaves behind on a type or link error, even when it never finishes the library or program. The compiler still sees a stable directory when it needs one for incremental compilation. Jato preserves source names, escaping and environment values, including literal mentions of that stable directory. For standalone rustc, Jato keeps the requested directory when a custom filename or a link makes rewriting unsafe. The new record version can cause a one-time miss.

If two checkouts have used the same target, repeating a command can now keep the last script result that Cargo confirmed in the current checkout. Jato checks the command, its inputs and the files in place. This prevents two older results from taking turns replacing the program and its warnings. Use separate targets for active checkouts so they can build independently.

If a script checked for a file before creating it, Cargo gets the first chance to accept that file on the next build. That next build can include a Rust edit or a switch from `jato check` to `jato build`. If Cargo reads the unchanged run marker and keeps the file directly under `OUT_DIR`, the first repeat can be a hit. Changing features can start a new script, which needs its own confirmation. Later Rust edits can retain that confirmation in the same target. When you replace or move Jato, Cargo verifies the script’s result again before Jato uses that confirmation. Jato checks the script, its inputs, its outputs and Cargo’s run markers. For a large build with confirmed outputs in the current target, `jato why` says when Jato verified the workspace and those outputs in one pass. Files under one Cargo profile share a single lock name, even in large generated trees. A fresh target still needs to satisfy the original check. On Linux, Jato can reject links in any component of a generated path with a single lookup.

A compiler can list a directory under `OUT_DIR` that one script just filled with regular files. For instance, `rustc` can search it for native libraries and a procedural macro can enumerate it. Jato checks that the script supplied every observed name and type before the first compiler started. A restore needs the same starting point. If the script created the directory, it must be absent. If the script found an empty directory, it must still be empty with the same permissions. If it read an old archive or object and replaced it with an identical file, the old file must also be there with its recorded contents and permissions. To reuse a build already in place, Jato checks the permissions and every output. Extra names prevent reuse.

A script can list an output directory, remove it and put the same files back. Jato checks the old directory mode, names and file contents before reusing that build. If a compiler makes an object and an archiver reads it, the compiler must have finished first and the file must still match what it wrote.

When a build script creates directories outside the checkout and target, Cargo can keep the script’s work in the same target. Jato checks each directory’s identity, permissions, entry names and types, along with the generated files. Every script that tried to create the directory keeps the condition. A different target still needs its own run.

When you repeat a build or test in the same target, Jato can check the run marker once for generated headers in the same directory. It still verifies each file, its permissions and its parent directories before using the build.

A cached script at the same location can supply generated files to a later compiler. Jato remembers whether the script found a file missing or replaced an existing file in `OUT_DIR`. In the latter case, replay requires the original contents, permissions and single link. The replacement must still match what the compiler read.

When the script lists a directory, adding or removing an entry can rerun that script. Jato can save the updated build for the next edit. It can also verify an existing object that an assembler checked before replacing. A change to the old object prevents reuse even if its size stays the same. If two writes can share a timestamp, Jato checks the old bytes while the writer is stopped. That check belongs to the individual replacement. Native tool commands keep the full output filename. A different generated object name can change a wrapper's output or exit status. When a build script starts Cargo, its reads still belong to the script with script caching disabled.

If a build script runs Cargo in a second target directory, Jato can reuse a warm build even when the inner Cargo rewrites a fingerprint with identical contents. This also works for a build script executable recreated by Cargo and an object a native linker reads and replaces. Jato checks the original file, including permissions and link count, and keeps it as an input. An edit to the calling application can leave the script and its embedded program in place. If the script created the inner target, Jato checks its directories under the inner profile locks and asks Cargo to confirm the first repeat. It can then reuse that build in place while the observed inputs and outputs match.

On Btrfs and XFS, Jato shares large files with the cache when the filesystem supports it. It can save small new compiler outputs directly from memory to avoid waiting for disk writes. For a newly linked program between 1 and 16 MiB, Jato can ask Linux to start writing the file while it checks inputs. Jato still verifies the program when it saves it.

The first check in a new cache can use up to four readers for large inputs such as the compiler’s shared libraries. They share a file descriptor. When a file ends just past a power of two, one reader handles the short tail before all readers share the larger part. Only one file per process uses extra readers at a time.

For large binary outputs, the same readers can also check for embedded workspace and target paths. They compare the bytes on both sides of each boundary before allowing reuse in another checkout.

| Task | How Jato helps |
| --- | --- |
| Check an edit | `jato diag` can run rustc or Clippy directly in a separate directory while a build uses `target/`. Focused checks can skip unrelated crates while verifying the full dependency chain. When Cargo has to check a package, Jato can learn missing local patches, path dependencies and workspace libraries with build scripts in the same pass. A bindings generator can watch Cargo’s target triple without requiring the caller to set `TARGET`. |
| Run a test suite | `jato test` can run test binaries in parallel and reuse passing results. A change to a fixture can invalidate even a test that only checked whether it existed. Jato never caches tests that use the network. |
| Repeat a focused test | After a Rust edit, Jato can rebuild just the affected crates without waiting for Cargo’s build lock. |
| Navigate code | With `jato rust-analyzer`, terminal queries can see unsaved edits in your editor. |
| Run several agents at once | Jato limits how many compilers run across builds using the same local cache. When one compilation finishes, waiting Linux builds can check and restore the result in parallel, even during cache cleanup. Each build checks its own inputs, including files read by macros. If lookup shows that two checkouts have different versions of a C header, their native compilers can proceed independently. Compilers finishing together can also share an index write for their incremental state. |

## Install

Building from source requires Rust 1.89 or newer and a C compiler.

```sh
cargo install --locked --git https://github.com/benmyles/jato
```

[Linux binaries](https://github.com/benmyles/jato/releases/latest) are available for x86_64 and ARM64 with glibc 2.35 or newer. Verify the archive against `SHA256SUMS`, then put the `jato` executable on your `PATH`. Release archives come from a tested Git tag. A push to `main` can be ahead of the latest binary release.

For a shared Linux account, run `./scripts/install-bin` or `just install` in a Jato checkout. The installer builds first, then lets Cargo publish the new version without the network, so that the registry index stays as it is under builds that are running. Running builds and tests keep their own Jato executable. New commands pick up the update. See [shared-account upgrades](docs/upgrading.md#shared-account-upgrades-in-022220) to keep one version across a sequence of commands.

See the [upgrade notes](docs/upgrading.md) for changes that may require repeating a check.

## Usage

Replace `cargo` with `jato` and keep your usual flags.

```sh
jato check --workspace
jato build --release
jato test
jato clippy --all-targets -- -D warnings
jato run
```

`jato run` can launch an up-to-date binary directly. Your program runs every time. To run every test even if Jato has a saved result, use `JATO_CACHE_TESTS=0 jato test`.

If one test uses the network, Jato may run the full test binary without observing it for 24 hours. A focused run such as `jato test --test mixed pure` can still record and reuse a passing result. Each nonempty leading test filter has its own backoff. Empty filters and calls that start with a test flag share the whole binary’s backoff.

From the workspace root, `jato run` and `jato run -q` can recompile a binary directly after you edit its source, existing modules or files it includes with `include_str!` or `include_bytes!`. This works for `src/main.rs`, `src/bin/tool.rs`, `src/bin/tool/main.rs` and custom `[[bin]]` paths inside the package. In a package with several binaries, use `jato run -p app --bin tool` or set `default-run` in `Cargo.toml`.

At normal verbosity, Jato shows `Compiling`, `Finished` and `Running` together once it has verified and published the edited program. Cargo takes over if the edit produces a diagnostic or Jato cannot reproduce Cargo’s display for the current terminal or pipe.

Jato needs a recorded native dev build in the same target directory with verified local libraries. You can edit or undo changes across up to 64 files inside the package that only this binary used. Jato compares each edit with the recorded build. Cargo handles shared inputs, added or removed dependencies, ambiguous selections, build scripts, procedural macros and custom runners. A repeat without an edit lets Cargo warm the cache again.

Between direct edits, Jato keeps the compiler’s library links only when every name and destination still matches the verified build. On Linux it can exchange each executable with its staged replacement, updating the public binary last. Filesystems without exchange support use ordinary rename.

```sh
jato watch                # On save, check the edited package first, then the workspace
jato watch --watch ../schemas  # Follow edits and replacements of an external directory
jato diag src/lib.rs      # Check a saved edit once, or add --clippy for lints
jato diag --timeout 30    # Stop a slow check and report incomplete verification
jato def src/lib.rs:42:12 # Find a definition by file, line and column
jato why                  # See what Jato reused or why it rebuilt
jato stats                # Check cache hits, replacements and disk usage
```

After a source edit, switching between Clippy and a regular build can reuse unchanged dependencies even when Cargo has refreshed `.rustc_info.json`. Jato leaves the active file in place after checking it against the last recorded command and verifying every retained output.

If verbose Cargo reports a missing fingerprint on a warm target, check `jato why`. It tells you when Jato asked Cargo to recheck the file and how many markers it could verify.

`jato why` shows the latest command started in this workspace. Use `jato why --target-dir DIR` for the last supervised build in a particular target directory. Overlapping commands keep separate reports. On Linux, Jato can start the next report in an idle file after its last reader and writer have finished. It checks the file’s identity and takes an exclusive lock before clearing any text.

Run `jato diag` without a file list to check Rust edits from Git. If you remove a module, move it to another package or redirect a source symlink, Jato checks all targets of the affected packages. A source directory named `target` is included unless it carries a cache directory tag. This can catch references to the old module in a test. An explicit directory must contain Rust files. For a linked module, pass its path in the importing package to check that package.

If a build script starts another Cargo, its compilers can still hit the cache. Jato learns the profile and features for direct checks, tests and launches from the Cargo command you requested. A later check of a package built only by the script needs Cargo once. A library built for a script or procedural macro can have different settings from the target library. If the previous link could be for either one, Jato asks Cargo for the target check.

You can prebuild tests with `jato test --no-run` and then set `RUST_LOG` when you run them. A change to runtime logging alone keeps the build reusable. Jato checks the new value for cached test runs and for builds that use `env!`, `option_env!` or `cargo:rerun-if-env-changed=RUST_LOG`. It also checks when a caller overrides a compiler variable that Cargo supplied through `[env]`. For environment reads inside a procedural macro, declare the variable in `JATO_KEY_ENV`.

If you set both `CARGO_PROFILE_DEV_DEBUG=0` and `CARGO_PROFILE_TEST_DEBUG=0`, a `jato test --no-run` build can also prepare file diagnostics for unit tests. The two environment values must match exactly. A test profile defined in a manifest or Cargo configuration still needs a separate check.

A procedural macro can turn the compiler's working directory or a Cargo path into a value without opening a file or embedding the path. When the compiler reads a shared library from the build, Jato keeps that result at its original checkout and target. This also covers macros re-exported through another library. Repeats at the original locations still reuse results.

`CARGO_PRIMARY_PACKAGE` can change when a crate becomes a dependency or gets selected explicitly. On a change of command or a new package plan, Jato asks Cargo to revisit compilations that read the marker or load a local shared library. Those compilations may hit once Cargo supplies the new environment. If you prebuild tests with `--message-format=short` and later run them with the default format, Jato can keep dependencies from that prebuild even when one package reads the marker. It checks the files in the target before choosing between them and an older build from another checkout.

For an integration test that starts a program through `CARGO_BIN_EXE_*`, Jato checks which executable Cargo supplied for that selection. Switching dependency features can change the program at the same path. If the matching binary plan is missing, Cargo runs again.

When you repeat a focused test, Jato groups the files each crate read by the library that produced them. It checks both the Rust archive and its metadata when the compiler used both. New plans keep long argument and dependency lists in a compact binary format.

A native tool can check whether its output already exists before it writes it. Jato keeps that check even if every invocation writes the same bytes. When several tools write the same file, Jato checks that each tool observed the previous result before it reuses the whole script. If an earlier flag probe called `readlink` on an existing regular file, the first compiler that replaced it must have recorded the original file for Jato to reuse that script.

When a focused test returns to Cargo, look for `subreason` in `jato why` or `JATO_LOG=debug`. For example, `direct_extern` means Jato could not verify a compiler dependency’s build plan. `binary_binding` means it could not identify the exact helper binary Cargo selected. A guard failure with `subreason=closure` points to a dependency in the selected graph. For `reason=input`, the line includes the plan’s origin, file category and failed check. Other log lines can contain paths. A missing library can require Cargo after `cargo clean` if the compiler previously accessed the archive by its absolute name.

If successive edits still need Cargo, look for `skipped diagnostic plans` in `jato why`. Jato groups skipped compiler units by reason and names one example crate per group. For example, `script_inputs` means Jato could not verify the script’s observed inputs.

When Cargo checks for a file that only the tests read, editing it alongside the application no longer costs a second build on a large project. Running the tests still checks the changed file.

After a small edit, Jato can carry a shared input into the new build record once. Every crate that read the file keeps its dependency on it, even if Cargo only rebuilt the final program.

When you alternate between files, `skipped_edits` in `jato why` counts older builds ruled out by a change in their contents. Jato uses up to four files per lookup. The same check runs before `jato run` launches an existing binary. Older builds can still supply unaffected parts of the next build. A match on the edited files still requires checking the rest of the build.

With `JATO_LOG` enabled, a `unit lookup` line on a compiler miss counts older records skipped after Jato verified a change to a source file or to a dependency’s `.rmeta` or `.rlib`. Undoing the edit can bring an older record back into consideration. Jato checks every input before it reuses that record.

On a build after an edit, `plans_ms` in `jato why` measures the time spent bringing diagnostic plans into the workspace. Jato skips identical copies and verifies inputs when you run diagnostics.

A focused check can reuse a workspace check across a required dependency with `default-features = false` when that dependency has no default feature. Even `default = []` can change conditional compilation.

Direct tests can reuse an incremental Rust library across compiler sessions. Jato first checks that the digest which ignores the session suffix came from the exact bytes of that library. Replacing an archive while Jato records it cannot substitute the replacement’s digest.

When a linked compilation supplies both diagnostic and test plans, Jato reads and sorts the target dependencies once. Each plan still checks which observations it can use. The next compilation starts with fresh observations. Jato records source paths and digests together for focused tests, including files embedded with `include_bytes!`.
On a workspace check, `jato diag` verifies compiler options before importing saved state and groups small updates to the shared index.
When you undo a broken edit, `jato diag` and `jato diag --clippy` can use the last successful check. Jato keeps the latest success and the latest error separately for each target. It rechecks the inputs and filters the recorded messages for the files you requested. On machines with at least four available CPUs, a large diagnostic check can use one helper thread to verify workspace files or read compiler plans.

After a test is relinked, `jato diag` can reuse its verified diagnostics even if the compiler saw a previous executable with the same name. Jato checks that file separately from library metadata. The same check lets a direct `jato test` reuse the linked program on the next run of an edited test. If you collect timings with `JATO_LOG`, keep its value constant. An edit can read it with `env!` just like any other caller variable. When you set a workspace compiler wrapper, Cargo handles the test and diagnostic commands so the wrapper receives the compiler first.

If you add a target runner in a new `.cargo/config.toml`, Cargo selects and runs it. Jato can leave verified build-script fingerprints in place during this change and after a workspace wrapper rejects a compiler probe. If a script itself read the configuration or its inputs changed, Jato asks Cargo to check it again.

When a workspace compiler wrapper rejects a version or target query, `jato run` reports the exit status that Cargo uses for that query. A failed compilation still reports a build failure, even if the compiler prints a message that looks like a query error.

Jato leaves repeated quiet flags and conflicts between quiet and verbose flags to Cargo before reusing a build or launching a program. Arguments after `--` still belong to the program or test. Cargo also handles repeated `--no-fail-fast`, conflicting test selectors with `--doc` and requests such as `run --future-incompat-report` before any cached program or test can start.

For a Rust test harness, Cargo appends `--quiet` after the filter and test arguments when quiet mode applies. Direct launches do the same. Custom test programs keep their original arguments. Explicit flags override the terminal defaults from the environment and Cargo configuration.

A failing test program can return its own exit code. If it dies on a signal or Cargo collects failures with `--no-fail-fast`, `jato test` returns 101. A flag following `--` is still a test argument. For a single named test target, the failure message includes the Cargo options to run it again. If a Rust test harness exits abnormally, Jato follows Cargo’s advice for showing captured output. With parallel tests, a failure stops unclaimed tests unless you use `--no-fail-fast`. Tests already claimed by workers finish and report in Cargo order. Edits keep Cargo’s choice of how to report unused dependencies alongside warnings from the source.

If an edited test fails to compile, Jato shows warnings from its dependencies before the test errors. The final summary names the package and target that failed. Jato can reuse successfully compiled dependencies and their warnings on the next edit.

With `jato diag --clippy --no-deps`, Clippy checks the selected packages while Jato follows their dependencies through libraries compiled by rustc. In a fresh worktree Jato can use the exact metadata a compiler read to find the corresponding compilation. It verifies the sources and dependencies again before reusing the result.

When Jato can identify which requested targets lack a compiler plan, `jato diag --json` and `jato why` report the exact `missing_target_count`. The `missing_targets` list shows up to eight sorted labels within 512 bytes of label text. Both fields describe the initial decision, whether Cargo runs or you specify `--no-fallback`.

During a diagnostic check, Jato groups each crate’s inputs by producer. When crates share a dependency, it checks the live file once per producer and compares it with each crate’s recorded input.
If all the diagnostic results still match, Jato can verify upstream metadata without copying it. Before running a compiler it verifies the copies the compiler will use. For a crate with hundreds of source files, diagnostics and focused tests check file attributes and cached content digests in parallel. An unsaved edit still takes precedence over the file on disk. Within a single lookup, Jato can use the same regular file's digest, mode and link count to verify a linked test or a saved diagnostic. Files first included by an edit get their own checks.
A burst of hits on direct diagnostics and test compilations can share a last-use timestamp for up to ten seconds. That timestamp only affects cleanup.
When staging files for a direct check or test, Jato copies files through 64 KiB by value and tries cloning larger files on supported filesystems.

Set your editor’s language server command to `jato rust-analyzer` to share it with `jato def`, `jato refs`, `jato hover` and `jato symbols`.

If you add several member folders from the same Cargo workspace, Jato loads that workspace once. Removing the last of those folders ends your editor’s subscription to that extra workspace. Other editors keep theirs.

If two editors have different unsaved versions of a file, each editor gets hover and document symbol results for its own text. A cached symbol lookup can finish without interrupting a query on the other version.

Jato sends diagnostics and clears to editors whose open text matches the version rust-analyzer checked. Each editor sees its own document version. After a switch between different buffers or a reopen, Jato drops unversioned updates for the open file because they may refer to earlier text.

If you edit or close a file while rust-analyzer starts or loads the workspace, Jato returns `ContentModified` for queries that still refer to the old text. Your editor can then ask again at the current position.

Jato cleans up old entries automatically. If writers are waiting and there is room, Jato can skip one optional cleanup batch before resuming where it left off. On Linux it can remove large groups of files in parallel once their names are reserved and the index writer is free. As of 0.22.274, a reserved batch of 128 or more files can use up to four workers. The workers share one cleanup slot and finish before another build can reuse the names.

A batch waiting for a cleanup slot leaves the writer available to other builds. A single resumed batch prefers its own slot so both shared slots remain available for publications. From 0.22.267, if all three slots are busy, the first waiting batch checks all three once a millisecond. It can use whichever opens first, even while a slow removal holds its preferred slot. In `jato why`, `retire_slot_wait_us` shows how much of the retirement wait was spent in that queue.

On Linux, a small compiler result can share an index write with a diagnostic plan or build script update even when the update queued first. Jato groups requests already waiting for the same index. If the transaction fails, each caller retries separately.

On Linux, Jato can let Cargo start the next crate while a check or Clippy result waits for the cache writer. Jato first captures the compiler’s inputs, diagnostic plans and the bytes of its metadata and dependency files. Cargo can then replace those files safely.

Up to 16 results per build can wait for the cache writer without occupying workers that hash and compress files. Since 0.22.273, checks and small linked compilations share those places. A linked compilation qualifies with up to 32 output files totaling at most 8 MiB. Larger results keep their worker. If all 16 places are taken, the next check finishes its write before replying. Jato waits for pending results before returning.

When a worktree restores compiler results, Jato refreshes up to 16 units or 1 MiB of diagnostic plans per batch. If the writer is busy, Cargo can continue while one full batch waits. A compiler saving a new result takes as many waiting plans as fit, starting with the oldest. Updates to the same plan stay in order. Jato finishes the writes before returning, so you can run `jato diag` immediately. Set `JATO_ASYNC_RECORD=0` for synchronous recording.

When several builds share the cache, `jato stats` shows how often diagnostic updates share a write and how many entries Jato examines to free space. It counts index syncs by trigger and shows how many ran on a worker. After a compiler result or diagnostic plan commits, Cargo can start the next compilation while a worker keeps the writer lock through the scheduled sync. From 0.22.276, this also works for build script records, saved compiler state and replacements that keep all objects in use. From 0.22.277, that worker can also remove small groups of unused files under the same lock or a reservation for the files. The supervisor waits for the worker before exiting. The publisher handles forced syncs, retries and larger cleanups that may have to wait for the writer again. Set `JATO_ASYNC_RECORD=0` to finish that sync inline. Use `jato limit 20GiB` to set a cache budget or `jato remote URL` to share a cache across machines.

A first miss such as `now exists` can describe a generated directory that Jato then verifies. If Jato still needs Cargo, look for `live script validation failed` in `jato why`. Its `stage` tells you which check failed. The line can include the number of differences, the input category and its recorded state.

When an edit cannot continue from a populated target, `jato why` and `JATO_LOG` report the final decision once. `action=verify` means Jato checks the target as Cargo runs. `action=delegate` leaves the build to Cargo. `entry=build` identifies a build command and `entry=ready` a build before launch. Look for `stage` and, where available, `check` to see what prevented continuation. For example, `stage=selection check=settings` means a Cargo setting changed.

When tools replace files in a build script’s output directory, `generated output snapshots` reports how much Jato read before those replacements. The shared 1 GiB budget allows up to 16 MiB per file and charges at least 4 KiB per attempt. If a settled file up to 2 MiB no longer fits, a native tool can charge the entire read to a separate 16 MiB reserve in 4 KiB pages. Both pools share the limit of 8,192 open attempts, including failures.

`charged_bytes` and `reserve_bytes` show usage of the shared budget and reserve. `tool_bytes`, `compiler_bytes` and `other_bytes` split the total by caller. `large_bytes` counts charges for files over 2 MiB. `declined_bytes` measures requests that exceeded either limit at the shared rate. `verified_bytes` counts bytes read successfully, `unsettled` counts probes of recent files and `elapsed_us` sums time spent on all attempts.

If a build was not stored because a program examined a file before writing it, `jato why` shows who used the file (`owner`), its original size and its link counts before and after the write. The flags show whether the program probed the file, opened it for reading or tried to remove it. `capture` describes the first attempt to preserve the old digest. `proof=changed_bytes` means that Jato compared the digests and found a difference.

For a target file that changed after a read, `owner=nested_cargo path_class=rustc_info` identifies a Cargo process started by a build script and a file named `.rustc_info.json`. `owner=mixed` means Jato could not attribute the access to a single owner. `proof=no_predecessor` means Jato lacked the original digest needed for comparison.

When that Cargo alone read such a file and then wrote other bytes to it, the build is stored all the same. Cargo does this to `.rustc_info.json` in its target directory after the compiler or Jato itself was replaced. Where the file came from the recorded build this one started from, the record holds the new file like any other the build made. Where it did not, Jato leaves the file in place and records that the build script has to run again: `jato why` then says the file `needs its build script to run again`, and the record is one to start a later build from, never one to put back whole.

The same holds for anything else a build script changed that only it had examined. A linker that reads its previous output in the script’s output directory and writes another, a Cargo started by the script that rewrites what it remembers of a crate, and a tool that changes its own cache outside the workspace and the target directory, as `zig cc` does with the manifests under `~/.cache/zig/h`, all leave the build stored. `jato why` says `a build script runs again wherever a build starts from this one`, followed by the program, the file and the same details a refusal would give, and counts further files of the kind. Only that script and what depends on it are made again when a build starts from the record. A file with a second hard link, one that a second build script, Cargo itself or one of Cargo’s compilers also examined, and one a program outside any build script touched still keep the build from being stored.

A file that a build script reads by an absolute path inside the workspace, for example one it finds through `CARGO_MANIFEST_DIR`, or a crate that a Cargo started by the script builds, is an input of that script alone. After a change to it the build starts from the recorded one with the script run again.

A build script may make a directory in the target and start a Cargo of its own there, for example with `--target-dir target/tools/<triple>`. The directory was missing when the script looked, so nothing that Cargo’s compilers wrote there can be put back before the script has run. In an empty target a build starts from such a record all the same: the script and those compilations are left out, the script runs again, and its Cargo gets unchanged crates back from the cache. A build that is put back whole gets the empty `.cargo-lock` Cargo keeps in each profile of the inner target, so the next command there is checked in place. In a target that already holds the directory, the directory is known to be the script’s by what its Cargo compiled there. When the script has to run again, after a change to a crate that Cargo builds, the build goes on from the one in the target: the script finds its directories, its Cargo is asked for the inner crates again, and nothing else is.

A script runs again whenever a compilation of its own Cargo has to be made again, whether or not the script names the changed file in `cargo:rerun-if-changed`: nobody else could have that Cargo make it. Where that is the only reason, and the build goes on in the target directory it was made in, the script’s Cargo keeps everything in its profiles that belongs to crates that did not change, and compiles the rest. Where a program has to be made again that the script or its Cargo runs, a build script of an inner crate or a program the script starts, everything the script wrote is taken away first as before, because that program would otherwise run where the one before it had.

Cargo puts a `CACHEDIR.TAG` into every directory it makes for itself: a target directory, and the one below it for a machine it was told. Jato records the ones a script’s Cargo made and puts them back with the build. A compiler that Cargo starts is told by the nearest such file which directory its outputs are named from. Without it a compilation in a build that had been put back was looked up as another command, and compiled again.

A test build goes on in the same way when a build script has to run again. The script finds the directories it made and what it had looked at in its output directory, as with Cargo alone. What else it wrote last time is taken away before it runs, and a file no record wrote stays. A directory or file that the script once looked for and did not find, and that is there now, is nobody’s that Jato knows of: that build is Cargo’s to make.

For an external file opened for update, `old_bytes` gives its original size and `scope` identifies the recorder (`script`, `whole`, `compiler` or `tool`). `proof=final_budget` means the final read exceeded the space available to that recorder. `proof=stamp` means the file’s identity or metadata changed before that comparison.

When a build script or one of its tools replaces a nested compiler input, `jato why` shows how the reader examined the path and who wrote it. `relation=same_child` means one invocation did both. With two tools, `order=prior` means the reader finished before the writer started. `order=overlap` means their observed event windows overlap. For a write by the script itself, `made` gives the write event. These numbers count events within the build.

If two commands in one build see conflicting inputs, `jato why` names the path, the first command recorded for it and the command that reported the conflict. The two states describe how Jato saw the path. For example, `file -> file` can mean that the contents changed. Commands can finish recording in a different order from when they ran.

If a build takes a long time to return after Cargo finishes, find `post_cargo_ms` in `jato why`. From 0.22.290, `join_recorders_ms` measures the remaining wait for compiler requests. The next two fields separate the time to publish pending plans (`flush_plans_ms`) from the remaining wait for an index sync (`join_sync_ms`). A sync can finish while other work is running. Even when `join_sync_ms` is zero, check the `index leases` line for time spent syncing while holding the writer lock.

Check `publish_build_ms` for the time to record the whole build. For concurrent builds, compare these phases with the index wait times and the time spent removing files after releasing the lock. The waits of different processes can overlap.

Once the cache is within its size limit, Jato can spare results smaller than 64 KiB while it searches for larger entries to free extra space. If the oldest entries are all small, Jato remembers where that run ends and rechecks the first 4,096 before seeking ahead.

### What a full cache gives up

When the cache is over its limit, Jato gives up the record that has been idle longest for what it is worth: idle time multiplied by the bytes its removal would return, divided by the time to make it again and by how often such a record is used. A record used within the last minute is never chosen. A cache of up to 512 records is scored whole. A larger one is sampled, 512 records at a time. The worst that samples came across and did not give up are remembered and ranked with every new sample, so what goes comes ever nearer the worst there is.

Bytes are what the removal returns, not what the record names. A file that another record still holds returns to nobody. A compiler result whose files a recorded whole build also holds is therefore kept for its metadata alone, and the build answers for those files and for the programs only it holds. Before 0.22.290 a recorded build counted for its metadata, was kept for a day whatever it held, and the results that any checkout could reuse were given up for nothing. On one shared host 266 recorded builds held 392 GB of a 481 GB cache, while 16,000 compiler results held 50 GB between them and were the ones evicted.

Expected use is learned. Each record counts its uses. Each command line and each kind of record remembers how many of its records were used again, fading by half in three days. A record of a command line whose results are used again is kept up to 16 times longer than an ordinary one, and one whose results never are goes up to four times sooner. A recorded build is used once by the next build in its checkout, which says nothing of a later use, so only its mistakes count.

Every record given up for room leaves a ghost for up to three days. When the same command is recorded again with the same key, the same output bytes or the same files read, the ghost was a mistake: the work was done twice. Mistakes count as uses the record would have had, which is how a kind of result that was always given up too early earns its place. `jato stats` reports them under `Given up`, `jato stats --retention` lists what was learned for each kind and the command lines most often mistaken, `jato stats --victims` shows what would go next and why without removing anything, and `jato stats --holdings` shows which kinds of record hold the stored bytes and how long they have been idle. Saved compiler state is weighed as half the compilation it came from.

All of this lives in tables an earlier Jato does not open, so old and new versions can share one cache. `JATO_RETAIN=0` returns to the oldest-first window with its fixed bonus.

For a busy cache, compare the cumulative `churn` counters in two readings of `jato stats --json`. `recipe_misses_1h` counts empty local lookups within an hour of a recorded eviction for that command. `reasked_1h` counts exact results recorded again within an hour. Both use bounded histories.
