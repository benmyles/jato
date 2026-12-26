# Jato checklist

## 0.23.0 development

- [x] Reduce Jato to the dev and cargo modes with six actions each.
- [x] Optimize cold dev compiles and share cache entries before the second worktree exists.
- [x] Reuse previous test passes only for matching development invocations. Report each skip.
- [x] Keep Cargo in charge of every program, benchmark and test launch.
- [ ] Measure the edit and test loops on an entire large workspace, separating build CPU, execution and cache I/O.
- [ ] Measure how much checkout storage accumulates when worktrees disappear.
- [ ] Complete [qualification of the new CLI](docs/reliability.md).

## Earlier work

This list preserves the earlier investigations and measurements. Items for
removed interfaces are historical.


- [x] Run test binaries live by default and include all visible environment values when the caller enables replay.
- [x] Retire every observation-derived lookup together, including records kept in a target and direct plans.

- [x] Check the observed sources of a build script and its local build dependencies before a direct test or `jato diag` uses the script’s directives (0.22.341).
- [x] Make room for new results while Cargo runs. Finish interrupted removals during another build and spare files a new record holds (0.22.341).
- [x] Share library compilations when Cargo’s `-L dependency` search moves with the host profile beside a named target. Check files read there under both names and keep results that name the profile in place (0.22.341).

- [x] Measure how much time publishers spend removing older results of the same command line. Let them give the files to a running worker and count the reasons they keep a batch (0.22.341).
- [x] Refresh Cargo’s answers after a configured compiler or driver changes despite matching length and modification time.
- [x] Observe mode changes, including those made through a descriptor, and keep persistent effects live.
- [x] Leave a build script alone in the target directory its build was made in while the files it replaced are as it left them, for the same command and for another (0.22.340).
- [x] Go on from the last recorded build after one that failed or was not recorded, without running every script again (0.22.340).
- [x] Record the first build of a workspace whose script’s own Cargo has its compilers search a directory that a build script made (0.22.340).
- [ ] A build after an edit is only one to start from where a script’s Cargo read its `.rustc_info.json` and wrote it anew. The next build confirms it once more with Cargo, 5 to 10 s in a large workspace.
- [ ] Take a plan of a quick check that is tied to a target directory for this checkout’s own where this checkout captured it in this very directory, also when its workspace record has gone and only the repository’s copy is left (`src/diag.rs`).
- [ ] A directory a script makes beside the checkout, reached from it and not by a full name, still keeps other commands from resting on the build.
- [ ] Share what a build script’s own Cargo compiles between checkouts. In one workspace four scripts build host programs with `--remap-path-prefix=<checkout>=/olo` and compilers named by their full path. The fetched crates below them know no checkout as a root, so the name goes into each command line as it is: `RUSTFLAGS`, the remap, `-L`, `CC_*`, `CFLAGS_*` and the script’s `OUT_DIR`. With it put in place of the real name two checkouts asked for the same thing word for word. In the first build of a new worktree 1,554 such compilations all missed, for 1,544 s of processor time. Another 66 that were tied to their place for other reasons took more than 2,050 s.
- [ ] Find out how often results are made twice because `LANG` or an `LC_` variable differs. They are part of every command line, and a job runner and a login shell seldom set the same. rustc goes by neither. A C compiler and a linker look for the locale’s files, which is seen, and only word their messages by it.
- [x] Run edited binaries and single tests with a separate `.rmeta` beside the `.rlib`. Check both files and give each its own place in the test unit fingerprint, including on a hit for a rebuilt library.
- [x] Serve a workspace whose builds lint (`rustc-workspace-wrapper = "clippy-driver"`): start it in a new target directory, check its files directly, launch its programs and answer `CARGO_BUILD_WARNINGS=deny` without compiling (0.22.338).
- [ ] Run a single test directly where Clippy’s driver compiles the workspace: it goes to Cargo today (`src/direct_test.rs`).
- [x] Leave the code of a build’s libraries in its place when a check or Clippy goes on from that build. They were taken away, because the new command tells those packages otherwise whether they are primary, and the next build put them back: 96 files with 9 GB and 20 s in one trial, 306 commands with such removals in four days on one host (0.22.339).
- [x] Use what a compiler made whatever packages the command names, where nothing the compilation read holds the name of Cargo’s marker: 221 commands compiled a crate again only for the marker within 17 hours on one host, 3,290 s for one crate alone (0.22.339).
- [x] Record a build that rests on another one, some of whose libraries a third command has replaced since: six in 17 hours were not (0.22.339).
- [x] Follow Cargo where settings take in other files (`include`), so that one checkout can have settings of its own (0.22.339).
- [x] Say in `jato why`, too, that a build was left to Cargo for a compiler wrapper or a setting (0.22.339).
- [x] Hand out a program that was put back only once it can be started: `Text file busy` ended one build of 200 random ones (0.22.339).
- [x] Go on from no build one of whose files something else has replaced since, a program or what a compiler said, and put no build back whole that was made under two umasks (0.22.339).
- [ ] Measure a fetched crate that runs macros by what another checkout’s compiler made of it, as a checkout’s own crates are: its macro gets the length or a hash of the place Jato shows and not of the target directory. `JATO_HIDE=0` gives it the directory.
- [ ] Let a direct test in a fresh checkout start a library from a sibling target directory when there is no saved session in the cache.
- [ ] Find out whether a recorder will be allowed to finish before returning a verified build early. On the `record-later` branch the supervisor keeps the target locked while it publishes the build and can finish copying a pinned compiler session afterwards. In three pairs on an unchanged Olo test build the median wait after Cargo fell from 1,797 to 1,182 ms. A job runner can kill the recorder even in its own session, a CI step can pack the cache before it finishes, and a killed caller can leave a build running. Keep the command synchronous wherever Jato cannot tell.
- [x] Count observer wakes before trying to read more notes at once. Across 14 unchanged Olo runs a median 84% of wakes for notes alone found one note. In four alternating pairs another read after a short batch moved median observer CPU time from 458 to 456 ms. Leave the reader as it is.
- [ ] Revisit when to assign earlier inputs to their readers if that cost grows. Doing it by position after sorting saved another 33 ms on Olo (median processor time 472 to 439 ms).
- [ ] Find what holds the index’s writer for seconds while plans are written: 7.05 s once, with two other builds waiting 2.0 and 1.8 s behind it.
- [ ] Choose the build that a first command of its kind in a target rests on by the compilations it needs and not by the number of files: after `clippy -p app` a first `test --no-run` rested on Clippy’s 79 files and not on those of the build before.
- [ ] Start a quick check from the state that a build saved, where no check has any near enough. Its option bytes are another command’s for a good reason: it holds what the code needed as well, and a compiler that writes metadata alone looks for the code of the crates below and doesn’t find it (“missing optimized MIR”). The check would have to run the build’s own command as far as the metadata and leave no state behind. rustc divides the crate into units before that, 6 to 9 s for a crate of 386,000 lines. After a build that lints, the state of the last check or of another checkout’s serves for now.
- [x] Don’t wait for another checkout’s compiler where its result is that checkout’s alone: two commands stood 98 and 206 s behind one, 7% of what a host’s agents waited for in that half hour (0.22.337).
- [x] Say in `jato why` that a compilation waited for another one, and for how long (0.22.337).
- [x] Remove the list of a workspace’s targets where no quick check ever ran (0.22.337).
- [ ] Answer a crate that runs macros in a second checkout without compiling it again: expand it twice, once told where it is and once not, and compare the text. That takes seconds, where the largest crate of one workspace takes minutes.
- [x] Compile a crate of a direct check as soon as those below have written their metadata, not when their compilers have also saved their state, which was about 8% of the time that 110 checks spent compiling (0.22.336). Going by each crate’s own dependencies would bring nothing on top: with every compiler waited for to its end it was 19,953 s level by level and 19,908 s crate by crate.
- [x] Read the plans of a direct check ahead and decode them on several threads, and look at the libraries it needs on several (0.22.336).
- [x] Sweep the state of direct checks: a note of Jato’s own beside it had kept all of it since 0.22.9, 200 GB on one host (0.22.336).
- [x] Tidy the overlays beside a check instead of before it (0.22.336).
- [ ] Compress rustc’s dependency graphs. Btrfs judges them by samples and never compresses them, though they shrink to half: 2,156 of them took 330 GB on one host.
- [ ] Do the same for a single test, which prepares and compiles its crates one step after the other (`src/direct_test.rs`).
- [x] Start a compiler from another checkout’s state where its own was saved under other options or is far from the sources: 31 of 219 crates in 28 target directories had such state (0.22.335).
- [x] Have a page of the index that is read count as used, without reading more than is asked for (0.22.335).
- [ ] Keep a large index in memory on a host whose builds need nearly all of it: of 13 GB, 0.3 to 0.6 GB were left after three minutes, with the advice of 0.22.335.
- [x] Name the file that sends a quick check to Cargo (0.22.335).
- [x] Take the state that Cargo’s compilers saved in other checkouts for a direct check too, where a crate that was never checked here started from nothing, about an eighth of what direct checks compiled in three hours on one host. Measured again with 0.22.335 and 0.22.336: of 873 compilations in seven hours one started from nothing, 1 of 23,252 s. Nothing more to do.
- [ ] Give a compiler the cache’s saved state where its own was saved under other options and no checkout has any.
- [x] Check edits directly after a build that was started from another shell or as a job, or with the workspace’s features: `jato diag` went to Cargo in 6,432 of 8,224 cases on one host, for minutes each time (0.22.334).
- [x] Lint files as they were last linted, `-D warnings` included, instead of compiling everything they use again under other lint options (0.22.334).
- [x] Go on from the state of an earlier check, here or in another worktree, whatever a build script has told the source meanwhile: a digest in a variable had a crate of one workspace compiled from nothing, 165 s instead of 20 (0.22.334).
- [x] Answer an unchanged check whatever else the shell has set: a variable with another number for every command kept all of them from being answered (0.22.334).
- [ ] Leave a crate that was asked about uncompiled where nothing changed since a build compiled it, and show what the compiler said then: a check of the files of a whole task compiles them all today, and every crate between them.
- [ ] Go on with a direct check where a build script read a source that has changed and Cargo ran the script since: the newer plan of another command says what it printed.
- [x] Find out why a large crate takes 20 s and more in a direct check with its saved state although nothing in it changed: what goes by the size of the crate (reading, expanding and lowering it, its metadata, the saved graph) is done each time, and a new type in a crate below has nearly all of it checked again (journal, 0.22.335).
- [x] Compress large programs in their place where Btrfs could not: mold reserves their room first, and 436 of them took 130 GB on one host (0.22.333).
- [x] Record a build while somebody commits in another worktree of the repository: git gives a pack the time of now, and nine builds of 1.5 to 8.5 minutes were not recorded for it in a day (0.22.333).
- [x] Record a build whose script’s Cargo makes a program again that had lost its second name (0.22.333).
- [x] Make no directory for the lock of a profile that gets no file: a build script that looks for its directory found one, and its Cargo left it without a mark (0.22.333).
- [ ] Record a build of `libgit2-sys` whose compiler listed a directory that the script had made again (`could not verify compiler listing of recreated script directory`).
- [ ] Tell what a compiler ran that had ended before anybody could look at it (`the code it runs could not be told`): such a crate is compiled where it is.
- [ ] Take up the clean-up of debug files where a build ended in the middle of it, without reading every library again.
- [x] Keep results the cache gives up in a second directory on another disk: 41% of an hour’s compile time on one host went into results the cache had held and given up, most of them 8 to 22 hours earlier (0.22.332).
- [x] Start a compiler without incremental state from the state in another checkout’s target directory: 620 of 1,827 incremental compilations in an hour started from nothing (0.22.332).
- [ ] Ask the attic for a command under the other common umasks too, as the cache is asked.
- [ ] Measure a compiler by a result in the attic that is tied to another checkout, as by one in the cache.
- [ ] Say in `jato why` when a crate’s metadata changed in nothing but its sources’ checksums and positions: every crate above is compiled again for it, 191 of 235 s of processor time after one line was added to one function of a large workspace.
- [x] Keep large files packed in the cache where files can be cloned: files of 4 MB and more were 93% of a cache of 220 GiB on one host, which replaced all it held every half hour (0.22.331).
- [x] Have large archives and programs of a build written in a dozen pieces where Btrfs would compress them into thousands (0.22.331).
- [x] Leave the number of names a file outside the workspace has out of what a result depends on (0.22.331).
- [x] Find out whether a mount is possible without making a directory for it: 27 of 36 waiting Jato threads of one host waited for that directory (0.22.331).
- [ ] Remember that a mount is possible here: every process that starts a compiler on its own finds out again, 4.6 ms on a busy host.
- [ ] Give the cache’s objects a Btrfs subvolume of their own in a cache that exists, and the index a file that is written in place: every store, every removal and each of the index’s commits changes the tree that all of `/home` shares.
- [ ] Notice that the index’s file was replaced, so that it can be compacted or moved while other processes have it open: one of 26 GB held 3.2 GB of rows.
- [x] Remember the listings of large directories: 75 threads of one lookup waited for the directory with the compiler’s own libraries (0.22.333: by the directory’s stamp, for all lookups).
- [x] Take away the debug files (`.dwo`) an earlier compilation of a crate left in a target directory: rustc does not, and 50,000 of them lay in each of 25 worktrees (0.22.333).
- [x] Keep a build’s record in its target directory, where the cache can give it up minutes after it was made: on one host every command in 25 worktrees started from another checkout’s build and had 220 to 300 of 700 compilations made again (0.22.330).
- [x] Leave builds that went on in place and name their checkout out of the index: 243 an hour were stored there, each with up to 17,000 rows, for one that was ever put back (0.22.330).
- [ ] Take a build made in this target directory under another umask for the same command where every file is in its place, instead of resting on it.
- [ ] Rest on another command’s build after an edit where a script of that build made a directory in the target (`rest_on_over_stale` gives up there today, `rest_on_target` does not).
- [ ] Where a start from another checkout’s build lacks files the cache has given up, have their compilations made again instead of turning the whole start down.
- [ ] Give an existing stamp cache the in-place attribute: it can only be set on an empty file, so the file has to be copied while nobody writes to it.
- [x] Give target directories a Btrfs subvolume of their own: 44 threads on one host waited at any moment for the one tree that holds every name below `/home` (0.22.329).
- [ ] Divide the objects of a cache among several subvolumes. All builds of a host store there, and staged files are linked into place, which cannot cross a subvolume.
- [ ] Give an existing target directory a subvolume when a command is about to replace all of it anyway.
- [x] Hand out compiler places without a lock that every wrapper shares: 817 waiting compilers of 29 builds left 4 to 9 of 64 places in use, because each turn went through all of them (0.22.328).
- [x] Spare watched programs the wait for the disk when they sync a file of the target directory: `cc` does it in every build script that looks for a C compiler, and on Btrfs it was behind 20 of 31 commits in a sample of one host (0.22.328).
- [x] A `jato test` straight after the same `jato test --no-run` in one target directory took a pinned record of another checkout to start from, put back 4 of 11,840 files and had 218 of 602 compilations made again, 309 s, where the target already held everything (`shiftup-v2`, December 22). The first ran under `umask 077` and the second under 022, which are two commands, and by then the cache had given the first one’s record up. The target directory has it now and the second rests on it (0.22.330).
- [ ] A build script that runs unwatched still waits for the disk, as does a test that is run without being recorded.
- [ ] Measure how long a place stays free between two compilers while many wait: 17 ms on average at a load of 200, where the wrapper that looks does so every 4 ms.
- [x] Keep a command line by what giving its results up has cost as well as by its uses, remember a result that goes for a newer one of its command line, and say in `jato why` when a result that was made again is one the cache had held (0.22.301).
- [x] Record a command in a target directory where a command under another umask made the build script’s output directory a compiler searches (0.22.301).
- [x] Decide how many results a command line keeps from `_regrets_newer` and `_regret_newer_ms`: 15,375 compiler results went for a newer one in 19 hours on one host, 2,482 GB, and nothing said how many were made again. A lookup reads at most as many candidates as a command line keeps (0.22.307: per-recipe `retain::variant_scale` and `retain::candidate_cap` track `Gone::Newer` turnover and regrets under a 33-byte `tables.learned` key alongside learned `keep`, expanding per-recipe variant caps and byte budgets up to 4x / `MAX_VARIANTS = 96` on repeated regrets or high reuse and halving sustained zero-reuse/zero-regret turnover down to 0.5x while self-healing on 2 regrets).
- [x] Share compiler results between processes of different umasks: the mask is part of every recipe, the bytes are the same, and an output’s mode follows from the mask (`0666` or `0777` less the mask) wherever the compiler asked for nothing else. Look under the recipes of the other masks in use and put the files back under this one. Not for `ar`, which can keep its members’ modes (0.22.302).
- [x] Answer the first repeat of a build from nothing whose build script compiles C: the record says the object’s name had to be free (`State::RequiresAbsence`), the target holds the object the build wrote, and the build is recorded a second time in place before the third run is answered (0.22.305).
- [x] Say in a miss, where the lookup finds no result, that a ghost of the command line is there: today only the store that follows says so (0.22.307: `retain::ghost` indexes the newest ghost per recipe under `recipe_key(recipe)` in `tables.ghosts`, `retain::recipe_ghost` / `Store::recipe_ghost` read it lock-free on `candidates.is_empty()` across current, shared-umask, and legacy recipes, and `jato why` appends `(a result of this command line was held until … ago and given up …)` on the miss line itself).
- [x] `CARGO_PRIMARY_PACKAGE` keeps a crate’s results apart between commands that select packages differently (`jato diag`’s Cargo, a test, a check of one package): plain `rustc` compilations with proc-macros now prove invariance across `"1"` and unset when deterministic outputs and diagnostics match, mark proved records with `JATO_PRIMARY_ALIKE`, promote matched portable `WORK_AT` records via `commit_beside`, and stay separate for Clippy, `option_env!("CARGO_PRIMARY_PACKAGE")`, macros whose code or warnings differ, and `JATO_SHARE_PRIMARY=0` (0.22.303).
- [x] Stop recording ephemeral `TMPDIR` scratch directories (and their unlisted, non-symlink ancestors) as inputs of compilers and native tools when `TMPDIR` was used strictly for temporary files created and removed during the run (0.22.303).
- [x] `jato diag` goes to Cargo four times in five on one host (`diag_fb_upstream_plan` most of all), once after 107 seconds of compiling in waves: decide on the fallback before a compiler runs (0.22.306: `pre_wave_unverified_upstream` and `pre_compile_unverified_upstream` detect transitive `!only_local_edges` `compiler_read` fallbacks before acquiring overlays or starting Wave 1, plus `verified_live_ws_deps` records `.rmeta` digests verified through `.rlib` lookups and `unverified_local_read` accepts CAS-shadowed `expected_ws_rmeta` when `only_local_edges` holds).
- [ ] Recorded builds alone hold a third of one cache’s bytes, files whose compiler results are gone: let a compilation be answered from a recorded build that holds its files.
- [x] Say in a miss whether another checkout’s result was of the same sources, why a compiler was told where its workspace is when it was, and why one ran a second time; count the three cases.
- [x] Measure a fetched crate that runs code not its own and writes a library programs load (a procedural macro that uses one) by what another checkout made of it, as a checkout’s own crates are: today it is compiled again for every target directory (sqlx-macros on the sample) (0.22.312: `Manifest::made_alike` includes raw target `.so` libraries, `Job::can_hide` returns `HidePlan::ProveTarget` for fetched packed crates with direct or transitive macro libraries (`elsewhere && packed && (macros || found())`), `unlike_its_place` validates matching `WORK` and distinct-length `TARGET`, `knows_mount` admits packed plugins when `hide.proof.is_some()` and holds the gate for `wrote_mount` byte verification, `settle_hidden` bypasses pre-0.22.312 `PACKED_UNSCANNABLE` memories when `prove_target` is true while still honoring `NOT_THE_OTHERS` mismatches, and `Hide.bare` drops `target_remap` for `prove_target`).
- [ ] Measure a program whose objects keep their debugging information in files named for one run (`split-debuginfo`) by its bytes less those names and numbers, and take the other checkout’s program with its files: under such a profile every checkout links its own programs and tests.
- [x] Stop keeping a checkout’s crates apart by how the build named its target directory: `CARGO_TARGET_DIR` not set, the directory’s name, or the end of the name that leads there (0.22.296).
- [x] A whole build keeps `CARGO_TARGET_DIR` as its command had it, and is put back whole only for a command that says the same. Its compilations are all answered one by one for another, which costs Cargo’s own time and the files’ copying. Measure on the host how often a recorded build is wanted by a command that names the directory another way, and whether a build whose compilers were all kept from the directory can be one for all three (0.22.316: `Job::build_target_dir_said` / `Job::apply_target_dir_said` wire `CARGO_TARGET_DIR` spelling and relativity across all whole-build lookup, continuation, seeding, and remote sites, requiring `cwd == WORK` for relative spellings and respecting `JATO_SAY_TARGET=0`; `Parts::add` and `record()` classify target-watching parts across all parts and unpinned parts (`!(apart && names)`), normalize relative `CARGO_TARGET_DIR` to `<TARGET>`, record whole-build `SAID_ALIKE` as `"either"` (all proved inside `WORK`), `"full"` (all proved, at least one outside `WORK`, recorded non-relative), `"set"` (all hidden inside `WORK`, recorded with `CARGO_TARGET_DIR` set), or advisory `"pinned:*"` for cross-checkout continuations that drop pinned units; `Manifest::settled_anywhere` ignores legacy leaked `(SAID_ALIKE, None)` and matches only explicit `"either"`/`"full"`/`"set"` modes while keeping `env_location` strict on all other env vars).
- [x] A compiler that is told where its target directory is, the first of its sources, answers in its own checkout only a build that names the directory the same way: a second build there that names it another way compiles again. Measure it by the first instead, as another checkout’s compiler is measured (0.22.308: `Manifest::holds_but_for_its_place` accepts a same-checkout told result when `here.target_dir_said` differs and `said_no_more` holds, promoting the second build to portable `WORK_AT` + `SAID_ALIKE` and distinguishing same-checkout proofs in `OtherCheckouts::said`).
- [x] Where several results could measure a compiler, take one whose build had `CARGO_TARGET_DIR` as this one has it before one that differs: a crate whose macro goes by the variable is otherwise compiled twice (0.22.308: `search` tracks `proof_same_target_dir` and upgrades `proof` when a candidate's `CARGO_TARGET_DIR` presence matches the caller, resetting `measured_primary` cleanly).
- [x] Prove `CARGO_TARGET_DIR` invariance (`SAID_ALIKE`) for `TargetOnly`-hidden fetched crates (such as `thiserror`, `idna_adapter`, `smithay`) and already-portable `WORK_AT` / `ProveTarget` crates (such as `shiftup_db`, `pages_collect`, `shiftup_integrations`, `shiftup`) when an earlier told record is gone or only the opposite `CARGO_TARGET_DIR` presence (set vs unset) is cached: 195 misses / 2,063.6 s CPU in 2.7 h on the host (0.22.314: `Manifest::holds_but_for_target_dir_said`, `SaidProof`/`SaidPromote`, `input_paths` filtering transient `State::RequiresAbsence` paths and their descendants, portable `WORK_AT`/`ProveTarget` proof reuse in `search()`, and `SAID_ALIKE` promotion via `Store::commit_beside` after verifying outputs, diagnostics, and observed input paths).
- [x] Measure a compiler by another checkout’s result whatever became of that checkout: an input kept by the name it had there is passed over where the result says the same file by its place (0.22.298).
- [x] Let the memory of a command that had to be compiled where it is lapse and say why: a day, then twice as long each time, a week at most (0.22.298).
- [x] Answer a compiler over the file of debugging information an earlier compilation left under the name of one of its own: an edit taken back under `split-debuginfo='unpacked'` was compiled again (0.22.298).
- [ ] A build recorded in a target directory Cargo used before can go by the list of sources Cargo keeps beside each library and program (`lib<name>.d`): Cargo reads it, and with the same sources leaves it alone on some runs and writes the same bytes again on others. Confirm in Cargo’s source that what it leaves alone is what it would have written. Record the file as the build’s own output with those bytes, so that the build is put back in an empty target, and count first how many recorded builds on a large host are tied to their target by nothing else.
- [x] Share a crate whose metadata goes by what its compiler kept of earlier compilations: a compiler that made something else than another checkout’s, with nothing else against it, is measured by its own second run, where it is told where its workspace is, and what its first run made is every checkout’s where the two agree (0.22.299). Say how the sizes compare when a measured compilation differs, whether the second run came out as the other checkout’s had, and what a result of the same command differed in when a compiler could have been measured by it.
- [ ] Measure a crate by its own two runs at once where its sources are another checkout’s but for what the build made below it: the library below was believed here, and what is above it was compiled against these bytes for the first time. Today such a crate is told, and the next checkout measures it by this one’s, so a workspace is shared whole from the fourth checkout on, not the third. The compilations are as many either way: it brings one checkout’s forward into the one before, and is worth it only where a third checkout is slower to come than the second’s sources last.
- [x] Leave the record of a second run out where the first run was believed: it holds the same metadata and an archive of the same objects under other names, and answers nothing the first run’s record does not (0.22.325: `Job::settle_first_in_record` settles `#first` before `store.commit_queued`, verifying matching deterministic outputs, `detail`, `width`, `ansi`, empty `first.manifest.pins`, and no Run-2-only `PRIMARY_ALIKE`/`SAID_ALIKE` or promotions, then commits `believed(&first.manifest)` atomically with Run 2's `PlanWrite`s via `Store::commit_beside_plans`, drops `#first`, drops Run 2's staged temps without publishing a duplicate pinned record, and hands Run 2's unstored temp digests through `Job::remember_omitted_outputs`/`Parts::unstored_objects` so enclosing whole builds stage Run 2's on-disk archive straight from disk via `From::Read` with zero `CommitOutcome::Missing` retry).
- [x] Find why a result that one command stored was not there for the next, once in a run of the whole suite: `crates_that_run_a_macro_are_shared_between_worktrees_of_a_repository` on Rust 1.89 (0.22.298), `a_checkouts_crates_that_run_a_macro_are_shared_between_checkouts` under Clippy on Rust 1.89 and again in the default suite (0.22.299). The index had been put aside as damaged by processes that opened it as its last user closed it, and an empty one started (0.22.300). Shown for the last of the three by its log and by a test that fails on 0.22.299; the first two fit it and their caches are gone.
- [ ] Count how many compilations were kept from their directory once more and how many of those came out the same, on a large workspace over a week, and set the first wait by that.
- [x] Compare a library’s metadata in the target directory without the number of names it has for a compiler, and restate the number where a build takes the record in as a part: 2.1% of the compile time after misses on a host with ten worktrees (0.22.302).
- [x] Keep the compiler’s saved state in a checkout across a change in how its workspace is shown: the state the last compilation there saved is given this command line’s option bytes where it carries exactly those of the same command line shown the other way (0.22.298).
- [ ] Do the same for a compiler that runs a second time where its workspace is under a supervisor that only holds the cache (a build in a target that is mostly built, and one with whole builds off). The process that ran the compiler starts it again without asking, and the crate is compiled from nothing that once. It needs a word from that process before the second run, which an earlier supervisor would not understand. From 0.22.299 the process says that word where the first run is kept to compare the second with, and the state is taken up then; any other second run there is still made from nothing.
- [x] `jato diag` takes state from the target directory only where it carries the option bytes of Cargo’s recorded run. After a compilation that was shown its workspace elsewhere the newest state there carries other bytes. Measure how often a first `jato diag` in a second checkout compiles without state for that, and give it the bytes as a build is given them (0.22.327: `learn_diag_alt_mark` probes `rustc`/`clippy-driver` with two 1-line probes and Cargo's `--json=artifacts,future-incompat` mode — cached in `AUX_KIND_MARK` under `diag-shown-` and `diag-mounted-` — verifying exact `RSIC` compiler headers and 8-byte `tracked_options_hash` before `seed_overlay_inc_for_crate` restates a copy into `overlay/inc/`, gated on `extra_args.is_empty()`, `plan.is_metadata_only`, `saved_state_wanted()`, `plan.state_recipe.is_some() || plan.captured_inc_mark.is_some()` so `forget_saved_state()` Clippy `--no-deps` primary-to-dependency plans are never restated, and `.jato-shown.<crate>` for `Shown` state; counted under `diag_inc_shown_restated` and `diag_inc_mounted_restated`).
- [x] Record a file a compiler only asked about by what asking shows, its kind, length and mode, not by its bytes: a library compiled again of the same sources after its result was given up is another file to every compiler above it, though they read the metadata beside it and never open the archive (0.22.309: `State::Probed(Option<ProbedFile>)` — `Probed(None)` for `readlink`-only regular files and `Probed(Some(ProbedFile { size, mode, links }))` for `stat`/`access`/`O_PATH` probes — checked without opening or hashing, size-verified via `verify_probed_file_size` before upgrading to `State::File`/`Program`/`Update` in whole builds and nested scripts, and guarded by `GuardCheck::Probed`/`LinkProbed` in `jato diag`).
- [x] Remove `damaged-*` indexes after a while, and say in `jato stats` that there is one: an index put aside is as large as the one in use and nothing takes it away (0.22.313: `set_aside` refreshes mtime on renamed `damaged-*` files via `touch_path_now`, `damaged_index_summary` groups `damaged-<stamp>` / `-lck` / `.why` siblings into `Stats.damaged_indexes` and `Stats.damaged_index_bytes` reported in `jato stats` and `--json`, `remove_damaged_indexes` removes groups once every sibling passes `DAMAGED_MAX_AGE_SECS` (7 days, configurable via `JATO_DAMAGED_MAX_AGE_SECS`) during `InlineSweep` and `jato gc` or immediately on `jato gc 0`, and `jato gc` prints bytes reclaimed).
- [ ] An index is still put aside where the lock file is of another format (`MDBX_VERSION_MISMATCH` from `lck_setup_locked`), which says nothing of the index either. It cannot happen while every Jato on a cache is built with the same libmdbx. Settle it before the vendored libmdbx is replaced by one with another lock format.
- [x] Count how often an index was opened again for a lock file without mutexes (`OPENED_AGAIN`) in `jato stats`, to see when no earlier Jato is left on a host (0.22.313: `Env::take_opened_again` hands each open's retry count once to `Store::at`, flushing `index_opened_again` into `tables.counts` only when non-zero, surfaced in `jato stats` under `Reopened` and in `--json` counters).
- [x] Do not send the record of a first run (`#first`) to a remote cache: it answers nobody and is never taken away there (0.22.313: `Manifest::is_first_look` identifies temporary `WORK_AT` `#first` records and `Store::commit_entry` skips `remote.push_entry` for them while still pushing promoted portable records committed via `commit_beside`).
- [x] Put a build back whole in another checkout where every compilation of it that carried a place was shown its workspace elsewhere and came out the same: today each of them is asked for again (104 of 270 on the 25-member sample, 5 s against about one) (0.22.308: `Job::build_work_at` / `Job::seen_env_in` wire `WORK_AT` across all whole-build lookup, continuation, and seeding paths; `Parts::absorb` and `record` leave proven portable `WORK_AT` Cargo units unpinned and store `(WORK_AT, Some(at))` on the build manifest—preserving `CARGO_TARGET_DIR=<TARGET>` portability when all target-watching units are hidden/pinned, ignoring legacy pre-0.22.308 `(WORK_AT, None)` build entries, keeping `env_location` strict on all other build variables, and rejecting `JATO_HIDE=0`/`target`/`unproven`/`all`, `JATO_HIDE_LIBRARIES=0`, `JATO_MOUNT=0`, Clippy ancestor `clippy.toml`, and pre-0.22.308 callers).
- [ ] Watch the programs a build script starts without the one observer thread standing between them and every other compiler: on the sample one script’s C compilers made 91,000 of 150,000 reported calls and a first build took half again as long as Cargo’s. Candidates: the loader’s opens answered from a note, more than one thread looking, a script’s tools watched by the process that answers for them.
- [x] Keep the compilers that saw the package selection when another command in the same target directory is known to tell them the same: a record says what each was told, for which package, and what each command line told each package. Rest on such a build instead of going on from it. A package named in a cluster of one-letter flags, and a member kept outside the workspace that names it in its own manifest, are told again.
- [x] After an edit, weigh the builds of other commands in the target directory by what this command asked for when it last ran there, before going on from its own record and where that record cannot go on.
- [ ] Keep what another command made again since an edit when a build goes on from its own record: it takes away the stale files of the other command’s compilations it holds, at the same paths, and that command then finds its own record incomplete (on the sample two check units after every build or test that follows an edit).
- [ ] Tell a test after a build that a member is primary without asking: a member no test with the same words has told yet is told again once per target directory, because Cargo tests nothing of a library that says so.
- [ ] Accept a recorded build in place where every output of it holds, a build script’s run marker included, under Cargo’s profile locks, without running Cargo: the second run of each command in a target directory misses on the script’s own files and costs one pass of Cargo’s.
- [x] Leave a C compiler’s own object file out of what its result examined where it was told its one output with `-o` and wrote all of it, never for an archiver. On the sample 394 compilations of aws-lc-sys miss whenever their script runs again in a populated directory (0.22.305).
- [ ] Give a program and its test harness different names where builds are compared by what their compilers wrote (`retained_output_key`).
- [ ] Read Cargo’s source for which packages it makes primary and add the cases the tests lack: artifact dependencies, `default-members`, a virtual workspace started in a member directory, `--exclude`.
- [ ] Bring a first build from nothing nearer to Cargo’s: 28 s against 17 s for a check of 274 packages, the largest part of what a development loop still costs over Cargo.
- [ ] Bring a command after an edit nearer to Cargo’s: 0.6 to 1.5 s against 0.2 to 1.1 s on the same workspace, no better than 0.22.292.
- [x] Share a dependency’s description between a check and Clippy: Clippy compiles a dependency with the plain compiler and the same arguments, and its result is kept under another recipe. A check that has to ask for the 246 dependencies Clippy described finds none (24 s on the sample) (0.22.304).
- [x] Leave the scheduled index sync of the last compiler results for a later writer when Cargo has already exited. Count even the commits made during a flush and sync by the 512th commit or on the first commit after a minute.
- [x] Publish a build’s record without waiting for a sync of the index: one command in a private cache waited 3.8 s behind it (0.22.310: `StampCache::sync_due_deferred` and `SyncPolicy::DeferSteady` skip `flush_ahead_of_sync()` and non-forced steady syncs on whole-build publications and post-Cargo `HitPlans::flush`, `Store::flush_batch`, and `Store::settle_build` up to `DEFER_SYNC_CEILING = 4 * SYNC_COMMITS`, keeping forced trims synced immediately and leaving periodic syncs to the next overlapped unit commit on `SyncWorker`).
- [x] Record a build whose parts were compiled under another mask. From 0.22.291 a compiler’s result answers in a checkout or a target directory whose group and world bits are others than where it was made. Its record went into the build’s, and into a build script’s, as it stood: one part said `target/debug` was 0700 and the next, compiled in place, 0755, and the build was not recorded (`changed while the build ran … directory -> directory`); where every part came from one other mask the build was recorded with modes that are nowhere in its target and was never put back; and a build script’s record that had taken in its C compiler’s never answered for the script again. On the shared host 3 of 37 targets were made under 077 and one under 002, and ten of the first 27 builds 0.22.291 could not record there were these. A record that answers is now restated with the modes found before it becomes a part of anything.
- [x] Keep what Cargo confirmed of a script’s outputs in a target when Jato’s executable gets another name. The proof that a build may be put back in the target that holds its generated files took in when the executable’s entry last changed. A hard link changes that and nothing Cargo goes by, and Jato links its own executable once for every state directory. The next command in every built target then ran Cargo where it could have put the build back. In the test suite, where every test shares one executable, `alternating_clippy_keeps_confirmed_script_outputs` got three of its four whole builds back in 3 of 24 runs with eight tests started together, and once in a release suite. Nothing was built wrongly.
- [x] Trim a full cache by less than a tenth at a time. Publication over the limit takes the cache to nine tenths of it: on the shared host it saws between 411 and 447 GiB of 450, so a twentieth of the limit is empty on average and each trim gives up 36 GiB of records at once, some of which are asked for again within the hour. See what the writer pays for smaller trims now that they are made on the sync worker (0.22.305: `trim_target` keeps 10% up to 1 GiB for small caches and 2% capped at 8 GiB for large caches).
- [x] Keep rustc’s crash dumps out of a worktree. When `jato diag --clippy` hits an incremental compiler crash and its retry with fresh state succeeds, rustc has already written `rustc-ice-*.txt` into the directory it ran in, and `git status` shows it (reported from Olo on 0.22.290). Point `RUSTC_ICE` at the diag overlay for compilers `jato diag` starts itself, and leave a value the person set alone. Exercise a compiler that crashes once.
- [x] Hand `jato diag --clippy` no saved state from a run that was linted otherwise. Under `--no-deps` a clippy-driver that is not told its package is primary compiles as the plain compiler, with other options and without the linter’s lints. A workspace crate that Cargo linted as a primary package and that `jato diag` compiles again as a dependency was given Cargo’s state with its option mark rewritten, and rustc found `shallow_lint_levels_on` changed with nothing it tracks changed (`Found unstable fingerprints`, reported from Olo on 0.22.290). The mark is no longer rewritten there. Exercise a crate with `#[allow(clippy::…)]` linted by `clippy --workspace --no-deps` and then compiled as a dependency by `jato diag --clippy --no-deps -p` of another package.
- [x] Share a dependency’s compilation between check and Clippy. Its recipe takes in `RUST_RECURSION_COUNT`, `RUSTUP_TOOLCHAIN_SOURCE` and `CLIPPY_ARGS`, which a plain rustc reads none of, so every dependency is compiled and stored once for each. Do it without making every stored result unreachable at once (0.22.304: canonical unit recipes omit `RUST_RECURSION_COUNT`, `RUSTUP_TOOLCHAIN_SOURCE`, and for non-Clippy programs `CLIPPY_ARGS`/`CLIPPY_TERMINAL_WIDTH`, with fallback lookup of pre-0.22.304 recipes so existing caches stay warm).
- [x] Bind-mount `TARGET` for C/C++ compilers (`-ffile-prefix-map=`) and assemblers (`nasm`/`yasm` without `-g`/`-F`), rewriting target flags and `LD_LIBRARY_PATH`, demounting live diagnostics, and retrying unmounted cleanly on target escapes or mountpoint-naming outputs so generated `OUT_DIR` headers and deleted checkouts no longer pin or invalidate cached C/C++/NASM objects across worktrees (0.22.304).
- [x] Rewrite `LD_LIBRARY_PATH` to the canonical target bind mount for non-compiling `rustc` probes (`--version`, `-vV`, `___ --print=file-names`) and unhidden mounted `rustc` compilations (`HIDE_LIB_PATH`, verified via dep-info `env_deps`, loaded `.so` plugin checks, and buffered output with clean retry on original `LD_LIBRARY_PATH` or unmounted on `LEFT_MOUNT`), eliminating `target/debug is gone` / `target/release is gone` misses when another checkout's target directory is deleted (0.22.323).
- [x] Detect partial `--remap-path-scope` / `-Z remap-path-scope` flags (any scope without `all`, including Cargo `trim-paths = "object"`) so Jato skips hiding `OUT_DIR` and `ProveWork`, disables target-source rewriting, rejects depfile prerequisites inside the mountpoint, and keeps `Gate::Holding` through `wrote_mount`, eliminating both silent mountpoint leaks in `.rmeta` for non-proc-macro `OUT_DIR` includes and 59 unique double compilations of `serde`, `thiserror`, and workspace crates in 13 hours on the host (0.22.324).
- [x] Say in `jato why` why a name that is taken now had to be free: a build script went by the free name, a script made the directory itself, or the file there is not the record’s own (and how it differs).
- [x] Compare a compiler result’s recorded mode by what the owner may do with a file or directory of the build that is the caller’s own, in the workspace and the target directory. Compare what a build script, a test or a recorded build examined bit for bit. Exercise checkouts and target directories made under umask 022, 077 and 002, a source file with another owner mode, a test that asserts a mode, and a build script that copies a file whose mode then changes for others only.
- [x] Share results between processes with different umasks. Compilers now reuse results across process masks (`022`, `077`, `002`, `027`, and remembered valid masks) whenever every output has standard creation permissions (`0666` or `0777` less the recording mask), restoring files with the caller’s mask (0.22.302).
- [x] Write the index’s changed pages out before a steady sync is due, in a writer that holds no lock, one process at a time. Defer a sync that falls due meanwhile to the next commit for at most two seconds. Count the writes and say how long a sync waited for its own process’s writers.
- [ ] Compare the writer wait per index write on the host for a day before and after 0.22.291 (0.22.290, first 50 minutes: 10,664 publications waited 719 s and held the writer 359 s, 248 s of it in 381 syncs).
- [ ] Find what a steady sync still waits for once its pages are written: `fdatasync` on Btrfs took up to five seconds for 64 pages of a private file while four builds ran, with and without copy-on-write.
- [x] Bound the plans in the index: a hundredth of the cache limit, the plans written longest ago first, and any written more than fourteen days ago. Keep a time for each plan in a table an earlier Jato does not open. Read the time of each plan an earlier Jato left once, in a build’s supervisor, before anything is removed. Exercise plans written out of order, one rewritten, one too old, launch records, plans without a time before and after the first look, a look that runs out of time, a time left behind by a removal, every writer of plans under a small room, and a supervisor beside another process that is tending.
- [ ] Return the room that removed plans leave in the index file. libmdbx reuses the pages and shortens the file only at its end.
- [ ] Measure how many `jato diag` and direct test runs fall back for a missing plan per day after 0.22.291, and set the plans’ share of the limit by that.
- [x] Write fewer plans. A compilation that is answered from the cache rewrites up to three plans of 24 to 48 KiB that often differ only in their time (1,483 writes in 50 minutes on the host, 50 s holding the writer) (0.22.306: `CheckPlan`, `BuildPlan`, and `DirectTestBinding` skip encoding and `check_plans` writes for 6 hours via `plans::REFRESH_AFTER` when equivalent, and sibling worktrees skip rewriting shared `repo`/`rmeta` rows when covered by an existing unpinned live plan).
- [ ] Share NASM objects that a build script assembles with `-g` and `-I<OUT_DIR>/` (rav1d: 1.2% of the time spent on misses). NASM 3.02 has no prefix map, so the object names its target directory.
- [ ] Only one counter slot is left in the shared stamp file before the miss counters. Plan the next layout before adding another counter.

- [x] Score records for eviction by idle time and returned bytes over rebuild cost and expected use. Weigh a recorded build by the files only it holds and keep a compiler result whose files a build holds.
- [x] Index large cache entries (`>= 1 MiB`) largest-first in `entries_by_bytes` and stratify retention sampling across `entries_by_bytes` (largest head + rotating slice), the oldest `entries_by_lru` head, and random probes while stopping a batch before draining tiny `< 64 KiB` entries far below a multi-megabyte victim: on a 67,828-entry shared cache, 100% of the top 100 worst entries (`26.07 GB`) sat among the 1,293 `>= 1 MiB` entries (1.9% of rows) that uniform 512-entry sampling missed, causing batches to evict 16/16 `< 64 KiB` metadata-only/reused compiler entries (`0.20 MB` total) instead of multi-gigabyte idle builds and `.rlib`s (0.22.315).
- [x] Learn expected use per record, recipe and kind. Leave a ghost for each capacity eviction and count a republication with the same key, output bytes or files read as a mistake.
- [x] Report mistakes, learned classes, the next victims and holdings by kind in `jato stats`.
- [ ] Compare regrets per thousand evictions and the hit rate by kind over a full day at a fixed cache size, before and after scoring by worth.
- [x] Decline to save compiler state for a recipe whose state is never given, keeping one in eight to notice a change (0.22.311: `retain::state_never_given` declines saved-state writes once a `"saved state"` or `"ranked saved state"` recipe reaches `STATE_DECLINE_STORED = 7.5` decayed saves with `< 0.5` reuse and regrets, `StampCache::next_state_probe` (`STATE_PROBE_DEV`) tracks lock-free 1-in-8 probe saves, `give_saved_state`/`jato diag`/`direct_test` count CAS saved-state reuse via `touch`/`touch_if_free` and `note_state_given`, `jato stats --retention` reports `state_declined_recipes`, and `JATO_RETAIN=0` disables declining).
- [ ] Count a recorded build restored into another target directory apart from one continued in its own.

- [x] Share a compilation between checkouts that includes a generated file through `OUT_DIR` or runs a procedural macro, by not telling the compiler where its target directory is. Compile it where it is when its output keeps the directory’s name. Exercise a target directory inside and outside the checkout, whole builds, a plain Cargo with the wrapper and `JATO_MOUNT=0`.
- [x] Share a checkout’s own crate that runs a procedural macro between checkouts: check, Clippy, libraries, programs and test binaries. Show the second checkout’s compiler its workspace at a fixed place and take its result for one of any checkout only where its metadata and programs are byte for byte what the first checkout’s compiler made where it was told. Compile it where it is when they differ, when it keeps the place’s name, goes above the workspace or follows a link out of it. Exercise three checkouts at different depths, a target directory inside, outside and in a listed package, whole builds, a plain Cargo with the wrapper, three worktrees of a repository, `JATO_MOUNT=0`, an edit after a result was put back, a macro that puts the length of its package’s path into a function body, a library above a library, and a checkout whose path is as long as the place.
- [x] Show every crate of a checkout its workspace elsewhere under Clippy on the same terms, and take a search for `clippy.toml` that finds nothing above the workspace for what it is.
- [x] Tie a recorded build to its checkout by each compilation that was shown its workspace elsewhere, so that an earlier Jato makes its own of them in another checkout.
- [x] Count compilations that ran a second time where their directory is (`hidden_again` in `jato stats`). It takes the last counter there is room for.
- [x] Keep the one compilation that is compared with another checkout’s from turning down the state its checkout saved when it was told, and the next edit from turning down what the compared one saved: done by giving the state on disk the other command line’s option bytes, not by one command line for both (0.22.298).
- [ ] Compare a library’s objects as well as its metadata. The metadata holds the hash rustc makes of every body, which is what found out a number in a private function that is never inlined; the objects themselves are named otherwise in each archive and are not compared.
- [ ] Take a result for a measure where only the search above its workspace differs. A crate whose macro starts git is shared between worktrees side by side and not between checkouts at different depths.
- [ ] Loosen what counts as a checkout named like the place. Every checkout as deep as `<cache>/mnt/work` is no measure now, and what is compiled after it stays told until a checkout at another depth compiled the same.
- [ ] Forget that a crate of a checkout had to be compiled where it is once its source no longer goes by the directory. It is remembered for a week from the last time it was found out.
- [ ] Share the procedural-macro crates of a workspace under Clippy where the workspace has a `clippy.toml`. Their output cannot be looked at for the name of the place, so they are compiled once per checkout, to the same bytes.
- [ ] Measure on a large workspace’s own history how many compilations of a checkout’s crates the third and later worktrees are now answered, and how many ran twice in the second.
- [ ] Measure the workspace tie again once this version is in use. In 400 recent logs it cost 10.5% of the time compiled after a miss, 1,309 compilations and 17,392 s: crates of the Olo and ShiftUp checkouts, about thirty times each.
- [x] Find out why a C compiler’s result holds its own object file as it was before the compiler wrote it. A result made over an older object answers only where that object is, and one made in an empty directory not where a file is: 4,927 such misses and 3,439 s in 400 recent logs, for aws-lc-sys, ring and zstd-sys (0.22.305: `gcc`/`as` and `clang` `stat` and unlink/rename their `-o` object path before writing it, which previously recorded `State::RequiresAbsence` in empty targets and `State::File`/declines in populated targets; omitted for `-c -o` when observation confirms a full fresh write).
- [ ] Hide the workspace directory as well, so that a crate of a checkout that runs a macro is shared. A compiler that goes up from its workspace has to find what it would have found: a bind of the workspace loses its parents and every link that leaves it. The compiler’s working directory, `CARGO_MANIFEST_DIR` and the other variables naming the checkout have to say the mountpoint, the observer has to put names seen there back under the workspace, and a library that is compiled after a macro has run holds its metadata back until it is done. Start with checks and with programs and tests, which nothing waits for.
- [ ] Tell which libraries a compiler can load from what it is given with `--extern`. A Cargo that keeps every library of a build in one directory leaves a crate of a checkout that uses another crate unhidden once a procedural macro was built there, and tied to its target directory by a generated file it includes.
- [ ] Hide a target directory whose name is part of the mountpoint’s, such as `/target` in a container. It is compiled where it is today.
- [ ] Tell a wrapper of an earlier Jato from one that can hide before asking it to: a build whose wrapper was replaced by an older version while it ran fails in the compilations it does not watch.
- [ ] Pass the metadata line on early for a compilation that runs a macro, where a recorded one with the same sources and macros never named the mountpoint. Measure a cold build of a large workspace with and without the wait.

- [x] Report the wait for compiler recorders, remaining plans and an index sync separately. Measure concurrent checks and linked builds with their active index writers.
- [ ] Break down whole-build publication on a large workspace and compare it with the waits of individual compiler requests on a busy index.

- [x] Check an archive a script read before replacing it by rename or truncation. Exercise another reader, a prior metadata check and a hard link.
- [x] Check replacements of an object and archive before a compiler lists their directory. Exercise matching files, a missing file, changed bytes and an additional entry.
- [ ] Measure how much work a clean target can take from a build that examined an earlier nested Cargo profile, including an archive the script read before replacing it.

- [x] Keep a local test build when only runtime logging changes. Recheck variables the compiler or a script used, including caller overrides of Cargo defaults.
- [x] Measure reuse across a change of test flags with an older build from another checkout. Keep verified dependencies and have Cargo reconsider the readers of the primary package marker.
- [ ] Compare the cost of checking multiple local prebuilds when several test commands differ only in diagnostic options.
- [x] Let Cargo check the next crate while a full batch of captured metadata waits for the writer. Verify every result in a fresh target and run diagnostics immediately.
- [x] Free a worker after staging a small linked unit. Share the limit with checks, keep large units within the worker count, and take a worker again before restaging anything evicted.
- [x] Measure writer waits on a workspace with both metadata and linked units in flight. Count small and large results separately and compare time spent after Cargo returns.
- [x] Measure the remaining wait for publication after Cargo finishes a long chain of checks with other builders using the same index.
- [x] Avoid two report replacements on repeated commands while keeping a separate file for each overlapping writer. Validate the workspace key before displaying a report.
- [x] Avoid creating a temporary file on Linux Btrfs to sample the restore time. Verify that an edit during or just after a restore still reaches Cargo.
- [ ] Measure the remaining setup and restore costs on filesystems without file cloning, including a populated target that needs no writes.
- [x] Tune the number of readers for warm builds with fewer than 2,048 inputs, including CPU time and busy workspaces where a worker can be preempted.
- [x] Reuse either publication slot as soon as it opens for a waiting cleanup. Recheck ownership under the index writer before reserving names for removal.
- [x] Let waiting worktrees check one published compilation together. Serialize compilers on a miss and catch a publication during the first lookup.
- [x] Run C compilers in separate queues when a previous observation reveals different edits in two checkouts. Compare overlapping builds with identical and different header edits.
- [ ] Compare compiler waits and the slowest build across multiple revisions in a large workspace with shared generated dependencies.

- [x] Run release checks locally with the Rust suites, skill installation and benchmark tests. Remove the push workflow.
- [x] Leave nothing out for a build script that has to run again beyond its program and what read its files. Cargo makes again every compilation it asks about that the script has a say in; another command’s that it did not ask about goes out of the record afterwards. Before, every compilation taken over from another command in the same target was left out with all that was made from it: a one-file edit after `check`, `clippy` and `test` in one target had 508 of 680 compilations made again and 103 build scripts run again (387 s).
- [x] Take a build script out of a record with the other command’s compilation that made its program, where nobody made it again, and with it what the script examined. The record of the build after an edit to a file such a script reads named the file as it had been, and never held: the same command again built again every time.
- [x] Say in `jato why` how many compilations of another command went out of a build because a build script had to run again.
- [x] Leave verified libraries of another command in place when a build script runs again. Exclude their unused profile copies and Make rules from a package test restored in an empty target.
- [x] Check package tests after workspace checks and builds on 161 packages, including a script that watches another crate’s edited file and an error in a crate the test never built.
- [x] Test the next workspace build after removing an unused library’s metadata, published copy or Make rule. Keep its freshness records out when the compiler outputs are missing.
- [x] Keep a build where a compiler lists a directory that one script created under `OUT_DIR` and filled with regular files. Exercise a macro, extra names, pre-existing contents, changed permissions and a backdated edit.
- [x] Keep the result when the script found an empty directory. Exercise `mkdir` succeeding in an empty target and failing when the directory already exists, including on a repeat after an edit.
- [ ] Measure search directories that several build scripts fill. Separate the case where one writer supplied every file a compiler saw.
- [x] Record a build where a compiler lists a build script’s whole output directory. Explain each name and its kind: a directory the script made, a file its C compiler wrote several times, and a file an earlier run left that the script found and kept. Exercise each from an empty target, where it was made, in a target Cargo built first, after an edit, file for file against a build from nothing, with every compilation asked for alone, and a file two scripts wrote, which stays refused.
- [x] Record a build where a listed output directory holds a name nothing of the build examined: an empty directory a script made, a link, a file left by an earlier version of the script. Say what the record would have to ask for (0.22.317: `ListingProof::unexamined` and `Parts::listing_dependencies` verify pre-existing untouched entries on disk — regular files left by an earlier build or interrupted `cc`/`ar` tool, pre-existing symlinks, and pre-existing empty directories — against every build write/create/remove/absent guard and cryptographically confirm `listing_digest(entries + found + extras) == digest`, recording their `(name, d_type)` in `listed.found` / `State::Dir(Some(found_digest), mode)` and reporting `only_there` prerequisites in `BuildRequirements::new` when `target_files=0`; entries created, written, or removed during THIS build without a kept file remain refused and named).
- [x] Record whole builds when a build script creates or recreates an `OUT_DIR` subdirectory (`mlua-sys` `out/lua-build/lib`, `libz-sys` `out/lib`) and fills it with `cc`/`ar` tools before `rustc` lists it, continue cleanly over carried recreated directories (`libgit2-sys`), and restore `earlier_link_probe` support after 0.22.305 `c_output` so failing `cc`/`c++` flag probes (`unrar_sys` `flag_check`) record both script and whole-build cache entries via `State::Probed(None)` (0.22.318: `Parts::only_script_tools`, `Parts::supplied_listing` tool-output support, `recreated_compiler_listings` + `ListingProof::file` `repopulated` support, `earlier_listings` reconciliation for `State::output_listing`, and `State::Probed(None)` link-probe discharge in `src/command.rs` and `src/scripts_cache.rs`).
- [x] Record whole builds when nested Cargo invocations in large populated targets exceed the 2 GiB predecessor-capture allowance (`capture=budget` on `olo_armadad`, `olo_pool_host`, `libaws_lc_sys.rlib`, and `fingerprint/*.json`) or when a downstream compiler probes a freshly written nested `.rmeta` after an unread removal (`inconsistent observations` on `rex-link/.../libolo_crash-*.rmeta`) (0.22.319: dedicated 32 MiB `REPLACED_METADATA_BY_CARGO` capture/verification reserve for nested Cargo metadata, sound `State::Absent` / `State::Replaced` fallbacks strictly on `capture=budget` / `last_budgeted`, and `taken_away` downstream `parts.units` read/probe reconciliation in `src/cas.rs`, `src/observe.rs`, and `src/command.rs`).
- [x] Avoid cascading `.rlib is gone` misses when Cargo pipelines a downstream library after an upstream library emits `.rmeta` while its `.rlib` is still compiling in-flight in the same session: `117` deduplicated misses / `1,299.3 s` CPU in 5 h on the shared host across `shiftup_llm`, `olo_mail`, `olo_kit_base`, `shiftup_evaltools`, `olo_diskbackup_ui`, `quinn_proto`, `ureq`, and `p256`/`p384`/`p521` (0.22.320: `Facts::emits_rlib`, `Job::expected_rlib`, `Job::rlib_in_search`, `Manifest::missing_in_flight_rlibs`, `Server::in_flight` / `InFlightRlibs` wait with pooled `Store` released and `before = scopes.events()` refreshed after wakeup, plus `pipelined_rlib_waits`/`pipelined_rlib_hits`/`pipelined_rlib_wait_ms` counters).
- [x] Keep whole builds when a single build script removes and recreates a listed `OUT_DIR` subdirectory under another umask (`0022` <-> `0077`, e.g. `mlua-sys` `out/lua-build/{include,lib}`, `13` live refusals in 80 min on `olo-prs4`) instead of dropping the whole build with `proof=ownership_or_order` (0.22.321: `State::recreated_directory_mode_changed`, `Parts::all_readers_after_recreation`, `replaced_dirs` + `replaced_repopulated` `State::Replaced` recording in `src/manifest.rs` and `src/command.rs`).
- [x] Eliminate 2–6.9 s `index-writer.lock` rollback stalls and `not stored: an output was evicted while it was being recorded` whole-build failures on large concurrent test builds (`11` live `shiftup-v2` builds spending `26–135 s` in `publish_build_ms` before giving up after 3 attempts) (0.22.322: read-only missing-object pre-check before linking or locking in `commit_queued`, parallel `PreparedObject::link` and rollback unlinks via `process_files`, early `Missing` and `TooLarge` checks before `object.claim` in `insert_submission`, lock-safe `CommitGuard` rollback ordering in `group()` before waking followers, index-checked `PreparedCleanup` outside the writer lock in `commit_queued()`, and `MAX_COMMIT_ATTEMPTS = 6` in `src/command.rs`).
- [x] After an edit that looks older than the build to C a build script compiles, the next command where the build is runs the script once more (`…-two.o changed (of 2 recorded)`). Find which record still asks for the object as it was before the edit (0.22.305: the `cc` tool record itself asked for the previous `two.o` bytes after `stat` + `unlink` before writing the new `two.o`).
- [ ] Measure on the host how many whole builds are recorded and put back per hour after 0.22.291, by project, and what the remaining refusals name.
- [x] Continue in place when another command replaced a compiler product. Ask Cargo for its producer and the observed readers. Check missing files and replacements together.
- [x] Follow Cargo’s freshness decisions after Clippy and two other packages’ tests. On the 158-package workspace Cargo asked for 374 compilations because byte-identical dependencies were newer than their readers. With verified dependency times it asked for two.
- [ ] Measure how often a changed native archive still forces a build script to run again after switching commands. Two archives with identical members in a different order can affect linking. Keep checking the complete bytes.
- [ ] Measure missed individual compiler hits when a metadata file has acquired a second hard link. Keep all checks that depend on the number of links.
- [x] Keep only the compilations used by a smaller fresh selection from a complete workspace without scripts. Preserve every retained compiler’s producers, leave the other package intact in the target and keep Cargo’s probes for the selected command. Check backdated edits, missing library roots, Clippy warnings and clean restores, including the extra names and Make depfiles that only the workspace used.
- [x] Measure fresh package selections with build scripts. Match script programs and runs to Cargo’s reads of the saved directives and fingerprints. Keep the larger selection where a nested build prevents that match.
- [x] Reject a whole build when a script uses another script’s output directly. Test both a live script and one answered from its record, followed by a package build in an empty target.
- [ ] Record the files a script reads from other scripts as dependencies within the build. Require every retained consumer to keep its producers when Cargo selects fewer packages. Exercise a changed producer, a missing file, a cached script and a path through a parent directory.
- [ ] Measure validation and startup separately for a fresh check of one package with scripts. Compare with Cargo at different loads. A check with no work to do can still be faster under Cargo.
- [x] Let the first Rust edit confirm the script’s earlier run in this target when Cargo reads its exact marker and keeps the files the script looked for before writing. Exercise a watched file change and a missing marker.
- [x] Let a different command confirm a script that Cargo kept in this target. Check the recorded warning, the executable, a lost marker, an older source edit and a change of features that runs a different script.
- [x] Measure the two input checks on warm builds with confirmed script outputs. Verify the workspace once where possible, including a backdated edit and a clean restore.
- [ ] Measure whether repeated target input probes dominate the first check after changing features in a workspace with multiple build scripts.
- [ ] Measure the first repeat after an edit with scripts that generate directory trees or run a Cargo inside their own output directory. A marker in an outer profile alone cannot confirm the inner Cargo’s decisions.
- [ ] Have a record hold in the target that made it where a build script’s archiver removed a file that was not there. The record says the file has to be absent, the file is its own output, and the next command runs Cargo once to find nothing to do and records again: 2 to 3 s after every build from nothing on the 158-package workspace, 150 ms on a two-crate one with the `cc` crate.
- [x] Preserve listings of compiler output directories on whole-build hits. Check outputs provided by a build script and its tools, including a C compiler fed through a pipe. Test a macro in an otherwise empty target with an added file and compare with Cargo, including Rust 1.89's shared dependency directory.
- [x] Verify a transitive library’s output directory when a nested Cargo clears it and a compiler then lists it. Recheck a script that replaces a nested warning file without reading it.
- [ ] Measure reuse with additional entries already present in a compiler output directory. Keep their observed names and kinds when the writer and each listing can be verified independently. Done in 0.22.291 for regular files the build examined; open for the rest.
- [x] Recheck native archives and generated source a library reads under `-L`. Check listings a macro uses there, including Cargo’s shared dependency directory. Exercise changes in place and a fresh target.
- [x] Leave rustc’s scan of each dependency’s own output directory out of a compilation’s inputs, as with Cargo’s shared dependency directory. Test a slow library searched while it is written, in an empty target and after an edit, and a stray file between two macro listings.
- [ ] Measure how many compilations recorded by 0.22.272 to 0.22.279 hold a listing of a dependency’s output directory taken while it was written, and how often one answers beside a complete one in the same build.
- [ ] Measure two macros that list Cargo’s shared dependency directory in one build on Rust 1.89. Such a build is not recorded today.
- [x] Give rustc’s Make rules the target names Cargo requested. Check the compiler’s stable output directory, an external target, paths with spaces, a busy edit and a clean restore.
- [x] Preserve the requested Make rule heads after a compiler error, including rules for outputs rustc never finished. Leave a file from an earlier run alone.
- [ ] Reduce the cost of naming compiler outputs during busy edits. Compare small and large dependency files with two compilers using the same output directory.
- [x] Keep the last script result Cargo confirmed for this checkout in a target several workspaces have used. Check repeated builds, the warning and executable, a generated file replaced with older bytes of the same length, and source and script input edits across checkouts.
- [ ] Measure how often shared targets need a new confirmation after replacing Jato or switching commands on a large workspace. Separate changed inputs from missing files and changes of executable identity.
- [x] Record a build whose scripts’ Cargos replace more than 128 MiB of what they linked. One build may read 2 GiB of files such a Cargo removes before its compilers write them again, and the refusal says which check failed.

- [x] Take the profile a script’s Cargo keeps for this machine, directly below a directory its script made, for that Cargo’s, and hold it where a command rests on the build.

- [x] Take away what a script’s Cargo kept of a build script’s printed lines when the script that started it runs again. A script that prints what its compilers said in the order they finished had every record say it must run again.

- [x] Keep a file that a script which ran again found in the target and left, also where the script was answered from its record. The record named a file as found that was gone, and every build after it had Cargo look at everything.

- [x] Know a file that a compiler or a script of the build wrote by where it is when asking who read it. By its bytes, the few lines of C every script tries flags on had 515 units compiled again for an edit that needs three.

- [x] Let a script’s Cargo keep its own target when its script runs again. Where the script runs again only because a crate its Cargo compiles has changed, and the build goes on in the target it was made in, that Cargo keeps what it holds of the crates that did not change: 130 s against Cargo’s 127 s at the same time on 158 packages, where it was 265 s against 113 s.

- [x] Record a build in which a script’s Cargo took a changed crate’s old archive or program away unread, before its compiler wrote the next, in a target no record describes. The release build before each push of the 158-package workspace ended `not stored: … removed … read=0 … proof=changed_bytes`.

- [x] Record and put back the `CACHEDIR.TAG` of directories that a script’s Cargo made. Without it the compilers that Cargo starts name their files from the directory above: after a build was put back whole they were looked up as other commands, compiled again and wrote other bytes.

- [x] Go on in the target where one build script runs again and another, which made a directory there for a Cargo of its own, does not. The record said that directory was not there, the build was left to Cargo, and every compilation was asked for again: an edit straight after the first build in a new target of the 158-package workspace took 261 s and 313 s, and the two builds after it 168 to 214 s and 9 to 10 s.

- [x] Keep saying of a script that ran again for its own Cargo’s compilations alone that it made its directory where there was none. The record after such a run named the directory for that Cargo’s compilers only, and the next edit was left to Cargo.

- [x] Put a build back whole in an empty target after a script’s Cargo found the empty directory one of its own build scripts writes to. It was recorded as a directory the build needs and nothing makes.

- [x] Say which path kept a recorded build from going on in the target directory, and why a directory there is not taken for its build script’s to make.

- [x] Put a build back whole under a Cargo from before units had directories of their own, after a script’s Cargo ran again for its compilations. That Cargo keeps a `deps` directory for the profile of this machine that holds nothing where it builds for a machine it was told, a compiler made again listed it, and the record named a directory nothing puts back. Run the scenarios for a script’s Cargo with Rust 1.89, whose Cargo writes `.rustc_info.json` and a unit’s `dep-` file in another order every time.

- [ ] Put the same build back at once after a build that went on in place where a build script made a directory in the target. The record says the directory was not there, Cargo is asked once more with nothing to compile, 4 to 13 s on the 158-package workspace, and only the build after that is put back.

- [ ] Let a test build go on in place where a script runs again for its own Cargo’s compilations. A test build starts from its record, the script finds nothing of what it wrote, and its Cargo asks for everything again.

- [ ] Let a script’s Cargo keep its target in an empty target and in another checkout: put back what that Cargo holds of unchanged crates before the script runs, where the directory is the Cargo’s own to make.

- [ ] Spare the second build after a new Jato in a built target. A nested Cargo writes `.rustc_info.json` anew when the Jato in front of the compiler is another file, the first record there says its script must run again, and the build after it has every nested compilation asked for once more: 186 s, then 218 s, then 18 s on 158 packages before the first hit.

- [ ] Say in `jato why` when a script ran again for a file it does not name in `cargo:rerun-if-changed`, and name the file. Cargo alone leaves such a nested build as it was: 106 s against 3.1 s for an edit to one crate of the 158-package workspace.

- [ ] Put a build back whole after a script used zig. Zig leaves a directory under `~/.cache/zig/tmp` that the script opened to change, the record says the script must run again, and the next run, 4 to 7 s with nothing to compile, is the first one a hit follows.

- [x] Record the first build after the build script of a crate changed that a script’s Cargo builds. The script’s program is that script’s by its unit, whoever of that Cargo’s compilers built it again.

- [ ] Measure the release build before a push on the 158-package workspace, with a few files changed, against Cargo alone: 441 s and 446 s with 0.22.256, never recorded.

- [ ] Cut what recording a build of 156,000 inputs costs: 38 to 42 s after a build in which every script’s Cargo ran everything, 2 to 3.5 s after an edit to one crate such a Cargo compiles, 1.3 s after a build in which no script ran.

- [x] Keep what Cargo keeps of a unit in a record only with what the unit’s compiler or script wrote. A check that had rested on Clippy’s build kept Cargo’s freshness records of Clippy’s compilations without the compilations and put them back later with a new time, and `jato clippy` said nothing about an edit that only the check had seen.

- [x] Rest on another command’s build whose script made a directory in the target for a Cargo of its own, and answer for that Cargo’s freshness records. Clippy after a check is recorded where two such Cargos at once had left it unrecorded.

- [ ] Find what GitHub’s runner says of a name forty links away while its first link is replaced. Two of 20,000 answers were not the file on Ubuntu 24.04 with ext4; here, on Fedora 44 with Btrfs, every answer is the file or a refusal for too many links. The test tells what was said when something of Jato’s is wrong.

- [ ] Compare a complete build against Cargo on the next large workspace with linkable libraries. Separate compiler metadata from path differences and check the dependency files of edited crates.

- [ ] Show the stale Clippy answer end to end in the suite. With a Cargo home of its own every build of the look-alike is recorded, and the answer only showed where Clippy’s build after the edit was not. The suite fails without the fix by what the check’s record holds.

- [x] Find the builds that are never recorded in real workspaces. A command that follows another and has no record of its own has Cargo look at every one of its units again: with the fix alone, Clippy on 150 crates took 4 to 26 s with nothing changed while its build went unrecorded. On a clone of a 158-package workspace no check in a built target was recorded, for the five reasons above.

- [x] Have watched programs tell of the calls that made them wait most: the names on the way to every library a compiler is given, the length asked of a file just opened, and Cargo’s repeated reads of a crate’s freshness record. A compilation with 150 libraries waits for 390 calls instead of 3,300.

- [ ] Cut what a note costs. Each is three calls of its own before the one it tells of: the process’s number, a look at the socket, and the send. On the 159-crate chain a check from nothing sends 315,000 notes and still takes 9.6 s against Cargo’s 4.4 s. Measure a page the kernel empties in a forked process for the number, and memory shared with Jato in place of the socket.

- [ ] Measure what recording one small compilation costs and where: 10 ms each on the 159-crate chain, 1.7 s of a 9.6 s check from nothing, most of it looking up libraries that the compilation before it had just recorded.

- [ ] Find what the kernel reports on Ubuntu 24.04 for a build of one small program after an edit: 2,375 calls on GitHub’s runner against 873 on Fedora 44, for the same sixteen-crate chain with the same compiler and Cargo.

- [ ] Tell of a directory’s listing. The C library reads the entries from inside itself, so each listing is still reported: 310 calls for a compiler given 150 library directories.

- [ ] Stand in for `__realpath_chk` and `canonicalize_file_name`, which C programs built with checks call, once a C compiler or linker is seen to ask for many real names.

- [ ] Answer `realpath` for a name relative to a working directory whose own name is longer than a file can be opened by. The C library finds such a directory by going up from it; the stand-in says the name is too long.

- [ ] Find why commands that follow one another in one target still ask Cargo about every compilation again on the 159-crate chain: the first `jato check` after `jato test` (3.4 s against Cargo’s 0.15 s, `rechecking nested Cargo fingerprints` and `rechecking Cargo fingerprints`), and `jato check`, `jato clippy` and `jato test` after an edit to a crate the build script’s Cargo builds (3 to 11 s against 0.3 s, the Clippy one `not stored: inconsistent observations of …/fingerprint/bin-oa`).

- [x] Publish an installed Jato without the network, so that an install no longer rewrites the registry index’s settings under running builds and leaves them unrecorded.

- [x] Keep a build in which a Cargo that a build script started read a file in the target directory and wrote it anew with other bytes. Leave the file in place and have that script run again where a build starts from the record. Exercise a replaced Jato, an edit and a repeat after it, and a script that read the file itself.

- [x] Measure how many builds a day another program’s refresh of the registry index leaves unrecorded, now that Jato’s own installs no longer cause it: one refresh rewrote 92 index files, left ten running builds unrecorded and sent about 15 commands to Cargo. There are one or two a day, 0.2 to 0.4% of what agents wait for.
- [ ] Compare a file of the registry’s index by the versions a lock file names, and the index’s `config.json` by its contents, so that a refresh leaves the builds that run beside it recorded.

- [ ] Measure what a build that starts from a record with a replaced script input costs over one put back whole, on a workspace whose build script builds another target with Cargo.

- [x] Continue from the recorded build after an edit to a crate that a build script’s own Cargo builds, and after a change to a file a build script reads by an absolute path in the workspace. Attribute the copy of an input kept under the name it was opened by to the scripts that examined it. Treat a program a script made and started as that script’s output.

- [x] Keep a build in which one build script changed something only it had examined: a file in its output directory replaced after it was examined, in any whole build; what a Cargo it started asked about and wrote anew; and a file outside the workspace and the target directory that it read and changed or could not be shown to have left alone. Say in `jato why` which file has the script run again. Keep refusing a second link, a second script, a stray and a file Cargo or its compilers examined.

- [x] Let a build read up to 1 GiB of files that tools replace in build script output directories, with the limits of 16 MiB a file and 8,192 opens.

- [ ] Put a continued build back whole in an empty target when the build script’s own Cargo found directories there that its earlier run had made (`examples`, `incremental`). Today that record is one to start from with the script run again.

- [ ] Measure the edit loop of a large nested build now that the script’s earlier output is left out before it runs again: an edit inside a crate the nested Cargo builds, against the same edit left to Cargo in place.

- [ ] Count the reads that objects a nested build replaces still need, and feed the stamp cache from the compilation that wrote them. (What a full Zig build asks of the allowance for files opened for update: 50 MB for four programs in one workspace, 25 MB of lists read twice. The allowance is 256 MiB since 0.22.340.)

- [ ] Keep a build made in a populated target that no record vouches for when a nested Cargo replaces its old program there (`removed …/out/inner`).

- [x] Start from the recorded build in an empty target where a build script made a directory in the target for its own Cargo (`target/armadad`): leave out what that Cargo’s compilers wrote there. Give a build that is put back the inner profiles’ `.cargo-lock`.

- [x] Go on from the build in the target when a build script has to run again there: for test builds, and where the script made a directory for its own Cargo. The directory is proven by what that Cargo compiled, and only for the script that runs again.

- [ ] Exercise a build in which a script’s Cargo took its previous program away before linking, where the build could not go on in place for an editing spell or a busy machine. In a target whose build is not the recorded one it is recorded since 0.22.258.

- [ ] Ask Cargo again only for what cannot be vouched for when a built target has `nothing to start from`. Today every compilation of the earlier selection is asked for again, which is a build from nothing wherever the cache does not hold them.

- [ ] Let a script that runs again find the files it looked at and wrote outside its output directory, a wrapper beside its Cargo’s target for one, and that Cargo’s own records. Today they are taken away with everything else it wrote, and its Cargo asks for every inner crate again.

- [ ] Prove an empty directory a build script made in its output directory. Nothing it wrote lies below it, so the same build again in that target has `nothing to start from`, and Cargo runs the script again.

- [ ] Find what kept Olo’s suite from being checked where it stood on Dec 17 (0.22.250, `target/armadad now exists (of 1 recorded)`, 1,357 crates made again by two commands in a row, the first `proc-macro2`). Only the first line of `jato why` was kept; Olo keeps the whole report from its next publish on. A look-alike with Zig, cached compilations and an edit does not show it.

- [ ] Say in the first line of a miss that the build in the target could not be checked in place and how many units Cargo was asked for again, with the stage that failed. Today that is further down in `jato why`.

- [ ] Find why compilations miss the cache when Cargo is asked for a script again right after a build was put back (4 of 12 in the look-alike, a `.d` file of another size).

- [ ] Name in the miss report a keyed variable whose value is a path outside the workspace and the target, and say whether a result that is missing was evicted or never stored.

- [x] Keep a compilation on its original paths when a relative link below the target leads above it. Exercise chained and dangling links, a library link in a searched directory and in `OUT_DIR`, an `--extern` path and a linked output directory. Retire older results that read such a link.

- [ ] Measure the listing of searched and written target directories before each compilation in a target with tens of thousands of files in `deps`. Check whether one listing can serve all the compilers of a build.

- [x] Keep a cached build script’s original file check when a later compiler reads its replacement. Reject overlapping reads, second writers and changes during staging.

- [x] Check relative compiler output paths before choosing a target alias. Exercise parent steps through symlinks and a safe mounted standalone compilation.

- [x] Track extra rust-analyzer folders by their original URIs. Check shared workspaces, moved links, removals on wake and cancellation before loading.

- [x] Route shared rust-analyzer diagnostics and clears by buffer text and document version. Check late updates after editor switches and reopens.

- [x] Keep parent traversals in compiler arguments on their original paths. Verify native archive selection, old cache entries and a safe mounted build.

- [x] Check queued rust-analyzer reads against the requesting editor’s text after startup and workspace loading. Remove cancelled requests and messages from detached clients.

- [x] Keep shared rust-analyzer queries on each editor’s own text. Discard stale reads across buffer switches and retry only safe reads whose positions still apply.

- [x] Recover an earlier result of another Cargo command after eviction. Stop at the first available record for each command and verify it before reuse.

- [x] Let focused tests record passing results even when the whole binary runs unobserved. Show which backoff applied and why an observation was incomplete.

- [x] Reserve 16 MiB for small, settled native tool outputs after the shared snapshot budget runs short. Keep the combined open limit and report charges by caller.

- [x] Explain why a read followed by a write in the target directory prevented recording. Distinguish a nested Cargo from a script that also read the file.

- [x] Explain the final decision to verify or delegate an edited build. Keep paths out of the new fields and suppress declines when another recorded build works.

- [x] Give final whole-build comparisons a separate 16 MiB reserve for unchanged external indexes. Verify script isolation, whole-read accounting and refusal on changes or exhaustion.

- [x] Spare compact entries during optional cache trimming when the scan can advance. Compare repeated trims with and without a saved position and check hard limits, headroom and explicit GC.

- [x] Support direct edits with plain `jato run`. Check Cargo’s terminal progress, argument quoting, warning summaries and failure status. Show each announcement once, including when Cargo takes over.

- [x] Break down DirectTest dependency and guard failures in `jato stats`. Report the same reason in `jato why` and `JATO_LOG` without exposing input paths. Check that a direct hit leaves all fallback counts unchanged.

- [x] Explain nested compiler input replacements in logs, `jato why` and `jato stats`. Distinguish probes, reads, separate tool invocations and writes by the parent script.

- [x] Support consecutive quiet runs after editing modules and included data used by one binary. Check partial undos, the 64-file limit, changed dependencies and a second edit during linking.

- [x] Exchange both executable names on Linux after a direct run edit. Test nonrecursive cleanup, a missing destination, verified library links and a stale search directory across consecutive edits.

- [x] Explain refusals for external files opened for update. Include the original size, recording scope and failed check. Exercise the shared read limit in both script and whole-build recording.

- [x] Let build scripts snapshot up to 128 MiB of generated outputs while keeping the shared limit of 8,192 open attempts. Report charged bytes and distinguish both limits in refusal diagnostics.

- [x] Support quiet runs after editing a package-local binary root. Verify explicit and default selections, leave sibling binaries fresh and defer ambiguous or feature-gated selections to Cargo. Report lookup, compilation, verification and publication times in `JATO_LOG`.

- [x] Recompile a single edited `src/main.rs` for quiet native runs. Verify the original Cargo build on every edit, keep direct outputs out of the cache and leave Cargo able to rebuild the binary even on a backdated revert. Test consecutive edits, failures, new inputs and other commands sharing the target.

- [x] Let a waiting plan or script update share its index transaction with one small publication. Check both arrival orders, size and count limits, separate indexes and independent retries after rollback.

- [x] Explain why a replacement prevented recording. Distinguish an output snapshot limit, different bytes and multiple links. Check ownership for Cargo running inside a script.

- [x] Name missing diagnostic targets in JSON and `jato why`. Learn plans with an explicit root manifest and check member defaults, feature selection and a direct repeat after Cargo fallback.

- [x] Follow dependencies compiled by rustc during Clippy diagnostics. Recover a displaced plan from observed metadata and check mixed Clippy histories, a cold worktree, backdated edits and missing feature variants.

- [x] Share the long part of an uneven BLAKE3 split among all readers. Check digests, short reads and checkout names that span the split.

- [x] Keep dependency warnings and verified compilations when an edited test fails. Check the next failure and the repair against Cargo.
- [x] Honour Cargo’s colour settings on build hits and direct launches. Replay a saved test warning through a pipe, on a terminal and through a pipe again.
- [ ] Compare warning order with Cargo when two independent dependencies report diagnostics and a third fails to compile.

- [x] Publish upgrades while running Linux builds and native tests keep their executable. Cover compiler and script helpers, tracked Cargo publication after a gate, cross-filesystem copies, failed installs and cleanup of unleased images.
- [x] Preserve the absolute and workspace-relative absence checks when compilers collide in a temporary directory above the workspace.

- [x] Keep a build across a proven temporary directory collision. Test a creator edit, a directory listing and a pre-existing directory.
- [ ] Measure how often temporary directory conflicts still cause a miss in large parallel builds.

- [x] Preserve the compiler’s unused dependency mode for linked tests and their option probes. Keep source warnings, deny settings and pipelined metadata delivery.
- [x] Compare complete error and warning summaries after direct edits with Cargo, including several error codes and a source message that resembles a compiler summary.

- [x] Report explicit test selectors and abnormal exits on the direct and parallel paths without relaunching a failed test.
- [x] Match Cargo’s capture advice after a non-quiet Rust harness exits abnormally. Keep custom test programs separate.
- [ ] Preserve multi-target rerun summaries in Cargo order under `--no-fail-fast`.

- [x] Check repeated execution options and build-only flags before a warm launch, including command aliases, a package selected twice and mixed documentation selectors.
- [ ] Compare mixed short flags and Cargo option boundaries across more subcommands and program argument forms.

- [x] Compare signals, explicit test exits and collected failures against Cargo in direct, serial and parallel runs. Include an option forwarded to the test program.
- [x] Preserve the first failure in Cargo order when parallel tests finish out of order. Skip only tests that no worker has claimed.

- [x] Exercise CLI, environment and configuration settings with a warm run, a backdated edit, a custom test program and `--exact --nocapture`.
- [x] Compare failed direct tests with Cargo for the rerun hint and process status across libraries, binaries, examples and custom tests.

- [x] Let Cargo reject invalid verbosity on a warm build, run or test. Exercise combined options, global flags and forwarded arguments.
- [ ] Check diagnostic and execution paths for other repeated single-use options after a successful run.

- [x] Distinguish a rejected compiler query from a compilation failure in `jato run`. Check a cached rejection, a signal and a real exit of 143.
- [x] Compare direct test harness arguments and launch announcements with Cargo when the caller selects quiet output in configuration or on the command line.

- [x] Retain verified fingerprints when Cargo sees a new runner and after a workspace wrapper rejects a compiler probe. Check that a script reading the configuration still observes the change.
- [ ] Compare fresh and changed runner settings inherited from a parent directory with runs from nested packages in the same workspace.

- [x] Confirm the ordered fingerprint for a large crate and recheck original and newly included files after a link count change. Cover an unsaved buffer and a symlink.
- [ ] Measure repeat diagnostics on a large crate with several test targets that share the same source files.

- [x] Keep source spelling, unsaved changes and the first failing attribute check across parallel readers. Test a file included by a library after restoring its timestamp.
- [x] Compare clean and edited diagnostic verdict checks when the selected crate itself includes thousands of files.

- [x] Scan large outputs for embedded paths using the same bytes as the digest. Place a checkout path across a split, repeat the original build and verify two copies, including an escaped path.
- [ ] Compare the CPU cost and time to return with several simultaneous large links. Measure when competing reads are better left serial.

- [x] Measure the first rustc probe in a new cache and compare bounded parallel input reads against the serial digest at chunk and block boundaries.
- [ ] Measure scans of large outputs for embedded paths, including a path that crosses the boundary between two readers.

- [x] Report the first command recorded for a path and the conflicting contributor. Change an included file between two real compilations and check the reason and refusal together.
- [x] Identify both contributors to the intermittent Rust 1.89 scratch directory conflict. Concurrent build script compilers and concurrent library compilers can both collide.

- [x] Keep the original compiler argument of a workspace wrapper on direct test edits. Verify that its failures reach the caller.
- [x] Reuse a directly compiled test even after Cargo saw an executable with the same name. Keep its exact observed inputs and exercise a backdated failing edit.
- [ ] Measure the cost of restoring several portable direct test units in a new worktree after a change to an upstream crate.

- [x] Check sibling headers against one script marker when the profile is locked and every output will be verified. Keep all absence checks for other paths.
- [ ] Measure the remaining time spent matching script inputs to output records on real native packages with deep include trees.

- [x] Preserve the original result across an executable replacement and two test launches with both direct modes off. Cover an atomic swap and a different path.
- [x] Check an existing target after changing Cargo runners or replacing a custom rustc wrapper used for a test dispatch.

- [x] Compare repeated test dispatch in a target with thousands of generated files. Avoid walking the full output path to identify its ordinary profile.
- [ ] Measure reuse of a verified script marker across consecutive files in a generated directory. Exercise a symlink replacing the second file.

- [x] Check the same settled index across sibling scripts without a second initial read. Verify a changed index, rejected link, another inode, separate builds and exhausted budgets.
- [ ] Compare script path selection, directory checks and output verification on a repeat with thousands of generated headers.

- [x] Keep the active Cargo compiler cache on a compiler-only edit between a Clippy check and a regular build. Verify retained outputs and reject an unrelated cache edit.
- [ ] Measure how many unchanged dependency fingerprints still need checking after a target switch with a changed build script.

- [x] Keep changed Cargo probes in both serial and parallel comparisons, including the final candidate. Exercise a test-only include and a library edit with old timestamps.
- [ ] Measure the cost of selecting an earlier build with many concurrent edits across separate worktrees.

- [x] Reuse a verified binary and test verdict after relinking. Check the observed executable separately and catch a backdated edit in a test-only include.
- [ ] Measure file diagnostics in a worktree without a previous test executable and with a large number of related local crates.

- [x] Record source paths with binary digests in linked plans. Skip the redundant workspace plan read on a fresh compilation and preserve enrichment on a hit.
- [x] Measure the cost of checking thousands of local source files on a clean focused test repeat.

- [x] Reuse the kernel observer’s name buffer and keep link probes through hidden directories, dot components and parents across page boundaries.
- [ ] Separate time waiting for kernel notifications from time checking each path on a large workspace link.

- [x] Match Cargo across quiet and regular builds and direct launches, with compiler warnings, script warnings and executable lists.
- [ ] Measure repeated verbosity switches in a workspace and the cost of retaining both Cargo transcripts.

- [x] Keep warnings when `run` and `test` launch directly, after an edit, an intervening `test --no-run` or a test runner dispatch.

- [x] Preserve complete failed prebuild diagnostics and JSON, show progress once, and let a compiler or Cargo use the combined output budget on either stream.

- [x] Rule out older rustc results after source and dependency edits. Exercise undo with a second changed input and distinguish workspace files from dependencies of the same name.
- [ ] Measure how much of the time from the last compiler to Cargo exit comes from resolving paths on builds with many compile-time inputs.

- [x] Distinguish changed build-script output from failed reads in existing-target checks. Share the actual digest of a stable file between candidates, including after a mismatch.
- [ ] Measure how often switching between check, build and Clippy changes each kind of recorded script output in one target.

- [x] Measure the shared read budget on three nested Zig builds. Charge each large index check separately and test a same-size edit with an old timestamp.
- [x] Measure repeated small index checks on larger native builds. Separate the page minimum from bytes actually hashed before changing the limit.

- [x] Retain unit-test diagnostic plans when the explicit test and dev debug levels match. Check unequal settings and an error confined to a unit test.
- [ ] Measure how often other test overrides are identical to their inherited values. Verify package-specific settings before accepting any additional cases.

- [x] Verify an earlier flag probe’s `readlink` on a regular output through the first compiler that replaced the file. Reject a check by a later writer alone.
- [ ] Count repeated or overlapping flag probes in native dependencies and measure how often the first writer lacks a verified file condition.

- [x] Carry several workspace input mismatches through the live binary check and the ordinary build lookup. Verify an undo and a previously unseen combination of inputs.
- [ ] Compare lookup time with compilation and linking after a change to a shared library used by several executables. Include a branch switch that changes more than four inputs.

- [x] Recheck directories that a script made outside the target. Confirm the same target with Cargo and carry the original condition for every script that used the directory.
- [ ] Compare the time to verify generated files and directory entries in a shared tool cache across more than two nested builds. Keep directory and name limits explicit.

- [x] Keep each file condition on a directory of generated headers, including script hits. Require the compiler to finish before an archiver reads a replacement object.
- [ ] Measure native directories with mixed file and subdirectory entries. Keep their old listing and all file conditions until each path can be checked.

- [x] Separate the first lookup miss from the check that ruled out reusing the script’s live outputs. Record the input type without including source or environment values.
- [ ] Compare snapshot declines across generated headers, objects and archives in repeated native builds. Separate the byte limit from files that change mid-read.

- [x] Preserve plan order and byte accounting when decoding a large set in parallel. Verify both halves of the Cargo inventory, including missing paths.
- [ ] Measure diagnostic startup across simultaneous worktrees on machines with two to eight available CPUs.
- [x] Keep a local diagnostic success across an edit that reports an error. Test undo with the manifest path folded into the code and then change an included file.
- [ ] Compare local verdict lookups on long sequences of distinct warnings and errors. Measure reads of a large prior diagnostic when every edit needs the compiler.

- [ ] Profile remaining recording costs after a Rust edit. Compare a library with generated headers against one with an empty script.
- [x] Verify a retained script after compiler edits, including a preexisting generated file and a backdated script input. Compare first repeats on a real native dependency.
- [x] Measure the cost of checking large generated trees when no inputs changed. Separate validation of script outputs from Cargo startup and compiler work.

- [x] Verify successive replacements of a native output across a mix of immediate writes and settled timestamps. Check both script cache settings, link count, mode and read budget.
- [ ] Count the bytes and time spent taking these snapshots during large native builds on filesystems with coarse timestamps.

- [x] Verify Cargo’s binary selection across dependency features and environment changes, and avoid decoding unrelated binaries when selecting focused tests.
- [x] Check direct execution after Cargo switches between two versions of the same program. Retain binary plans with distinct executable digests through ranking.
- [ ] Compare first-repeat validation time after a feature switch with the cost of rechecking changed compiler environment variables.
- [x] Compare cloning, buffered copies and early writeback for a newly linked executable. Count writes on the edit and the revert. Keep cloning and overlap writeback with verification.
- [ ] Check the writeback overlap on larger programs and simultaneous test links, including a saturated disk. Keep a bound on how many dirty bytes a recorder can request at once.

- [x] Keep the first native tool’s check on an output and verify ordered replacements inside a script. Exercise a compiler running in the script’s output directory and in the package.
- [ ] Measure how often repeated native writes still need Cargo on populated cross-compilation targets.
- [x] Index direct test inputs by producer once per consumer. Preserve alias paths, companion files and conflicting observations.
- [x] Measure decoding time on a long library chain. Read both compact and earlier test plans, including after an upstream edit.
- [ ] Measure unchanged and edited tests with many unrelated library targets. Compare plan lookup, validation and the actual test run.

- [x] Guard compiler results against procedural macros deriving values from Cargo paths and the working directory. Check a copy, a separate target, direct tests and diagnostics.
- [x] Recheck compilations that can observe whether Cargo selected the package directly. Exercise both directions with a fresh target and an existing one. Retain observed compiler directories across unmounted tests.
- [ ] Measure how often a location guard for a macro prevents a compiler hit on a worktree switch. Distinguish shared library reads from other reasons for a miss.

- [x] Check linked archives against the metadata producer before a direct diagnostic. Exercise an old, a missing and a current archive with and without target mounts.
- [x] Share raw target reads across plans for one linked compilation. Index each consumer’s dependencies for a diagnostic selection.
- [ ] Compare linked plan costs on a restored unit and on a fresh compilation with many generated inputs.
- [ ] Measure selection on wide workspaces with few edges per crate and many build script outputs.

- [x] Tie both archive digests in direct test plans and units to the same contents. Replace a library while recording and check that a known raw digest can still recover its own session-independent digest.
- [ ] Measure how often direct tests can recover a normalized archive digest by raw checksum on a second target.

- [x] Reuse the observation and new input positions of a file read by several retained compilers. Verify a backdated edit after restoring the shared file’s readers.
- [x] Reuse root classification between the parallel and ordered input checks. Compare a generated catalog and a workspace of 139 packages.
- [x] Compare classification and sorting costs for deep target paths without allocating a component list for every file.
- [ ] Measure time spent checking external script inputs near a deep checkout with many environment paths.

- [x] Skip decoding an older whole build after verifying a conflicting workspace digest. Exercise a revert and a change to another input.
- [x] Measure lookups when edits alternate between packages. Keep up to four pairs of digests in memory per lookup and reuse the existing file stamp table.

- [x] Check a large set of unchanged indexes across concurrent native cross-builds and still reject a changed file or one above the per-file limit.
- [x] Recheck native links and build script executables after a header edit. Verify the old and new bytes before accepting a replacement.
- [ ] Reduce the first verification pass after a native header edit. Keep declining to store any build that changed an index it read.

- [x] Verify a script-created nested Cargo target and thousands of generated headers without weakening a restore’s original absence checks. Exercise a sibling directory and a backdated library edit.
- [ ] Measure the first repeat with multiple nested targets sharing an ancestor. Separate profile checks, repeated lookups and the Cargo pass.
- [ ] Measure checked, same-location reuse where a path needs escaping in Makefiles or JSON.

- [x] Report the first failed check when a focused test rejects its compiler plan. Keep filenames and values out of the new fields.
- [x] Exercise cold sibling tests with and without target mounts. Distinguish a missing archive from an unavailable generated path.
- [ ] Measure absolute archive lookups by compiler and linker in unmounted builds. Check whether they can be avoided while preserving literal path reads.

- [x] Bind script results and their compiler plans to the locations that supplied them. Recheck a moved dependency even when the script emits only one digit.
- [ ] Measure how much of a moved build Cargo can keep after its scripts run again. Compare a generated file with and without a path inside.

- [x] Avoid preparing a full batch for an empty note queue. Reject malformed and truncated datagrams in every active recording.
- [ ] Reduce the remaining kernel round trips on link lookups in a warm dependency chain. Compare alternating edits to the same command under Cargo.

- [x] Skip copying identical workspace plans on a restore. Test competing profiles with obsolete and current plans in both orders.
- [ ] Measure how much of the remaining plan time goes to decoding arguments and transitive dependencies on large workspaces.

- [x] Let Cargo continue after a unit commits while keeping the index writer through scheduled sync. Check visibility, contention, retries and shutdown.
- [x] Let build script and saved state publications hand scheduled syncs to the supervisor. Cover replacement with shared files, removal of the last reference, and the script and state lookups after commit.
- [x] Measure how much time a sync holds up Cargo during capacity trimming. Keep the writer lock or a reservation through every pending removal on the worker.
- [ ] Compare the share of scheduled syncs that finish on the worker in a large cache under real eviction pressure. Separate the waits of later publishers from the time on Cargo’s critical path.
- [ ] Compare the time from compiler exit to the next compiler start under sustained index writes. Include the wait shifted to other writers and the last recorder.
- [ ] Reserve more counter space before adding another shared metric. Keep every existing slot and the stamp buckets at their current offsets.

- [x] Distinguish host library settings from the requested check after a build script or procedural macro compilation.
- [ ] Count profile checks that need Cargo in workspaces with external dependencies. Measure how many could reuse a library observed in a target compilation.
- [x] Keep nested Cargo profiles and features out of direct plans, including on compiler hits.
- [x] Compare index writes and waiting time on repeated nested target builds with compiler hits.
- [ ] Measure nested cross builds during shared index contention and separate recording time from compiler time.
- [x] Keep nested path scripts with their invoking workspace, learn missing libraries in one fallback and report skipped diagnostic plans.
- [x] Measure and share script input checks between diagnostic and test plans for one linked compilation.
- [ ] Separate script binding lookup, guard allocation and serialization costs for linked packages with thousands of headers.

- [x] Keep preexisting script inputs separate from generated replacements during seeding and partial restores. Check the program after cleaning as well as on the original target.
- [x] Keep unselected readers of a replaced library out of a borrowed build. Exercise check, Clippy, build and test with the same assembly dependency. Keep verifying any test executable a new compiler reads.
- [x] Keep verified rustc dependencies across Clippy selection changes. Compare Cargo fingerprint checks, build script reruns and native archive bytes across four cycles.
- [x] Verify the script result Cargo accepted in an intact target. Compare repeated commands, a new target and a missing published executable with plain Cargo.
- [x] Measure alternating check, Clippy, build and test. Restore Cargo’s own compiler cache only between verified local selections. Check scripts that read it.
- [ ] Measure the first cycle after Cargo accepts generated files on a large workspace. Separate compiler probes from changes to generated archives.

- [x] Match focused diagnostic checks with a workspace check across required local dependencies that disable a nonexistent default feature. Test empty and populated default features separately.
- [ ] Measure which remaining changes in package selection involve development dependencies, optional features or target conditions before extending plan reuse.

- [x] Keep independent compilations when a script replaces a changed file in its output directory. Check what it sees, all retained readers, symlinks and hard links.
- [x] Preserve the original script input for restores after verifying a replacement file in a live build. Compare the running program with plain Cargo across edits.
- [x] Prefer a verified script that ran for a more recent Cargo selection to a stale record of the requested command. Exercise a switch from a JSON prebuild to a test.
- [ ] Count remaining rebuilds when switching between native check and link profiles on long-lived targets. Keep archive order part of the digest.

- [x] Save small, freshly generated binaries from the verified inspection buffer. Check compression, root detection and the boundary with larger shared objects.
- [ ] Measure additional physical writes and storage per metadata change on other cloning filesystems. Compare memory budgets and incremental builds.

- [x] Send link lookups through the observation library. Exercise short buffers, a directory descriptor, a missing entry and link replacements across observation modes.
- [ ] Count how many link lookups still reach the kernel in a large build using bindgen. Measure lookups relative to a directory descriptor separately.

- [x] Keep identical rewrites by a nested Cargo as both inputs and outputs. Check a warm target with a different cache, a changed child program, a backdated source edit and configuration Cargo overwrites.
- [ ] Measure nested build refusals in large cross builds. Count changed contents and bytes beyond the snapshot budget separately.

- [x] Track Cargo launched by a build script when script caching is off. Change a configuration file Cargo itself replaces and verify the program after each edit.

- [x] Preserve the complete native output argument in the recipe. Check bytes, diagnostics and failures for both forms of `-o`, as well as reuse across checkouts.
- [ ] Measure native misses due to generated object name differences across checkouts. Look for exact command reuse by upstream build systems without guessing what the tool does with a filename.

- [x] Preserve the initial file condition when an assembler probes an existing output, including a tool working inside the output directory. Limit reads across scripts and share verified digests.
- [ ] Measure refusals and bytes checked for native archives on larger debug builds and cross builds. Count the cases that exceed each read limit separately.

- [x] Wake waiting compilers after a successful publication, including a shared transaction. Keep the queue locked during any retry after a missing object or an abort.
- [ ] Measure coalescing waits and the slowest caller over complete eviction cycles without an imposed delay. Check how much queued cleanup moves to subsequent publications.

- [x] Preserve the error from a failed lookup through build, script, compiler, test and direct diagnostic reuse. Check permission changes, missing names, non-directory components and dangling links.
- [x] Keep a binding generator’s watched Cargo target separate from an environment read by rustc. Exercise an edited header with a restored timestamp.
- [ ] Measure how many direct plans are rejected by a watched environment variable supplied to the script only. Keep values and caller paths private.

- [x] Learn a missing workspace library and the inputs of its build script while Cargo checks its consumer. Exercise both a package selection and a file with a renamed dependency.
- [ ] Measure additional compiler probes during diagnostic recovery in workspaces with many build scripts. Compare against the number of repeat Cargo fallbacks avoided.

- [x] Recheck vacated cleanup slots at the front of a queue outside the writer. Report the wait separately and verify that two queued batches can proceed while the writer is occupied.
- [ ] Compare cleanup slot wait, index writer hold and build elapsed time during capacity trims with similar numbers of files. Track pressure on publishers that also use the shared slots.

- [x] Include the owner of a removed or renamed module when Git also lists edits in another package. Check both owners when a link points into another member. Use the importing package for a module named through a symbolic link in an explicit file or directory argument. Recognize generated directories by their cache tag and keep an empty directory selection separate from automatic discovery.
- [ ] Measure the work to check deleted files in crates with many test targets. Investigate using previous observations to narrow coverage while accounting for changes to the module tree.

- [x] Count empty command lookups after a recent eviction separately from exact republications. Test a recipe collision, stale and future hints and an ordinary compiler miss followed by a hit.
- [ ] Measure empty lookups and exact republications per entry kind alongside compiler time over a shared cache cycle.

- [ ] Compare repeated eviction of build scripts, probes and native tools per thousand recordings over a full day at a fixed cache size.

- [x] Give a waiting publisher a turn between optional cleanup batches. Check hard limits, reset on a budget change and continued progress even with a full queue.
- [ ] Measure cleanup frequency, queue latency and capacity required by bursts across a full day of mixed builds.

- [x] Use up to four workers for a full reserved batch without taking another cleanup slot. Test names on both sides of all worker boundaries.
- [ ] Compare the time spent waiting for reserved names against the effect on other writes during concurrent builds on slower devices.

- [x] Take the dedicated retirement slot first so two ordinary publications can release the writer while removing unrelated files.
- [ ] Measure how often the two shared slots fill during bursts of large whole-build replacements on a busy cache.

- [x] Group verified batches of retired objects by directory before dividing up the ownership checks. Include removal and close times in `jato why`.
- [ ] Compare time spent removing objects, closing files and waiting for a writer during large builds across multiple busy filesystems.

- [x] Retry the search once after the closest partial build fails a check before staging. Exercise loss of an object owned by one of two builds.
- [ ] Count actual recoveries by failure reason and the number of compilations saved in busy workspaces. Compare lookup latency with the extra search disabled.

- [x] Follow an external directory replaced after an entire check with the path missing. Exercise both a path dependency and an explicit extra directory. Check file and directory symlink swaps as well.
- [ ] Measure save latency when many independent watched root directories share a busy parent. Check updates to intermediate symbolic links in a chain.

- [x] Copy small compiler files with bounded reads and writes. Check growth, truncation and both sides of the 64 KiB boundary.
- [ ] Compare clone and copy costs for larger metadata on a busy filesystem with many overlapping workspaces.

- [x] Use modification times already read for verified direct records to coalesce cleanup timestamp writes. Cover short and disabled retention settings, time errors and future timestamps.
- [ ] Track cleanup of shared test compilations and diagnostics during long edit sessions with a small overlay byte budget.

- [x] Defer diagnostic metadata copies until a compiler runs, verifying both the initial hit and the private copy. Test replacement with different bytes of the same size and an old timestamp.
- [ ] Measure how many verified metadata files a single diagnostic compiler wave actually opens on wide graphs. Keep transitive search paths intact.

- [x] Collect verified diagnostic compiler identities across dependency levels and publish them in bounded transactions. Keep failed probes out and release each compiler permit promptly.
- [ ] Compare busy-writer skips and repeat probes on shared indexes. Separate time in probes, compiler admission and index sync.

- [x] Explain fingerprint reads during Cargo selection, including nested builds and a fresh cache on an existing target.
- [ ] Measure how often verified builds are unavailable when the cache changes between commands on one target. Count rechecks separately from calls Cargo makes because a file is genuinely absent.

- [x] Learn missing plans for local path overrides on the first diagnostic fallback. Check a renamed library, a new package selection, a change of compiler driver and a backdated build-script input.
- [ ] Measure first and second edits separately for workspaces with local overrides. Check how often a missing dependency still needs another Cargo pass.

- [x] Measure the five-second interval from the actual completion of a successful sync. Retain the 128-commit trigger, forced cleanup and retry after failure.
- [ ] Compare total time holding the writer for index syncs against the number due by elapsed time or by commit count during busy and quiet periods.

- [x] Let a resumed trim secure a bounded slot before taking the writer. Verify that it reserves every name, checks each digest again after commit and lets unrelated publications through.
- [ ] Compare the time from index commit to the end of cleanup with time holding the writer, including periods when several publishers have to queue for the extra slot.

- [x] Group larger saved sessions with waiting publications. Limit the combined file count and check refcounts at the boundary, after rollback and on independent retry.
- [ ] Measure the fraction of larger sessions that join a waiting publication in mixed build and test workloads. Track retries and restored state separately.

- [x] Keep a Cargo directory probe separate from a superseded build script listing when the script came from a hit. Test additions, removals and an unrelated edit.
- [ ] Measure how often retained directory readers still prevent reuse after a migration change. Compare a simple include with generated includes in a large workspace.

- [x] Preserve both the script's initial absence check and the later compiler's read of the generated file after a script hit. Exercise a fresh target, a warm repeat and identical bytes already present.
- [ ] Measure remaining refusals to store nested tool inputs after script hits. Check separate directories for probes, headers and compiler outputs.

- [x] Split large reserved removals among bounded workers after commit. Join them before releasing any name. Exercise both encodings, linked directories, replacements and a short last group.
- [x] Share one cleanup slot across workers for reserved batches from 128 files. Recheck a partial batch with raw and packed files that another writer claimed.
- [ ] Compare reserved removal times and writer waits per thousand files during shared capacity trims. Account for changes in filesystem load, syncs and re-publication of retired objects.

- [x] Keep a live build after losing compiler outputs or Cargo markers. Check borrowed libraries, missing siblings, generated headers and edits with older timestamps.
- [x] Explain rejected partial restores and missing retained outputs by category, without additional paths or values.
- [ ] Measure how often each placement check fails in populated targets. Separate missing files from changed files, lost records and mixed targets.
- [ ] Measure recoveries across build, run, test, check and Clippy. Compare compiler requests and extra script runs with earlier versions.

- [x] Honor diagnostic deadlines during source discovery, metadata admission and compiler probes. Cover a blocked Git command, a saturated slot, a stuck probe and a failed sibling. Report the selected tool on timeout.
- [x] Verify compiler identities in bounded groups before seeding a diagnostic wave. Exercise one available compiler slot and a subsequent edit with an error.
- [x] Record a small native index already read before an update open only with a verifiable initial stamp and an unchanged result. Distinguish changed or unsettled inputs.
- [ ] Measure where the first direct workspace check spends its remaining time after grouping identity probes. Compare compiler CPU and elapsed time on warm edits too.
- [ ] Investigate nested Cargo fingerprint replacements on cross builds without forgetting inputs that the nested tool examined.

- [x] Let Cargo start a dependent crate after a check has captured its inputs, diagnostics and metadata. Exercise replacing the metadata in place while the writer is busy, restoring the original bytes and checking the next diagnostic. Compare package checks and Clippy with and without writer contention.
- [ ] Measure metadata publication on workspaces with many independent crates and real concurrent writers. Count requests that run out of background workers and compare time through the last worker.
- [x] Let Cargo continue while a full batch of plans from compiler hits waits for the index writer. Keep successive replacements in order through independent writes, oversized plans and retries. Exercise a check with a blocked writer and a diagnostic immediately after it returns.
- [ ] Compare worktree restores with real competing publications, including workspaces where most compiler hits have no diagnostic plans. Separate time before the first crate, time at batch boundaries and the final wait.
- [x] Let compiler plan refreshes and build-script input updates join a waiting publication. Keep each compiler’s plans together and join the oldest units that fit. Exercise failed commits, separate indexes and standalone retries.
- [ ] Measure how often large plans leave room for only one unit under the byte limit during a cross-worktree restore.
- [x] Resume long capacity scans behind the oldest 4,096 entries. Keep each contended scan and batch bounded, including after a budget change or a stale position.
- [ ] Measure resumed capacity scans on a shared cache. Compare rows scored and writers per GiB, one-hour returns by kind, sync time and total writer waits over complete trims.
- [ ] Measure mixed command sequences with many compiler hits and a few new publications. Compare the plan updates that join a publication with those that retry independently.

- [x] Observe names passed to `fstatat` and `statx` with `AT_EMPTY_PATH`. Check passing tests, scripts and macros before and after a file appears.
- [ ] Measure the extra cost of observing descriptor-only metadata calls. Keep the kernel and library paths equivalent when a filename accompanies the flag.
- [x] Restrict focused diagnostic guard checks to candidates reachable through recorded upstream variants. Reject an unchecked plan if another edge needs it.
- [x] Share a source inspection across one fingerprint, its observed inputs and verdict coverage. Preserve symlink, permission, editor and hard link checks.
- [x] Count entries displaced by publication separately from capacity evictions and explicit retirements, including replaced compiler sessions.
- [ ] Measure workspace plan lookup and verdict replay with a wide dependency graph. Bring cold startup and warm workspace checks closer to Cargo while retaining observed input checks.
- [ ] Compare replacement bytes and capacity evictions by entry kind on a busy cache. Measure how often discarded variants would have been used again.
- [ ] Reproduce the Rust 1.89 temporary directory conflict during simultaneous compiler publications. Track which process looked for the directory before another used it.

- [x] Preserve distinct verified diagnostic selections across a compiler hit and a shared library stem. Check both diagnostics and exit status after editing shared sources.
- [x] Count upstream plan fallbacks by their first missing edge, separately from checks for which Cargo is disabled.
- [x] Retain a bounded set of selected plans without Git. Verify each local key and exercise replacement at the cap.
- [ ] Compare plan lookup and compiler times on large Git worktrees after switching among previously checked package sets. Track time spent on unrelated sources during a file check.
- [x] Track intermediate compiler outputs in a script that checks and replaces an object. Keep checks of earlier files and failed compiler observations.
- [ ] Measure the remaining initial file probes in native scripts across cold targets, warm repeats and package switches.

- [x] Let compilers that shared an update of diagnostic plans or script bindings return at commit. Verify all joined requests before the steady sync starts.

- [x] Let a small saved session join a waiting writer. Keep unclaimed private files out of group transactions and wait only on conflicting cleanup reservations.
- [ ] Measure end-to-end build times with small and large saved sessions together. Compare cache write counts, retry counts and total compiler wait at the ordinary minimum duration.

- [x] Let workers return after a grouped commit and bound large unreserved removals. Test previously reclaimed objects, both cleanup slots occupied, aborted commits and damaged batches.
- [ ] Track publish and retire wait with concurrent whole-build replacements. Check the time through the last recorder as well as the other writers' waits.
- [x] Retry a transient third metadata link once with a fresh check of every input. Split a single conflicting writer out of a publication group.
- [ ] Compare time spent checking transient links against compilation time avoided on large projects. Measure persistent third links and mixed publication groups separately.
- [x] Avoid writing workspace diagnostic bindings for external Cargo script hits and reserve replacement and capacity removals together when bounded.
- [ ] Measure the last publisher's latency alongside the queue during sustained cache turnover. Track time in sync, commit, file removal and closing retired files separately.
- [x] Reuse direct diagnostic and focused test results across unchanged parent directory steps. Check both the shared module and the intermediate directory even when the edit changes only the route.
- [x] Omit unused metadata files for terminal binary diagnostics and avoid rewriting identical compiler option markers.
- [x] Distinguish compiler failures from fallback during Cargo planning or build script staging.
- [ ] Measure shared modules with many examples and integration tests, including edits to a module reached through more than one relative name.

- [x] Keep absolute file lookups valid when another checkout still holds an identical copy. Exercise scripts, presence tests, file names observed by Rust and data under an existing target.
- [x] Skip records from the earlier observer without counting a failed script or test lookup as damage.
- [x] Preserve a caller’s open descriptors while passing compiler observations. Check the fast path with its preferred descriptor already in use.
- [x] Compare link queries, directory changes, descriptor reads and edits to sources using procedural macros with independent Cargo builds.
- [x] Keep raw and relocated file digests separate during candidate checks. Exercise an unmounted build after deleting the original checkout and after replacing a path dependency’s metadata.
- [x] Seed a direct dependency check from saved queries after deleting the original unmounted target. Require the signature error on both stable and the pinned nightly.
- [ ] Measure how often rustc canonicalizes dependency archives on hosts without mounts. Test any improvement with a literal absolute read of that same archive.
- [ ] Measure the cost of location checks for generated source and native tools on a multi-package build. Find cases where the observer can establish an equivalent file name across checkouts without trusting an equal digest alone.

- [x] Give the README a Jato banner, a comparison with Cargo and Kache, and a short install and usage guide.
- [x] Read and publish from processes with equal PIDs in different Linux namespaces. Test immediate replacement after a crash under `JATO_TEST_PID_NAMESPACES=1`.
- [x] Allow unrelated index writes while a publishing process removes reserved object names. Exercise simultaneous retirements, a waiting publication, a replacement with retained bytes, an older writer and optional updates.
- [ ] Compare the time spent on reserved names, synchronous deletion and steady sync during sustained capacity trims. Include large single-state batches that keep the writer. Measure end-to-end waits on an ordinary worktree.

- [x] Install embedded libraries through unique temporary files and verify their contents. Exercise same-PID staging and repair while a reader has the previous copy open.
- [x] Verify deep target paths in one lookup and remember each emptied ancestor once. Exercise a configured target symlink and reject links beneath it.
- [x] Reuse unmarked script objects when recording a whole build. Exercise an edited script input, root-marked text and a new target with spaces.
- [ ] Measure script preparation, publication, stale output cleanup and total time on projects generating many headers with both observers. Check changes that cut the time spent unlinking files on a busy filesystem.

- [x] Group small replacements while keeping every retired object out of later claims in the same transaction. Exercise both storage layouts, failure and retry.
- [ ] Measure index commits, wait and deferred unlinks on overlapping real workspaces after grouping replacements.
- [x] Identify which output failed in-place validation and count the first cause for each omitted compilation. Keep the added fields free of user paths.
- [ ] Measure how many partial builds start with missing outputs, changed fingerprints or a changed script input shared by many parts. Check whether an isolated missing output can be restored when every other input and output still matches.

- [x] Check all targets Cargo selects for a shared source file, including targets with no previous successful compilation. Keep a single named integration test focused.
- [x] Resolve test, example and bench roots through symlinks and custom manifest paths. Keep the named target in mixed file and package checks.
- [x] Retry direct coverage for a helper behind a parent's `cfg(test)`. Resolve module paths with spaces and `..` when checking Cargo's depfiles.
- [ ] Measure package diagnostic latency for files shared with many binaries and for a module first seen through a test harness.
- [x] Reuse checked outputs of the previous focused test under the test directory lock. Exercise a changed executable, a missing companion, an unexpected directory entry and concurrent use.
- [ ] Measure how often successive filters of a large test suite use the same program, and how much time remains in preparing and launching it.
- [x] Avoid extra metadata links after a library finishes. Exercise pipelining and a complete hit across four crates.
- [ ] Measure bytes written when staging just-linked test programs with buffered copies on a busy cloning filesystem.

- [x] Check Cargo feature unification across package, workspace and development dependency selections. Compare file and package diagnostics after a profile change in a manifest, a configuration file and the environment.
- [x] Exercise ordinary diagnostics after a test build selected only the library harness. Require `cfg(not(test))` errors to reach the caller.
- [x] Widen file checks for spaced and nested test attributes. Exercise both a cold check and an edit with a warm plan.
- [ ] Measure how often changing package selection forces Cargo to repeat a check with the same compiler flags. Keep direct reuse only where the full feature requests can be proved equivalent.



- [x] Look past clusters of compact entries while bounding scored rows and probes. Test ties, fresh entries, the hard limit and actual removals.
- [x] Report the largest number of unlink attempts from one entry and count extended scans and their evictions.
- [x] Distinguish changes in source, metadata and link counts without exposing the file name in the new fields. Cover serial checks, parallel checks and a later hit.
- [ ] Compare extra candidates scored with extra entries evicted under sustained publishing. Check the effect on small entries requested again within an hour and on time spent holding the writer.



- [x] Recheck declared variables supplied by Cargo configuration on a warm target and after switching commands.
- [x] Separate the caller’s search paths from Cargo’s additions when learning a plan from a compiler-only build.
- [x] Keep command-line configuration, feature switches and alternate profiles out of plain diagnostic plans.
- [x] Keep exact spellings of declared macro settings across target changes, warm builds and diagnostic retries. Exercise a macro that stores only the length.
- [x] Stream large dependency files, reject incomplete reads and unescape compiler environment names. Test a split record, a missing final newline, escaped names and oversized inputs.
- [ ] Measure freshness work after changing a declared variable in a project with several profiles and target selections.
- [x] Guard paths observed through build script directives and distinguish a library search list used as data. Test both cache layers with moved roots and the same libraries.
- [x] Check direct test and diagnostic verdicts after search path changes and source edits.
- [ ] Measure direct plan refreshes when crossing shells with different tool paths.
- [x] Check the caller’s library search path on builds used to fill an empty target for a different command.
- [x] Check a compiler’s literal PATH even when Cargo sees an extra directory of C tool wrappers.
- [x] Keep the caller’s environment dependency when a leaf build script overrides the same variable.

- [x] Verify both files in a direct library result and publish them together. Cover a missing partner, damaged metadata, corrupt messages, oversized records and a long warning stream.
- [x] Share portable edits across worktrees after checking all path flags. Bind newly location-dependent direct results to the workspace and target.
- [ ] Measure direct test reuse after switching worktrees in larger projects. Separate compiler reuse, linking and actual test time.

- [x] Separate settled file digests from older writers on coarse clocks. Exercise raw, archive and relocated file keys across upgrades.
- [x] Recover library plans after losing the input record for the build script. Exercise aliased path patches, backdated edits, failed builds and repairs.
- [ ] Count the next fallback reason after recovery in large worktrees. Check whether a different Cargo selection still needs to request another plan.
- [ ] Measure repeated hashing of fresh files on devices outside the cache mount. Identify additional filesystems where multigrain timestamps can be verified cheaply.

- [x] Group diagnostic plan writes after restored compilers. Bound memory per Cargo command and test both a failing last unit and synchronous recording.
- [x] Let parallel test programs share pending publications and recency writes. Check open failures, counters and the per-worker limit.
- [x] Check filesystem support before relying on multigrain timestamps on Linux 6.13 or later.
- [x] Check both file digest caches on Linux before 6.13. Exercise small files, large inputs, tagged archives and derived keys.
- [x] Compare parallel deletion and higher deferred close limits on Btrfs. Keep the existing limits after measuring both CPU and elapsed costs.
- [ ] Measure how much of a busy writer’s hold is due to objects from just one retiring entry. Look for lower-cost ways to retire large compiler states.

- [x] Check direct diagnostics and tests through a registry crate that re-exports a patched library. Cover missing and same-name plans, backdated changes, first use after an edit and unrelated registry dependencies.
- [x] Compare repeated check and Clippy diagnostics across many crates. Reuse matching file checks within one request and bound the temporary cache.
- [ ] Measure how often an opaque dependency still requires Cargo after changing a patch. Distinguish compiler probes from the metadata rustc needed without weakening the check.

- [x] Finish a queued group before continuing a pending capacity trim. Exercise different budgets, a hard limit, shared files, replacement and aborts.
- [x] Compare matching Rust and Go edits in private Git projects. Time the first build, unchanged commands, a type error and repair, then program and library edits.
- [ ] Follow the shared writer over a full eviction interval. Compare contention, retries, total commits and time spent in sync with a similar interval before the change.
- [ ] Reduce the time from a library edit to running the dependent program. Measure compiler observation, linking, object storage and publishing separately.

- [x] Keep both primary and dependency Clippy plans and apply current lint options and package markers to the selected graph. Compare edited and unchanged dependencies with a clean Cargo target.
- [x] Keep diagnostics from a rebuilt dependency across repeats and filter changes. Check verdict caching both on and off.
- [ ] Measure how often a direct check changes dependency lint settings. Separate the time to lint newly included packages from the time to replay unchanged diagnostics.
- [x] Recover missing library plans in a single Cargo fallback. Exercise excluded dependencies with different package names, aliases and library names and a backdated type error with whole builds disabled.
- [x] Verify small read-write indexes within the observation budget. Change the last of 384 files and test the per-file limit.
- [x] Keep original absence checks when continuing a nested build in its own target. Check both script modes, crossed host and target profiles, a busy or absent lock, a symlink and a changed input.
- [ ] Measure library plan recovery on larger checkouts. Count the requested libraries, fingerprints rechecked, primary Clippy plans and direct checks on the following edit.
- [ ] Investigate the next refusal after a native header edit. Distinguish real reads of an old object from probes of a name the tool replaces. Keep changed inputs out of the cache.
- [ ] Compare index sync and commit times on a loaded filesystem after grouping writes. A writeback hint shifted stalls to individual commits on a private Btrfs fixture.

- [x] Restrict Clippy's secondary lookup to the missing rustc artifacts. Exercise two libraries of the same name, a patched dependency, a live metadata rescue and a missing lockfile.
- [x] Reject a diagnostic plan whose dependency stem disagrees with the filename. Cover binary and legacy records.
- [x] Reuse source stamps from attribute checks within one lookup. Check symlinks, exact path spellings, edits between commands and unsaved buffers.
- [ ] Measure direct checks on large workspaces after upgrade. Separate initial plan loading, secondary selection, compiler time and fallback reasons.

- [x] Share the index writer among small publications already waiting in a build. Exercise successful and failed transactions, shared files, plans, script records, replacement of old objects and a full group.
- [x] Skip busy admission locks when sampling permit usage. Leave live tickets alone and keep the other queue's counts available.
- [x] Avoid opening every ticket for a compiler that is still waiting for a full pool to release a place. Check priority, starvation and compiler death.
- [ ] Measure commit sharing on busy development builds after upgrade. Compare writer time, retries, publications and end-to-end return times for like selections under like loads.
- [ ] Compare the time spent checking occupied compiler slots with the time spent reopening their lock files. Preserve the handoff at exec and fairness across builds.

- [x] Recheck unverified dependencies when learning a diagnostic plan from a populated target. Exercise an upgrade and a backdated edit after plain Cargo.
- [x] Observe inputs introduced during direct compilation. Change a file read by a procedural macro after an edit redirects it to a new path, then check diagnostics and the focused test against clean Cargo.
- [x] Check new macro effects, symlinks and directory permissions in direct, whole-build and passing test records. Distinguish traversing an output directory from looking for a shared library.
- [x] Pass the synchronous wakeup flag by value and check the result on a real Linux listener.
- [x] Verify a local procedural macro by its shared library digest. Replace the file with an older valid library in an otherwise current target. Check an unchanged macro recaptured after its consumer.
- [x] Keep the absolute checks on directories along the path to a named toolchain without tying those probes to the checkout’s location.
- [x] Keep verified workspace metadata reusable on Rust 1.89 when an unrelated output appears or another worktree lacks the original dependency directory.
- [x] Match generated-file checks to Cargo’s actual run marker for a custom build script. Check that switching from a build-only test to a live run retains generated headers.
- [x] Keep generated headers and observed directories through a Rust-only edit and several changes to a script input. Compare the script’s answers with plain Cargo, and force a new run after deleting the header.
- [x] Reproduce a second Cargo pass for a missing split debug companion when the successful compiler cannot be cached. Test the effects of the retry on a macro and verify only complete replacements by one compiler.
- [ ] Look for other split debug retry causes in repeated builds across checkouts. Compare the preceding compiler refusal, debug group and primary files with the checkout that supplied the starting build.
- [x] Open a warm lock file without first trying to create its directory. Check independent lock ownership when several threads open a cold file together.
- [ ] Compare lock acquisition costs under an ordinary shared build load. Separate opening the file from waiting for a writer.
- [ ] Measure how often compilers repeat path resolution along the same prefixes. Reduce observation cost without overlooking a symlink or a missing component.

- [x] Recheck direct tests and diagnostics when a dependency includes a file by absolute path outside the checkout. Verify an edit with test replay disabled.
- [ ] Measure the cost of checking compiler inputs shared by many packages, including toolchain libraries, before and after switching the toolchain.

- [x] Distinguish a tool opening an index for update from a tool changing it. Check both whole builds and script replay, including direct diagnostics, backdated changes and replacement of the file.
- [ ] Measure repeat restores with Zig across target directories. Separate changes to the tool index from reads of an existing object that a linker replaces.

- [x] Recheck a path dependency that keeps the same package name and changes its library name. Cover external, excluded and configured patches with direct diagnostics and focused tests.
- [x] Verify a live external library before a direct test. Change its inputs, follow links to other manifests and check discovery through a workspace member pattern.
- [ ] Measure how checking local dependency manifests scales when hundreds of workspace dependencies use paths. Keep repeated tests of tiny packages fast.

- [x] Reproduce conflicting answers to the Linux mount check across simultaneous compilers. Check a private directory name from another PID namespace and compare dependency files with a fresh build.
- [x] Reuse only digest-verified package declarations and resolve member paths again on each query. Change the destination of a patch while the old package stays intact.
- [x] Compare a focused Clippy edit and its unchanged repeat on workspaces with 1, 64 and 256 packages.
- [ ] Measure workspace validation separately from plan lookup after switching between packages with a populated target and after adding a package.

- [x] Match warm tests and launches when scripts probe files and directories they then create. Verify the same inputs again in a fresh target.
- [x] Match a change to a regular file's link count across both input lookup paths, build scripts, procedural macros and passing tests. Keep older manifest encodings readable for eviction.
- [x] Count index waits, holds, syncs and unlink time by operation, and classify native tools that could not be recorded without storing command details.
- [x] Compare direct Clippy against Cargo after changing a non-member path override and its consumer together.
- [x] Preserve metadata links observed inside rustc incremental state independently of saved session reuse. Release a private name when rustc replaces the file.
- [x] Check a sibling dependency’s source and metadata before using a direct verdict. Repeat the failing focused test with result caching disabled.
- [x] Verify local patches supplied in Cargo configuration, including overrides outside the workspace and a renamed library.
- [x] Follow path dependencies of workspace members selected by Cargo using a character class in the pattern.
- [ ] Measure the cost of checking declared dependencies on large workspaces and add verified direct test reuse for unchanged external packages.
- [ ] Measure the cost of recording a link count on every observed regular file, including compiler outputs that Cargo hard-links after compilation.

- [x] Keep Cargo’s check-time binary values for integration tests, including a first use after a source edit and a check after a linked test build.
- [x] Compare direct checks and Cargo on edited examples, benches, custom targets and harness-free checks. Keep compiler warnings consistent.
- [x] Release sweep preview locks even when a concurrent fork retains a descriptor.
- [x] Keep a script’s file checks when a header or assembler probe replaces its output. Bound the reads, reject hard-linked outputs and check permissions.
- [x] Keep independent generated files separate on restore. Check writes through both names, a deliberate hard link, a nested Cargo build and compiler metadata.
- [ ] Measure the cost and benefit of recording the link relationships of script outputs when those names all lie inside the target.
- [x] Verify live launches after Cargo keeps generated paths. Cover script markers, edits to runtime data, nested directories and alternate roots.
- [x] Batch optional worker explanations. Retain command logs and preserve newer explanations.
- [ ] Measure how often the per-build probe budget runs out on large native libraries.
- [ ] Compare writer wait per commit and the number of skipped explanations during concurrent native builds.
- [x] Replace outputs and diagnostics on repeated publication with identical conditions. Exercise a wrapper path change, shared files, new objects, changed diagnostics and stale test selections.
- [x] Race a restore against replacement of the same entry. Check that an obsolete reader cannot retire the new result as damaged.
- [x] Keep the original check on a replaced file across Cargo selections. Verify the executable in a fresh target with script caching enabled and disabled.
- [ ] Measure how often native tool probes of existing generated files prevent recording a repeat build. Include an assembler and a header generator.
- [x] Verify generated runtime data for live launches. Check arbitrary filenames, versioned shared libraries and concurrent use of the target by another package.
- [ ] Measure live launch costs with thousands of generated outputs. Separate path validation, stamp lookup and rehashing.
- [x] Recheck existing Cargo fingerprints on default build, run, check and Clippy misses after another builder has written the target. Cover backdated sources, switched caches and redirected script outputs.
- [ ] Measure unit requests after changing selections in populated targets. Retain more verified dependencies across equivalent selections without trusting timestamps.
- [x] Share cache handles among workers in one Cargo command. Keep each worker’s pending writes private and the scratch lease through the last worker.
- [ ] Measure peak descriptor counts at high concurrency during object publication and restoration. Include simultaneous full and partial hits.
- [x] Recheck a populated child target after a backdated edit, with script caching enabled and disabled. Distinguish nested Cargo looking up a Rust source from the script examining it.
- [ ] Measure how many nested Cargo units can reuse an independently verified child build after a script reruns. Include mixed profiles and a target outside the observed tree.
- [x] Recover a missing diagnostic plan when Cargo considers an existing check fresh, including after an upgrade. Keep the rebuild scoped to the missing check.
- [ ] Measure the cost of learning missing targets in a package containing many integration tests. Count repeat fallbacks after widening the selection.
- [x] Exercise a cold build with fewer descriptors than the fixed observation and external target descriptors, plus a warm restore and an edit.
- [ ] Profile observation overhead on small linked edits at low and ordinary file limits. Separate compiler time, supervisor work and process launch.
- [x] Reuse the variant scan for diagnostic plan recovery and trimming. Check dependencies in short read transactions and test metadata, environment, alias and index mismatches.
- [ ] Measure plan recording and direct diagnostics separately on a large workspace with many worktrees. Compare repeated source edits with a change of package selection.
- [x] Exercise conflicting raw and compressed copies, remote refills, shared objects and failed diagnostic restores after interrupted publication.
- [ ] Measure restoration under concurrent eviction with mixed storage settings. Record object lookup time and repair frequency separately.
- [x] Capture the first build script when Cargo creates a new target below a link or a parent component.
- [x] Record temporary probes from anyhow and aws-lc-sys when the script removes the compiler output inside its own scratch directory. Test the original lookup before generation, including a successful missing-header search and cleanup of an older object.
- [x] Limit an explicit incremental sweep to named tracked targets. Protect nested targets, locked or replaced directories and unrelated cache trees.
- [ ] Measure whole-build hits after the first persistent-target repeat of scripts that generate conditional headers. Separate the first changed condition from warmed edits.
- [ ] Measure time spent finding, validating and measuring idle sessions in an explicit sweep limited to a large target.
- [x] Follow macro expansion spans for file diagnostics. Keep the original error and the position of the selected call.
- [x] Recheck linked and escaped target paths under the right lock. Finish compiler-only retries, check v18 targets and reject redirected fingerprint removal.
- [x] Keep a build script’s canonical output directory distinct from the path Cargo supplied, including when the configured link moves before the next build.
- [x] Respect the configured target in direct diagnostics and tests. Distinguish both spellings in compiler plans, environment values and results.
- [x] Skip optional recipe and cache-wide explanations while the writer is busy. Keep the target report and count missed updates.
- [ ] Compare index_reason_busy, wait time and repeated test backoff on warm shared-host builds after deployment.
- [ ] Measure fingerprint selection and late retry costs on a large linked target with both Cargo layouts and several worktrees.
- [x] Retain analyzer targets while Cargo or a compiler holds them, including a profile with no incremental directory and a cross build. Expire a separate checker independently and preserve linked and unrelated directories.
- [x] Check activity below a profile during the byte count. Cover nested cross builds, recent build script output and a file updated without changing its parent.
- [x] Keep startup, capability probes and shim backups from following old links. Cover two installation directories, a program replaced at the same path and a failed capability probe.
- [ ] Measure profile lock checks on expired analyzer targets with many saved compiler sessions and a low open-file limit.

- [x] Hold cache directories open for object publication, reads, capacity eviction and stray cleanup. Exercise moved staging buckets, rollback after replacement and links in the cache, including the analyzer logs and direct-test directory.
- [x] Check the requested mode before reusing matching bytes from a single-object restore.
- [ ] Compare writer hold time by number of files and distinct shards retired, with concurrent readers and a low descriptor limit.

- [x] Group repeated object digests by lookup slot and format each raw or packed path in one allocation. Exercise a large restore with unique and repeated files.
- [ ] Measure object lookup separately from writing and publishing on large real workspaces under storage contention.

- [x] Keep failed write opens, exclusive creation and missing temporary paths in compiler, script and test records. Check an identical preexisting target file separately.
- [x] Preserve prior directory existence when a script writes inside it. Check both directions on a clean target and carry the condition across Cargo selections.
- [x] Recheck self-bound Unix stream socket names before replay. Detect listeners and unconnected datagrams. Test delivery to a service named like a Jato supervisor.
- [ ] Measure Unix datagram use in otherwise reusable programs. Keep a run with a private datagram channel only once every peer and unconnected send has been verified.

- [x] Bind launch settings to a verified build when executable bytes and diagnostics match across different builds. Exercise republishing, rollback and eviction.
- [x] Recheck a target that appears during a restore before publishing staged files.
- [ ] Measure how often a direct launch falls back after a Cargo replan. Reuse only when both package metadata and script exports are verified.

- [x] Check the parent directories of target outputs before recording or replay. Preserve a link installed after the build and the external file it names.
- [ ] Measure the cost of parent checks on a large no-write hit and a partial restore. Preserve the same checks for configured targets that are themselves links.
- [x] Keep retry cleanup inside the selected target even when a script writes through a parent path or a directory symlink. Check both log files after a forced retry.
- [x] Keep the result of a failed removal as an input. Never replay a deletion on a replacement file.
- [x] Recognize Cargo 1.89 replacing a build script before executing it. Keep earlier reads by a script or another tool visible.
- [ ] Compare the cost of walking target directories from an open descriptor with the time spent removing files on a busy build server. Check both shallow and deeply nested outputs.

- [x] Distinguish Cargo comparing its own metadata from build tools reading or updating an existing file under the target. Cover replacement, in-place changes and appends in builds and tests.
- [ ] Measure how often nested tool caches change a file after reading it. Consider partial reuse only where Cargo will run every affected reader and writer again.

- [x] Explain a missing output or skipped script before the next Cargo pass in both reports. Separate verification from cleanup. Remove a name only once and preserve unrelated programs and Cargo locks.
- [ ] Compare missing outputs, skipped scripts and unverified fingerprints on large builds after deployment. Track cleanup time per file separately on Btrfs and ext4.

- [x] Check literal shell, wrapper, loader and job settings before replaying a test. Preserve duplicate and empty search path entries. Verify direct execution and both supervised launch modes.
- [x] Skip Cargo host and version queries when a direct launch has no runner or binary path to resolve.
- [x] Match the toolchain and native library paths Cargo adds for both proxy and standalone Cargo.
- [ ] Measure warm and cold launches on larger projects with custom runners.

- [x] Pass new caller values into edited direct compilations even under tool prefixes. Preserve workspace defaults, forced values and script exports at runtime and invalidate incompatible plans.
- [ ] Measure fallback frequency for parent and Cargo home settings. Reuse observed exports only when all configuration sources, precedence and caller overrides are verified.

- [x] Visit large sets of objects in index order and reuse negative lookups during publication. Check duplicate outputs, the producer tag and local and remote restoration.
- [x] Bound the number of scans during large eviction retries. Cover missing, repeated and changed outputs and incompatible encodings.
- [ ] Measure publication wait and hold times after deployment with multiple concurrent writers and large compiler states. Track how often eviction recovery needs at least 64 objects.

- [x] Include caller-visible Jato settings in test pass keys. Keep forced suites parallel and free of test observation even when Cargo supplies a conflicting value to the runner.
- [ ] Measure test recording avoided in large forced suites and check how often runtime settings vary between ordinary runs.

- [x] Defer reading location-bound records during exact lookup after the first candidate. Retain partial restores across six checkouts and report skipped records.
- [ ] Compare skipped exact lookups and eventual partial-restore reads on large edits with competing checkout histories.

- [x] Verify files added to a direct diagnostic by an edit, including Git files, directories skipped during discovery and external target files.
- [x] Preserve upstream metadata stamps across repeated diagnostics and verify staged copies. Check that later worktrees can use a repaired pair and verdict.
- [ ] Measure diagnostic cache reads across worktrees with frequent edits to dependencies. Separate time spent on metadata from target discovery and waiting for the compiler.

- [x] Stop scoring eviction candidates when the next last-use time and entry ID cannot improve the batch. Check ties, legacy rows, recent entries and the scan limit.
- [x] Compare deferred file close limits in both storage modes during repeated builds and on private copies of the same cache.
- [ ] Measure how often eviction reaches the full window in production. Separate the cost of scoring from object retirement, sync and closing files.

- [x] Let the first workspace become ready immediately. Check analysis errors and reloads before accepting CLI navigation replies, and report queued requests and timeout stages.
- [ ] Separate rust-analyzer startup, workspace analysis and request processing on a large cold worktree. Check what happens to a daemon started from a short-lived job.

- [x] Reserve the size of a single compressed record during lookup. Keep decode limits and support for unknown sizes, concatenated frames and checksum checks.
- [x] Compare serial and parallel file removal inside the index writer on private copies of small and large build outputs. Keep serial removal given the measured hold times.
- [x] Rank compiler plans as they are decoded. Preserve the order of live metadata lookups and count exact duplicates without copying them.
- [ ] Measure remaining diagnostic memory on large worktrees. Separate compressed records copied during lookup, retained plans and file guard storage.
- [ ] Separate time spent retiring entries from file removal and sync in contested publishes with a realistic mix of compiler states and whole builds.

- [x] Bound reads for changing files and damaged local objects. Stop streaming expansion before writing excess bytes. Restore literal bytes and relocated text from the same packed object.
- [x] Reuse files after binary path inspection, including new compilations and parallel batches. Keep independent copies when recovering from concurrent eviction.
- [ ] Count buffered binary reuse across ordinary edits on large workspaces. Compare time spent probing new objects, copying fresh output and rechecking a cloned snapshot on busy and idle disks.

- [x] Preserve directory entry types through the observer, script reports and listing checks. Exercise a new Cargo target, a build script and a cached test that read the type without a separate stat.
- [ ] Measure observation on filesystems without native directory entry types. Compare large listings and link replacements during a build.
- [x] Verify workspace discovery before repeating a focused test and return Cargo’s exit status on compilation errors.
- [x] Verify workspace membership and targets in file-only diagnostics, including an unchanged verdict after a wildcard member breaks.
- [ ] Reduce the file-check cost of validating Cargo metadata on large workspaces. Measure guard verification separately from compiler time and test changing the selected manifest path.
- [x] Keep the full workspace selection with explicit files and verify coverage before reporting diagnostic success. Align JSON and exit status for unverified files.
- [x] Measure redundant Cargo metadata queries when a direct diagnostic falls back. Share verified inputs where the selections agree.
- [ ] Measure the remaining first-diagnostic cost after a whole build in a large workspace. Separate plan loading, target discovery, dependency preparation and compiler time.
- [x] Return a structured diagnostic error when a Cargo metadata failure prevents selection in JSON mode.
- [ ] Measure discovery costs for large wildcard workspaces and track how often a new selection needs Cargo metadata.
- [x] Guard the layout of the selected package before dispatch. Test new main, binary and library targets, including one created by a test.
- [x] Include parent and Cargo home settings in direct diagnostics and test selections. Exercise caller-supplied compiler wrappers.
- [x] Exercise project-level compiler wrapper configuration and command-line configuration files, including relative paths and Cargo’s precedence rules.
- [ ] Measure configuration reads across build setup, target discovery, job selection and diagnostics. Check nested Cargo invocations with their own directory settings.
- [ ] Measure diagnostic plan refresh on projects with inherited configuration and follow target discovery across workspace membership changes.

- [x] Bind direct tests to the checked upstream workspace manifests, including after a Rust version override.
- [x] Skip unrelated test harnesses and avoid reading files to rank a unique stem. Verify file opens and failures after changing targets.
- [x] Measure selection time and peak memory on 200 plans in fresh processes and verify skipping unrelated plan bodies in a Git workspace.
- [x] Limit copying of focused test plans to verified selection summaries. Exercise a concurrent replacement with identical selection data.
- [ ] Measure cold reads with large repositories across multiple worktrees. Compare copying the selected plans with the cost of reading many bodies twice for a deep dependency graph.
- [ ] Repeat the focused-test comparison under stable disk load and a mix of large workspaces. Track the selected graph separately from plan ranking.

- [x] Require the exact Cargo selection before direct test execution. Exercise feature changes, misspelled names, profiles and rejected flags.
- [ ] Measure the first focused run after `--no-run`. Investigate carrying an exact Cargo selection forward when the prebuild identifies every executable and the runtime environment.
- [x] Require an unambiguous package before direct test selection. Exercise a custom harness sharing a name with another member’s ordinary harness.
- [ ] Measure the cost of delegating implicit default-member selections. Recover direct execution only with evidence that covers the entire selected set.
- [x] Preserve the metadata estimate for legacy build entries only. Test compiler, tool, state and build records after recency updates.
- [ ] Track per-producer changes in eviction and first-hour reuse after enough size-tagged entries accumulate on a busy host.

- [x] Keep plans for diagnostics with caller-supplied overrides. Recheck their presence, observed inputs and new reads after edits.
- [x] Retain the latest 64 compiler capability probes within the existing entry limit and distinguish auxiliary operations in writer reports.
- [x] Alternate temporary directories and selections across two worktrees. Check direct rustc and Clippy results after each edit.
- [ ] Measure how often diagnostics still fall back in larger workspaces using caller overrides. Separate missing plans from stale guards.
- [x] Check compile-time and runtime caller overrides separately in focused test and run plans.
- [ ] Measure how often removing a shell override sends a job back to Cargo after changing the build environment.

- [x] Recheck compiler capabilities after wrapper changes that preserve mtime and size. Resolve bare names from the request environment.
- [ ] Measure how often valid capability answers are lost to eviction during build-script or incremental state bursts.

- [x] Keep an identical verified script lookup on a repeat hit and exercise changed inputs and undo.
- [ ] Compare the number of unchanged build-script lookup hits with actual script invalidations on repeated package selections under contention.

- [x] Prefer the current checkout for partial restores when the target history has been cleaned or displaced.
- [ ] Compare this choice with using several compatible older builds on a large workspace with both workspace and target pins.

- [x] Avoid a second lock attempt for the same skipped directory in an explicit sweep.

- [x] Keep newly appeared sessions during busy-profile cleanup unless their own lock was acquired.
- [x] Spread slow incremental removal work across routine sweeps with sufficient headroom. Preserve immediate and explicit cleanup.
- [ ] Track remaining incremental bytes and the number of intervals to reach the target after heavy edits. Compare the time to scan with the time to remove one large session.

- [x] Honor the compiler’s shared and exclusive session flocks in incremental sweeps alongside record locks.
- [x] Measure in-place verification and cleanup separately, avoid duplicate hashes of hard links and recheck idle sessions under the profile lock.
- [ ] Compare output bytes hashed and plan adoption time on a large in-place selection during concurrent gate runs. Measure scan cost on cold directories.

- [x] Count capacity evictions, bytes freed, new entries and one-hour repeat publications by producer without scanning manifests.
- [ ] Compare per-producer recovery costs and bytes reclaimed under sustained storage pressure. Measure older unlabelled entries and marker collisions before changing the eviction policy.

- [x] Protect stalled file digest writers across PID namespaces, even before their first payload store.
- [ ] Measure slot loss after interrupted builds and consider recovery at a proven quiescent point.
- [x] Defer a contested renewal of recently saved compiler state on a busy host, with a bounded extension.
- [ ] Measure state renewals deferred in shared builds, bytes saved and the cost of the next cross-checkout edit. Include the age of the session rustc actually accepted.

- [x] Recheck test dependencies during Cargo selection even when an inherited fingerprint prevents trusting any of the restored units.
- [ ] Measure checks on nested targets and separately track how frequently the outer build can prove that a nested fingerprint was only a compiler or script input.

- [x] Use TOML workspace declarations for file checks and keep the original lookup counts for missing diagnostic plans.
- [ ] Investigate repeated empty plan lookups in large Git worktrees with conventional manifests. Compare record counts, lockfile scope and read failures across consecutive diagnostics.

- [x] Leave identical target history in place after a whole hit and preserve unrelated files at the former staging name.
- [ ] Measure how much of a warm restore still goes to writing reports in large worktrees, including multiple queries for the same target.

- [x] Reuse the object rows checked under the writer and cancel matching reference changes during variant and saved-state replacement. Measure transfers, trim work, unlinks and deferred closes across processes.
- [x] Split optional capacity trimming for contending writers by files retired. Measure the tradeoff between shorter writer holds and repeated scans of the eviction window.
- [ ] Measure contended batches after deployment, including the cost of indivisible compiler sessions, the time until the cache reaches 90% and the cost of closing files outside the lock.

- [x] Recheck unverified fingerprints during a repeat of the same test selection. Exercise a new dependency with an old source timestamp and an API change that previously stopped compilation before the final recheck.
- [ ] Measure rechecks after manifest edits on large shared workspaces. Separate inherited freshness decisions, newly selected units and failed compilations.

- [x] Check execution permission and original bytes on replay, including helpers beneath the target, structural guards and the test and script binaries themselves. Merge a read and an execution conservatively.
- [x] Check existing Cargo fingerprints under the target lock even when the target path requires escaping. Cover older edits, permissions, unavailable locks and compiler-only caching.
- [ ] Measure verified repeats on paths requiring escaping in a large workspace. Compare the cost of rechecking every selected unit with keeping a local record that never relocates.
- [ ] Measure helper permission checks in large workspaces with many build scripts, including shared interpreters and isolated target directories.

- [x] Require an exact stamp for linked file adoption. Verify the open file again when a link changes during staging. Use the session metadata once and check stored objects in bounded batches.
- [ ] Compare verification concurrency on large warm workspaces under light and heavy load. The first small-workspace sample reduced CPU time with fewer workers but had noisy elapsed times.
- [x] Separate physical file stamps from generated text and Cargo fingerprint digests. Cover different roots on one inode, hardlinks, literal binary markers and generated paths in direct compiler inputs.
- [x] Honor disabled structural test backoff on retries with identical arguments and avoid the duplicate reason write.
- [ ] Measure cold and warm generated-file reads across large worktrees. Break out digest lookup time, payload bytes and hits after restoring output to a new directory.

- [x] Overlap warm plan verification with Cargo target discovery and share target decoding with the file fallback. Reject unknown target kinds and incomplete records.
- [ ] Compare package and file-only warm diagnostics with release binaries at different workspace sizes and degrees of host contention.

- [x] Verify package and workspace diagnostic coverage with Cargo, including new targets and previously unchecked members. Keep empty metadata lookups distinct by target path.
- [ ] Measure the cost of listing targets in very large workspaces. Preserve correctness for custom targets, optional features and new package members.
- [x] Recover the first plan after a lockfile change from verified fresh Cargo metadata. Reuse common file checks within one restore.
- [ ] Measure how often missing plans on real edit loops can be recovered after Cargo reports fresh artifacts, including tests and Clippy.

- [x] Account for new objects once per publication and ignore unrelated staging files. Exercise mixed raw and compressed objects, sharing, saved compiler files and retirement.
- [ ] Measure publication phases for large entries in a populated shared cache. Separate insertion and linking from sync and unlink time.

- [x] Check workspace and repository keys against diagnostic and direct-test plans. Share direct-test file checks within a request and avoid decoding unneeded variants during publication.
- [ ] Measure how much direct tests spend checking distinct dependency artifacts and external inputs in workspaces with many repository variants.

- [x] Retry deferred incremental usage updates without repeating a completed sweep. Let the sweep lock idle profiles after a recorded build.
- [ ] Measure the cost of the first due sweep separately from publishing deferred usage on large incremental targets under load.

- [x] Check Cargo freshness after switching between worktrees that share one target. Include different package selections and source files older than the other checkout's outputs.
- [ ] Measure the cost of shared-target checks in large workspaces, including dedicated external targets first used before 0.22.63. Compare repeated selections and switches between profiles.
- [ ] Measure script and compiler plan updates on the shared host after deployment. Separate writer contention from file removal and sync times.
- [x] Publish a build script and its diagnostic lookup together. Batch contended script hits and invalidations with compiler plan updates and test failed transactions.

- [ ] Measure direct checks in workspaces with included Cargo configuration. Support configured package markers directly once every setting and precedence rule can be verified.

- [ ] Track how often old build script plans need a compiler refresh. Compare direct and normal checks across workspace and dependency selections after the upgrade.

- [ ] Measure diagnostic plan selection in worktrees where many crates read the same migrations. Compare exact and relative spellings and track the effect of the guard memory limit.

- [ ] Compare Clippy freshness rechecks on unchanged selections, package switches and workspace membership changes in large workspaces. Track how often a missing primary package plan triggers a Cargo fallback after upgrading.

- [ ] Measure diagnostic plan refreshes after large merges while other builds publish. Compare the number of writer acquisitions, time waiting and the fraction of crates Cargo reports as fresh.

- [ ] Compare first and repeated diagnostic phase timings on large workspaces. Separate direct plan lookup from time spent in Cargo and classify the most common fallback reasons.

- [ ] Measure how often busy writers cause a repeated compiler options probe on the next edit. Record the second edit's latency as well as the first.
- [ ] Measure skipped compiler recency batches on busy caches and check the effect on eviction of frequently reused units.
- [ ] Separate the cost of steady sync from unrelated filesystem traffic during large parallel builds. Keep the sync deadline, retry behavior and writer serialization intact.

- [ ] Measure first-time target registrations delayed by a busy writer, recovery on the next build and the effect on incremental usage estimates.

- [ ] Measure explicit sweep time on a loaded shared cache after batching usage updates. Separate the time spent measuring exclusive bytes, unlinking files and waiting to publish target statistics.

- [ ] Measure missing script output checks on large diverged targets. Include nested builds, multiple profiles and a target whose previous records were evicted.

- [ ] Measure how often missing generated inputs require a Cargo run because the live directory has extra files. Compare the cost of preserving a complete directory on large native builds with the cost of rebuilding.

- [ ] Measure the writer time spent adopting real diagnostic plans on the first restore in a new worktree. Keep the restored plans available after a sibling branch changes.

- [ ] Measure the effect of absolute `OUT_DIR` includes on cross-checkout builds. Only share a consumer when there is evidence that moving the path cannot change the result. Include a mixed constant and include in the same crate.
- [ ] Measure whole-build misses on relative paths that reach generated files through a parent directory. Preserve the observed traversal when a symlink changes where it leads.

- [ ] Measure the effect of location hints on manifest decoding across mixed worktrees. Compare repeated edits within one checkout and changes across many. Keep checking capacity eviction separately from per-command trimming.

- [ ] Measure allocated and exclusive bytes reclaimed by idle overlay cleanup on a shared Btrfs host. Track the cost on the triggering command.

- [ ] Measure startup time before lookup on a busy cache for standalone compiler probes. Compare the first and subsequent probes under concurrent Cargo workloads.

- [ ] Measure how often indirect include paths prevent storing direct compilations. Preserve the exact route and its resolution before sharing those entries.

- [ ] Measure how often whole hits skip usage updates under concurrent publishing. Check repeat sweep costs, recency and eviction of hot large builds. Use the new phase timings to separate cleanup from index waits.

- [ ] Measure the cost of validating source and guard paths outside the dependency closure of an explicit diagnostic request. Preserve selection for new modules and alternate features, and the fallback for unavailable workspace dependencies.

- [ ] Measure direct compiler cache misses from unrelated environment changes and settings overridden during the original compilation. Exercise Cargo configuration inherited from a parent directory or Cargo home.
- [ ] Measure misses when GCC probes a temporary directory that disappears between runs. Preserve checks on files, directory listings and paths embedded in generated output.
- [ ] Measure how often repeated selections on loaded hosts use an older list, exceed the compressed size limit or have no history. Compare second passes for each case.
- [ ] Compare repeated incremental crashes in Cargo diagnostics with direct retries. Check for repeated queries after a native session is rejected.
- [ ] Measure direct plan recovery after upgrading a populated workspace. Investigate whether verified unit records can supply the missing environment guard when Cargo leaves an unchanged dependency fresh.
- [ ] Compare a real worktree's colliding crate identities with Cargo's dependency selection. Check transitive metadata in the direct compiler's search paths.
- [ ] Measure checkout-specific hits and cold lookup costs on a large workspace with more than eight active worktrees. Track variant trims separately from capacity eviction.
- [ ] Check the next slow missing-metadata diagnostic against the new phase timings and compiler detail. The original report did not identify the unavailable artifact.
- [ ] Compare shared-cache writer holds and end-of-build flush times across deployed Olo and ShiftUp gates. Break down the remaining time inside publication by object adoption, trim, commit and sync.
- [ ] Measure the remaining long calls that truncate the lock file on final close. Preserve the final synchronized close protocol.
- [ ] Measure Btrfs waits when updating the diagnostic overlay's last-use marker and verdict times. Check whether fewer writes preserve expiry and cleanup behavior under concurrent use.
- [ ] Investigate the nightly Clippy crash in `shallow_lint_levels_on` if it recurs. Compare native incremental state, a verified restored session and a fresh target with saved state disabled.
- [ ] Measure unique extents across large split-debug builds and active debug consumers before considering automatic reclamation.
- [ ] Measure diagnostic and direct-test response times across concurrent large workspaces with warm and expired cleanup intervals.
- [ ] Check diagnostic coverage of units borrowed from another selection and of sibling plans without a local match.
- [ ] Check hint coverage on large selections under concurrent worktree churn. Measure the size distribution and frequency of missing hints.
- [ ] Measure timestamp updates in populated targets on a loaded build server before changing the order or concurrency of those writes.
- [ ] Compare recorder waits on concurrent large builds with the new staging directories. Check whether state cleanup still dominates after the index writer is released.
- [ ] Compare post-Cargo waits on large, unrelated crates and shared recipes in real gates. Check link preparation, work products, cleanup and writer waits separately.
- [ ] Measure guard validation, compiler and Cargo time separately on a large worktree when a structural input changes.
- [ ] Measure how much time direct diagnostics spend verifying dependencies after stamp eviction. Compare cold and populated targets, and keep the exact digest check for archives.
- [ ] Measure second-pass frequency with overlapping BDD selections. Compare remaining rejected markers with verified compiler inputs and outputs.

- [ ] Check direct test unit sharing on a cold sibling after a body edit. Verify the scanner’s per-path flags, stderr, source guards and materialized dependencies before sharing a compiled unit.
- [ ] Measure the cost of repeated test execution across locations. Keep the location and caller’s literal strings observable to tests.

## 0.22.61

- [x] Supply the current package marker to direct diagnostics and tests. Preserve build script overrides and reject ambiguous legacy plans before recompiling them.

- [x] Share observed script files and directory listings within one diagnostic plan lookup. Test two crates with different expected digests for the same path, changes between calls, links, failed walks and memory limits.

## 0.22.60

- [x] Preserve Clippy's primary package marker and current lint flags. Recheck unverified Clippy decisions when a dependency becomes a primary package under `--no-deps`.

## 0.22.59

- [x] Batch verified plan refreshes and check that metadata lookups name the right mode and digest.

## 0.22.58

- [x] Keep the diagnostic decision and phase timings in `why`. Wake on compiler exit.

## 0.22.57

- [x] Reap both incremental compiler probes even when one fails to start or returns an error. Reject cached marks with inconsistent header lengths.
- [x] Skip saving a verified compiler options mark while the writer is busy and count the skipped writes. Keep the probes that other compilers wait on serialized.
- [x] Set the age of local and remote publications after acquiring the writer. Test the order of writer admission and the recorded last-use time.

## 0.22.56

- [x] Count Cargo handoffs, direct test fallbacks, slow diagnostics and scratch cleanup without taking the index writer. Preserve older counts.
- [x] Skip compiler recency batches when another process owns the writer. Exercise store shutdown and required updates in mixed batches.
- [x] Verify the command key before caching a target probe. Use the verified record to continue edits and distinguish absent, unreadable and empty build records.

## 0.22.55

- [x] Save usage after Cargo with required bookkeeping. Let optional recency and usage wait for the next opportunity when the writer is busy. Cover a warm check and required counters and run markers.
- [x] Release Cargo and Jato target locks before waiting for the writer during an explicit sweep. Batch usage records, skip rows changed since measurement and test the batch boundary.
- [x] Exclude named targets from a single sweep without reserving their build locks. Cover aliases, repeated options, invalid arguments, previews and the following unrestricted invocation.

## 0.22.53

- [x] Keep folded manifest locations local to their checkout. Exercise an edit that introduces the dependency after compilation of the original plan and a fresh target in the same checkout.
- [x] Leave direct tests and diagnostics to Cargo when a sibling plan needs a root whose path requires escaping.
- [x] Detect adjacent strings in small and streamed binary outputs. Verify that a moved test executable actually passes in the second checkout and that old plans are rejected.
- [x] Key passes on the real executable path, working directory, arguments and filtered environment. Exercise directory-dependent tests with no file accesses and a changed fixture with no source edit.
- [x] Publish the last whole-build note with its result or recipe failure. Verify both a newly inserted record and repeat publication.

- [x] Rank competing diagnostic plans without probing the outputs of single candidates for ranking. Preserve ranking order and tie selection.
- [x] Skip duplicate plan decoding and validation across workspace and repository keys. Test the exception for an absent lockfile.

## 0.22.52

- [x] Group overflow plan refreshes under the existing per-transaction limits. Verify visibility and rollback, and count writes on a real workspace under contention.
- [x] Defer reclaiming up to 64 objects per transaction on hosts with descriptor space. Protect replacement files and preserve the smaller limits.
- [x] Include peak writer wait and hold times in target reports. Replace a stale report on supervised compiler-only checks and compare the measurements with a private trace.

## 0.22.51

- [x] Avoid repeatedly flushing the temporary lock header on Btrfs after an orderly last close with pending pages. Exercise writer exits before and after commit, mixed versions, a different boot hint and a steady close.

## 0.22.50

- [x] Protect checks inside `OUT_DIR` when restoring a build script independently of the whole build.
- [x] Check local history before unrelated whole builds. Bound additional checkout-specific records by newly stored bytes, and verify the executable in four real worktrees.
- [x] Restore a release build followed by a test into an empty target when git walks unignored Cargo output directories. Keep package discovery and script listings guarded.
- [x] Keep the existence of a directory probed by a build script in another target profile. Exercise an empty checkout and both script-cache settings.
- [x] Preserve verified server units when rechecking test-only dependencies during Cargo selection. Exercise the first test build after a backdated edit and its immediate repeat.
- [x] Recheck unverified dep-info while Cargo selects test units in a populated target with no verified starting build. Exercise reordered Cargo 1.89 paths, backdated edits, script reads and the second-pass fallback.
- [x] Exercise new compile-time environment reads in direct checks and tests. Check both a changed and a removed variable after warming the verdict and unit caches.
- [x] Keep workspace defaults distinct from forced or script-supplied values in direct runs and tests.
- [x] Carry forward plain version 3 plans. Require fresh observations where older plans could have omitted workspace defaults or script exports.

## 0.22.49

- [x] Keep a successful direct retry for subsequent edits. After a source error, start the next direct compilation without importing the rejected session again.
- [x] Retry an internal incremental compiler error with isolated state during direct and Cargo diagnostics. Preserve real source errors, surface repeat failures and keep ordinary errors on a single pass.
- [x] Preserve and check `CARGO_INCREMENTAL` for edits that introduce an environment read in direct checks or tests. Reject invalid cached incremental directory names.
- [x] Keep recent compact test selections through bursts of compiler state publication. Read only timestamp headers when trimming and try older hints for the same command and target.

## 0.22.48

- [x] Reject direct plans recorded with different Cargo flags. Verify that correcting an external library flag clears a false crate identity collision.
- [x] Have Cargo confirm crate identity collisions from direct checks and tests. Exercise a real collision and retain Cargo's error.
- [x] Exercise nested Cargo cross-compilation for two musl targets with partial restores in a populated and an empty target.

## 0.22.47

- [x] Reproduce partial restoration of generated siblings in direct diagnostics and tests. Verify the copies, preserve the real target and exercise a file passed through `cargo:rustc-env`.
- [x] Report the target and compiler message for missing extern or metadata. Separate plan loading, selection, dependency preparation, compiler waits and execution time.

## 0.22.46

- [x] Measure the cost of reopening an idle index on Btrfs, test interrupted writers and check database flushes independently of temporary lock metadata.
- [x] Reuse empty compiler search directories and stop on incomplete cleanup before diagnostics and direct tests.
- [x] Batch pooled compiler store bookkeeping by index, cap each group and report writer wait separately. Exercise rollback and retry.

## 0.22.45

- [x] Release the index snapshot before walking targets. Measure a single named target and distinguish unknown extent sharing from a measured zero.
- [x] Track Cargo targets with spaces independently of whether cached diagnostics can be relocated. Keep truncated checkout names valid UTF-8.
- [x] Measure split DWARF accumulation over eight builds. Check a whole-build restore, a unit restore and the linked DWARF IDs.
- [x] Replace PID ownership of temporary diagnostic and test directories with OFD locks and throttle shared scans. Measure the filesystem work on warm diagnostics.

## 0.22.44

- [x] Keep verified test units when a build script reads an unrelated fingerprint. Explain the reason for a second Cargo pass in the target report.
- [x] Identify the package, crate and target kind for a failed diagnostic guard.
- [x] Reproduce a stale lockfile guard after a successful test build. Refresh local plans for verified units retained when Cargo replans the same selection.
- [x] Exercise three lockfile changes in a 96-package Git workspace. Measure the phase containing plan refresh and verify unrelated plans still refuse.
- [x] Reproduce a second Cargo pass after alternating server, BDD and eval builds in one target and evicting the previous selection. Keep bounded fingerprint hints after eviction.
- [x] Report the selected partial restore and how much of publication went to timestamp updates in `jato why`.
- [x] Spread temporary object files across staging directories. Time incremental state recording separately from unit publication and test cleanup during publication.
- [x] Measure preparation of state links and compare bounded parallel linking and cleanup on a crowded filesystem. Avoid duplicate session publication from concurrent checkouts.

## 0.22.43

- [x] Explain which recorded input prevented a direct diagnostic. Distinguish compiler and environment mismatches and borrow loaded plans during selection.
- [x] Share compiler and file observations while ranking plans in one diagnostic lookup. Check the next invocation against fresh state.

## 0.22.42

- [x] Keep build-script outputs separate from Cargo copies with identical bytes during partial restore, target seeding and pruning. Exercise an embedded library snapshot and a clean replay after the dependency changes.
- [x] Reproduce the second Cargo pass after a partial test restore when Cargo checked an absent fingerprint. Retain rechecks for inherited markers and backdated edits.

## 0.22.41

- [x] Stage identical buffered outputs once per batch and count only distinct new objects against the entry size limit. Check concurrent publication, independent restaging, packed storage and replay of different file modes.
- [x] Verify live diagnostic dependencies after stamp loss and name a missing object in the incomplete report. Reject changed same-size files and preserve workspace plan checks.

- [x] Respect custom Cargo runners in extensionless configuration, quoted target tables, dotted keys and arrays. Test runner rejection after a passing test and a successful run.
- [x] Parse test concurrency settings as TOML so dots inside a quoted key stay literal.
- [ ] Measure how often configured build targets and external configuration files require native Cargo execution. Preserve Cargo's runner choice in any direct path.
- [x] Reuse the prebuild index for observed test binaries. Count lock-file opens and cache hits on a warm two-binary run.
- [x] Reserve each index until native close completes. Exercise cleanup during close, independent cache opens, and concurrent retries after a failed open.
- [x] Avoid quadratic name comparisons on wide output directories. Check nested listings, non-UTF-8 names, target exclusions, sibling additions and agreement between serial and parallel verification.
- [x] Reject incomplete parallel checks, recording, output placement and diagnostics when a worker panics. Exercise multiple failed workers in one group.
- [x] Trace lock-file initialization on standalone builds and repeat with a watcher keeping the same cache open.
- [ ] Separate index startup, registry waits, lookup and final close in ordinary build logs. Measure the remaining startup and shutdown cost under storage pressure.

- [x] Publish executable metadata and test selection hints with whole builds. Exercise direct execution after restore, repeated selections, and a backdated test-only input.
- [x] Split the stale-reader check from environment sync in writer traces and report the trigger, including retries.
- [ ] Compare these phases on the shared index during long holds. Check whether elapsed time or the commit threshold triggers most syncs under load.

- [x] Let concurrent unit hits share a pending plan refresh. Bound the batch and test cache isolation, visibility before return, rejection of an invalid update and independent recovery.
- [ ] Compare plan refresh counts and recorder waits in ordinary builds with many shared library hits after deployment.

- [x] Avoid creating and deleting temporary files when a whole build finds its outputs in the cache. Check both storage formats, verify restaging after eviction and count creations in real builds.
- [x] Use the same path boundary check while hashing, copying and compressing. Cover a directory prefix at the end of a block and a real path ending at EOF.
- [x] Report input, output lookup, staging, preparation, publication and cleanup times for whole builds and traced units.
- [ ] Measure cold whole builds with large new raw objects. A miss can require an extra digest pass on filesystems with fast cloning.

- [x] Release the cache writer before closing a bounded set of unlinked files on Linux. Exercise replacement under the same name, low descriptor limits and concurrent edits.
- [ ] Investigate long gaps between compiler completion and publication on large workspaces. Compare recorder join, verification, staging, temporary file cleanup and incremental sweep timings with local and shared lock waits.

- [x] Preserve referenced objects across aborted capacity and variant trims. Bound deferred deletion memory and skip damaged batches. Report time spent on retirement and deletion.
- [x] Renew saved compiler state in one transaction. Account for the replaced session before capacity eviction. Exercise tight budgets, an unrelated recipe and real builds in another checkout.
- [ ] Measure writer queues under sustained shared storage pressure after the publication changes. Check whether syncing, removing files or updating the index dominates long holds, and compare against time waiting for compiler recordings after Cargo exits.

- [x] Identify an unverified upstream crate in direct diagnostics, preserve the fallback reason and prove an explicit Cargo check can supply the next direct check.
- [x] Exercise the self-bound socket test with a long temporary directory while retaining external and leaked socket rejection.

- [x] Measure index writer wait and hold time per operation and keep ordinary directory scans and local object placement out of the writer. Exercise a concurrent adopter, a replaced file, rollback, zero grace, a live writer during cleanup and native compiler probes with logging enabled.
- [x] Publish verified diagnostic and linked test plans in the same transaction as the compiled unit. Exercise a missing object, retry, stale hit, direct test and Cargo build.
- [x] Split automatic capacity trimming across writers after meeting the hard limit. Report variant, capacity and unlink times. Preserve the steady sync deadline on failure and measure forced syncs separately.
- [x] Measure wall time by phase after each supervised Cargo exit in the target report and private log. Exercise successful builds, failures and exact restores.
- [x] Keep one cache environment open across run and test lookups and fallback. Release it before execution. Verify that idle expiry still detects an active command.
- [x] Protect existing siblings and concurrent publishers from temporary file collisions. Exercise filesystem probes, local staging, an existing target and a corrupt remote download.
- [x] Compare post-Cargo waits across simultaneous builds under steady sync and sustained eviction. Drain benchmark pipes independently, report each pass, and keep small capacity trims on the steady sync schedule.
- [x] Publish a whole build and its cross-command seed in one transaction. Cover first insertion, replacement of an existing seed, retirement and rollback.
- [ ] Measure large entries that require more than one batch to meet the hard limit. Separate object placement and index mutation time in the remaining slow publications.
- [x] Keep the MDBX lock region initialized across automatic checks on save. Verify that the watcher does not hold the installation lock between checks.
- [ ] Profile remaining slow saves in `bench/feedback.py` across both package and workspace checks, including the time from a fixed source to a successful check on a busy machine.

- [x] Check metadata permit grants by order, notify tests once the queue ticket is locked, and exercise the 200 ms starvation threshold with a controlled clock.
- [ ] Measure how often mixed selections or changed fingerprints still cause a second Cargo pass on a large workspace. Investigate whether prior unit records can verify the remaining skipped units and supply all their observed dependencies to the whole-build record.
- [x] Say on stderr why Cargo runs twice when a test build's units are rechecked (`src/command.rs` `tell`, `recheck_target_units`; `tests/cargo.rs`): the explanation went only to `JATO_LOG`, so a warm `jato test --no-run` printed several hundred `Compiling` lines after Cargo's own `Finished` with no word of Jato's.
- [x] Add root `justfile` with `install` (building/installing `jato` and syncing agent skills), `install-bin`, and `install-agent-skills`.

- [x] Share one index between PID namespaces (`build.rs`, `third_party/libmdbx/mdbx.c`, `third_party/libmdbx/jato_mdbx.c`, `src/mdbx.rs`): the lock file's two mutexes no longer use priority inheritance or error checking, which go by thread ids that mean nothing in another namespace (`assertion failed: e != ESRCH || !robust`; `lck_rdt_unlock() failed: err 1`). Exercise readers and writers of one index in two PID namespaces at once.
- [ ] Exercise two processes that have the same process id in two PID namespaces on one index. libmdbx marks a live process by a byte lock at its process id, on the lock file (`lck_rpid_set`) and on the index file, so the second is expected to be refused while the first has the index open. If so, give each process an id of its own there.
- [x] Find out why `cross_command_seed_covers_the_larger_requested_library` and `edited_split_debug_units_keep_the_companions_referenced_by_the_linked_program` fail under `cargo +nightly-2026-11-14 test` while CI passes them (`tests/cargo.rs`, `tests/split_debug.py`). Not the sandbox, its PID namespace or btrfs: the nightly's Cargo (1.102.0-nightly, ede6cefea 2026-11-11) no longer copies a library to `target/debug`, with its own rustc keeps a library's metadata in its `.rmeta` alone, and empties a unit's directory before it compiles the unit. The first test gives rustc each library's `.rlib` and `.rmeta` where Cargo's messages say they are; the second says where its declined handoff could not be set up, and why.
- [x] Pipeline pure-library `.rmeta` metadata handoffs across dirty DAG chains in `direct_test` (`src/direct_test.rs`, `src/stamps.rs`, `src/main.rs`, `tests/cargo.rs`), keeping linking targets gated on all transitive dirty upstream `.rlib`s, rendering JSON diagnostics to human stderr, and persisting pipelined units into the direct-test unit cache (`direct_test_pipelined` counter).
- [x] Shrink dev build and cache footprint: tighten default incremental sweeping (`JATO_KEEP_INCREMENTAL=1`, `JATO_INCREMENTAL_MAX_AGE=12h`, `JATO_TARGET_INCREMENTAL_MAX_BYTES=2GiB`, dedicated `JATO_RA_INCREMENTAL_MAX_BYTES=1GiB`, `JATO_RA_TARGET_MAX_AGE=3d`), auto-reclaim orphaned pre-v2 `JATOROOT` `<cache>/store/` pack directories inline (`src/cas.rs`), and add `split-debuginfo = "unpacked"` to `jato dev` (`src/dev.rs`).
- [x] Update `skills/jato/SKILL.md` with workspace feature-unification guidance, checkout-path literal pinning avoidance, `jato diag` metadata-first iteration, slim `jato dev` profile, and updated `direct_test` / sweep behavior.

## 0.22.39

- [x] Reclaim indexed objects in registered idle private scratch caches, with an automatic bounded pass, a dry run and removal counters.
- [ ] Measure the residual size of scratch indexes and overlays after object expiry. Whole-directory disposal needs an ownership and lifetime agreement for those files and their consumers.

## 0.22.38

- [x] Keep the verified parts of a test build when a script probes and replaces an output in its own `OUT_DIR`.
- [x] Let diagnostics callers skip the Cargo fallback and distinguish an incomplete check from a compiler error.

## 0.22.37

- [x] Recheck test-only dependencies on the first pass when a server prebuild supplies the shared units. Exercise a backdated test-only input, the built executable, a shared fingerprint, and a server-only fingerprint carried by the test record.

## 0.22.36

- [x] Serialize shared-account installs with active builds and tests, and document how a gate can protect its before/after identity checks. Exercise a real Cargo install, concurrent builds in separate caches, a native test handoff, a waiting old image, and failed publication.

## 0.22.35

- [x] Recheck matching Cargo fingerprints from the previous run of the same test selection before the first Cargo pass in a populated target. Exercise a backdated dependency edit, a different test selection sharing the target, and the fallback for a changed fingerprint.

## 0.22.34

- [x] Keep a live test executable available during rebuild preparation. Exercise a backdated compile error, the repaired test, and an exact restore. Verify atomic replacement of both names of a hardlinked executable.

## 0.22.33

- [x] Put a whole build back in the target that made it when its build script started a Cargo with a target directory inside that target (`src/manifest.rs` `own_output_found_absent`, `src/cas.rs` `holds_readonly`; `tests/cargo.rs`). A file a part of the build looked for and then wrote is recorded as missing and as an output; the record held only where it was still missing, or was a raw file in `OUT_DIR` with the output's bytes. It now holds wherever in the target the file is exactly the record's own output (bytes, mode, marked text). Exercise the same build again in place, with one such file gone, and with one changed.
- [x] Pass a stop on to the Cargo that runs now (`src/session.rs` `pass_stops_to`, `wait_for`; `tests/cargo.rs`): `ctrlc` takes one handler a process, so in a command that runs Cargo twice a stop went to the first Cargo's process id, which had ended.

## 0.22.32

- [x] Show pre-existing target file requirements and output location restrictions for the actual recorded build. Check a populated target, a second checkout, and an executable that embeds its checkout location.

## 0.22.31

- [x] Retain whole-build decisions and elapsed restore phases per Cargo target. Exercise a quiet exact restore, a different target in the same workspace, a failed build, an escaped target path, bounded retention and read-only inspection of a missing target.

## 0.22.30

- [x] Record a changed directory from a build script that ran again. Exercise additions and removals shared with a procedural macro, exact replay and a second script that still depends on the old input.

## 0.22.29

- [x] Keep previously published executables available during narrower builds and tests after a shared source edit. Exercise a backdated edit, an ignored test that launches both helpers, a forced build retry, an empty target and an explicit rebuild.
- [x] Check ownership before replacing an existing executable during an exact restore. Exercise two feature variants in a populated target.

## 0.22.28

- [x] Track which build outputs each compiler read. Invalidate consuming units, Cargo copies and inherited script directives when a producer changes. Exercise unrelated whole-test replays over a current executable and into an empty target.
- [x] Separate whole builds and target histories from v18. Revalidate pre-existing Cargo freshness on an affected target's next selected build.

## 0.22.27

- [x] On an opt-in warm target, offer a strictly closer and newer recorded compiler session alongside the recognized local session. Preserve native priority on ties, active sessions, unknown provenance and older alternatives. Verify actual reuse of a donor-only object under nightly incremental checks.

## 0.22.26

- [x] Reclaim interrupted snapshot staging on retry and during maintenance while protecting active publishers. Bound speculative source reads on the open descriptor and use existing digests for target artifacts.

## 0.22.25

- [x] Select intact rustc sessions by observed source and upstream artifact digests, with bounded probes, writers and storage. Publish complete sessions atomically and verify borrowed table bytes.
- [x] Prefer compatible linked work shared with the requested build in an empty target. Exercise missing snapshots, occupied local targets, concurrent migration worktrees, and cross-command library outputs.
- [x] Observe selected native compiler names and built-in Protobuf descriptor generation, including imported schemas.
- [ ] Measure opt-in wall time on a maintained large workspace with identical private warm and cold targets. Record a separate result for an exact repeat.

## 0.22.24

- [x] Preserve directory listings when a build combines Cargo's probes, compiler and script observations, and retained inputs from another build.
- [x] Verify the observed inputs of the build script supplying compiler directives before using a direct test or diagnostics plan.
- [x] Bound remote-cache framing and transfer memory and authenticate supervisor peers at both ends.
- [ ] Measure the cost of validating observed build-script guards on a full workspace after its first 0.22.24 gate.

## 0.22.23

- [x] Rewrite replayed Cargo `Executable <label> (<path>)` stderr lines on whole-build restores (`replayed_for`, `rewrite_executable_line`, `resolve_replayed_target_rel`, `format_target_rel` in `src/session.rs`, component-suffix `test_label` matching in `src/direct_exec.rs`, trailing-slash normalization in `locate()`) so restored builds across different `CARGO_TARGET_DIR` and `cwd` layouts report the active target directory (relative to `cwd` if inside `cwd`, else absolute, preserving ANSI styling and working on existing cached whole builds with zero cache invalidation), verified with unit and real-Cargo tests covering both stderr `Executable` and `--message-format=json`.

## 0.22.22

- [x] Close cross-worktree `.rmeta`/`.rlib`, pinned-crate, and vendored-crate soundness bugs in `direct_test` and `diag` (`src/direct_test.rs`, `src/diag.rs`, `src/stamps.rs`, `src/main.rs`, `tests/cargo.rs`): bump `BUILD_PLAN_VERSION = 2` and `UNIT_CACHE_VERSION = 2` (keeping `BINDING_VERSION = 1`), track `pinned` + `produced_rmeta_{size,mode,digest}` in `BuildPlan` and backward-compatible `flags & 8` `pinned` in `CheckPlan`, verify and materialize BOTH `.rlib` and `.rmeta` in `expected_cas_ws_deps` and `stale_down`, scan emitted artifacts before publishing to `<cache>/direct-test/shared/`, guard `[workspace] exclude` vendored path crates via `discover_local_repo_crates()`, enforce ironclad Step 5/Step 4 refusal of unverified workspace-dep materialization, cross-plan digest conflicts, and live-crate shadowing with append-only counter `unverified_ws_dep_fallback` (slot 92, `Guards` in `jato stats`), extend `classify_rustc_failure()` with `E0462`/`E0523`/`required to be available in rlib format`/`found possibly newer version`, and cover with multi-worktree real-Cargo and unit regression tests.

## 0.22.21

- [x] Change `jato diag`'s default 600 s wait from a hard kill to a soft reporting goal (`DiagBudget` in `src/diag.rs`, `diag_slow_goal` in `src/main.rs`, `tests/cargo.rs`): report once to stderr with live host load and let active `rustc`/`clippy`/`jato check` finish (adding `slow_goal_exceeded: true` to `--json` and `diag_slow_goal` to `jato stats`), while keeping explicit `--timeout SECS` as a hard process-group kill deadline.

## 0.22.20

- [x] Close `left_to_cargo_no_prior` / `left_to_cargo_evicted` when a populated target holds another verified recorded build in `.jato-builds-v16` by falling back to `command::rest_on()` inside `session::build()` and `session::ready()` (`src/session.rs`, `tests/cargo.rs`).
- [x] Close `dt_fb_no_binding` by recording relocated workspace + repo-wide `DirectTestBinding`s directly from Cargo's live runtime invocation inside `tests_cache::run()` (`direct_test::record_binding_from_observed` in `src/direct_test.rs`, `src/tests_cache.rs`, `src/direct_exec.rs`, `src/main.rs`, `tests/cargo.rs`).
- [x] Upgrade `index::evict_entries()` (`src/index.rs`, `src/cas.rs`) to sample 2,048 oldest LRU entries (batch 64), compute KiB-accurate cost-density (`4 KiB` floor, up to `+24 h` protection, strict `< 60 s` fresh floor), and score whole-build manifests by metadata size instead of their shared refcounted output sum so giant one-off binaries/saved-state blobs evict ahead of tiny C `.o` tool objects, compact shared crates, and whole-build records.

## 0.22.19

- [x] Add exact per-reason counters for `build_left_to_cargo` (`left_to_cargo_{edit_window,busy,no_prior,diverged,non_compiler,evicted,pinned,locked,disabled,other}` in `src/command.rs`, `src/session.rs`, `src/main.rs`) and `direct_test_cargo` (`dt_fb_{no_binding,no_plan,upstream_plan,guard,build_script,proc_macro,missing_cas,rustc_extern,rustc_inc,rustc_failed,other}` in `src/direct_test.rs`, `src/main.rs`), surfaced as sorted breakdown lines in `jato stats` and as fields in `jato stats --json`, with regression tests in `tests/cargo.rs`.

## 0.22.18

- [x] Add lock-free verified-fresh fast path for `jato run` (`Store::detail`, `command::verify_live_run`, `direct_exec::resolve_binary`/`exec_resolved_binary`, `build_only_run_variants`, `session::try_run_fresh` in `src/cas.rs`, `src/command.rs`, `src/direct_exec.rs`, `src/session.rs`, `src/main.rs`, `tests/cargo.rs`) so verified-fresh binaries launch immediately without blocking in `locks/targets.lock` while another build/Clippy compiles in the same target directory, falling back cleanly to the target lock on any edit, miss, missing/stale binary, or transient exec error.
- [x] Track exact capacity-evicted manifest keys recomputed within 1 hour via disjoint 3-byte tombstones in `tables.reasons` (`src/index.rs`, `src/cas.rs`, `src/stamps.rs`, `src/main.rs`), appending `evicted_reasked_1h` (slot 90) and `build_evicted_reasked_1h` (slot 91) to `jato stats` (`Churn`) and `jato stats --json`.
- [x] Bound `<cache>/diag/<overlay>/{inc,cache}` and `<cache>/direct-test/<overlay>/{inc,cache}` with automatic lock-safe sweeping (`src/sweep.rs`, `src/diag.rs`, `src/direct_test.rs`), reclaim unlocked orphaned `*-working` incremental sessions idle `>= 6 h`, stop double-counting `<cache>-ra-targets` in `targets_incremental` (`src/ra.rs`, `src/cas.rs`), add on-demand `jato sweep [--dry-run] [--json]` with Btrfs exclusive bytes, and add per-target exclusive/logical/shared disk reporting (`Target disk` / `targets_storage`) to `jato stats --storage` (`src/sweep.rs`, `src/cas.rs`, `src/main.rs`).

## 0.22.17

- [x] Prevent `start_from_cached()` from clobbering fresher verified builds already on disk in a populated target directory (`compiled_output_key`, `rest_on_over_stale`, and multi-recipe best-coverage selection in `rest_on`, `src/command.rs`, `tests/cargo.rs`) so commands like `jato test ... --no-run --message-format=json` followed by `jato test ...` (even with an intermediate `jato run` pushed on top of `.jato-builds`) reuse the target with 0 recompiles and 0 `test_build_rechecked` while preserving `check -> build` `build_near` reuse.
- [x] Scale per-recipe variant caps in `variants_for_bytes(stored_bytes, cache_limit)` (`src/cas.rs`) up to ~1% of `cache_limit` (clamped to `[floor, 24]`) so large shared caches retain branch variants of heavy workspace crates without weakening small-cache floors.

## 0.22.16

- [x] Switch `JATO_LOAD_AWARE` to opt-in (`JATO_LOAD_AWARE=1`, default off) and make `effective_slot_limit()` purely Linux PSI-driven (`cpu + io + 2*mem` above `15%` deadband across `15%..85%` down to floor `(limit / 4).clamp(2, 16)`, never clamping on whole-host `load1`) while keeping live host load & PSI unconditionally visible in `jato stats --json` (`src/jobs.rs`, `src/main.rs`, `README.md`, `skills/jato/SKILL.md`).

## 0.22.15

- [x] Add direct Cargo-free single-target `jato test` (`BuildPlan` + `DirectTestBinding` in `src/direct_test.rs`, `src/command.rs`, `src/main.rs`, `src/cas.rs`, opt-out `JATO_DIRECT_TEST=0`): `<1 ms` guard check, `<5 ms` clean instant fast path (0 Cargo, 0 `rustc`, 0 copies) for repeat runs and green TDD restores, BLAKE3-verified topological direct compilation in isolated per-worktree overlays with `.d`-verified shared unit cache (`<cache>/direct-test/shared/`) and Btrfs-reflink / CAS incremental seeding, `CARGO_BIN_EXE_*` compile-time + runtime dependency wiring, and sound Cargo fallback on structural changes, proc-macros, or untracked build scripts.
- [x] Fix Cargo / `direct_exec` / `direct_test` runtime environment parity (`src/direct_exec.rs`, `src/tests_cache.rs`, `src/manifest.rs`): preserve Cargo/rustup default-if-absent vars in `extract_target_with_rustc_env`, avoid `Path::join("")` trailing slashes on root-package `test_cwd`, apply `TestThreads::ParallelDefault` in `run_single_direct`, order `<sysroot>/lib/rustlib/<host>/lib` before inherited `LD_LIBRARY_PATH`, and deduplicate repeated `LD_LIBRARY_PATH` dirs preserving first-pass precedence in `libraries_found_alike()`.
- [x] Add load- and Linux PSI-aware compiler & linker slot scheduling (`src/jobs.rs`, `src/stamps.rs`, `src/main.rs`): smoothly scale normal compiler slots, `Priority::HeavyLink` link slots, and `mold --threads=N` down under elevated `load1` or 10 s CPU/I/O/memory PSI down to `(limit / 8).clamp(2, 8)` while keeping the `FastMetadata` fast-lane open (`JATO_LOAD_AWARE=0/1`), append 6 counters strictly at slots `84..=89`, and surface live pressure/effective limits/throttling/direct-test metrics in `jato stats` and `jato stats --json`.
- [x] Add unit, real-Cargo, and pinned-nightly `-Zincremental-info -Zincremental-verify-ich` regression tests (`src/jobs.rs`, `src/direct_test.rs`, `src/manifest.rs`, `src/stamps.rs`, `tests/cargo.rs`).

## 0.22.14

- [x] Accept hashless incremental binary `.rcgu.dwo` split-debug companions in `split_debug::unit_name()` / `crate_stem()` and raise `.dwo` inspection cap from `64 MiB` to `256 MiB` (`src/split_debug.rs`, `src/command.rs`, `tests/cargo.rs`).
- [x] Prefer fresher cross-command whole-build seeds over stale same-recipe `near` builds on empty targets using shared `Here::seen` verification (`src/command.rs`, `tests/cargo.rs`).
- [x] Raise `keep_state()` default session size limit to `6 GiB` (`JATO_STATE_MAX_BYTES`), shorten `KEEP_FOR` to `600 s`, and gate `Mode::Watched` `keep_state()` behind `acquire_recorder()` (`src/command.rs`, `src/session.rs`).
- [x] Trap `mknod`/`mknodat` and `bind(AF_UNIX)` for hermetic temp-dir/FIFO/self-bound-Unix-socket test caching and log unobserved backoff causes in `jato why` before execution (`src/observe.rs`, `src/tests_cache.rs`, `tests/cargo.rs`).
- [x] Support `--no-deps` and trailing `-- <lint flags>` on `jato diag --clippy` (`src/diag.rs`, `README.md`, `skills/jato/SKILL.md`, `tests/cargo.rs`).

## 0.22.13

- [x] Restore append-only `COUNTER_NAMES` slot indices in `stamps-v3.cache` (moving `"diag_verdict_hit"` to slot 83) with `counter_slots_preserve_append_only_on_disk_indices` (`src/stamps.rs`).
- [x] Close missing-upstream-lib-`CheckPlan` soundness gap in `jato diag` via lazy workspace-member discovery (`discover_workspace_member_crates`, `src/diag.rs`, `tests/cargo.rs`), mark `unparsed_build_tail` + lexical `..` normalization for legacy `0.22.11` whole-build `jato` exe inputs (`src/manifest.rs`, `src/roots.rs`), and add bounded `ETXTBSY` retry helpers in `tests/cargo.rs`.

## 0.22.12

- [x] Ignore Jato's own executable (`roots::own_jato_paths()`, captured at startup) in observer ignore lists (`src/session.rs`, `src/command.rs`, `src/tests_cache.rs`) and when verifying legacy `0.22.11` whole-build manifests (`src/manifest.rs`) so atomic Jato upgrades neither spoil in-flight builds nor invalidate cached whole builds across patch releases.
- [x] Recover cleanly from concurrent capacity eviction during commit (`Store::commit_with_missing` + `Store::restage_many` in `src/cas.rs` and `src/command.rs`) by re-staging only evicted digests from disk with BLAKE3 + encoding verification before retrying commit, and cap `>= 1 GiB` entries to `2` variants in `variants_for_bytes()`.
- [x] Fix persistent-target `OUT_DIR` `only_there` poisoning (`aws-lc-sys` / `cc-rs` `flag_check.c` and `include/openssl/*.h`): match idempotent `State::Absent` inputs strictly inside Cargo build-script `OUT_DIR`s when disk holds exact BLAKE3-verified bytes of that manifest's own `Output` (`src/manifest.rs`), prefer clean candidates in `scripts_cache::lookup()` (`src/scripts_cache.rs`), heal poisoned `builds_here` targets onto clean candidates in `continue_from_cached()`, and raise the default `continue_from_cached` busy threshold to `2.5x` cores while keeping explicit `JATO_BUSY` verbatim (`src/command.rs`).
- [x] Encode `CheckPlan`s in compact `JCP2` binary format, prefix `SCOPE_REPO_V2` by `(is_clippy, lock_hash)` (with `SCOPE_REPO_V2` mode-only fallback when gitignored `Cargo.lock` is absent), add O(1) `SCOPE_REPO_BY_RMETA` indexing for `adopt_plans_after_whole_build_restore()` / `load_workspace_plans()` / `refresh_fresh_plans()`, raise `REPO_GUARD_VARIANTS` to `48`, and run one-time OFD-locked seamless migration of legacy JSON `SCOPE_WORKSPACE` / `SCOPE_REPO` plans (`src/diag.rs`).
- [x] Add strictly-verified leaf-crate `jato diag` verdict caching (`DiagVerdict`, raw `rustc` JSON stderr + full live `.d` `dep_sources` + live `diag_unit_fingerprint`, counter `diag_verdict_hit`, opt-out `JATO_DIAG_VERDICT_CACHE=0`) and refresh stale `overlay/inc/` sessions in `seed_overlay_inc_for_crate()` whenever `existing_secs < plan.recorded_at_secs` (`src/diag.rs`, `src/stamps.rs`).
- [x] Exclude ephemeral Rex/terminal/agent harness vars (`REX_*`, `CLAUDE_CODE_TMPDIR`, `GPG_TTY`, `TERM_SESSION_ID`, `ITERM_SESSION_ID`, `TMUX_PANE`, `STY`, `WINDOWID`) in `tests_cache` (`TEST_EPOCH` v8) and add 24 h per-(repo, binary stem[, filter]) automatic unobserved backoff (`JATO_TEST_BACKOFF`) reporting unobserved execution and cause in `jato why` (`src/tests_cache.rs`).
- [x] Add idle-crate expiry (`JATO_INCREMENTAL_MAX_AGE`, default `18h`) and per-target byte budget (`JATO_TARGET_INCREMENTAL_MAX_BYTES`, default `8GiB`) to lock-safe incremental sweeping (`src/sweep.rs`).
- [x] Add unit and real-Cargo integration regression tests covering every change (`src/manifest.rs`, `src/cas.rs`, `src/diag.rs`, `src/tests_cache.rs`, `src/sweep.rs`, `tests/cargo.rs`).

## 0.22.11

- [x] Adopt matching `SCOPE_REPO` `CheckPlan`s into `SCOPE_WORKSPACE` on all partial whole-build restores (`start_from_cached` / `build_near`, `continue_from_cached` / `build_continued`, and `seed_from` / `build_seeded`, respecting `leave`) in addition to full `build_hit`, skipping unchanged up-to-date entries (`src/diag.rs`, `src/command.rs`).
- [x] Fix `load_workspace_plans()`, `by_stem`, `PrimaryPlanRank`, and `refresh_fresh_plans()` ranking so verified live on-disk `.rmeta` matches (`live_rmeta_matches`) and matching sources (`sources_match` on cold stems) beat stale pre-merge `SCOPE_WORKSPACE` plans (`!relocated`), and add multi-variant clean CAS digest matching (`by_stem_digest`) so cold upstream stems materialize matching CAS `.rmeta`s instead of cascade-rebuilding when multiple valid `SCOPE_REPO` digests coexist (`src/diag.rs`).
- [x] Align `jato diag -p PKG` and `--workspace` target scope with `jato check` (lib + bin targets by default, adding `--all-targets` for tests/examples/benches) identically on both direct and Cargo fallback paths, keep `unchecked_packages` strictly "any target that did not run" (even when overlapping `packages`), and report exact target names (`targets_checked`, `targets_unchecked`, `targets_skipped`) in both `--json` and text output (`src/diag.rs`).
- [x] Add regression tests `diag_near_build_adopts_workspace_plans_and_live_rmeta_beats_stale_workspace_plan`, `diag_package_scope_matches_cargo_check_and_reports_checked_unchecked_and_skipped_targets`, and `target_label_formatting_matches_direct_and_cargo_conventions` (`tests/cargo.rs`, `src/diag.rs`).

## 0.22.10

- [x] Surface blocking upstream crate error diagnostics in both `--json` (`diagnostics` + `errors`) and text output whenever `jato diag` halts before selected downstream targets run (both direct and Cargo fallback paths, `src/diag.rs`).
- [x] Report `"unchecked_packages"`, failed upstream `"packages"`, `"unverified_files"`, and `note: stopped after an upstream crate failed; not checked: ...` on the Cargo fallback path (`run_cargo_once` / `run_cargo_diag`, skipping non-error `custom-build` events, `src/diag.rs`).
- [x] Preserve observed transitive `target_deps` and `(captured_inc_mark, captured_target_dir)` across `refresh_from_hit()` and `store_check_plan()` (`enrich_plan_from_existing`), rank plans with transitive `target_deps` ahead of older truncated hit plans, and include materialized `-L` search directories from `plan.args` in `plan_mat_dirs` (`src/diag.rs`).
- [x] Fix `capture_unit_inc_mark()` to read depth-1 crate dirs from `report.state` instead of `report.paths` (which ignores `incremental/`), and prefer the fresher of `.jato-inc-v2` sibling diag overlays vs CAS `state_recipe` in `seed_overlay_inc_for_crate()` (`src/diag.rs`).
- [x] Emit all known `stamps::COUNTER_NAMES` at `0` in `jato stats --json` (`src/cas.rs`) while keeping zero-valued trailing counters omitted from human-readable `jato stats` (`src/main.rs`).
- [x] Add regression tests `diag_halted_upstream_reports_diagnostics_and_unchecked_on_direct_and_cargo_paths` and `diag_unit_hit_preserves_transitive_target_deps_and_captured_inc_mark` (`tests/cargo.rs`, `src/diag.rs`).

## 0.22.9

- [x] Fix `jato diag` false `"missing optimized MIR"` errors caused by adopting `--emit=link` `dep-graph.bin` files into `--emit=metadata` compilations (`src/diag.rs`, `src/stamps.rs`, `src/main.rs`): record `is_metadata_only` and `captured_inc_mark` in `CheckPlan`, enforce `MarkAdoption` (`ExactOrCaptured` for `target/` and `captured_target_dir`; `SameOptionsDifferentRoot` only for metadata-only CAS `state_recipe` and `.jato-inc-v2` sibling diag overlays whose `.jato-opts` matches `diag_inc_opts_hash`), self-clean pre-0.22.9 `overlay/inc/` directories via `.jato-inc-v2`, prefer `is_metadata_only` plans in `PrimaryPlanRank`, and fall back cleanly to Cargo with dedicated counter `diag_fb_rustc_inc` (`rustc_inc=<N>` in `jato stats`) if `rustc` ever emits `"missing optimized MIR"` or `"incremental compilation error"` (wiping that crate's `overlay/inc/` dir).
- [x] Report unchecked downstream crates explicitly when `jato diag` halts on an upstream wave error (`src/diag.rs`): populate `"unchecked_packages"` in `--json`, add skipped target files to `"unverified_files"`, and print `note: stopped after an upstream crate failed; not checked: ...` in text output.
- [x] Fix cold full-workspace `jato diag` rebuilds after whole-build restores (`src/diag.rs`, `src/command.rs`): mix `produced_rmeta_digest` into `SCOPE_REPO`'s variant key (`repo_variant_hash`, `REPO_GUARD_VARIANTS = 16`), rank `live_rmeta_matches` in `load_workspace_plans()`, adopt matching `SCOPE_REPO` plans into `SCOPE_WORKSPACE` on `Scope::Build` whole-build restores (`adopt_plans_after_whole_build_restore`), and isolate rebuilt `.rmeta` outputs into per-stem `overlay/deps/<produced_stem>/` directories with per-plan transitive `-L dependency=` flags.
- [x] Add regression tests `diag_never_seeds_link_dep_graph_into_metadata_and_reports_unchecked_crates` and `diag_whole_build_restore_adopts_workspace_plans_immune_to_sibling_branch_edits` (`tests/cargo.rs`, `src/diag.rs`).

## 0.22.8

- [x] Fix `rustc` discarding seeded incremental query caches on Call 1 (`src/diag.rs`): stage ONLY `dep-graph.bin` and `query-cache.bin` (`is_diag_inc_table`), omitting `work-products.bin` alongside `.rmeta`/`.o` so `rustc` never hits `could not find file for work product: metadata.rmeta`; assert zero work-product warnings under nightly `-Zincremental-info -Zincremental-verify-ich` (`tests/cargo.rs`, `src/diag.rs`).
- [x] Fix relocated `SCOPE_REPO` feature-unification stem hijacking (`src/diag.rs`): rank `primary_by_target` by `(guards_valid, !relocated, produced_rmeta_digest.is_some(), all_externs_backed, self_present, target_present, overlay_cached, recorded_at_secs)`, covered by `diag_relocated_plan_prefers_matching_stem_affinity_over_newer_sibling_feature_stem` (`tests/cargo.rs`).

## 0.22.7

- [x] Fix `SCOPE_REPO` `workspace_crates` poisoning across sibling worktrees (`src/diag.rs`): skip relocated `SCOPE_REPO` plans whose `crate_root` or `package_manifest` does not exist on disk in the current `workspace_root` and require on-disk existence before adding a crate to `workspace_crates`.
- [x] Fix `recipes.lock` false coalescing serialization across divergent worktrees (`src/command.rs`): fingerprint `recipe`, root source, every `--extern` artifact (`store.digest_placed`), and workspace crate `.rs` files / `Cargo.toml` / `OUT_DIR` files (via O(1) `stamps-v3.cache`, capped at 1024 / 64 files) so identical concurrent builds still coalesce while divergent branches compile in parallel.
- [x] Add deterministic regression tests `diag_ignores_vendored_crate_plans_from_sibling_worktree` and `divergent_worktrees_compile_same_crate_in_parallel_without_false_coalescing` (`tests/cargo.rs`).

## 0.22.6

- [x] Make first `jato diag` after `jato check --workspace --all-targets`, `merge main`, or whole-build restore genuinely warm incrementally (`src/diag.rs`, `src/command.rs`, `src/stamps.rs`, `src/main.rs`): omit unused 3rd `--remap-path-prefix=<overlay_target>` flag unless `OUT_DIR` is materialized, probe & cache exact `<crate>-<base36>` dir + `RSIC` header + 8-byte `options_mark` (`diag_inc_identity` in `AUX_KIND_MARK`), stage `.bin`-only query tables with sibling `<stem>.lock`, verify `RSIC` header + `nlink == 1` (`adopt_dep_graph_mark`), seed local newer sessions + `captured_target_dir` + BLAKE3-verified CAS `saved state` (`CheckPlan.state_recipe`) + sibling diag overlays, and track `diag_inc_seeded` in `jato stats`.
- [x] Fix spurious `diag_fb_upstream_plan` fallbacks on untouched vendored/patched crates behind crates.io deps (`src/diag.rs`) while keeping direct workspace `--extern` edges strict.
- [x] Qualify same-worktree and cross-worktree CAS incremental seeding with `adopt_dep_graph_mark_rejects_header_mismatch_and_hardlinks` (`src/diag.rs`) and `diag_seeds_incremental_state_across_worktrees_and_verifies_with_nightly_ich` (`tests/cargo.rs`, `-Zincremental-info -Zincremental-verify-ich` under `JATO_TEST_NIGHTLY`).

## 0.22.5

- [x] Fix relocated `SCOPE_REPO` downstream `CheckPlan`s overriding verified live on-disk upstream workspace `.rmeta`s during Step 4 CAS materialization (`src/diag.rs`): extend closure/wave discovery to transitive workspace `target_deps`, track `verified_live_ws_deps`, mark intermediate clean crates dirty when their recorded upstream digest differs from live disk (`stale_downstreams`), clean `overlay/target/` on every run, and require rebuilds for relocated legacy plans without `produced_rmeta_digest`.
- [x] Eliminate `diag_fb_guard` `Cargo.lock` thrashing & repeat fallback loops (`src/diag.rs`, `src/cas.rs`): key `SCOPE_REPO` plans by `(plan_key_hash, guard_hash)` capped at `REPO_GUARD_VARIANTS = 6` via `put_check_plans_with_deletes`, and refresh `guard_files` for Cargo `"fresh": true` clean upstream workspace artifacts after verifying compiler stamp, `watched_env`, unchanged sources, and exact live `.rmeta` BLAKE3 digest.
- [x] Add integration regression test covering relocated-downstream + live-upstream shadowing, divergent two-worktree upstream edits (both orders), single-worktree `A -> B -> A` oscillation, and multi-epoch `Cargo.lock` guard refresh (`tests/cargo.rs`).

## 0.22.4

- [x] Widen `Priority::HeavyLink` link-gate concurrency from `(limit / 16).clamp(1, 4)` to `(limit / 3).clamp(2, 24)` (`21` on 64-core) in `src/jobs.rs` so multi-test `jato test --workspace` runs stop serializing behind 4 codegen+link slots while CPU slots sit idle, and expose `link_waiting` in `PermitStats` and `jato stats`.
- [x] Seed cold `jato diag` `overlay/inc/` directories via copy-on-write `FICLONE` from `target/<profile>/incremental/` (or `plan.captured_target_dir` for cold sibling worktrees, capped at `64 MiB` on non-cloning filesystems) and pass canonical `--remap-path-prefix=<WORK>=/proc/self/cwd` / `<TARGET>=/proc/self/cwd/target` before user args (`src/diag.rs`, `src/cas.rs`).
- [x] Cache rebuilt upstream `.rmeta`s across consecutive `jato diag` calls (`overlay/cache/`) and across sibling worktrees (`<cache>/diag/shared/`, auto-pruned `<= 256` entries / `<= 2 GiB` / `<= 7 d`, portable-only via `scan::digest_file`) keyed by exact `diag_unit_fingerprint()` + `.d` depfile `extra_sources`, with lock-free atomic `diag_rmeta_hit` telemetry in `stamps-v3.cache` and `jato stats` (`src/diag.rs`, `src/stamps.rs`, `src/main.rs`).

## 0.22.3

- [x] Fix `jato diag` upstream metadata soundness (`src/diag.rs`): key `CheckPlan`s by `plan_key_hash()` (`target_id_hash + produced_stem`) so feature-unified test/lib stems never overwrite each other, walk the full transitive workspace DAG (`closure` + `rev_deps`) with forward dirty propagation (`A -> B -> C`), fall back cleanly on any unresolved workspace `--extern` stem (`missing upstream workspace CheckPlan`) instead of silently reading stale `target/` metadata, verify `produced_rmeta_digest` against disk/CAS, track non-`.rs` workspace inputs in `sources`, and clean stale `overlay/deps/` `.rmeta` files between runs while preserving `overlay/inc/`.
- [x] Fix `jato diag` non-test stale `test_harness` fallback loop and add per-reason `diag_fb_*` atomic telemetry counters (`src/diag.rs`, `src/stamps.rs`, `src/main.rs`) summarized under `Diag` in `jato stats` and exposed in `jato stats --json`.
- [x] Fix build-script and test cache env busting across agent lanes (`src/scripts_cache.rs` `SCRIPT_EPOCH` v6, `src/tests_cache.rs` `TEST_EPOCH` v7): align `script_recipe()` with `script_keyed_env()` + `JATO_KEY_ENV` + `manifest.which` (omitting `PATH`) and record emitted `cargo:rerun-if-env-changed=` vars in `manifest.env`; exclude ephemeral agent-session/invocation harness IDs from `tests_cache::excluded_env()`.
- [x] Fix whole-build & build-script recording blockers (`src/observe.rs`, `src/command.rs`): do not mark `access.probed` on `ENOENT` probes after `Use::Remove` (`cc-rs` `remove_file` + `ar cqD` on `libpsm_s.a` / `libaws_lc_*_crypto.a`), and allow pipelined `TARGET` `.rmeta`/`.rlib`/`.so` `ctime`-only hardlink uplifts (`same_contents`) without false `"changed while it ran"` errors.

## 0.22.2

- [x] Fix `jato diag` Cargo fallbacks on workspaces with `cargo:rustc-env=` build scripts (`src/diag.rs`, `src/command.rs`): parse Cargo's build-script stdout (`run/stdout` and legacy `output`) so `cargo:rustc-env=` vars are excluded from shell `watched_env` (with lazy backward-compatible support for existing `CheckPlan`s), merge `SCOPE_WORKSPACE` + `SCOPE_REPO` plans ranking valid workspace > valid repo > newest stale, refresh stale workspace plans on `Scope::Unit` hits (`refresh_from_hit`), ignore Cargo target dirs (`CACHEDIR.TAG`) in git-modified `.rs` discovery, normalize `--remap-path-prefix=<WORK>=/proc/self/cwd`, and emit `"fallback_reason"` in `jato diag --json`.
- [x] Fix cache eviction thrashing & false `damaged` counts under high multi-worktree turnover (`src/index.rs`, `src/cas.rs`): lower hit LRU refresh threshold from 60 min to 5 min (`LRU_TOUCH_INTERVAL_US`), switch `evict_entries()` to cost-density protection (`cost_ms / MiB`, backward-compatible 80-byte `entries_by_lru` rows), apply size-aware `variants_for_bytes()` (`24`/`12`/`6`/`3`), and distinguish concurrent eviction from `damaged` in `Store::restore()`.
- [x] Auto-tune heavy parallel linking (`mold`/`lld`) in `src/facts.rs` and `src/jobs.rs`: detect heavy binary/test/dylib links (including `[[test]] harness = false`), gate concurrent links to `(limit / 16).clamp(1, 4)` fair-shared kernel POSIX slots (`link-0..link-{K-1}`), and dynamically scale `mold` `--threads=N` at exec time (32 idle, 4..16 busy; byte-identical output, untouched recipe, respects explicit user flags and `MOLD_DEBUG`).

## 0.22.1

- [x] Serialize `Env::sync()` under `write_mu` (`src/mdbx.rs`) and keep `index-writer.lock` held across steady sync (`WriteGuard::commit_synced` / `commit_and_sync_now` in `src/index.rs`, `src/cas.rs`) so `MDBX_NOSTICKYTHREADS` multi-threaded builds never race `mdbx_env_sync_ex()` against a sibling thread's write transaction (`dxb_sync_locked: Assertion 'legal4overwrite' failed`), covered by a 12-thread stress regression test.

## 0.22.0

- [x] Add cross-process `libmdbx` steady sync (`note_commit_needs_sync(128, 5)`) and periodic dead-reader slot reclamation (`Env::reader_check()`) outside the writer lock so `index-v3.mdbx` recycles MVCC freelist pages continuously under multi-process workloads without manual `jato gc`.
- [x] Move monotonic telemetry counters to lock-free atomics in `stamps-v3.cache` (making cache hits 100% read-only against `index-v3.mdbx`), auto-size `stamps-v3.cache` from host RAM (`128`–`512` MiB), cache cross-worktree `.rlib` session-independent digests via `rlib_by_raw_key`, switch manifest compression to zstd level 1, and auto-clean legacy `stamps-v2.cache` after idle grace with zero `SIGBUS` during rolling upgrades.
- [x] Refresh reused object `mtime` (`touch_path_now`) at every `stage_file()` object-reuse site and keep a bounded grace window in `sweep_strays()` so concurrent staging never races with inline or manual sweeps.
- [x] Skip `saved state` snapshots for external `CARGO_HOME` crates (`registry/src/`, `git/checkouts/`) and fast crates below `JATO_STATE_MIN_MS` (default `500` ms), and always zstd-compress `dep-graph.bin` / `query-cache.bin` incremental tables.
- [x] Ignore empty `.rcgu.dwo` split-DWARF stubs cleanly in `src/split_debug.rs` when `.debug_info.dwo` is absent or zero bytes.
- [x] Record `.jato-ra-origin` for shared `<cache>-ra-targets/` dirs and prune deleted-origin targets after 1 h grace; auto-tune `rust-analyzer` daemon memory/threads/backends for dedicated Rust dev hosts, shard shared backends at `JATO_RA_MAX_WORKTREES` (default `6`), unify CLI navigation onto compatible backends regardless of `checkOnSave`, unload deleted worktrees on tick, and prefer evicting surplus shards first for cross-repo fair sharing.
- [x] Re-architect `jato diag` (and `jato diag --clippy`) around direct incremental `rustc`/`clippy-driver` execution from automatically recorded `CheckPlan`s (`src/diag.rs`, `index-v3.mdbx` `check_plans`): <1 ms guard validation via `stamps-v3.cache`, isolated per-worktree overlays with cold-worktree CAS reflinking, parallel topological waves, unsaved editor buffer support via private bind-mount without starting `rust-analyzer`, and sound fallback to targeted `jato check`/`jato clippy`; remove old RA-pull diagnostic retry/verifier hacks (`src/ra_cli_check.rs`).
- [x] Eliminate the second Cargo launch on unambiguous `jato run` and single-target `jato test` (`--test <name>`, `--lib`, `--bin <name>`, `--example <name>`) via `src/direct_exec.rs`, executing verified artifacts directly with Cargo's exact runtime env and `tests_cache` replay (`direct_exec` counter).
- [x] Add a fair-share metadata/diag fast-lane to the global compiler scheduler (`src/jobs.rs`, `Priority::FastMetadata`, bounded `fast-0..fast-{k-1}` overflow slots with kernel POSIX lock `SIGKILL` release, global fair sharing across builds, and 200 ms anti-starvation for normal builds).
- [x] Fast-path `rustc`'s ignored depth>=2 `incremental/<crate>/<child>` file syscalls (`openat`, `stat*`, `access*`, `unlinkat`, `mkdirat`, `renameat*`) through a dedicated `STATE_STUB` in `libjato_fast.so` (`src/fast/shim.rs`, `src/fast/abi.rs`, `src/observe.rs`) while keeping depth-1 `<crate>` observed identically to `JATO_NOTES=0` and closing `..` traversal in `Tracker::ignored()`.

## 0.21.0

- [x] Replace SQLite completely (`rusqlite` / `libsqlite3-sys` removed) with a maintenance-free, NVMe-native storage engine: vendored amalgamated `libmdbx` v0.13.12 (`third_party/libmdbx/`, Apache-2.0, zero `bindgen`/`libclang`, Rust 1.89+ compatible) in `index-v3.mdbx` with wait-free mmap reads, O(1) inline object refcounting and live byte/count aggregates (`_stored_bytes`, `_logical_bytes`, `_raw_bytes`, `_object_count`, `_entry_count`), inline expiry of `ran`/`targets`/`storage_minutes`/`aux`, and automatic page recycling/tail shrinking without `VACUUM` or scheduled GC.
- [x] Replace SQLite stamp storage with a fixed-size, lock-free memory-mapped 8-way set-associative atomic seqlock cache (`stamps-v2.cache`, default 128 MiB / ~1M slots, `JATO_STAMPS_MB`) with ~30 ns cross-process lookups, inline LRU eviction, dead-PID recovery, and single-pass parallel manifest checking (eliminating stamp preloading completely).
- [x] Replace all per-key lock files under `locks/` (`locks/<40-hex>`, `locks/target-*`, `locks/turn-*`, `locks/mark-*`, `locks/sweep-*`, `locks/probe-*`) with a fixed pool of single-file Linux OFD byte-range locks (`src/ofd_lock.rs`: `index-writer.lock`, `targets.lock`, `recipes.lock`, `probes.lock`, `env-init.lock`), index-stored `aux`/`targets` metadata, and inline rotating stray/legacy cleanup (`JATO_STRAY_GRACE_SECS`) so caches stay clean continuously through normal usage with zero manual maintenance.
- [x] Rewrite `README.md` fresh for `0.21.0`.

## 0.20.15

- [x] Move remembered file-digest stamps into a separate auto-vacuuming `stamps-v1.sqlite3` database capped by age (7 d) and row count (`JATO_MAX_STAMPS`, default 1M) and replace full-table `preload_stamps()` with targeted per-inode `prefetch_stamps()`, eliminating multi-gigabyte per-process preload memory and stalls.
- [x] Add lock-safe automatic incremental session sweeping (`src/sweep.rs`) keeping the newest `JATO_KEEP_INCREMENTAL` (default 2) `<crate>-<hash>` folders per crate with a 1-hour grace window (`JATO_INCREMENTAL_GRACE`) in both project target directories and `<cache>-ra-targets/`, expire abandoned shared analyzer target directories (`JATO_RA_TARGET_MAX_AGE`, default 7 d), and report surviving external incremental usage and swept totals in `jato stats`.
- [x] Add throttled automatic cache housekeeping (`JATO_MAINTAIN_SECS`, default 10 min) cleaning `stamps-v1.sqlite3`, stale `ran`/`builds`/legacy `stamps` rows, rotating orphan object shards, dead temp/lock files, and incremental SQLite freelist pages; guard filesystem headroom during eviction (`JATO_MIN_FREE`); and compact `index-v2.sqlite3` / `<cache>-ra-targets` in `jato gc`.
- [x] Scope explicit-file `jato diag` git synchronization and stale-view checks to owning packages and transitive local dependencies, avoid `--all-targets` when a targeted check suffices (escalating automatically if uncovered), condense secondary incomplete-file spam on failing compilations, raise default `JATO_RA_IDLE_SECS` to 1800 s, and launch the shared `rust-analyzer` daemon in its own transient systemd user scope (`JATO_RA_SYSTEMD_SCOPE`).

## 0.20.14

- [x] Give a cancelled or stalled CLI diagnostic pull a compiler check on the selected source view, with a bounded analyzer wait and the original command deadline.

## 0.20.13

- [x] Verify empty analyzer reports against the selected worktree and report uncovered files as incomplete.

## 0.20.12

- [x] Verify rust-analyzer inference findings automatically with the stock compiler, preserve editor buffer contents and report incomplete checks explicitly.

## 0.20.11

- [x] Restore native build-script output across checkouts when parallel Make connects standard input through a pipe. Qualify a changed header, compiler flags, and source sent through the pipe.
- [x] Verify a symlinked Cargo registry by both its absolute link and the directory reached by moving up from the crate.
- [x] Use a client's explicit compiler for the analyzer and support compiler diagnostics for selected Cargo packages from a cold checkout.

## The 0.12 engine

- [x] Replace admission rules and compiler-specific keys with observed command results: what a command examined is recorded as it runs, and a result is reused when all of it is unchanged.
- [x] Store results relative to the workspace and target directory, so another target directory or checkout finds them. Keep output that names a real location where it was made.
- [x] Record and restore whole Cargo commands. `jato build`, `check` and `clippy` are looked up as one result; `jato test`, `bench` and `run` have the build they need looked up or made first.
- [x] Record rapid edits by default. A positive `JATO_EDIT_WINDOW` opts into unwatched incremental compilations.
- [x] Share the machine among builds: compilers started through Jato queue for as many places as there are processors.
- [x] Make the first edit in a restored target incremental: keep the state rustc saves, once for each crate, and hand it to a compilation that has none, in any checkout, and for libraries in any target directory.
- [x] Step around another compiler cache that is set up on the machine: its directory of stand-ins on PATH, C compilers named behind it, rustdoc and rustc named as links to it.

## 0.13

- [x] Remember the C, C++ and assembly that build scripts compile, like Rust: looked up, observed and recorded as parts of the build, with the workspace's other names passed to gcc and clang so that their output does not keep a build with one checkout.
- [x] Count a part that cannot be recorded, or that failed without failing the build, as the build's own doing.
- [x] Look at what a build takes from beside its checkout beside each checkout, and at what a search above it finds above each.
- [x] Give restored files a time that an edit made right afterwards is certain to be newer than, and leave a lock file that is already right alone.
- [x] Say which program and which file kept a build from being recorded or with one checkout.
- [x] Respect the busy-host cutoff when the user enables the unwatched editing window.

## 0.14

- [x] Have watched programs tell of the files they read themselves, through a library loaded ahead of their C library, with the kernel's filter letting only those calls through unreported and reporting everything else as before.
- [x] Take a directory's listing down when it is opened for reading, and stop having the calls that read its entries reported.
- [x] Turn a record down when a path the command found missing is there by the time it ends.
- [x] Keep objects as clones of compiler output where the filesystem allows, compressed copies elsewhere, under one budget with least-recently-used eviction.
- [x] Test through real Cargo projects: restores, edits and undo, other checkouts and targets, proc macros that read files and directories, build scripts, linkers, damaged and evicted objects, concurrent builds, the network, PATH changes.
- [x] Compare with kache, sccache and bare Cargo on ripgrep and Olo, with private stores and daemons.

## 0.14.1

- [x] Put a build back in another git worktree, in a clone, on another branch and after a commit: what Cargo itself reads of a repository is not an input of a build, what a build script reads there is.
- [x] Let a build outlive the checkout that made it: the directories a workspace is inside are no inputs.
- [x] Take a name for searched for only where the places it was seen in follow one another up from the workspace. A crate kept in `lib` had made every program's look at `/lib` a search, and its build was never found again.

## 0.15

- [x] Start a build of sources that differ a little from the nearest recorded build: its files are put in place without what the compilers wrote whose inputs differ, Cargo makes those again and what depends on them, and the result is recorded like a build from nothing. Who examined each input is part of a whole build's record.
- [x] Do not take a call for missed that a thread never made because its program exited while the call waited to be looked at. One in four checks of all of Olo went unrecorded for it on a busy machine.
- [x] Say in `jato stats` when the last build recorded is of use only in its own target directory: someone who starts using Jato where Cargo has already built gets nothing in the next worktree, and was not told why.
- [x] Read the records that may stand for a command one at a time. All of them were read at once, three times for a build that had to be made: for a workspace of Olo's size that is 90 MB each time once two dozen builds are recorded.
- [x] Record a build made where another command's build already was as resting on it, with that build's files and conditions, so that it is put back in a target directory the other command never used. Clippy first in a new worktree of Olo had been 55 s for one package.
- [x] Take a build that Cargo runs for clippy for Cargo's own: the command's own program is any its first process has been.
- [x] Know text in the target directory that names a root by what it says without the name, as a compiler reads it. A crate that includes generated source with full paths in it was compiled again in every checkout.
- [x] Take the terminal out of what tells one build from another. A person at a terminal was never given a build an agent had made, nor one made in a window of another width, and a crate with a warning was compiled again for each width. Colours are left out where a build is put back without a terminal, as Cargo leaves them out.
- [x] Count the names in a directory Cargo lists only where Cargo goes by them. In a git checkout Cargo lists the top of the repository, and a file git does not track there, or a `target` directory beside a build made elsewhere, kept builds from being put back.

## 0.16

- [x] Give Cargo its tokens in a pipe with a name. With its own, Cargo starts every compiler as a copy of itself: 29 of the 60 processor-seconds of a check of all of Olo in which every compilation but 49 was answered, one compiler at a time. That check went from 15 s to 11 s. Left alone wherever something says how many compilers to run, and where a make older than 4.4 would be found.
- [x] Take the loader's list of directories out of what tells one compiler command from another, and compare it by what would be found. Cargo lists one directory more for what a build script starts in a build than in a check, so the 1,113 commands that Olo's build scripts start, most of its C and assembly, were made again by the first build after a check.
- [x] Put a build back with no more files open than the threads doing it. Every file to copy was opened first, and a check of all of Olo has 13,000 of them: under the usual limit of 1,024 nothing was put back and nothing said so but the log.
- [x] Find what programs keep in the home directory by its name. In a checkout directly in the home directory, git's `.gitconfig` was one step up from the workspace, and every worktree further down looked for it one step up from itself.
- [x] Leave a pipe of tokens that has a name out of what a compiler examined. A build started by make with such a pipe was never recorded.
- [x] Learn which process a thread belongs to with one read of the top of its status. It was read whole, in 15,000 pieces, half of all the system calls of a build in which every compiler was answered.
- [x] `JATO_RECIPES` writes what every command is known by where two runs can be compared.
- [x] Start a build from one made in another checkout whose output names that checkout. The record says which compilers wrote such output, and they are run again. Olo's `build --workspace` in a new worktree: 47 s to 12 s.
- [x] Read a file before compressing it, and do not compress what the cache holds; read a file that has two names once. Recording a dev build of all of Olo on ext4: 20 s to 2.5 s.
- [x] Put a build back with a thread for each processor up to sixteen, each taking the next largest file, give files their time as they are written, and move them into place on several threads. A dev build of all of Olo, 21,600 files and 21 GB on ext4: 4.3 to 5.1 s, now 2.7 to 4.
- [x] Say in `jato stats` whether the cache's filesystem clones files, and how large a build was that the budget turned away.
- [x] Tell a target directory that is already built by what this command's own compilers wrote. A build's record has the files of the check it rested on in it, most of the record on Olo, so a worktree where only the check had been put back was taken for built, the build left to Cargo and never recorded there.
- [x] Read a build's files into the cache on several threads when it is recorded. A dev build of all of Olo: 2.5 s to 1.1 s on ext4, 4.7 s to 2.3 s on Btrfs.
- [x] Take the time for a build's files before its sources are looked at. A source saved while the files were being written looked older than the build to Cargo.

## 0.17

- [x] Start a build from an earlier one whose manifests or lock file differ, and leave it to Cargo to plan again: 17 of every 100 of Olo's commits change one. The record says which inputs only Cargo examined. What a compilation wrote that Cargo no longer asks about is taken away, and nothing outside the target directory is put back or removed.
- [x] `bench/compare.py` has a step for a copy of the sources whose manifest changed before anything was built there.
- [x] Say in a build's record what each build script examined and wrote, with the compilers it started. A changed input of a build script has the script run again, by having the compiler that made it run again: a lock file one of Olo's build scripts reads, a header of C, a file a script reads without telling Cargo.
- [x] Leave to Cargo anything that only Cargo examined and that differs, its settings excepted: a directory that is new or gone, a file it asked about that is gone.
- [x] Take out of the target directory what is no part of a build that started from another: what a compilation wrote that Cargo no longer asked about, what a build script wrote that has gone or ran again, what Cargo kept in a directory it no longer looks at. Forty commits back in Olo's history that was 2,035 files, and the target directory then held file for file what a build from nothing leaves.
- [x] Say in the log why an input leaves nothing to start from, what a record holds for a later build to start by, and what was taken away.
- [x] Compare with kache 2.3.0 on the build server, for the check and the dev build of all of Olo.

## 0.18

- [x] Relocate absolute `WORK`/`TARGET` paths inside Cargo binary `dep-*` fingerprint files (both legacy and checksum layouts) so build scripts emitting absolute `rerun-if-changed` paths no longer pin whole builds or trigger spurious reruns in new worktrees (eliminating Olo's 20 s spurious build-script rerun on first `cargo test`).
- [x] Compute a session-independent digest for incremental `.rlib` archives (stripping only the random base36 CGU session suffix from `*.rcgu.o` member names and their exact references inside `lib.rmeta-link` while hashing every byte of `/`, `lib.rmeta`, object payloads, and native members verbatim): Olo `build --workspace` `copy_manifest` drops from 55 s / 710 processor-seconds to 10.1 s / 83 processor-seconds (beating kache 2.3.0 by 2×).
- [x] Exclude Cargo's own `.git` reads from `manifest.read` when a build script also reads `.git`, propagate ownership to `Surroundings` twins, tolerate build-script-written files like `conftest.c` changing between sub-compilations, canonicalize `TARGET`-internal `..` paths, and attribute pinned build-script outputs to the compiler that builds the script's program: all 6 real-world repos (`ripgrep`, `rust-analyzer`, `cargo`, `tokio`, `nushell`, `ruff`) now record whole and start from recorded builds cleanly in new worktrees.
- [x] Leave out a rebuilt build script's earlier outputs before Cargo runs so builds with changed build scripts are recorded.
- [x] Count only newly staged bytes against the half-cache-limit check in `Store::commit`, emit a stderr hint when exceeded, and use zstd level 1 for packed storage.
- [x] Seed an empty target directory from a compatible recorded whole build of another command (`builds` table, SQLite schema v2), pruning unused parts after Cargo completes (`jato test -p olo-system --no-run` and `jato clippy -p olo-system` in fresh worktrees seed from `build --workspace`). Pre-warm libraries ahead of `jato test --doc`.
- [x] Add observed hermetic test result caching and parallel workspace test execution (`jato test`), keyed on binary digest, arguments, working directory, and filtered full environment with observed file/fixture/subprocess inputs; skip failing, network, external-socket, survivor, and side-effecting tests.
- [x] Bulk-preload SQLite stamps and parallelize `Manifest::holds` and `Manifest::differences` across up to 8 lock-free threads (Olo 72k-input check in 62 ms; `fresh` 0.13–0.15 s).
- [x] Add configurable RAM acceleration (`jato memory [SIZE|--unset]` / `JATO_MEMORY=<SIZE>`): scales SQLite `cache_size`/`mmap_size`, stores hot objects uncompressed in a single staging pass on non-cloning filesystems, and restores via single-pass SIMD BLAKE3 verification (Olo 20.6 GiB ext4 restore in 1.78 s = 14.2 GB/s).
- [x] Decouple successful linked `rustc` unit recording from Cargo's critical path asynchronously behind a bounded recorder pool (verifying absent inputs at compiler exit before waking Cargo); Olo `build --workspace` cold drops to 239.8 s (faster than bare Cargo's 248.1 s).
- [x] Age-tiered value-aware eviction (`cost_ms` protection beyond 60 s) and `jato why`.

## 0.19

- [x] Eliminate per-file `mmap`/`munmap` TLB shootdowns with a thread-local digest buffer (`src/scan.rs`), batch read-notes with `libc::recvmmsg` (64 notes/syscall) and single-lookup `Tracker::touch_ref` (`src/observe.rs`), and share an in-memory `SharedStamps` cache with per-inode singleflight deduplication across pooled SQLite stores (`src/cas.rs`, `src/session.rs`).
- [x] Add two-stage lazy manifest decoding (`Manifest::decode_for_reuse`, `decode_tail`) with zero-allocation `pins` pre-check, zero-allocation `Roots::join_into` in `holds_parallel`/`differences_parallel` (up to 24 threads, pre-indexed `dir_own`, no wasted `here.seen` insertion on hits), and `LookupCache` shared across `reuse` → `mostly_built` → `start_from`: Olo `fresh` drops from 0.125–0.146 s to 0.057–0.071 s (2.1–2.2× faster).
- [x] Accelerate `Store::restore()` across ext4 and Btrfs: bulk zstd decompression (`<= 4 MiB`) + streaming `raw::Decoder` (`> 4 MiB`), zstd `-5` fast packed compression, smart `.zst` lookup + digest deduplication, sorted single-threaded parent directory creation (3× faster than contended parallel `mkdir` on ext4), hardlink deduplication for identical large raw `TARGET` outputs (halving 20.9 GiB restore I/O and target disk space), atomic sibling directory rename for fresh targets, ext4 `auto_da_alloc` bypass (unlink before rename on large overwrites, 47× faster on ext4), parallel hardlink placement, single-threaded `retouch` (2.5× faster on ext4), and `RLIMIT_NOFILE`-aware thread capping (`fd_thread_cap`): Olo 20.9 GiB `new_target` drops from 3.18 s to 1.25 s packed / 0.73 s with `jato memory 64GiB` (28.7 GB/s), and `undo` drops from 8.94 s to 0.69 s (13–15× faster).
- [x] Unify `mostly_built` unwatched Cargo builds onto the pooled supervisor (`supervise_unwatched`) with named-pipe jobserver, `SharedStamps`, disk-cached `options_mark` overlapped with `place_saved`, exact crate-hash `SavedState` check so lib targets no longer hide same-named bin targets' saved state, cryptographic `verify_unchanged` + hardlink adoption in `keep_state` eliminating Cargo uplift races, capped `keep_state`/`place_saved` worker threads, and `boost_recorders()` expanding background recording to all cores as soon as Cargo exits: Olo `build` `edit_first` drops from 14.75 s to 9.55–10.62 s and `copy_manifest` from 12.99 s to 7.55 s.
- [x] Eliminate remaining O(N²) loops and duplicate `stat`/`read` passes in `command::record()` (parallel `carried` metadata, O(1) bitflags over `base` input sets, single `have` set, pre-indexed `dir_own`/`direct_out_parents`, `known_objs` dedup in `Store::commit()`, piggybacked bookkeeping flush, one-pass `compress_single_pass`).

## 0.20

- [x] Reap test binaries independently of inherited output pipes, give final writes a bounded drain and reap surviving-process observer helpers.

- [x] Use the saved file for CLI queries over clean editor copies, label unsaved sources and list per-client document holders in daemon status.

- [x] Match regenerated split-DWARF companions to a fully observed compiler unit and carry the original debug files through whole restores, compiler hits and incremental handoffs.

- [x] Preserve native Cargo locks and external build-script inputs during restores and retries. Queue index publication across concurrent writers and drain recorders at Cargo exit.

- [x] Enforce same-UID `SO_PEERCRED` peer authentication on all abstract Unix domain session sockets (`src/wire.rs`, `src/session.rs`, `src/tests_cache.rs`), fix `supervise` fallback command cloning and nested-seccomp test fallback, and search `PATH` after `JATO_STAND_INS` in `tools::after()` to prevent wrapper loops.
- [x] Add optional unprivileged Linux user+mount namespace target canonicalization (`src/mount.rs`, `JATO_MOUNT=0` opt-out, automatic fallback when userns is restricted) rewriting `--out-dir`, `--extern`, `-L`, and `-C incremental=` onto one canonical mountpoint so `rustc` preserves zero-copy CGU hardlinking and shares incremental state across checkouts and out-of-tree target directories, translating mountpoint paths in `observe.rs`, `reported_artifacts()`, and stored output details, and retrying `unshare(CLONE_NEWUSER)` across Linux `pthread_join` teardown in `enter_for_exec()` with safe unmounted fallback.
- [x] Record whole builds after edits in already-built targets (`continue_from_cached` + `Store::holds_all_parallel`, `build_continued`, `JATO_RECORD_EDITS=0`): verifies unchanged outputs in parallel, removes only stale outputs while keeping `incremental/` intact, catches hidden inputs (proc-macro files, older mtimes), and records the edited build whole for other worktrees.
- [x] Add observed Cargo build-script execution caching (`src/fast/script_shim.rs` zero-symbol preload + `src/scripts_cache.rs` + `jato __script`, `JATO_CACHE_SCRIPTS=0`): caches passing hermetic build scripts whose surviving writes stay inside `OUT_DIR` across both Cargo layouts, works with `JATO_NOTES=0`, nests individual C-tool caching, relocates `OUT_DIR`/`WORK` paths in stdout/text outputs, and attributes all inputs/outputs to the enclosing whole build.
- [x] Share kernel-owned compiler permits across concurrent builds with a private Cargo jobserver per build (`src/jobs.rs`) and route `jato watch` (`src/watch/mod.rs`) through `jato` itself for whole-build undo hits, in-place whole-build recording, seeding, and test caching.
- [x] Add `aarch64` Linux read-note shim support (`src/fast/abi.rs`, `src/fast/shim.rs`, `src/observe.rs`, `build.rs`, 64 KiB page-aligned stub + icache coherence) and an optional zero-dependency remote/shared cache (`src/remote.rs`, `jato remote`, `JATO_REMOTE`, `JATO_REMOTE_READONLY`, `JATO_REMOTE_TOKEN`) supporting `file://` and HTTP/1.1 CAS with cryptographic manifest, detail, input, and streaming BLAKE3 object verification.
- [x] Support per-project (`[workspace.metadata.jato]` / `[package.metadata.jato]` `parallel-tests` and `test-threads`) and per-run (`JATO_PARALLEL_TESTS=<N>`, `JATO_TEST_THREADS=<N>`) test concurrency caps for `jato test` and divide available CPUs among parallel binary slots when libtest threads are unspecified.
- [x] Add shared `jato rust-analyzer` LSP multiplexer daemon and optional transparent `rust-analyzer` PATH shim (`src/ra.rs`, `jato rust-analyzer [status|stop|shim install|uninstall|status|--help]`): shares one tuned `rust-analyzer` backend across concurrent sessions and sibling git worktrees of a repository with lazy startup (~1.5 ms warm init, stat-validated toolchain lookup cache, coalesced cold capability probes), 60 ms batched `didChangeWorkspaceFolders` reloads, singleflight coalescing of concurrent identical read queries, 100%-sound single-file syntax response cache (`documentSymbol`/`foldingRange`/`selectionRange`), non-blocking two-lane `ClientWriter` backpressure, worktree-scoped URI filtering, document refcounting with divergent-close restoration, shared per-repo `cargo.targetDir`, idle hibernation with seamless auto-wake, crash auto-recovery with process-group reaping, RSS/count LRU eviction, deterministic fuzz tests, and an adversarial chaos test suite.

- [x] Bridge `jato rust-analyzer` with Jato's build cache and expose instant CLI semantic queries (`src/ra.rs`, `src/ra_cli.rs`, `src/command.rs`, `src/cas.rs`, `src/main.rs`): wire `RUSTC_WRAPPER=jato` and `JATO_CACHE_DIR` into spawned backends (`JATO_RA_CACHE`), asynchronously pre-seed empty shared `cargo.targetDir`s from compatible recorded whole builds via direct `TARGET` roots and non-blocking target locking (`JATO_RA_SEED`), route default `checkOnSave` through `jato check --workspace --all-targets --message-format=json` in an isolated sibling `-check` target dir (`JATO_RA_CHECK_JATO`), isolate incompatible client settings via `settings_hash`, keep push diagnostics intact for push-only editors, enforce mutual client/server `SO_PEERCRED` auth, guarantee `ManagedChild` process-group reaping across shutdown races, and expose `jato diag` (plus `--check`), `jato def` (`--type`/`--impl`), `jato refs`, `jato hover`, and `jato symbols` over the warm shared daemon.

- [x] Bound observation of test binaries, run repeat misses directly after a costly observation, and report why test runs could not be stored.

- [x] Verify prepared test builds in populated targets, including Cargo-fresh libraries from earlier checkouts and backdated source edits.

- [x] Give competing builds fair access to each freed compiler slot. Explain per-crate misses and individual test outcomes in the workspace’s last-command report. Verify registry reuse across checkouts, leaf edits and changes in target selection.
- [x] Report recent unique-object and record charges by invoking checkout, producer and artifact, the bytes removed on eviction, and dated filesystem measurements alongside the logical budget.

## 0.20.7

- [x] Record script interpreters and ELF loaders at exec, including a loader outside the first page. Retire records that could omit this input.
- [x] Restore builds and coordinate target locks at Cargo's configured target directory, including settings with relative paths.
- [x] Remove a retired program's Cargo depfile when replanning a recorded build.
- [x] Track directory entries on enumeration. A program that opens a directory only to sync it can reuse its result when an unrelated entry changes.
- [x] Keep sibling worktrees and their documents attached while a shared rust-analyzer request is pending.
- [x] Keep rustdoc alive through the execution of merged doctests during a parallel Cargo suite.

## 0.20.8

- [x] Use the ARM64 directory and temporary-file open flags in the read observer. Exercise directory enumeration, build-script execution, whole-build restoration and test replay with the archived program on both supported Linux architectures.

## 0.20.9

- [x] Finish test preparation when a Jato install overlaps two builds sharing one target. Keep the test runner attached to its original supervisor and identify the executable and system call when a build's filesystem view cannot be verified.

## 0.20.10

- [x] Report unresolved Rust names and associated items in native diagnostics. Reject outdated and incomplete reports, honor the CLI deadline during reloads, identify analyzer and compiler verdicts, and release a timed-out compiler check.

## Planned enhancements and measurements

- [x] Publish a three-way public-workspace comparison covering real build edits, linked worktrees, repeated tests, terminal diagnostics, editor memory, and save-to-error latency. [Ruff measurements](bench/README.md#ruff)

- [x] What a compiler writes inside its ignored incremental state directory (`JATO_STATE_DIR` depth >= 2) is now fast-pathed through a dedicated `STATE_STUB` in `libjato_fast.so` while depth-1 `<crate>` dirs and any path leaving `JATO_STATE_DIR` still trap normally.
- [ ] With programs telling of their own reads, a compilation of `olo-system` watched and unwatched in alternation at a load of 38 to 46 took the same time within what runs differ by (8 to 17 s for 7 processor-seconds). Whether compilations in a built target still need to go unwatched on a busy machine wants the same comparison for the edits of the whole workspace, side by side.
- [ ] A crate from beside the workspace gets a different name from Cargo in every checkout, so its compilations and those of its dependents are not shared between checkouts, only whole builds are.
- [ ] rustc's incremental state doubles the size of a build made from scratch, in the target directory and in the cache. Leaving it out of such builds would need another source for the state handed on at the first edit: on Olo, compiling a crate without it was no cheaper than compiling it incrementally from nothing (116 to 127 against about 110 processor-seconds), so nothing is gained by leaving it out of first edits.
- [ ] Recording on macOS and Windows. Commands there run as they would without Jato.
- [ ] The names `cc`, `gcc` and the others stand for Jato only where a build script finds its compiler along `PATH`. One named by its full path, in `CC` or by CMake's own search, is run as it is and its work is the build script's. A compiler other than gcc and clang is not told the workspace's other names.

## Cache behavior

- A procedural macro that opens a manifest can read any of its bytes. Jato verifies the whole file, including comments. A change to Cargo settings or the toolchain file returns planning to Cargo, with each compiler result verified separately.
- Cross-command builds in an edited target can continue from a recorded build when its surviving inputs and outputs verify. Unrecorded files already present in a target remain conditions for reuse.
- Cargo may ask to run a build script with no declared inputs in a new checkout. Jato can replay the script after verifying its observed inputs.
- A search above a workspace verifies the file reached from that checkout and its original location. Identical bytes at a different absolute location can require a fresh run.
