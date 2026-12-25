# Work journal

## 2026-12-25 · Jato 0.22.337

Commands that waited minutes for another checkout’s compiler and could do nothing with what it made.

Findings (the shared host of the entry below, 17 worktrees of one workspace, load 60 to 150):

- In half an hour the agents waited 4,298 s for the commands that were looked at. For 304 s of that, two commands of one worktree did nothing but stand behind a compiler of another, 206 and 98 s. The crate, its sources and everything below it were the same in both worktrees, as they are after both have merged `main`.
- What that compiler made could not be used. The crate runs procedural macros and nobody had compiled the same sources elsewhere, so its compiler was told where its workspace is and the result is that checkout’s alone. Whoever waited compiled the crate after all.
- `jato why` said nothing of the wait. The time looked like the compiler’s.

Changes:

- `Job::stays_here` (`src/command.rs`): whether what the compiler makes that is started next is for this workspace and target directory alone. Where it is, both are part of the key by which compilations wait for one another (`coalesce_key`), and another checkout goes ahead. Two that are measured by a third one’s result still wait for each other, because what the first of them makes is everybody’s.
- A compilation that waited says so in the decision log, and for how long.
- A build records the list of a workspace’s targets in the directory a quick check would use. Where no check followed, the directory had no mark of its last use and stayed for good, a Btrfs subvolume each: 271 on that host. One that holds nothing but the list goes after 48 hours (`listed_alone`, `src/overlay.rs`).

- A small crate’s compiler can be gone before anybody has looked at the libraries it loaded, which is how a macro is known to have run. It then runs again where its target directory is, and that was remembered of the crate for a day. It says nothing of the crate, and no command remembers it any more (`Untold::Gone`, `src/mount.rs`). A program that is no compiler, such as a script that starts one, is remembered as before: it will be one the next time. Found in the suite on Rust 1.89, where forgetting it again waited for the index while a test held that. In the decision logs of three days of real builds it does not appear.

- Four unit tests took for granted what a busy host delays, and three of them failed at a load of 125 to 145. A batch in the queue for a cleanup slot may look at the slots for the first time when one is free already: the round is done again until the batch had to wait. A closed report stays open in the children other tests start until they run their programs: the test waits for that. An overlay’s own thread may still look through the others when the test asks for the same: the test ends it first.

What 0.22.336 brought in its first hour, against the five hours before (quick checks of the same agents, load 50 to 150):

| step | 198 checks before | 36 checks after |
|---|---|---|
| reading the plans, median | 1.82 s | 0.84 s |
| the same, on average and at most | 3.83 and 138 s | 1.26 and 8.1 s |
| placing the libraries, on average and at most | 2.49 and 37.1 s | 0.71 and 6.0 s |

Measured and left alone, on the same host at a load of 80 to 160 (one crate’s compiler, metadata only, 91 G instructions, in turn):

- A higher priority (nice -10) for a compiler: 32.5, 36.3 and 38.8 s against 30.3, 32.0 and 36.8 s without. A compiler that computes for half a minute had a processor 97 to 99% of the time anyway.
- A processor core of its own, with nobody on the other thread (core scheduling, nice -19): 0.88 instead of 0.80 instructions a cycle, and 40.0 to 42.6 s instead of 30.3 to 36.8, because it then waits for a core to be free.
- Pages of 2 MB for a compiler’s memory (`MALLOC_CONF=thp:always`): a tenth fewer cycles in the compiler, up to a fifth where such pages were free, and more than that spent by the kernel on moving memory about to make them. 42.4 s on a processor instead of 38.4 at the median of five.

## 2026-12-25 · Jato 0.22.336

Quick checks that spent seconds on their preparation and waited for compilers that had already made what the next one needs.

Findings (one host with 64 processors, load 60 to 200, two large workspaces; 110 checks that compiled something within six hours):

- Their compilers took 20,475 s. For a chain of crates each was started when the one below had ended. Of the largest crate’s 52.5 s under Clippy, the metadata was there after 47.9 s; the rest is the state for the next check. Starting at the metadata would have saved about 8% of all of it. Starting each crate by its own dependencies and not level by level saves nothing: 19,908 instead of 19,953 s.
- Before the first compiler, 141 checks read their plans in 3.85 s at the median and placed the libraries they need in 1.25 s, 4.1 s on average and up to 31 s. Both were done by one thread, a page or a file at a time, mostly from an index that was not in memory. The advice that 0.22.335 gives the kernel is not enough for an index of 13 GB there: 0.3 to 0.6 GB were left after three minutes.
- rustc says when its metadata is written only if it is started with `--json=artifacts`, and counts that option among those its saved state depends on. It gives the finished file its name in one step, so the file says the same.
- Of 206 checks, 24 lost another 5 to 39 s before their first compiler. Every five minutes one of them looked through all overlays in its cache: 33 with 2,400 directories of compiler state. With such a sweep due the step took 3.8 and 15.0 s, without 0.07 to 0.1 s.
- That sweep hardly ever removed anything. It takes a crate’s state only where it knows all that lies beside it, and `jato diag` writes a note there (`.jato-opts`, since 0.22.9, and `.jato-seen`). So neither age nor size limited the state of a checkout: 317 GB in 33 overlays, 165 GB of it more than 12 hours old.
- Of 806 compilations of a crate checked here before, 36% came more than an hour after the last one, 6.5% more than three hours and 0.2% more than six. The limit of 2 GiB for a checkout, had it worked, would have taken state that was still wanted: two large crates have that much between them.

Changes:

- `INC_NOTES` (`src/diag.rs`) names what a check writes beside the state, and the sweep passes over it. After an hour two directories of each crate stay, and 8 GiB for a checkout. On copies of four real overlays the two idle ones went from 27.5 to 3.7 GB.
- `put_aside` (`src/overlay.rs`): what is to go gets another name, in one step, and `Tidying` removes it beside the command, with a rest after each large file, and ends with it. What is left goes the next time. The other overlays are looked through by that thread too, only those idle for an hour, and each once an hour. Their locks are held for as long as it takes to look and to rename: an owner who finds the lock taken gets a temporary overlay and compiles from nothing.
- `Compilers` and `Level` (`src/diag.rs`): the compilers of all levels report to one thread. A level is started when all of the one below have their metadata in place, and the answers are taken in level by level in the order they were started. A failure without metadata stops the check where it did before. One after it, or a second run after a crash, goes to Cargo (`BUILT_UPON_NOTHING`), and so does metadata that is another when its compiler has ended. A compiler whose answer nobody wants any more is stopped (`Watch`). The log says when the metadata was there (`metadata_ms`).
- `RoCursor::ask_ahead` (`src/mdbx.rs`, `jato_mdbx_ask_ahead`): asks for all pages of a range of rows before the first is read. On a private copy, with nothing in memory, 3,173 plans took 0.443, 0.159 and 0.212 s instead of 1.610, 1.251 and 1.790 s.
- `PlanLookup::visit` decodes and checks groups of 16 plans on up to 8 threads (`parallel::in_order`), from 96 plans on, and takes them in the order of the index.
- `place_needed_files`: libraries whose stamp says what they hold cost no thread, the rest are read by 8 threads and copied by 2. More threads made copying slower, because files in one Btrfs subvolume are changed one at a time. 140 libraries of 143 MB: reading 54 to 16 ms, and 864 to 186 ms with none in memory; copying 52 to 62 ms, the same within the noise.
- `SharedGuards` and `SourceDigests` remember 65,536 names, sixteen times as many: a check of a workspace asked for more than the 4,096 they held, and looked at the rest again for every plan.

## 2026-12-25 · Jato 0.22.335

Compilers that started from state of little use although a better one lay in the next worktree, and an index that didn’t stay in memory.

Findings (27 worktrees of two large workspaces, one host with 251 GB of memory, load 60 to 200):

- Of 219 crates with saved state in 28 target directories, 31 had been compiled from sources of which most had changed since, while another checkout had state less than half as far away. That is what a worktree looks like after it has taken over what others changed.
- Up to five commands with different compiler options save their state in the same directory. rustc throws state away that was saved under other options, and says so only under `-Zincremental-info`. Clippy with `-D warnings` and without are two of them.
- Preparing a quick check took 7.6 s on the busy host and 1.1 s with the index in memory. 12.7 GB of the index, just read, were down to 0.7 GB half a minute later, with 30 GB of memory free. libmdbx turns read-ahead off with `MADV_RANDOM`, and Linux doesn’t count a page that is read through such a mapping as used. A million lookups in an index of 200 MB, read into memory just before, took 10.9 to 31.9 s and read 114 to 415 MB of it again.
- Without that advice every page that isn’t in memory brings what lies around it, 4 MB on Btrfs: 50 lookups in a file of 3.7 GB that was not in memory read 333 to 365 MB instead of 0.7 and took five times as long.
- After a changed input of a build script a quick check goes to Cargo. `jato why` said so without naming the file. All five fallbacks in the first two hours after 0.22.334 was installed were of that kind.

Changes:

- `src/elsewhere.rs`: a compiler that has state of its own takes another checkout’s where its own was saved under other options, or where at least four more of its files changed since and at least twice as many (`NEARER_BY`). rustc goes by the time in a session’s name, so what is put beside its own is named for now (`named_now`).
- `JATO_MDBX_PAGES_COUNT_AS_USED`: the index is mapped with `MADV_NORMAL`, and each page is asked for by itself before it is read (`jato_ask_for`), once for each snapshot of a process. The million lookups took 1.7 to 5.0 s and read 0 to 72 MB, and the 50 as long and as much as before.
- `structural guard file changed` is followed by the file.
- The test harness gives each test a stamp cache of 4 MiB. The 256 MiB and more that this host would give it filled the memory with nearly all of it for every test, because of the large pages.

Why near state helps less than one would think (rustc 1.100, a chain of crates of which the largest has 386,000 lines):

- A new plain function in a crate below costs the large one 28 s of processor time. 17 of its functions are checked again. The rest is work that goes by the size of the crate: lowering 4.7 s, expanding macros 4.2 s, its archive 3.9 s, its metadata 3.3 s, the graph 2.9 s, saved results 2.6 s, late name resolution 1.7 s, dividing the code into units 1.9 s.
- A new type with derives in the same place costs it 149 s: 15,489 functions are checked again. `trait_impls_of` holds all impls of a trait under one fingerprint, and every question whether a type has a trait reads it whole. One more impl of `Debug` anywhere below, and nearly every function above is checked again.
- `#[async_trait]` writes bounds between lifetimes. rustc keeps the answer to “is this future `Send`” for everybody only where nothing depends on lifetimes, so below such a method it walks the whole future again for every one that asks: 611 G instructions for one crate of that workspace from nothing, and 366 G with the same boxing written without the bounds.

## 2026-12-25 · Jato 0.22.334

Quick checks that went to Cargo or compiled from nothing, and five faults that showed on the shared host while 0.22.333 was tested there, each in a run in twenty or fewer.

Findings on quick checks (`jato diag`, December 25, two large workspaces, one host):

- 6,432 of 8,224 had gone to Cargo, which takes 2 to 10 minutes there. In 32 minutes, 9 of them took 2,674 s of the 16,000 s that the agents waited for Jato.
- One worktree’s plans existed under three or four environments that differed in `PATH` alone: the shells of three kinds of agents, and jobs. The 48 plans that a repository keeps for each crate were full of them.
- `jato diag FILE` asked for the features of `cargo check -p`. The builds before it had been of the workspace.
- Every file with steps of behaviour tests was taken for test code, because patterns in it held `test`.
- `jato diag --clippy FILE` after `clippy -- -D warnings` compiled 17 crates from nothing. The compiler counts lint options among those its saved state depends on.
- An unchanged second check compiled everything again under a shell that sets a variable to something else for every command.
- The checks that did go to the compiler directly took 170 to 560 s. The state a check had saved was known by every variable of the compilation, and a build script of that workspace puts a digest of some sources in one: 7 values in 29 plans of the largest crate. Whenever one of those sources changed, the state in the worktree was thrown away, and no other worktree’s would do. Clippy on that crate takes 165 s from nothing and 19 to 22 s from its own state with nothing changed (7 s of that for expanding macros and lints, 2.4 s for writing the state again).
- Every check waited up to 3 s to empty its own log: the file was in the tree that all of `/home` shares. The host keeps the logs on another disk now.

Changes:

- `CheckPlan::by_finds`, `GuardCheck::Found`, `SearchPaths` (`src/diag.rs`): a plan names what was looked for along the path and what was found. It has a form of its own (`JCP4`) that an earlier Jato doesn’t read. A plan recorded under another path is brought to that form where everything it guards is found the same.
- `Selection`: the digest of a selection says first which manifests there were and then what was asked for. For files, any selection under the same manifests will do, and the one that leaves the least to compile is taken. `Selection::recorded_before` knows the digests an earlier Jato made.
- `lints_in_force`, `last_linted`: files are linted as they last were, and saved state is dropped only where the lints in force differ.
- `mentions_test_attribute`: test code is told by its attributes, not by its words.
- `hash_compiler_env` takes the variables that compilers are known to read, and `CompilerInputs::asked` keeps what the source asked for.
- `diag_inc_opts_hash` holds the options and no longer everything that was set. What a build script says to the source is not among them.
- `SeenSources`: with that, a dozen worktrees have state for the same crate. The newest one was taken, also in place of what the last check here had left, as soon as a build here was newer than that. Now it is the one whose sources are nearest, and what lies here stays unless another is nearer.
- The log says why each crate is compiled again, whose saved state its compiler started from, how long it took and why a result is not kept for the next check. The reason for going to Cargo is that of the plan that came nearest: “Cargo feature selection changed” had hidden all others.

Three files of a workspace with 27 packages, checked after a test, a build and a Clippy run, on the busy host (load 100 to 150, one run each): 473 s before and 70 s after, with `--clippy` 472 and 108 s, a second time without a change 78 and 1.9 s, with `--clippy` 82 and 0.9 s.

Findings on the five faults:

- Two processes that opened the index while the last one that had used it was still unmapping it were refused: “Resource temporarily unavailable”. The lock on the data file belongs to the open file, and a mapping keeps that open. With 3.7 GB of index the unmapping takes a while.
- A build whose script looks for a C compiler had looked at every mounted filesystem of the machine. libmdbx goes through all of them to learn whether the index is on a network filesystem, until one has the index’s device. A Btrfs subvolume has a device no mount has. A disk taken out or a session that ended was then reason enough not to put the build back.
- With `..` in the name of the cache directory no compilation was recorded: the names the kernel reports for files in the cache hold none, so what Jato itself did there counted as the compiler’s doing.
- rustc gives its temporary directory six random letters. Two compilers that begin in the same instant draw the same ones. The second is refused the name and takes another, and its record asked for the first one’s directory from then on.

Changes:

- `lck_destroy` gives up the lock on the data file before it closes the lock file, and `Env::open` comes back when it is refused, because an earlier Jato still closes the other way.
- `osal_check_fs_local` asks no mount where `statfs` already says that the filesystem is a local one.
- `cache_dir` takes the way up out of the name once, following links as the kernel would.
- `Report::forget_taken_names`: a name of that form that was refused at the first look, never looked at again and given up for another of the same form is no input.

## 2026-12-22 · Jato 0.22.333

What builds had left behind on the shared host, and builds that were not recorded for reasons of no concern to them.

Findings (25 worktrees of two large workspaces, `split-debuginfo=unpacked`, Btrfs with zstd):

- 900,110 debug files (`.dwo`) in 16 target directories were named by nothing, 195.6 GB by their length. They were four of five files of that kind, and every compiler reads the names in those directories.
- 436 programs of 64 MB and more took 130.4 GB. mold reserves the room of its output, and Btrfs doesn’t compress what is written into reserved room. In a sample of 318 of them, what was compressed afterwards takes 20% of its length.
- Nine builds of 1.5 to 8.5 minutes in 18 hours were not recorded because a file in the repository’s `objects/pack` had changed while a build script read it. git gives a pack the time of now whenever it would have written an object the pack holds, in whichever worktree somebody commits.
- Two builds were not recorded because a script’s Cargo made a program again that had lost its second name to another kind of the same program.
- 75 threads of one lookup waited to read one directory, the one with the compiler’s own libraries. On Btrfs a directory is one reader’s at a time.

Changes:

- `src/leftovers.rs`: a thread of the supervisor takes away the debug files nothing names, while Cargo runs, once an hour for a profile this build’s Cargo has locked. Files of a run that only repeat another’s are taken away straight after the compilation and aren’t recorded.
- `own_tree::pack`: the same thread has Btrfs compress programs that nobody linked for an hour.
- `Access::still_holds`: one rule for whether a file is what it was when a command read it, for compilers, build scripts, tests and builds. A pack that still ends with the checksum in its name is.
- `Access::ran_old`: whether anybody ran a program that was there before the build.
- `Profiles::filled_by`: Jato no longer makes a profile directory for its lock alone. The new test for the second name found this on nightly: the directory of a script’s Cargo had no `CACHEDIR.TAG`. A script that looks for that directory found one where a build from nothing has none, on every toolchain.
- `list_known`: the names in a directory are known by its stamp.

The first version of the clean-up had a race that its own test found, once in 12 to 24 runs on Rust 1.89: rustc links the debug files of units it takes over from its last run into place under new names with their old times, reads them again for the archive and only then writes the library that names them. A run now stays if it got every one of its names since a compiler still at work on that crate was started.

## 2026-12-22 · Jato 0.22.332

Two things were made again on the shared host that somebody there still had, or had had until that morning.

Findings (25 worktrees and one cache of 110 GiB, one hour):

- 41.3% of 30,018 s of compilation were for results the cache had held and given up for room, most of them 8 to 22 hours before. 32.3% had no matching result anywhere, 11.4% followed a changed source.
- 620 of 1,827 incremental compilations started without state, 18,920 of 60,908 s of processor time. The cache had their command’s state in few cases. Another worktree’s target directory had it in most.
- The system disks of the host were nearly idle and had 590 GB free. 102,229 results in the cache were worth a copy, 122.5 GB with everything packed.

Changes:

- `src/attic.rs`, `jato attic`: a second directory with copies of what is worth keeping, written while Cargo runs and read when the cache has no result. It is laid out like a `file://` remote, and `pull_from` serves both. A result that is taken back is recorded under its own kind and isn’t counted as made twice.
- `src/elsewhere.rs`: each target directory says which command’s state it holds, and a compiler without state gets the nearest copy, with its files of debugging information. `keep_state` packs nothing for the cache that another target directory holds.
- A sweep of incremental state leaves the newest copy that any checkout has.
- Who holds a test’s output open after the test has ended is looked for among the processes started after it first. Going through all of `/proc` in order took longer than its 200 ms on the shared host with 3,400 processes, and the message named nobody.

Checked on a private clone of ShiftUp (728 compilations, commits 222 files apart, a busy host with 64 threads):

| build from nothing | time |
|---|---|
| every result given up, from the attic (806 results, 34.6 s of reading over all threads for 3,322 s of compile time) | 24.8 s |
| 268 compilations to make again, state from the other checkout’s target directory | 1,095.6 s |
| the same, state from the cache | 1,091.0 s |
| the same, no state | 1,250.8 s |

- Half of the 806 results came back within 4 ms, nine in ten within 85 ms, the longest in 2.9 s. 18 took longer to read than to make, 2.4 s in all.
- 3,036 results (7.0 GB) were copied to the attic in 96 s, before small files were packed in one go.
- Going through 24 versions of a command with 2,000 inputs each takes 30 ms when none fits.
- After one line was added to one function of the largest crate, 127 s: 38 s for that crate and the rest for the 13 above it, though nothing they use had changed. Its metadata holds the checksum and the positions of its sources. That is the compiler’s and stays for later.

Tests added:

| test | what it shows |
|---|---|
| `attic::tests::what_the_cache_gives_up_comes_back` | bytes, kind and cost come back; whole builds and state aren’t copied; a cleared cache stays cleared |
| `attic::tests::a_damaged_copy_is_a_miss_and_is_made_again` | entry or object cut short, changed or gone |
| `attic::tests::what_was_used_longest_ago_goes_first`, `one_process_makes_copies_and_only_in_a_directory_that_is_the_callers` | the trim and the lock |
| `cargo::what_the_cache_gave_up_is_taken_back_from_the_attic` | nothing is compiled, as units, whole and under a plain wrapper, and the files are the same |
| `cargo::a_build_copies_results_to_the_attic_while_it_runs` | the supervisor fills it |
| `test_output::tests::what_was_started_after_a_test_is_looked_at_before_anything_else` | the order of the search |
| `cargo::a_compiler_without_state_starts_from_what_the_nearest_checkout_s_target_holds`, `state_another_command_saved_since_or_a_compiler_is_using_is_left_where_it_is`, `state_from_another_checkout_brings_its_files_of_debugging_information`, `a_sweep_leaves_the_newest_state_of_a_command_for_the_other_checkouts`, `rustc_accepts_and_verifies_saved_state_from_another_checkout` | the state goes from checkout to checkout and the compiler takes it |

## 2026-12-22 · Jato 0.22.331

On the shared host the cache replaced everything it held every 25 to 30 minutes, and what it gave up was asked for again.

Findings (25 worktrees and one cache of 220 GiB on Btrfs with zstd):

- In 25 minutes 580 entries with 166 GB went and 466 of the results made meanwhile were ones the cache had held, 90 minutes of compile time. In 57 minutes it was 2,417 entries with 377 GB and 92 minutes, in the 20 minutes after 221 GB and 55 minutes.
- 4,595 of 137,065 objects had 4 MB or more, and 219 of 234 GB. zstd at level 1 leaves 14.7% of those over 256 MB, 27.7% from 64 to 256 MB, 29.1% from 16 to 64 MB and 26% from 4 to 16 MB. All in all the same contents would count 67 GB.
- Btrfs compresses in pieces of 128 KB. One archive of 1.5 GB lay in 11,400 of them. 184 archives of 64 MB and more in the target directories had 607,819 pieces. Each has to be entered in the extent tree when it is written, cloned or removed, and most blocked threads of the host waited for locks and room there.
- Of 36 Jato threads that waited at one moment 27 waited to make or remove `probe-XXXXXX` in the cache’s `mnt`. Every process that starts a compiler on its own did that once to see whether it may mount.
- `perf record` as root had given mold, bash, git and zig a second name in its build-id cache. Records say how many names a file has, so what was made before no longer fitted, and the reverse once the names were gone.

Changes:

- Outputs of 4 MiB and more that shrink to half are stored packed where files can be cloned too (`worth_packing`, `pack_large`). Pieces of 8 MiB are packed, hashed and searched for the roots by up to four threads (`scan::digest_in_pieces`), each a frame of its own. `unpack_in_pieces` unpacks files of 32 MiB and more the same way. Every earlier version reads them.
- Archives and programs of 64 MiB and more in a target directory get the attribute that has Btrfs write them as they are (`own_tree::in_few_pieces`), before the first byte where Jato writes them and right after the compiler otherwise.
- `same_links` passes over the number of names of a file outside the workspace and the target directory, and `State::take_names_of` lets two parts of one build differ in it.
- `mount::probe` mounts the mountpoint over itself and makes no directory.

Measured:

- 76 of ShiftUp’s own archives of 4 MB and more (7.7 GB) as the contents of 76 libraries, built with a cache of its own on `/home`: everything was stored 66 s after the start, and 115 s without packing. Storing had to wait for the disk there, because a clone of a file just written makes Btrfs write all of it first. The cache then counted 4.3 GB against 31.7 GB.
- The same build put back (762 files, 36.8 GB) three times each in turn: 6.4, 12.6 and 5.8 s packed, 8.4, 8.0 and 11.9 s cloned. Unpacking takes 16 s of processor time.
- A build of the whole ShiftUp workspace from nothing takes 8.9 GB of the cache and 19.7 GB in its target directory. On an idle disk its 14,046 files were written in 2.4 s. The installed 0.22.330 put the same record back, and all 13,375 files of the target directory it was made in had the same bytes.

Tests added:

| test | without the change | with it |
|---|---|---|
| `cargo::a_large_archive_is_written_in_few_pieces_and_kept_packed` | 128 MB stored, compressed by Btrfs in the target | under 64 MB stored, written as it is; a second checkout gets the same bytes and modes, as units and whole |
| `cargo::another_name_for_a_file_outside_the_workspace_is_no_change` | the program is linked again | answered, and the build is put back whole |
| `cas::tests::large_outputs_that_shrink_are_packed_even_where_files_are_cloned` | cloned | packed in frames of one piece each; noise is cloned |
| `cas::tests::an_output_is_unpacked_whether_it_was_packed_in_pieces_or_as_one_stream` | – | both read; cut short, damaged and one frame too many are turned down |
| `scan::tests::a_file_taken_in_pieces_is_hashed_and_scanned_as_a_whole` | – | the digest and the names found are those of one pass |
| `manifest::tests::how_many_names_a_file_outside_has_stays_as_first_seen`, `own_tree::tests::only_a_large_file_is_kept_in_few_pieces_and_never_by_a_link` | – | the rules one by one |
| `mount::tests::a_probe_makes_nothing_where_the_mountpoint_is_there` | the times of `mnt` move | nothing changes there |

## 2026-12-22 · Jato 0.22.330

Every command in a ShiftUp worktree on the shared host compiled 220 to 300 crates again, whatever had been edited.

Findings (25 worktrees and one cache of 220 GiB, `jato why` of live commands):

- `build`, `test` and `test` in three worktrees started from the build of another worktree, because the cache had no record of their own last build. They had 272 of 640, 253 of 698 and 253 of 698 compilations made again and 69 to 73 build scripts run again. The files of their own last build were all in place.
- A build’s record lasted 1 to 20 minutes. About half went for newer builds of the same command in other worktrees and half for room. 69 records of builds named 164.8 GB of files.
- 243 whole builds an hour were stored and 455 given up. Each has up to 17,000 rows in the index, and storing or removing one held the index’s writer for 1 to 2.5 s. In 48 hours of explanations 18 commands were answered by a recorded build.
- `just evals-build` ran under `umask 077` and `just evals` after it under 022, which makes two commands of them. The second found no record of the first and had 218 of 602 compilations made again.

Changes:

- `src/kept.rs`: the target directory keeps the record of its newest build of each command, with what the index holds beside it (the output, the launch record, the test selection). `Store::entry_here`, `record`, `detail`, `get_aux` and `get_check_plan` fall back to it. It has a stamp made with a secret of the cache directory. A whole hit writes the file where there is none yet.
- A build that went on in place and is tied to its checkout is kept there and nowhere else (`stays_here`). Its outputs are named without staging them (`Store::name_many`). The cache is given one an hour from each target directory, unless another gave it that command within ten minutes.
- `rest_on_target` and `rest_on_over_stale` say why they pass over another command’s build.
- A new stamp cache on Btrfs is written in place and may have 1 GiB on a machine with that much memory. The host’s had been the file with the most small writes: 23% of all new extents. Btrfs keeps no checksums of such a file, so each slot has a check word of its own.
- Two counters, `build_kept_here` and `kept_record_used`, in the last three unused groups of the stamp cache’s header. The table of counters was full.

Checked on a private clone of that workspace (728 compilations, 74 build scripts, 13,373 files) on a second disk, with a cache of its own:

- From nothing with 16 compilers at a time, next to the host’s other work: 1,357 s. The record in the target directory takes 1.6 MB.
- After an edit to one program: 4.2 s for the whole command, 1 of 728 compilations made again. Recording took 0.5 s of it, mostly to look at the inputs. Writing the record took 23 ms, and nothing went to the index.

Tests added:

| test | without the change | with it |
|---|---|---|
| `cargo::a_target_goes_on_from_its_own_build_once_the_cache_has_given_the_record_up` | Cargo looks at everything, and the build is answered crate by crate | an unchanged build is put back in place, an edit compiles two crates, a changed input runs the script again, `--locked` rests on it; the files are those of a build from nothing |
| `cargo::a_kept_record_is_believed_only_whole_and_only_for_the_cache_it_was_made_with` | – | a record cut short, changed, linked, gone, under another secret or from before `gc 0` is left alone |
| `cargo::programs_and_tests_start_from_a_kept_record_without_cargo` | Cargo runs | they start at once, as they do while the cache has the record |
| `cargo::a_build_the_cache_cannot_hold_is_one_to_go_on_from_where_it_was_made` | the next build starts over | it goes on in place |
| `cargo::a_command_under_another_umask_rests_on_a_kept_record` | compiles again | compiles nothing |
| `cargo::a_build_tied_to_its_checkout_stays_in_its_target_while_it_is_edited` | every build is stored | one is; the rest stay, and the files are those of a build from nothing |
| `cargo::a_build_that_stays_in_its_target_is_given_to_the_cache_where_it_cannot` | – | stored with a writable remote cache and with `JATO_KEPT_BUILDS=0` |
| `kept::tests` (3), `stamps::tests::a_slot_that_reached_the_disk_by_halves_is_not_believed`, `stamps::tests::a_new_stamp_cache_is_written_in_place_on_btrfs` | – | the forms on disk |

## 2026-12-22 · Jato 0.22.329

With compiler places handed out again (0.22.328), the builds on the shared host waited for the next thing: the one tree in which Btrfs keeps every name below `/home`.

Findings (64 threads, Btrfs, 30 builds, load 200 to 230):

- 44 threads on average waited for a lock on a tree of the filesystem, all of them for the same one. Btrfs has such a tree for each subvolume, and `/home` was a single one. Whoever makes, renames or removes a file locks its upper nodes.
- Copying 2,236 files inside `/home` took 77.3 s and 68.0 s. Into a subvolume made there it took 0.4 s and 1.8 s, from a copy that was in a subvolume too. Removing them took 6.5 s and 9.8 s against 1.1 s and 0.2 s.

Changes:

- `src/own_tree.rs`: `create_dir` makes a directory as a subvolume at once where `mkdir` would give it no more than the umask leaves. Where the directory around it has a group, an access list, a label or flags to pass on, which the kernel leaves out for a subvolume, `settle` copies them from a plain directory and puts the subvolume in its place. If anything is in the way the plain directory stays. Not used with quotas, where each subvolume leaves a group behind.
- Used for a target directory that a restore makes, one that Cargo is about to make (`NewTarget`, with Cargo’s own `CACHEDIR.TAG`, taken away again if Cargo writes nothing there), an analyzer’s target, the working files of `jato diag` and of direct tests, and a new cache.
- The stamp cache knew one device whose file times are fine enough to believe at once, the cache’s. A subvolume is a device of its own, so a restored target would have been read in full on the next command. The devices of the workspace and the target directory are now looked up as well (`note_clock_at`).
- `jato watch` takes no notice of a directory that Jato fills beside a missing target directory (`target.jato-…`). It took a slow restore for an edit, stopped the command and started it again.
- `JATO_SUBVOLUME=0` turns it off.

The first full run failed in 21 tests. 20 of them linked or moved files between the target directory or the cache and a directory beside it, which no subvolume allows: they now say that they want everything in one tree. In the last, `jato watch` started its command over and over, because the first version made a neighbour of the target directory for a moment each time.

Measured with one recorded build (795 files, 695 MB) put back on `/home` by the two versions in turn, six times each, at a load of about 210:

| | 0.22.328 | 0.22.329 |
|---|---:|---:|
| put back into a missing target directory | 10.9 to 21.7 s, median 16.6 s | 4.2 to 7.6 s, median 5.8 s |
| the same command again | 0.3 to 6.6 s, median 1.9 s | 0.1 to 1.8 s, median 0.5 s |

What is left of a restore is nearly all cloning file contents out of the cache, which was still in the shared tree.

Tests added:

| test | without the change | with it |
|---|---|---|
| `own_tree::tests::a_directory_with_a_tree_has_all_that_mkdir_gave_it` | a subvolume lacks the group, the set-group bit and the access list of the directory above | the same as a plain directory; one that has files or a tree already is left alone |
| `own_tree::tests::a_target_nobody_used_is_taken_away_again` | – | the directory and the ones made above it go again, unless somebody has put a file there |
| `own_tree::tests::a_new_file_in_a_tree_of_its_own_is_known_by_its_times_at_once` | only on the cache’s device | on a subvolume’s too |
| `cargo::a_new_target_directory_has_a_tree_of_its_own_and_is_else_as_cargo_makes_it` | a plain directory | a subvolume after a first build, a restore, an unwatched build and `jato diag`, with the files Cargo makes; plain with `JATO_SUBVOLUME=0` |
| `cargo::a_new_cache_has_a_tree_of_its_own_unless_it_is_a_scratch_cache` | a plain directory | a subvolume, except in a private `TMPDIR` |
| `cargo::watcher_takes_no_notice_of_an_output_directory_filled_beside_its_place` | the watched command starts again | it goes on |

## 2026-12-22 · Jato 0.22.328

Builds on the shared host crawled while its processors were 60 to 80% idle. Two causes, both fixed here.

### Free places nobody could take

Findings (64 threads, 251 GiB of RAM, Btrfs, 29 builds at once):

- 817 wrappers waited for a compiler place. 4 to 9 of the 64 places were in use, and about 8 compilers started per second on the whole host. 40 build jobs together used 7.8 threads.
- `admission.lock` was held 100% of the time, 88 holds a second of about 10 ms each. Whoever had it opened and tried to lock the ticket of every other waiting wrapper (`waiters`), on arrival and on every poll that saw a free place. Most then did not get it and came back 8 ms later. Tickets were also created and removed under the lock, on a filesystem that was busy committing.
- Removing the waiting tickets every 0.1 s from outside, as a stopgap, brought 53 to 62 places into use and the 40 jobs to 71 threads.

Changes (`src/jobs.rs`):

- No lock is shared by all wrappers. A wrapper that finds a free place reserves it at once. One that does not waits for the turn of its build and class: an OFD lock on one byte of `locks/permits/queue`, at `class << 32 | build`. The rest of the build wait behind it in the kernel, which wakes one at a time. Only the one with the turn looks again, every 4 ms.
- Who has a place is read with `F_GETLK`: the wrapper and then the compiler lock one byte of the file of the place, and its position names the build. Who else is looking is read from `queue` the same way. Nothing is created, written or removed.
- A free place is left to a waiting build with fewer places for 30 ms at most. It was exact before, and exactness is what cost the time.
- A process opens the file of each place once for all of its threads. A compiler closes its copies of the others when it starts, and closing a second descriptor of the same file would give up its own place. The old code had that race too, for the moment another thread had the file open.
- A compiler that cannot lock its place, because the place was handed on before to a program that did not start, runs without it instead of waiting for whoever has it.
- The files are in `locks/permits`. An earlier Jato goes on with its own in `locks/jobs`.

Measured with `places_are_in_use_while_hundreds_wait` on that host at a load of 165 to 236, places of 64 in use with compilers of 300 ms, one run each:

| waiting | before | after |
|---|---:|---:|
| 40 of 2 builds | 24.7 | 36.8 |
| 128 of 8 builds | 8.1 | 61.1 |
| 810 of 30 builds | not done after 230 s | 61.1 |

The builds got 64 to 72 runs each in the last case, so places are still shared out evenly.

### Waiting for the disk

- Btrfs was in a commit 23% of all time since the host started, one every 6.3 s, and 93% during four test suites and a large removal. About 100 threads were blocked then. In a sample of 31 commits, 20 were asked for by build scripts: `cc` syncs the file by which it finds out what compiler there is (`detect_compiler_family.c`).
- The observer now answers `fsync` and `fdatasync` itself where the descriptor leads into the target directory. Cargo syncs nothing it builds. All 90 build scripts seen in 25 s on that host ran under the observer.

Tests added:

| test | without the change | with it |
|---|---|---|
| `jobs::tests::a_wrapper_that_does_not_run_keeps_no_other_build_from_a_place` | a stopped wrapper that has the admission lock stops every build | another build gets the free place after its patience, and the stopped one the next once it goes on |
| `jobs::tests::a_compiler_keeps_its_place_while_another_thread_looks_at_all_of_them` | a second descriptor of the file, closed at exec, gave up the place | three compilers hold three places |
| `jobs::tests::waiting_builds_receive_their_share_as_running_compilers_finish` | a ticket for each waiting compiler | waiting adds no file |
| `cargo::stats_counts_places_and_waiting_builds_without_waiting_for_any` | no sample while the admission lock was held | counts places held and builds waiting while they are |
| `observe::tests::nobody_waits_for_the_disk_to_have_a_file_of_the_target_directory` | the kernel refuses to sync a pipe with a name in the target directory | told it is done there, refused beside it, and a closed descriptor is still an error |
| `cargo::a_build_script_does_not_wait_for_the_disk_to_have_what_it_writes` | the script’s sync goes to the kernel | spared, with `JATO_SKIP_SYNC=0` not, and the build is recorded and put back |

## 2026-12-20 · Jato 0.22.327

Completed `TODO.md` item: let `jato diag` take up incremental state left in the target directory by compilations that were shown their workspace elsewhere (`shown`, marked by `.jato-shown.<crate>`) or compiled with a bind-mounted target (`MountedTold`), instead of discarding that state when its 8-byte option mark differs from Cargo's recorded run.

Findings:

- `rustc` hashes `--json=artifacts` and `--json=future-incompat` into `dep-graph.bin`'s 8-byte `tracked_options_hash` (while ignoring `diagnostic-rendered-ansi`, `diagnostic-short`, `--diagnostic-width`, and `--color`). Because `jato diag` probes with `--error-format=json` alone, Cargo's `dep-graph.bin` mark always differs from `diag`'s `id.mark`, so `seed_overlay_inc_for_crate` could only adopt local incremental state matching `plan.captured_inc_mark` (for `plan.captured_target_dir == effective_target`) and fell back to a cold incremental check whenever a second checkout's newest local state came from a `shown` compilation (`M_shown` + `.jato-shown.<crate>`) or a wrapper/other-checkout `MountedTold` compilation.

Changes:

- Made `saved_state_wanted` and `shown_here` `pub(crate)` in `src/command.rs`.
- Added `build_diag_probe_args_with_remaps`, `diag_inc_mark_key_prefixed`, `DiagAltMark` (`Shown` and `MountedTold`), `read_dep_graph_mark`, `learn_diag_alt_mark`, and `SeededInc` in `src/diag.rs`. `learn_diag_alt_mark` probes `rustc`/`clippy-driver` with two 1-line probes (`same` vs `other`) using Cargo's `--json=artifacts,future-incompat` mode and exact `Shown` (`work_mp`, `target_mp`, `mount::attach_shown`) or `MountedTold` (`workspace_root`, `effective_target`, `target_mp`) remaps, caches verified identities in `AUX_KIND_MARK` (`diag-shown-` / `diag-mounted-`), and requires byte-for-byte `RSIC` header equality with `id.header`.
- Updated `seed_overlay_inc_for_crate` (Priority 1 and Priority 2a) to try `Shown` (only when `.jato-shown.<crate>` exists beside the crate's state) and `MountedTold` (in Priority 1 when `captured_target_dir != effective_target || captured_inc_mark.is_none()`) strictly when `extra_args.is_empty() && plan.is_metadata_only && saved_state_wanted() && (plan.state_recipe.is_some() || plan.captured_inc_mark.is_some())`, keeping `forget_saved_state()` Clippy `--no-deps` primary-to-dependency plans blocked, leaving Cargo's target session untouched, and counting restatements under `diag_inc_shown_restated` and `diag_inc_mounted_restated`. Zero `EPOCH` bump; existing caches remain directly reusable.
- Added `WorkspaceMetadata::non_proc_macro_libs` and `is_probed_proc_macro_rmeta` (`src/diag.rs`), wired into closure discovery, dependency materialization, and `unverified_local_read`: under pre-per-unit-dir Cargo (Rust 1.89), `cargo check --workspace` emits both `debug/deps/lib<mac>-<h_so>.so` (`--emit=link`, recorded as a `proc-macro` `CheckPlan`) and `debug/deps/lib<mac>-<h_rmeta>.rmeta` (`--emit=metadata`, skipped so it does not overwrite the `.so` plan) into the shared `deps/` directory, and downstream crates checking through `-L dependency=target/debug/deps` probe the sibling `.rmeta` before loading the `.so`. Ignoring that probed `.rmeta` strictly when the crate has no non-`proc-macro` library target in the workspace and the same plan also observed its tracked sibling `.so` in the exact same directory prevents false `missing upstream workspace CheckPlan (transitive_artifact)` fallbacks while keeping edits to the proc-macro fail-closed.

Tests added:

| test | without the change | with it |
|---|---|---|
| `diag::tests::seed_overlay_inc_restates_shown_mark_and_guards_marker_and_forget` | `seed_overlay_inc_for_crate` rejected `Shown` state even with `.jato-shown.<crate>` | restates exact `Shown` mark into `overlay/inc/` while leaving source untouched, caches in `AUX_KIND_MARK`, and refuses missing `.jato-shown.<crate>`, `forget_saved_state()`, wrong `RSIC` header, and foreign `--emit=link`/lint marks |
| `diag::tests::diag_refuses_unverified_workspace_dep_and_increments_guard_counter` | no unit guard for probed proc-macro sibling `.rmeta` | verifies `is_probed_proc_macro_rmeta` accepts a sibling `.rmeta` only alongside a tracked same-directory `proc-macro` `.so` and fails closed for non-proc-macro library names, other directories, `.rlib`, or untracked `.so` |
| `cargo::diag_restates_shown_incremental_state_without_violating_clippy_no_deps` | first `jato diag` after `shown` or wrapper `mounted-told` compile in `wt2` seeded `0` sessions | restates `shown` (`diag_inc_shown_restated=1`) and `mounted-told` (`diag_inc_mounted_restated=3`) cleanly with `diag_fb_rustc_inc=0`, respects `JATO_SAVED_STATE=0`, blocks Clippy `--no-deps` primary-to-dep demotions (`lib_a`/`lib_b`) while restating primary crates (`app`/`lib_b`), and passes `JATO_TEST_NIGHTLY` `-Zincremental-info -Zincremental-verify-ich` |

## 2026-12-20 · Jato 0.22.326

Observed on the shared host from harvested `jato why` telemetry (`2026-12-20`):

- `mime_guess-2.0.5` (`68` cross-checkout misses / `45.7 s` in 2.5 h + `44` double compiles), `olo_armadad_carried` (`50` misses + `28` double compiles), `olo_diskbackup_host_builds` (`17` double compiles), `olo_rex_link_carried` (`2` double compiles), and `olo_screen_fill_wire` (`12` double compiles + `6` misses) were repeatedly compiled twice and pinned for 24 h+ with `uses <VAR>, which names the directory, for more than including a file`.
- Confirmed root cause in `mime_guess-2.0.5/src/impl_bin_search.rs:4` (`include!(env!("MIME_TYPES_GENERATED_PATH"));`) and `only_includes()` (`src/command.rs`): `only_includes` only accepted `include!(concat!(env!("VAR"), ...))` with parentheses, rejected direct `include!(env!("VAR"))`, `include_str!(env!("VAR"))`, `include_bytes!(env!("VAR"))`, `core::`/`std::` qualified built-ins, trailing commas, and single-arg `concat!(env!("VAR"))`, and treated any `//` or `/* ... */` comment mentioning the env-var name as a non-include use.

Changes:

- Added lexer-accurate `strip_rust_comments` (`src/command.rs`) replacing real `//` line comments and nested `/* ... */` block comments strictly outside string, raw string (`r#"..."#`/`br#"..."#`/`cr#"..."#`), byte/C string, and char literals (`'"'`, `'\''`, UTF-8 scalars, distinguishing lifetimes), failing closed (`None`) on unterminated literals or comments and skipping the pass entirely when the env-var name is absent.
- Extended `only_includes` (`src/command.rs`) to accept direct `include!(env!("VAR"))`, `include_str!(env!("VAR"))`, and `include_bytes!(env!("VAR"))`, single-arg `concat!(env!("VAR"))`, optional `core::`/`::core::`/`std::`/`::std::` prefixes (`strip_builtin_macro`, rejecting non-builtin module prefixes like `my_mod::include!`, `foo::core::include!`, and `option_env!`), optional trailing commas, and matched `()`/`[]`/`{}` delimiters. Comment-only files with zero real includes return `Some(0)` and remain rejected by `asks_for_more`.
- Updated `asks_for_more` rejection wording to `"beyond including a file"` and bypassed stale pre-0.22.326 `"for more than including a file"` memories once in `Job::settle_hidden` and `Job::remember_real` so already-pinned crates re-measure on their first build after upgrading. Zero `EPOCH` bump; existing caches remain directly reusable.

Tests added / extended:

| test | without the change | with it |
|---|---|---|
| `command::tests::a_variable_is_known_to_be_used_only_to_include_a_file` | rejected direct `include!(env!("OUT_DIR"))`, `core::include_bytes!`, single-arg `concat!`, and comments mentioning `OUT_DIR` | accepts direct/qualified `include!`/`include_str!`/`include_bytes!` and nested/line comments alongside real includes; rejects comment-only files in `asks_for_more`, non-builtin prefixes, extra arguments, unterminated comments, and `env!("OUT_DIR")` leaks after `"http://"` or `'"'` literals |
| `command::tests::settle_hidden_rechecks_legacy_include_memory_once` | stale 24 h+ `"for more than including a file"` entries stayed pinned after upgrade | bypasses pre-0.22.326 `"for more than including a file"` once while keeping post-0.22.326 `"beyond including a file"` remembered |
| `cargo::direct_env_includes_and_comments_share_across_checkouts` | `gen_rs` (`include!(env!(...))`) and `carried_bin` (`core::include_bytes!(::core::env!(...))`) ran twice and missed across checkouts | both share across checkouts with zero double compiles and zero mountpoint bytes in `.rmeta`/`.rlib`, while adversarial `leaker` (with `"http://"` and `'"'` before `env!`) is rejected and emits each checkout's real target path (`JATO_WHOLE_BUILDS=0` and `1`, `default`, `JATO_NOTES=0`, `JATO_STORAGE=packed`) |

## 2026-12-20 · Jato 0.22.325

Completed `TODO.md` item: leave out the redundant pinned second-run record when `first_look` (Run 1) is proved portable (`place_proved_here`).

- Previously, whenever a compiler ran twice under `first_look` (for example after incremental state made metadata differ from another checkout) and Run 2 confirmed Run 1, `record()` still committed Run 2's checkout-pinned record and its duplicate `.rlib` archive (the same objects under different CGU names) before `settle_first()` promoted Run 1's portable `WORK_AT` record and dropped `#first`. That stored two entries and two full `.rlib` copies for every proved `first_look` compilation even though Run 1's believed record already answers every checkout, including the recording one.
- Added `Store::commit_beside_plans` (`src/cas.rs`) so promoting `believed(&first.manifest)` publishes Run 2's `jato diag` / `direct_test` `PlanWrite`s in the same MDBX write transaction.
- Updated `Job::settle_first` / `Job::settle_first_in_record` and `record()` (`src/command.rs`) to verify matching deterministic outputs (`first.made`), diagnostics (`detail`, `width`, `ansi`), empty `first.manifest.pins`, and no Run-2-only `PRIMARY_ALIKE`/`SAID_ALIKE` or promotions, commit `believed(&first.manifest)` with `plans`, drop `#first`, discard Run 2's staged temps without calling `store.commit_queued`, and log `"left the second run's record out: what the first run made answers every checkout"`.
- Tracked Run 2's unstored temp digests through `Job::remember_omitted_outputs` / `Job::take_omitted_outputs` -> `Server::used_unit` (`src/session.rs`) -> `Parts::unstored_objects` (`src/command.rs`), skipping `From::Part` for those digests during whole-build `record()` so enclosing whole builds stage Run 2's live on-disk archive straight from disk via `From::Read` with zero `CommitOutcome::Missing` retry. Zero `EPOCH` bump; existing caches remain directly reusable.

Tests added / extended:

| test | without the change | with it |
|---|---|---|
| `command::tests::settle_first_in_record_omits_redundant_second_run_and_keeps_guards` | `settle_first` ran after Run 2 had already committed, ignored `detail`, and did not carry `PlanWrite`s | omits Run 2 and writes unit plans atomically with `believed(&first.manifest)`; rejects mismatched diagnostics (`detail`); falls back to committing Run 2 when `can_omit == false` or `first.manifest.pins` is non-empty; hands omitted digests to `Parts::unstored_objects` |
| `cargo::a_library_made_otherwise_after_an_edit_is_every_checkouts_once_its_second_run_agrees` | stored Run 2's pinned duplicate alongside Run 1's believed record across all four modes | asserts `"left the second run's record out"`, zero `"re-staged"` retries in whole-build mode, and clean-target cache hit on Checkout 2 across `units/build`, `whole/build`, `wrapper/build`, and `whole/check` |
| `cargo::proved_first_run_omits_duplicate_second_run_record_and_archive` | stored 4 new entries (+3 pinned) when Checkout 2 proved `lib` | stores exactly 3 new entries (portable `lib` + `top` + `app`) and only 2 pinned entries (`top` + `app`), and both Checkout 3 and a clean-target rebuild of Checkout 2 hit `lib` (`default`, `JATO_NOTES=0`, `JATO_STORAGE=packed`) |

## 2026-12-20 · Jato 0.22.324

Observed on the shared host from harvested `jato why` logs (`2026-12-20T06:00Z`–`19:45Z`) and confirmed by local reproduction:

- `59` unique cross-compiled `musl` release builds (`21` `serde`, `21` `thiserror`, `7` `olo_net`, `5` `olo_app`, `4` `olo_watch`, `1` `olo_ssh_sign`) compiled twice with `lib<crate>-<hash>.rmeta names the directory as only this run was given it`.
- Confirmed root cause and an accompanying silent correctness bug: when `rustc` receives a partial `--remap-path-scope` (any scope list without `all`, such as `--remap-path-scope=object` from Cargo `trim-paths = "object"`, or `-Z remap-path-scope=...`), `rustc` keeps unremapped real source paths in `.rmeta` and `.rlib` even when Jato passes `--remap-path-prefix=<mp>=...`. For crates with proc-macros or workspace hiding, `wrote_mount` caught `<mp>` after compiling the whole crate and forced a second compilation; for non-proc-macro crates using `include!(concat!(env!("OUT_DIR"), ...))` under `TargetOnly` hiding, `knows_mount` returned `Knows::Nothing`, opened `Gate::Open`, skipped `wrote_mount`, and silently stored `.rmeta` containing the literal mountpoint path (`.../mnt/target/...`).

Changes:

- Added `Facts::partial_remap_scope` and `Facts::has_partial_remap_scope` (`src/facts.rs`) recognizing `--remap-path-scope` and `-Z remap-path-scope` whenever `all` is absent (tested across Rust 1.89, stable 1.90+, and nightly).
- Updated `Job::unit` (`src/command.rs`) to disable target-root remapping when `facts.partial_remap_scope` holds and the crate root source itself lives inside `TARGET`.
- Updated `Job::can_hide` (`src/command.rs`) to skip hiding under `partial_remap_scope` when `OUT_DIR` is present (avoiding `serde`/`thiserror` double compiles and `OUT_DIR` leaks while keeping unhidden mounted sharing for `build.rs` crates that do not `include!` from `OUT_DIR`) and to skip workspace hiding (`ProveWork`, avoiding `olo_net`/`olo_app`/`olo_watch`/`olo_ssh_sign` double compiles), while keeping `TargetOnly`/`ProveTarget` sharing for fetched crates without `OUT_DIR`.
- Hardened `knows_mount` / `knows_mount_from_dep`, `run_piped_hidden` (`src/command.rs`), and `session.rs`: under `partial_remap_scope`, any `.d` prerequisite naming `hide.mp` or `hide.work` immediately returns `Knows::Name(...)`, and `Knows::Nothing` / `Gate::Open` is never taken so `wrote_mount` always verifies every emitted `.rmeta`/`.rlib` artifact for mountpoint bytes. Zero `EPOCH` bump; existing caches remain directly reusable.

Tests added:

| test | without the change | with it |
|---|---|---|
| `facts::tests::partial_remap_scope_detects_non_all_scopes` | `--remap-path-scope` was ignored by `Facts::parse` | distinguishes partial scopes (`object`, `object,diagnostics`, `macro,diagnostics,debuginfo`, `-Z remap-path-scope=...`) from absent or `all` scopes |
| `command::tests::partial_remap_scope_guards_hiding_and_knows_mount` | `can_hide()` hid `OUT_DIR` and `ProveWork`, and `knows_mount` returned `Knows::Nothing` | skips hiding for `OUT_DIR` and `ProveWork` under `object`, preserves hiding for `--remap-path-scope=all` and fetched crates without `OUT_DIR`, disables remap for in-target sources, rejects `.d` prerequisites naming `hide.mp`, and returns `Knows::Maybe` instead of `Knows::Nothing` |
| `cargo::partial_remap_scope_prevents_mountpoint_leaks_and_double_compiles` | `outinc` silently leaked `mnt/target/.../private.rs` into `.rmeta`; workspace proc-macro user compiled twice | zero `mnt/target` or `mnt/work` bytes in any `.rmeta`/`.rlib` across `OUT_DIR` include, custom target env-var include, and workspace proc-macro crates; `hidden_again == 0` for `OUT_DIR` and workspace proc-macro crates; `--remap-path-scope=all` still shares across checkouts (`default`, `JATO_NOTES=0`, `JATO_STORAGE=packed`) |

## 2026-12-20 · Jato 0.22.323

Observed on the shared host from harvested `jato why` logs (`2026-12-20T12:00Z`–`18:50Z`):

- `136` deduplicated unit misses totaling `200.1 s` across `olo_crash`, `olo_sync`, `olo_rex_sync`, `___`, `rustc`, `libc`, and `rustversion` missed with `.../target/debug is gone` or `.../target/release is gone` after another checkout's target directory was deleted. Two unrewritten `LD_LIBRARY_PATH` paths caused `ld.so` to stat `<target>/debug` (or `release`) directly and record `(roots::ORIGINAL, <target>/debug, State::Dir)`:
  1. Non-compiling `rustc` probes (`--version`, `-vV`, `___ --print=file-names`), where `enable_mount` returned early on `!self.facts.compiles()` and `Job::unit` left `roots.target` unset when neither `--out-dir` nor `OUT_DIR` was present.
  2. Unhidden mounted `rustc` compilations (first-checkout crates without proc-macros and `JATO_HIDE=0` runs), where `run_piped_with_state` ran with `rewrite_lib_path = false` even though `TARGET` was already bind-mounted.

Changes:

- Supplied `known_target` as the target hint in `Job::unit` (`src/command.rs`) for non-compiling probes when neither `--out-dir` nor `OUT_DIR` is set and `LD_LIBRARY_PATH` names `known_target`, and added `Job::can_mount_probe` + `enable_mount` support for probes with an existing plain `TARGET` directory and no target/mountpoint arguments, buffering output and retrying unmounted via `output_names_mp` and `tool_needs_unmount` if anything leaks or escapes.
- Added `HIDE_LIB_PATH = 2` (bit 0 clear so `Hide::of` returns `None`, keeping wire compatibility with `Hide::byte`), `Job::is_direct_rustc` (shared with `can_mount_probe`, rejecting custom `RUSTC` wrappers), `Job::wants_lib_path_mount` (requiring direct `rustc`/`clippy-driver` and no remembered `stay_real` state), `unmounted_rustc_argv`, `rustc_lib_path_retry`, and `run_piped_buffered_with_state` (`src/command.rs`), and wired both `probe_mount` and `lib_path_mount` across standalone `run_recorded`, watched `RUN` / `TOOL_CHECK` (restoring `state_dir` from `mp` to `real` on unmounted retry), and unwatched `RUN_OWN` (`src/session.rs`).
- Verified every `HIDE_LIB_PATH` run afterward via `rustc_lib_path_retry`: checks for `LEFT_MOUNT` (retrying unmounted), compilation failure or buffer overflow, loaded shared libraries inside `real`/`cwd`/`work`/`--extern`/`-L` (catching transitive proc-macros), and written `.d` depfiles (both newly created `Kind::Absent` and in-place overwritten `Kind::File`) confirming `LD_LIBRARY_PATH` is absent from `env_deps`, retrying with the original `LD_LIBRARY_PATH` otherwise. Zero `EPOCH` bump; existing caches remain directly reusable.

Tests added:

| test | without the change | with it |
|---|---|---|
| `command::tests::lib_path_mount_eligibility_for_probes_and_unhidden_rustc` | probes and unhidden `rustc` never rewrote `LD_LIBRARY_PATH` | validates `HIDE_LIB_PATH` encoding, `can_mount_probe`, `wants_lib_path_mount`, `unmounted_rustc_argv`, and `output_names_mp` |
| `command::tests::rustc_lib_path_retry_checks_dep_info_plugins_and_mount_escape` | no post-run `LD_LIBRARY_PATH` verifier | accepts clean brand-new and overwritten `.d` files + sysroot `.so`; retries mounted on `env-dep:LD_LIBRARY_PATH`, build/`-L` `.so` plugins, missing `.d`, or `wrapper_retry`, and retries unmounted on `LEFT_MOUNT` |
| `cargo::ld_library_path_mount_shares_probes_and_unhidden_rustc_and_retries_env_reads` | second checkout missed with `first/target/debug is gone` on probes and `JATO_HIDE=0` crates | 100% cache hits (`miss=0`, `query_miss=0`) across deleted first target in both `JATO_WHOLE_BUILDS=0` and `1`; passing/failing `env!("LD_LIBRARY_PATH")`, transitive proc-macro `std::env::var("LD_LIBRARY_PATH")`, and echoing probe all see the real target dir and never leak `mnt/target` (`default`, `JATO_NOTES=0`, `JATO_STORAGE=packed`) |

## 2026-12-20 · Jato 0.22.322

Observed on the shared host in `shiftup-v2` `cargo test` builds (`11` builds in ~7.5 h, still reproducing on `0.22.312`):

- Large whole builds failed to store with `not stored: an output was evicted while it was being recorded` after spending `26–135 s` in `publish_build_ms` and exhausting all 3 attempts. Each retry also held `index-writer.lock` for `1.95–6.88 s` (`committed=false`, `claim_us` up to `819 ms`, `check_us=0`) because `insert_submission` claimed all `PreparedObject` hard links before checking whether any borrowed outputs were missing, `CommitGuard` dropped before `WriteGuard` on decline so synchronous Btrfs unlinks ran inside the global writer lock, `PreparedObject::link` ran serially for whole builds, and `commit_queued` waited for the writer before noticing already-evicted borrowed outputs.

Changes:

- Added a read-only missing-object pre-check in `Store::commit_queued` (`src/cas.rs`) right after the `TooLarge` check (when any required digest lacks a private temp copy and the entry is not already indexed), returning `CommitOutcome::Missing` in milliseconds before creating any prepared hard links or waiting on `index-writer.lock`.
- Parallelized `PreparedObject::link` across all publication types via `process_files`, and parallelized `CommitGuard` and `PreparedCleanup` rollback unlinks (`unlink_identity`) via `process_files`.
- Moved the `!existing` missing-object and `new_bytes > object_limit` checks in `Store::insert_submission` ahead of `wg.protect_new` and `object.claim` so racing evictions and oversized payloads decline without statting or claiming prepared links under the writer lock.
- Kept `CommitGuard` rollback unlinks inside `WriteGuard` (and kept follower `reply`/`refreshed` channels outliving `WriteGuard` and `CommitGuard` in `Store::group` so a rolled-back group finishes unlinking claimed links under the lock before waking followers to retry), and added a `PreparedCleanup` drop guard in `commit_queued` that skips live matching `tables.objects` refills in short read snapshots and removes unclaimed unindexed links by verified `(dev, ino)` identity under `in_object_shard` outside the writer lock on any decline or error.
- Raised `record()`'s recovery budget (`MAX_COMMIT_ATTEMPTS`) from `3` to `6` in `src/command.rs` so large whole builds survive multiple concurrent eviction waves. Zero `EPOCH` bump; existing caches remain directly reusable.

Tests added:

| test | without the change | with it |
|---|---|---|
| `cas::tests::declined_missing_prechecks_and_cleans_prepared_links_outside_writer_lock` | blocked on `index-writer.lock` before returning `Missing` and unlinked prepared links inside the lock | returns `Missing` immediately while `index-writer.lock` is held without linking; on a racing eviction after RO pre-check, cleans 39 unclaimed links outside the lock, preserves a concurrent replacement inode, keeps temps, and commits on retry |
| `cas::tests::declined_too_large_cleans_prepared_links_outside_writer_lock` | unlinked prepared links inside the writer lock on racing `TooLarge` | declines before claiming, releases writer lock before unlinking prepared links, and leaves no orphan object files |
| `cas::tests::group_rollback_unlinks_claimed_objects_before_waking_followers` | waking a failed follower before `CommitGuard` unlinked under `index-writer.lock` let a retrying follower re-claim an inode that rollback then deleted | finishes rollback unlinks under `index-writer.lock` before waking followers, and keeps every object intact across concurrent shared-output `Plans` commits |
| `cas::tests::prepared_cleanup_preserves_refill_of_indexed_object` | blindly unlinking every prepared link on decline deleted a link that had refilled a vacated live indexed object | checks `tables.objects` in short read snapshots, preserves live matching refills, and unlinks unindexed prepared links |
| `command::tests::commit_recovers_across_four_eviction_waves` | gave up after 3 attempts (`an output was evicted while it was being recorded`) | recovers across 4 consecutive retirement waves via `restage_evicted` and commits cleanly within `MAX_COMMIT_ATTEMPTS = 6` |
| `cargo::whole_build_recovers_after_mid_build_cache_eviction` | real whole build after mid-build cache eviction had to acquire writer lock before learning borrowed outputs were missing | detects evicted `dep` outputs, restages from disk, stores the whole build cleanly (`build_stored=1`, `build_uncacheable=0`), and hits whole in a fresh target (`default`, `JATO_NOTES=0`, `JATO_STORAGE=packed`) |

## 2026-12-20 · Jato 0.22.321

Observed on the shared host in `olo-prs4` (`13` whole-build refusals in 80 min):

- `build-script-build examined .../build/mlua-sys-.../out/lua-build/include before writing it (owner=script probe=1 read=0 unlink_attempt=1 ... proof=ownership_or_order)` when a build run under umask `0077` followed an earlier build in the same target created under umask `0022` (or the reverse). `State::recreated_directory` requires `file_mode(now) == a.mode`, so recreating a listed `OUT_DIR` subdirectory with `0700` over `0755` fell through to `proof=ownership_or_order` and discarded the entire whole build even though only that single build script touched the directory.

Changes:

- Added `State::recreated_directory_mode_changed` (`src/manifest.rs`) matching the exact single-script `OUT_DIR` directory recreation shape of `State::recreated_directory` when `file_mode(now) != a.mode`, returning `Err("dir_mode_changed")` in `record()` while leaving same-mode recreations untouched on the existing `State::recreated_directory` + `check_recreated_directories` path.
- Added `Parts::all_readers_after_recreation` (`src/command.rs`, delegating tool checks to `Parts::only_script_tools` plus `self.units` `window.before > made`) and a `script_out_dir` branch in `record()` that marks the recreated directory as `State::Replaced` in `replaced_dirs` + `manifest.inputs`, forces that build script (and post-recreation reader parts bound to that input index) to rerun on continuation or empty-target seeding while keeping the rest of the workspace cached, and skips merging `parts.inputs` `State::Dir` over `State::Replaced`.
- Upgraded repopulated `cc`/`ar` tool outputs inside a mode-changed parent directory to `State::Replaced` (`replaced_repopulated`), verifying parent ownership in `replaced_dirs` before `check_recreated_directories`, and guarded the post-recreation script-listing verifier against `State::Replaced`. Zero `EPOCH` bump; existing caches remain directly reusable.

Tests added:

| test | without the change | with it |
|---|---|---|
| `command::tests::cross_umask_recreated_out_dir_records_replaced_and_guards_reader_order` | `record()` fails with `proof=ownership_or_order` | records single-script `0755 -> 0700` `OUT_DIR` subdirs as `State::Replaced` when readers start strictly after recreation; refuses pre-recreation readers (`before <= made`) and two-script contention |
| `cross_umask_recreated_out_dir_subdirs_record_and_recover` | `0022 -> 0077` populated build drops whole build with `proof=ownership_or_order` | records `State::Replaced` whole build across `0022 -> 0077`, seeds untouched `helper` into an empty target and hits whole on repeat, and recovers cleanly in place under `0077 -> 0077` with whole-build hit (`default`, `JATO_NOTES=0`, `JATO_STORAGE=packed`) |

## 2026-12-20 · Jato 0.22.320

Measured on the shared host from harvested `jato why` logs (`2026-12-20T12:00Z`–`17:17Z`, 5 hours):

- `117` deduplicated unit misses totaling `1,299.3 s` (21.6 CPU-minutes) missed with `.../lib<dep>-<hash>.rlib is gone` across `shiftup_llm` (`58.4 s`), `olo_mail` (`24.0 s`), `olo_kit_base` (`18.3 s`), `shiftup_evaltools` (`8.6 s`), `olo_diskbackup_ui` (`7.6 s`), `quinn_proto` (`6.3 s`), `ureq` (`4.3 s`), and `p256`/`p384`/`p521`. When a transitive dependency library (`base -> mid -> top`) was already built on disk during an earlier build, `rustc` for `top` opened `libbase-*.rlib` from `-L dependency=...` and recorded it as an input. On a later build where `base` missed (for example after eviction), Cargo pipelined `mid` and `top` as soon as `base` emitted `.rmeta` while LLVM was still generating `libbase-*.rlib`, causing `top` to miss immediately even though `base` finished writing the exact expected `.rlib` bytes seconds later.

What changed:

- Added `Facts::emits_rlib` (`src/facts.rs`), `Job::expected_rlib`, and `Job::rlib_in_search` (`src/command.rs`) to identify target-relative `.rlib` archives produced by linked Rust library compilations (`--crate-type lib|rlib`, `--emit=...link`, `--out-dir`) and verify that a missing `.rlib` belongs to a downstream unit's own `-L` search directories or `--extern` arguments.
- Added `InputMismatch::missing_target_rlib` and `Manifest::missing_in_flight_rlibs` (`src/manifest.rs`), and wired `UnitLookup::{in_flight, wait_rlibs}` through `search()` (`src/command.rs`): when a candidate fails solely on one or more missing `.rlib` inputs currently compiling in-flight in the session and reachable via `rlib_in_search`, skip `edits.learn` on that provisional absence (so later candidates can still hit immediately) and collect all missing in-flight `.rlib`s without emitting a provisional miss explanation.
- Added `InFlightRlibs` / `InFlightGuard` on `Server` (`src/session.rs`), tracking live library compilations across both watched and unwatched (`Seeding`/`Continued`) paths and waking waiters as soon as the compiler finishes writing `.rlib` (`drop(in_flight)` right when Cargo is woken on `async_record` and right after `used_unit` on synchronous paths, with RAII cleanup on any early exit). Waiting units return their pooled `Store` before blocking (holding no MDBX transaction, singleflight lock, or compute slot), refresh `before = scopes.events()` after waking so whole-build happens-before windows remain exact, and re-run `reuse_unit` with full byte-for-byte verification (`pipelined_rlib_waits`, `pipelined_rlib_hits`, `pipelined_rlib_wait_ms`). Zero `EPOCH` bump; existing caches remain directly reusable.

Tests added:

| test | without the change | with it |
|---|---|---|
| `manifest::tests::missing_in_flight_rlibs_waits_only_when_every_other_input_matches` | missing helper | returns missing in-flight `.rlib` only when every other input and search filter match; returns `None` when disallowed or when any source or target input differs |
| `session::tests::in_flight_rlibs_tracks_refcounts_and_wakes_waiters_on_drop` | missing tracker | holds waiter until all refcounted guards drop, then wakes and clears tracker |
| `cargo::pipelined_downstream_library_waits_for_in_flight_rlib_and_hits_cache` | `top` missed with `libbase-*.rlib is gone` when evicted slow `base` pipelined `.rmeta` ahead of `.rlib` | `top` waits for in-flight `libbase-*.rlib` (`pipelined_rlib_waits >= 1`, `pipelined_rlib_hits >= 1`), hits cache (only `base` misses), records a clean whole build matching `assert_as_from_nothing`, and does not wait when `top` itself was edited (`default`, `JATO_NOTES=0`, `JATO_STORAGE=packed`) |

## 2026-12-20 · Jato 0.22.319

Measured on the shared host from live `jato why` logs on `0.22.310` (`2026-12-20T00:00Z`–`16:16Z`):

- `23` whole-build refusals on `2026-12-20` (including 9-minute and 13-minute `olo-prepush` / `olo-bug-3` builds with `cargo_ms=544613` and `781661`) failed with `capture=budget proof=no_predecessor`: nested `cargo build --release` invocations across multiple cross-target directories (`armadad`, `pool-host`, `diskbackup-host`, `rex-link`) unlinked more than `2 GiB` of pre-existing `.rlib`/binary outputs unread (`read=0 probe=1 removal=1`), exhausting `Predecessors::cargo`. Once exhausted, both subsequent unread removals (`olo_armadad`, `olo_pool_host`, `libaws_lc_sys-*.rlib`) and tiny 85–500 byte nested-Cargo metadata files (`fingerprint/lib-olo_armada_core.json`, `fingerprint/output-*`) hit `capture=budget` and dropped the entire build.
- `7` post-`0.22.310` whole-build refusals (`inconsistent observations of rex-link/.../out/libolo_crash-*.rmeta`) occurred when `taken_away_unread` recorded `State::Absent` and inserted the output into `conditional_outputs`, and a downstream compiler in `parts.units` then probed (`State::Probed`) or read (`State::File` with `carried`) the newly compiled output, colliding with `State::Absent` during `record()`'s `parts.inputs` merge.

What changed:

- Added a dedicated `32 MiB` metadata reserve (`REPLACED_METADATA_BY_CARGO`, files `<= 1 MiB`) in `Predecessors::capture_rewrite_read` (`src/cas.rs`), routed nested-Cargo read-then-replace and `is_nested_cargo_metadata` (`fingerprint/*`, `.fingerprint/*`, `.rustc_info.json`) captures (`src/observe.rs`) and verifications (`TargetRewrites::matches_with_reserve` in `src/command.rs`) through it so gigabytes of unread binary/archive removals cannot starve small metadata files.
- Added `TargetRewrites::last_budgeted` (`src/command.rs`) to distinguish genuine verification-budget exhaustion from I/O/race failures without changing error strings. Strictly when budget runs out (`capture=budget` or `last_budgeted`, never `capture=no_attempt` or I/O failures), `taken_away_unread` falls back soundly to `State::Absent` (same condition as `changed_bytes`/`size_or_mode`) and `rewritten_whole_by_nested_cargo` falls back soundly to `State::Replaced` (keeping the rest of the build and forcing that script to rerun on continuation).
- Reconciled `taken_away` compiler outputs during `parts.inputs` merge in `record()` (`src/command.rs`): when a downstream `parts.units` compiler only read or probed a freshly written output strictly after `first_event < writer.window.before <= reader.window.before` (unique `parts.units` writer, `!parts.loose`, matching digest/size/mode/links), keep the pre-build `State::Absent` condition instead of failing with `inconsistent observations`. Zero `EPOCH` bump; existing caches remain directly reusable.

Tests added:

| test | without the change | with it |
|---|---|---|
| `cas::tests::capture_rewrite_read_uses_metadata_reserve_when_cargo_budget_is_empty` | no dedicated reserve; empty `cargo` rejected small metadata files with `Err("budget")` | captures `<= 1 MiB` metadata files from `cargo_reads` when `cargo == 0`; rejects `> 1 MiB`, drained `cargo_reads`, and outside-target files |
| `command::tests::nested_cargo_budget_exhaustion_and_taken_away_downstream_reads` | `capture=budget` refused both `taken_away_unread` and `rewritten_whole_by_nested_cargo`; pipelined downstream `State::Probed` hit `inconsistent observations` | records `State::Absent` and `State::Replaced` on `capture=budget`, accepts post-writer pipelined `State::Probed`, rejects pre-writer reader (`window.before < writer.window.before`) |
| `cargo::nested_cargo_records_whole_builds_when_rewrite_budget_runs_out` | failed with `capture=budget proof=no_predecessor` on unread removals and `fingerprint/*` | stores cleanly under `JATO_TEST_CARGO_REWRITE_LIMIT=0` (direct repeat hit without `State::Replaced`, file-for-file match against fresh cache, stale binary miss) and under `JATO_TEST_CARGO_METADATA_LIMIT=0` (`State::Replaced`, never hits whole) |

## 2026-12-20 · Jato 0.22.318

Measured on the shared host from harvested `jato why` logs (`2026-12-19T18:10Z`–`2026-12-20T15:35Z`):

- `18` whole-build refusals (`not stored: a compiler listed .../out/lua-build/lib, where the build writes` and `.../libz-sys/.../out/lib, where the build writes`) hit `mlua-sys` and `libz-sys` whenever a build script created (or removed and recreated) a subdirectory under `OUT_DIR` and populated it via Jato-intercepted `cc`/`ar` tools before `rustc` listed it via `-L native=`.
- `8` whole-build refusals on `2026-12-20` (`not stored: .../unrar_sys/.../build_script_build examined .../out/flag_check before a nested compiler replaced it`) hit `unrar_sys` across `olo-bug-1`, `olo-bug-2`, `olo-ux1`, and `olo-prepush` because `0.22.305` (`c_output`) omitted `-c -o` outputs from the succeeding `c++` command's recorded inputs, preventing `earlier_link_probe` from discharging an earlier failing `c++ -stdlib=libc++` flag probe's `readlink` on `OUT_DIR/flag_check`.
- `2` whole-build refusals (`not stored: inconsistent observations of debug/build/libgit2-sys/.../out/build`, also hit when continuing in place after a recreated `OUT_DIR` subdirectory) occurred when a downstream compiler listed a carried directory whose `base.inputs` held `State::Dir(Some(nothing_found), mode)` while the new build merged `State::output_listing(mode)` without consuming `earlier_listings`.

What changed:

- Added `Parts::only_script_tools` (`src/command.rs`) and updated `Parts::supplied_listing`, `recreated_compiler_listings`, and `ListingProof::file` (`repopulated` check) so a build script's own Jato-intercepted tools (`cc`/`ar`, `writer.under == script`, strictly after `ready` and before `before`, with no stray readers, other scripts' tools, or non-compiler listings) satisfy listed `OUT_DIR` subdirectories on both clean creation and populated `remove_dir_all` + `create_dir_all` reruns.
- Reconciled `earlier_listings` in `record()` (`src/command.rs`) when a downstream compiler's `State::output_listing` matches a carried `State::Dir(Some(nothing_found), mode)` with unchanged mode and outputs, preserving the stricter carried `State::Dir(Some(nothing_found), mode)` condition instead of failing with `inconsistent observations`.
- Restored `earlier_link_probe` discharge after `0.22.305` `c_output` in both `src/command.rs` (including `restored_probes`/`restored_files` script-hit support) and `src/scripts_cache.rs`: when an earlier failing flag check only called `readlink` on a pre-existing regular `OUT_DIR` file that a succeeding `-c -o` compiler overwrote without recording it as an input, record `State::Probed(None)` so both script caching and whole builds store and hit when a regular file is present while missing if it is removed or replaced by a symlink. Zero `EPOCH` bump; existing caches remain directly reusable.

Tests added/updated:

| test | without the change | with it |
|---|---|---|
| `command::tests::only_script_tools_accepts_same_script_after_ready_and_rejects_others` | missing helper; `parts.loose` blocked all `cc`/`ar` tools | same-script post-`ready` tools accepted; pre-`ready`, other-script, non-compiler listing, and stray rejected |
| `cargo::script_created_out_subdir_filled_by_c_tools_records_whole_builds` | failed (`a compiler listed .../lua-build/lib, where the build writes`, then `inconsistent observations` on continuation) | stores on empty target (matches `assert_as_from_nothing` and `JATO_WHOLE_BUILDS=0`), stores and hits on populated `remove_dir_all` + `cc`/`ar` rerun, continues cleanly after edit, misses on stray file |
| `cargo::failed_flag_probe_before_c_output_records_script_and_whole_builds` | failed (`examined .../flag_check before a nested compiler replaced it`) | stores both script cache and whole build with `State::Probed(None)`, hits on repeat and regular-file rewrite, reuses `script_hit` on format switch, misses on symlink, refuses explicit `stat` probe |
| `cargo::a_script_link_probe_can_use_its_compilers_first_file_check` | `!checked` branch required refusing build when first writer didn't check file | updated `!checked` branch to verify direct `State::Probed(None)` recording/hit on regular files and miss on symlink or missing file |

## 2026-12-20 · Jato 0.22.317

Measured on the shared host from harvested `jato why` logs (`2026-12-19T18:10Z`–`2026-12-20T14:55Z`):

- `38` deduplicated whole-build refusals (`not stored: a compiler listed other entries in ...: <name> is there, and the build neither wrote it nor examined it as a file`) hit `aws-lc-sys`, `zstd-sys`, `openh264-sys2`, and `rav1d` targets whenever an earlier interrupted `cc` probe (`<rand>detect_compiler_family.c`), `ar` temp file (`stwZOoZg`, `stf9yGp4`), or pre-existing file sat inside `OUT_DIR` while a compiler listed it via `-L native=`, permanently blocking whole-build caching in that target directory until `cargo clean`.

What changed:

- Added `ListingProof::unexamined` and updated `Parts::listing_dependencies` (`src/command.rs`): when `entries + found` does not match the compiler's listing digest, inspect non-output entries on disk (`fs::read_dir`) and accept them if every extra entry is pre-existing and untouched by the build (not in `writers`, `parts.outputs`, `carried`, `parts.removed`, `parts.differing`; not `Absent`/`RequiresAbsence`/`Failed` in `parts.inputs`; no `written`/`created`/`updated`/`removed`/`tried_removal`/`exclusive_create`/`appeared`/`origin` in `report.paths`, and known `d_type != DT_UNKNOWN`) AND `observe::listing_digest(entries + found + extras) == digest` across every reader. Record their `(name, d_type)` entries in `listed.found` (`State::Dir(Some(found_digest), mode)`).
- Updated `BuildRequirements::new` (`src/command.rs`) to report `only_there` (`Cargo needed pre-existing target directory entries in ...`) when `target_files=0` and a non-empty target `observed_listing` exists. Zero `EPOCH` bump; existing caches remain directly reusable.

Real-workspace A/B check (`0.22.310` vs `0.22.317` on a Cargo project whose `leaf` `OUT_DIR` holds a stranded `7428detect_compiler_family.c` probe file, an empty directory, and a symlink):

| step | 0.22.310 | 0.22.317 |
|---|---|---|
| `build1` | `not stored: 7428detect_compiler_family.c is there, and the build neither wrote it nor examined it as a file, with 2 more` | **`stored` (`only_there`: pre-existing target directory entries)** |
| `build2` (repeat) | `miss: not stored` again | **`restored the complete build` (`build_hit`)** |
| `rm old-link` | `miss: not stored` again | **clean miss (`entries of .../out changed`) -> rebuilt & stored cleanly** |

Tests added/updated:

| test | without the change | with it |
|---|---|---|
| `command::tests::a_listing_needs_every_name_and_type_from_one_script_before_the_first_compiler` | refuses any pre-existing unexamined `stray` entry | accepts pre-existing unexamined file, empty directory, and symlink into `listed.found` while still refusing build-created empty directories (`created it without writing a kept file`) and wrong `d_type` |
| `preexisting_unexamined_entries_in_listed_out_dir_record_whole_builds` | drops whole builds whenever an unexamined entry sits in listed `OUT_DIR` | verifies recording, `only_there` notice, repeat hit, unexamined content edit hit, unrelated edit continuation, empty-target non-hit, removal invalidation, clean-rebuild empty-target hit (`assert_as_from_nothing`), and refusal of build-created empty directory and symlink across `default`, `JATO_NOTES=0`, `JATO_STORAGE=packed`, Rust 1.89 |

## 2026-12-20 · Jato 0.22.316

Measured on the shared host from harvested `jato why` logs (`2026-12-19T18:10Z`–`2026-12-20T14:03Z`):

- `17` deduplicated whole-build misses failed directly on `the environment variable CARGO_TARGET_DIR changed` (`15` unset -> workspace-relative, `2` workspace-relative -> unset), falling back to Cargo and answering every compilation one by one even when every target-watching compilation inside the build had already been hidden behind `MOUNT_AT` and proved `CARGO_TARGET_DIR`-invariant.

What changed:

- Added `Here.target_dir_relative`, whole-build `SAID_ALIKE` matching (`"either"`, `"full"`, `"set"`) in `Manifest::settled_anywhere`, and `pin_build_env(..., said_alike: bool)` (`src/manifest.rs`), ignoring pre-`0.22.316` leaked `(SAID_ALIKE, None)` and advisory `"pinned:*"` tags for cross-spelling while rejecting `JATO_SAY_TARGET=0` (`target_dir_said = None`) and keeping `env_location` strict on all other build variables.
- Added `Job::build_target_dir_said` (requiring `cwd == WORK` for relative spellings and `JATO_SAY_TARGET != 0`) and `Job::apply_target_dir_said` wired across all whole-build lookup, continuation, seeding, and remote sites (`src/command.rs`).
- Updated `Parts::add` (`src/command.rs`) to stop leaking unit `SAID_ALIKE`/`MOUNT_AT` onto whole builds and to track both all-part and unpinned-part (`!(apart && names)`) target-dir flags (`unproved`, `any_unhidden`, `outside` via `from.path(roots::WORK) != to.path(roots::WORK)`).
- Updated whole-build `record()` (`src/command.rs`) to normalize relative `CARGO_TARGET_DIR` to `<TARGET>`, record `"either"` (all watchers proved inside `WORK`), `"full"` (all proved, at least one outside `WORK`, non-relative build), `"set"` (all hidden inside `WORK`, `CARGO_TARGET_DIR` set), or advisory `"pinned:*"` on pinned builds so a cross-checkout continuation that drops all pinned units (`!kept_pinned`) can still emit `"either"` / `"full"` / `"set"`. Zero `EPOCH` bump; existing caches remain directly reusable and pre-`0.22.316` callers stay safely separate on `SAID_ALIKE` whole builds.

Real-workspace A/B check (8-crate workspace with proc-macro across `c1(unset)` -> `c2(full)` -> `c3(unset)` / `c4(rel)` / `c5(full)`, release binaries `0.22.309` vs `0.22.316`):

| checkout | 0.22.309 | 0.22.316 |
|---|---|---|
| `c3(unset)` | `2,077.9 ms` (`build_hit=+0`, `unit_hit=+7`) | **`396.2 ms` (`5.2x` faster, `build_hit=+1`, `0` unit calls)** |
| `c4(rel)` | `861.0 ms` (`build_hit=+0`, `unit_hit=+8`) | **`451.2 ms` (`1.9x` faster, `build_hit=+1`, `0` unit calls)** |
| `c5(full)` | `530.4 ms` (`build_hit=+1`) | **`558.6 ms` (`build_hit=+1`)** |

Qualified `c4(rel)` restored target directory file-for-file via `bench/same.py` against a fresh build from nothing (`58/58` build files identical, only Cargo's `.cargo-build-lock` extra in the fresh run) and under `JATO_WHOLE_BUILDS=0` (`unit_hit=+8`, `unit_miss=+0`).

Tests added:

| test | without the change | with it |
|---|---|---|
| `manifest::tests::build_manifest_shares_target_dir_by_said_alike_mode` | no whole-build `SAID_ALIKE` mode handling | validates `"either"`, `"full"`, `"set"`, `JATO_SAY_TARGET=0`, legacy `(SAID_ALIKE, None)`, and advisory `"pinned:*"` non-cross-spelling |
| `whole_builds_share_across_target_dir_spellings_when_parts_are_kept_and_proved` | whole builds miss whenever `CARGO_TARGET_DIR` spelling changes | verifies `"either"` (unset/rel/full + `JATO_SAY_TARGET=0` + subdir relative), `"full"` (fetched `CARGO_HOME` proc-macro rejecting rel), `"set"` (full -> rel via `pinned:*` continuation, rejecting unset), and negative separation for branching proc-macro, `option_env!("CARGO_TARGET_DIR")`, and `rerun-if-env-changed=CARGO_TARGET_DIR` build script across `default`, `JATO_NOTES=0`, `JATO_STORAGE=packed`, Rust 1.89 |

## 2026-12-20 · Jato 0.22.315

Measured live on the 220 GiB shared host cache (`67,828` entries on `0.22.309`, `12:19Z`–`13:27Z`):

- Capacity eviction (`evicted/given up (room)`) was the largest avoidable miss source on the host (`1,342` deduplicated misses / `4,503.2 s` CPU in 1 hour, `14,127` entries evicted, `164,802` unlinks, `whole build` sole bytes climbing from `34.9 GB` to `42.1 GB` in 5 minutes).
- Comparing `jato stats --victims` against `jato stats --victims=all` caught the root cause immediately:
  - In the full cache (`67,828` entries), `100/100` of the true top-100 worst entries (`26.07 GB`, scores `636M`–`31.1B`) and `480/500` of the top-500 (`87.26 GB`) lived in the `1,293` entries with `weight >= 1 MiB` (`1.9%` of rows). Freeing `5.51 GB` optimally needed only `10` zero-use `6h`–`37h`-idle entries (`3.91 GB` whole build, `466 MB` `.rlib`, `327 MB` test harness, etc.).
  - Uniform 512-entry sampling over `tables.entries` missed those `1.9%` large entries almost every batch, and `limit = 16` drained every large entry found so `retain_pool` (`#17..#80`) filled exclusively with `< 64 KiB` entries. As a result, `jato stats --victims` returned `16/16` `< 64 KiB` entries (`0.20 MB` total, scores `34K`–`274K`, rank `#4,934` below `168 GB` of worse entries), evicting multi-hit `.rmeta`/build-script records (`libproc_macro2.rmeta`, `libzvariant.rmeta`) and build-shared test harnesses (`close_seen.d`) for a few kilobytes of metadata while orphaning their megabytes inside live whole builds.

What changed:

- Added `tables.entries_by_bytes` (`src/index.rs`, `LARGE_ENTRY_BYTES = 1 MiB`, key `(!stored_bytes, id) -> key`, zero `EPOCH` bump, 25th of 32 MDBX DBIs so earlier Jatos ignore it), maintained inline by `set_entry_lru_bytes`, `refresh_record` (preserving `retain`-mode whole-build stored bytes), and `remove_entry`. Fresh indexes mark `retain_large_backfill = "done"` on `open_index`; upgraded `<= 0.22.314` indexes backfill lazily in `LARGE_BACKFILL_STEP = 4096`-row chunks from the oldest end of `entries_by_lru` at the start of `retain::candidates`, and stale rows from earlier-Jato removals are cleaned in `retain::settle` and `retain::sweep`.
- Stratified `retain::choose` (`src/retain.rs`) on large caches (`count > SAMPLE`) across `POOL` (64), `LARGE_HEAD` (64 largest in `entries_by_bytes`), `LARGE_ROTATE` (192 rotating across `entries_by_bytes` via `retain_large_cursor`), `LRU_HEAD` (64 oldest non-fresh in `entries_by_lru`), and `RANDOM_DRAWS` (256 random probes in `tables.entries`). Added a tiny-victim cutoff: once a batch already holds `>= 1 MiB` of victims, stop before draining `< 64 KiB` entries whose score is `< 1/64` of the batch's worst (while tiny-only caches keep evicting normally).
- Fixed a load-induced race in `tests/cargo.rs` (`diagnostic_timeout_includes_git_file_discovery`) by writing `called-$DELAY` via temp-file + atomic `mv` so killing the delayed fake `git` mid-write cannot leave an empty `called-$DELAY` file.

Simulation on the live `67,828`-entry shared-host snapshot (`jato stats --victims=all`):

| trim goal | old uniform sampling | 0.22.315 stratified sampling |
|---|---|---|
| free `5 GB` | `9` batches, `120` entries (`46` `< 64 KiB`, `41` reused), `828.1 s` rebuild cost | **`2` batches, `7` entries (`0` `< 64 KiB`, `0` reused), `51.3 s` rebuild cost** (`17x` fewer evictions, `16x` less rebuild cost) |
| free `20 GB` | `25` batches, `379` entries (`169` `< 64 KiB`, `115` reused), `2,991.7 s` rebuild cost | **`5` batches, `67` entries (`0` `< 64 KiB`, `6` reused), `863.5 s` rebuild cost** (`5.7x` fewer evictions, `19x` fewer reused evicted) |

Tests added:

| test | without the change | with it |
|---|---|---|
| `retain::tests::large_entries_are_evicted_ahead_of_tiny_entries_and_removed_from_size_index` | uniform 512-sample evicts tiny `4 KiB` entries alongside or instead of `4 MiB` entries | frees `12 MiB` by evicting `<= 4` large entries, leaves all `700` tiny entries intact, and keeps `entries_by_bytes` in exact sync |
| `retain::tests::tiny_entries_are_not_drained_behind_large_victims_but_tiny_caches_still_evict` | warm `16`-victim batch drains `13` tiny entries behind `3` large victims | stops at the `3` large victims in both cold and warm samples, then evicts tiny entries normally once no large entries remain |
| `retain::tests::large_entries_from_earlier_jato_are_backfilled_and_stale_rows_cleaned` | no `entries_by_bytes` backfill or stale-row cleanup | backfills upgraded `<= 0.22.314` indexes from `entries_by_lru`, picks large entries on the first batch, and removes stale rows in `settle` |
| `size_indexed_eviction_surfaces_large_artifacts_and_cleans_on_gc` | no end-to-end Cargo coverage for `entries_by_bytes` + `--victims` + `gc 0` | builds a real Cargo workspace with a `> 2 MiB` binary and small library, verifies `--victims` / `--victims=all`, `gc 0`, rebuild, and repeat hit across `default`, `JATO_NOTES=0`, `JATO_STORAGE=packed`, Rust 1.89 |

## 2026-12-20 · Jato 0.22.314

Measured on the shared host from 2.7 hours of harvested `jato why` logs (`09:37Z`–`12:19Z` on `0.22.308`):

- `195` unit misses (`2,063.6 s` CPU, `34.4 min`) failed on `the environment variable CARGO_TARGET_DIR changed` (set in full vs unset) across both `TargetOnly`-hidden fetched crates (`thiserror`, `idna_adapter`, `smithay`) and already-portable `WORK_AT` workspace crates (`shiftup_db`, `pages_collect`, `shiftup_browser_worker`, `shiftup_integrations`, `shiftup`, `shiftup_agents`).
- `TargetOnly` crates (`MOUNT_AT` without `WORK_AT`) never entered `ProveWork`/`ProveTarget` and therefore never set `SAID_ALIKE = "either"`; meanwhile, once an older told record aged out of cache, a checkout switching `CARGO_TARGET_DIR` (set vs unset) could not measure against an existing portable `WORK_AT` record because `holds_but_for_its_place` skipped `MOUNT_AT`/`WORK_AT` records, forcing it to compile told and miss again on the next checkout.

What changed:

- Added `Here.said_elsewhere` and `Manifest::holds_but_for_target_dir_said` (`src/manifest.rs`) to match hidden (`MOUNT_AT`) records that differ only in `CARGO_TARGET_DIR` (set vs unset, `said_no_more`), rejecting told records, `#first`, `#unproven`, already-`SAID_ALIKE`, and `JATO_SAY_TARGET=0`.
- Added `SaidProof` / `SaidPromote`, `Job::{settle_said_proof, take_said_proof}`, `UnitLookup::take_said_proof`, and `input_paths` (`src/command.rs`, wired in `src/command.rs` and `src/session.rs`), excluding transient `State::RequiresAbsence` paths and their descendants (such as `rustcXXXXXX/raw-dylibs/` and `ccXXXXXX.res`) while preserving all real reads, probes, listings, and `State::Absent` inputs. Extended `primary_made` to reject `split-debuginfo` `.so` outputs (`names_a_run()`).
- Updated `search()` (`src/command.rs`) so when `want_proof && proof.is_none()`, an unpinned portable `WORK_AT` (for `ProveWork`) or `MOUNT_AT` (for `ProveTarget`) record from `holds_but_for_target_dir_said` can also supply `proof` (leaving `proof_same_target_dir = false` so a same-`CARGO_TARGET_DIR` told candidate still upgrades over it, and leaving `job.measured_by` unset so `record()` verifies diagnostics and input paths before setting `SAID_ALIKE`).
- Updated `record()` (`src/command.rs`) to track `explicit_target_dir` (`env!`/`option_env!("CARGO_TARGET_DIR")`), verify `detail`, `primary_made`, and `input_paths` against `said_proof`, mark `SAID_ALIKE = "either"`, and promote the matched hidden record via `Store::commit_beside` when `promote.has_work_at == shown_work`.

Real-workspace A/B check (release binaries `0.22.313` vs `0.22.314`, told `c1` evicted so only portable `WORK_AT` unset + `TargetOnly` unset records remain hot, then `c3 (full)` -> `c4 (full)` with `JATO_WHOLE_BUILDS=1`, and `c5 (unset)` pulling only `c3 (full)`'s records):

| check | 0.22.313 | 0.22.314 |
|---|---|---|
| `c3 (full)`: wall / `place_proved` | `4,749.8 ms` / `+0` (compiled `ws-app` told) | **`2,295.4 ms` / `+1`** (proved `WORK_AT` + `SAID_ALIKE` on first compile and promoted `c2` + `fetched-dep`) |
| `c4 (full)`: wall / unit misses / `build_hit` | `848.4 ms` / `+1` / `+0` | **`220.0 ms` (`3.9x` faster)** / **`+0`** / **`+1`** |
| `c5 (unset)` from `c3 (full)` only: wall / unit misses / hits | `3,503.5 ms` / `+2` / `+1` | **`1,114.1 ms` (`3.1x` faster)** / **`+0`** / **`+3`** |

Tests added:

| test | without the change | with it |
|---|---|---|
| `manifest::tests::holds_but_for_target_dir_said_checks_hidden_records_only` | no `holds_but_for_target_dir_said` helper | matches `TargetOnly` `MOUNT_AT` and portable `WORK_AT` across set vs unset, and rejects told, `#first`, `#unproven`, already-`SAID_ALIKE`, non-target paths, and `target_dir_said = None` |
| `command::tests::input_paths_excludes_requires_absence_and_descendants_but_keeps_absent` | no `input_paths` filtering | excludes `State::RequiresAbsence` and probes inside those transient directories while keeping real `State::File` and `State::Absent` inputs |
| `hidden_crates_prove_target_dir_invariance_across_set_and_unset` | `fetched-dep` never set `SAID_ALIKE` or promoted, and `ws-app` compiled told without a told `c1` | proves `SAID_ALIKE` and promotes both `fetched-dep` and `ws-app` in `c3`, hits with `0` misses in `c5 (unset)` / `c6 (full)` and for `ws-app` in `c4 (rel)`, keeps `fetched-dep` separate for `rel` under `CARGO_HOME`, honors `JATO_SAY_TARGET=0`, and keeps output-branching, warning-branching, and `option_env!("CARGO_TARGET_DIR")` crates separate across `default`, `JATO_NOTES=0`, `JATO_STORAGE=packed`, Rust 1.89 |

## 2026-12-20 · Jato 0.22.313

Three cache-hygiene and observability fixes from `TODO.md` (`:36`, `:38`, `:39`):

- **Aged `damaged-*` index reporting and cleanup (`TODO.md:36`)**:
  - `set_aside` (`src/cas.rs`) now calls `touch_path_now` on moved `damaged-<stamp>` and `damaged-<stamp>-lck` files so renaming an infrequently written index does not inherit an old mtime.
  - Added `damaged_index_groups`, `damaged_index_summary`, and `remove_damaged_indexes` (`src/cas.rs`), grouping `damaged-<stamp>`, `-lck`, and `.why` siblings together. `Stats` now reports `damaged_indexes` and `damaged_index_bytes` in `--json` and under `Damaged` in `jato stats` (`src/main.rs`).
  - `InlineSweep::run` (on shard wrap / `grace == 0`) and `Store::prune` remove any group whose siblings are all at least `DAMAGED_MAX_AGE_SECS` (7 days, configurable via `JATO_DAMAGED_MAX_AGE_SECS`) old; `jato gc 0` removes them immediately, and `jato gc` prints `Removed ... of damaged indexes put aside`.
- **Report `index_opened_again` in `jato stats` (`TODO.md:38`)**:
  - `EnvInner` (`src/mdbx.rs`) keeps the `tries` count from `Env::open_with_options` and exposes `Env::take_opened_again()` once to `Store::at` (`src/cas.rs`), which records and flushes `index_opened_again` into `tables.counts` only when non-zero (zero cost and zero static stamp slots on normal opens). `jato stats` prints `Reopened N time(s) for a lock file without mutexes` when non-zero.
- **Skip pushing `#first` records to remote caches (`TODO.md:39`)**:
  - Added `Manifest::FIRST_SUFFIX` (`b"#first"`) and `Manifest::is_first_look()` (`src/manifest.rs`) and skipped `remote.push_entry` in `Store::commit_entry` (`src/cas.rs`) when `record.is_first_look()` is true, while still pushing promoted portable records committed through `Store::commit_beside`.

Tests added:

| test | without the change | with it |
|---|---|---|
| `cas::tests::damaged_indexes_are_reported_in_stats_and_removed_after_max_age` | `damaged-*` files were hidden from `Stats` and kept forever | reports grouped counts and bytes, protects groups with a fresh `.why` sibling, removes aged groups in `InlineSweep::run`, and clears remaining ones in `prune(Some(0))` |
| `cas::tests::first_look_records_are_not_pushed_to_remote_but_promoted_records_are` | `#first` staging records were uploaded to the remote cache and left orphaned there | skips remote push for `#first` (`remote_push == 0`, empty remote) and pushes only the promoted portable record from `commit_beside` (`remote_push == 1`) |
| `cas::tests::an_index_opened_by_two_processes_as_its_last_user_closes_is_kept` | `OPENED_AGAIN` was only an in-process test atomic | asserts `stats.counters["index_opened_again"]` matches the exact child reopen total per round (and stays `0` after closes of this Jato) |
| `damaged_indexes_reported_in_stats_and_cleaned_by_gc` | `jato stats` and `jato gc` ignored `damaged-*` files | verifies `jato stats`, `jato stats --json`, grace preservation under default `jato gc`, and removal + report under `JATO_DAMAGED_MAX_AGE_SECS=0 jato gc` across `default`, `JATO_NOTES=0`, `JATO_STORAGE=packed`, Rust 1.89 |

## 2026-12-20 · Jato 0.22.312

Measured on the shared host from 88 minutes of harvested `jato why` logs on `0.22.308` (`09:37Z`–`11:05Z`):

- Fetched procedural-macro crates that themselves run a direct or transitive procedural macro (`sqlx_macros`, `prost_derive`, `quote_use_macros`, `manyhow_macros`, `get_size_derive2`) missed in every worktree and target directory (`41` misses / `87.8 s` across those 5 crates alone in 88 minutes) and pinned their whole builds, because `can_hide()` refused fetched packed crates with direct macros and `knows_mount()` refused transitive ones (`what it writes cannot be looked at for another name of the directory`) (`TODO.md:16`).

What changed:

- Extended `Manifest::made_alike` (`src/manifest.rs`) to include raw target `.so` libraries alongside `.rmeta` and executable programs (excluding `split-debuginfo` `.so` outputs with `manifest.names_a_run()` in `search`).
- Added `HidePlan::{TargetOnly, ProveTarget, ProveWork}` and `Job.prove_target` (`src/command.rs`) so fetched packed crates (`elsewhere && packed && (macros || found())`) hide `TARGET` at `mp` and measure their `.so` byte-for-byte against another target directory's told compilation (verifying matching `WORK` and distinct-length `TARGET` in `unlike_its_place`, never skipping proof under `JATO_HIDE=unproven`, setting `SAID_ALIKE` when proving across `CARGO_TARGET_DIR` differences, and keeping `options_mark`/`restate_or_note` scoped to `shows_work_now()`).
- Updated `knows_mount` (`src/command.rs`) to admit packed plugins when `hide.proof.is_some()` and hold the gate whenever `hide.proof.is_some()` so `wrote_mount` always verifies byte equality across direct wrapper, `session` standalone, and `session` whole-build paths.
- Updated `settle_hidden` (`src/command.rs`) to bypass pre-`0.22.312` `PACKED_UNSCANNABLE` `told-<recipe>` entries when `prove_target` is true (so already-cached hosts start proving `sqlx-macros` / `prost-derive` immediately without waiting up to a week) while scoping `before_second_runs` to `self.shown.is_some()` so genuine `NOT_THE_OTHERS` mismatches on target-dependent fetched proc-macros are properly remembered. Updated `Hide.bare` to drop `target_remap` for `prove_target`.

Real-workspace A/B check (release binaries, 4 distinct checkouts using both direct `direct-outer -> inner-pm` and transitive `trans-outer -> reexport-pm -> inner-pm` fetched proc-macros with `JATO_WHOLE_BUILDS=1`):

| check | 0.22.308 | 0.22.312 |
|---|---|---|
| Checkout 2 (`c2`): unit misses / `place_proved` | `+4` / `+1` | `+3` / `+3` (`direct_outer`, `trans_outer`, and `app` proved portable) |
| Checkout 3 (`c3`): unit misses / `build_hit` | `+3` / `+0` | **`+0`** / **`+1`** |
| Checkout 4 (`c4`): wall / unit misses / `build_hit` | `1,407.3 ms` / `+3` / `+0` | **`278.3 ms` (`5.1x` faster)** / **`+0`** / **`+1`** |

Tests added:

| test | without the change | with it |
|---|---|---|
| `manifest::tests::made_per_run_...` (`made_alike` `.so` coverage) | `made_alike()` returned `[]` for `libouter-*.so` | returns raw target `.so` while ignoring `.d` and `Encoding::Text` |
| `command::tests::fetched_packed_target_proof_validates_pins_and_bypasses_legacy_unscannable_memory` | no `prove_target` pin validation or legacy memory bypass; `before_second_runs` bypassed `NOT_THE_OTHERS` when `shown` was `None` | validates `WORK` match and `TARGET` length inequality, bypasses legacy `PACKED_UNSCANNABLE` when `prove_target` is true, and honors genuine `NOT_THE_OTHERS` mismatches |
| `fetched_proc_macro_using_proc_macro_is_measured_and_shared_across_targets` | `direct_outer` and `trans_outer` missed in every checkout and prevented whole-build hits | proves both direct and transitive fetched proc-macros in Checkout 2, gets `0` misses in Checkout 3, whole-build `build_hit` in Checkout 4, `0` misses under standalone `RUSTC_WRAPPER=jato`, and detects + remembers target-dependent `evil_outer` (`hidden_again` fires on `e2` and is `0` on `e3`) across `default`, `JATO_NOTES=0`, `JATO_STORAGE=packed`, Rust 1.89 |

## 2026-12-20 · Jato 0.22.311

Measured on the shared host (`jato stats --retention` and 56-minute live delta on `0.22.308`):

- `saved state` had accumulated **145,222** publications, **105,842** capacity evictions (**5.64 TB**), and **28,168** superseded removals (**2.35 TB**), with decayed `stored = 27,810.7`, `reused = 4,990.3`, `regrets = 0.0`, `keep = 0.312`.
- In a single 56-minute window (`09:36Z`–`10:33Z`), `saved state` published **1,276** records and evicted **1,157** (**72.19 GB** churned in under an hour) while `state_given` increased by only **108** (`8.5%`), displacing live compiler outputs and contributing to capacity regrets (`TODO.md:78`).

What changed:

- Added `retain::STATE_DECLINE_STORED = 7.5` (eight recent saves under the 3-day half-life), `retain::STATE_PROBE_EVERY = 8`, `retain::is_state_kind` (covering both `"saved state"` and `"ranked saved state"` across `variant_scale`, `candidate_cap`, `superseded`, and `state_never_given`), and `retain::state_never_given` (`src/retain.rs`). Added read-only `state_declined_recipes` to `retain::Summary` (`jato stats --retention`).
- Added lock-free cross-process 1-in-8 probe counting in `StampCache::next_state_probe` under virtual device tag `STATE_PROBE_DEV` (`src/stamps.rs`), avoiding any MDBX writer lock or `fdatasync` on declined saves and using zero static counter slots.
- Added `StateSave::{Save, Probe, Decline}`, `Store::note_state_given`, `Store::state_save_decision`, and non-blocking `Store::touch_if_free` (using `commit_deferred`) (`src/cas.rs`), and wired `keep_state` and `give_saved_state` (`src/command.rs`) so never-given recipes decline 7 of 8 saves before scanning incremental directories or locking the index, probe 1 in 8, and resume saving immediately when given.
- Updated `jato diag` (`src/diag.rs`) and `direct_test` (`src/direct_test.rs`) to record CAS saved-state reuse via `store.touch_if_free`, so recipes whose CAS state is consumed by `jato diag` or direct tests are counted as reused and never declined.

Real-workspace A/B check (release binaries, 24 single-checkout edits across two crates with `JATO_KEEP_FOR=0`, followed by a fresh second-checkout build):

| check | 0.22.308 | 0.22.311 |
|---|---|---|
| 24 single-checkout edits (`c0`, `c1`; 48 compiles): `state_saved` / `state_published` | `48` / `48` | `20` / `20` (`8` initial + `2` probes per crate; `28/32` = `87.5%` post-threshold saves declined) |
| 24 single-checkout edits: `superseded` / `superseded_mib` | `46` / `6.14 MiB` | `18` / `2.40 MiB` (`-60.9%` over 24 edits; `-87.5%` steady-state) |
| `jato stats --retention`: `state_declined_recipes` before / after second-checkout pickup | — | `2` / `0` |
| Second checkout (`ws2`) fresh-target build: `state_given` / `state_saved` delta | `+2` / `+2` | `+2` / `+2` (immediate resumption) |

Tests added:

| test | without the change | with it |
|---|---|---|
| `retain::tests::state_never_given_declines_after_threshold_and_resumes_on_use` | no never-given declining; ranked saved state could leave `Gone::Newer` ghosts | declines plain and ranked saved state at `>= 7.5` with zero reuse, ignores regular compilers and `JATO_RETAIN=0`, counts `state_declined_recipes`, resumes on `used()`, and re-declines after reuse decays past half-life |
| `stamps::tests::next_state_probe_advances_across_handles_and_isolates_recipes` | no lock-free probe counter | advances `1..=17` across separate `StampCache::open` handles and isolates independent recipes |
| `saved_state_for_never_given_recipes_declines_and_probes_one_in_eight` | saves every compilation indefinitely | saves 8 times, declines 7 attempts (`skipping saved state: never given`), probes on the 8th (`probing saved state: never given`), declines attempt 9, hands the probe state to a second checkout (verified with `-Zincremental-verify-ich` under `JATO_TEST_NIGHTLY`), resumes saving immediately, and respects `JATO_RETAIN=0` (`default`, `JATO_NOTES=0`, `JATO_STORAGE=packed`, Rust 1.89, nightly) |

## 2026-12-20 · Jato 0.22.310

Measured on the shared host from 2 hours of harvested `jato why` logs (`08:00Z`–`10:00Z`, 143 builds):

1. **Confirmed bug blocking `olo` whole-build storage**: 34 whole builds failed to store in 2 hours with `not stored: .../target/debug/build/mlua-sys/<hash>/out/lua-build/lib changed while the build ran (first recorded by "script:mlua-sys", conflict from "mlua_sys", listing -> listing)`. `lua-src` runs `if lib_dir.exists() { remove_dir_all(&lib_dir); } create_dir_all(&lib_dir);` before compiling `liblua5.4.a`, and `rustc` then lists `-L native=.../out/lua-build/lib`. On a cached script hit, `Parts::add` poisoned `script_listings` on the compiler's listing and recorded a `listing -> listing` disagreement; on a live script run in a populated target, `listed_after_creation` only accepted `State::RequiresAbsence` and rejected `recreated_dirs`'s `State::Dir(None, _)`.
2. **Post-Cargo `fdatasync` stalls (`TODO.md:53`)**: across 143 builds, `post_cargo_ms` totaled **1,107.5 s** (`med = 4.83 s`, `p90 = 20.33 s`), with `publish_build_ms` alone totaling **469.0 s** (`med = 1.87 s`, `p90 = 9.96 s`). Whole-build publication (`RecordIndex::Build`) and post-Cargo flushes (`HitPlans::flush`, `Store::flush_batch`, `Store::settle_build`) called `flush_ahead_of_sync()` and synchronous `mdbx_env_sync_ex` (`fdatasync`) after Cargo had already exited.

What changed:

- Updated `Parts` and `record()` (`src/command.rs`) to track `ScriptListing { window, guarded }` separately from Cargo compiler listings (`compiler_script_listings`), merging a single restored script's pre-script empty listing with later compiler listings in either recorder finish order without poisoning `script_listings` or `differing`. In `record()`, both cached script hits and live `recreated_dirs` runs feed the compiler's listing digest through `parts.listing_dependencies()`, proving every listed name and file kind against the script's outputs with zero unexplained entries, wiring compiler dependency edges to the script outputs, and rejecting pre-script compiler starts, conflicting compiler listings, or second non-compiler listings.
- Added `DEFER_SYNC_CEILING = 4 * SYNC_COMMITS` and `StampCache::sync_due_deferred` (`src/stamps.rs`), plus `SyncPolicy::{Inline, Worker, DeferSteady}` and `WriteGuard::commit_deferred` / `finish_with_policy` (`src/index.rs`). Wired whole-build publications (`RecordIndex::Build`), post-Cargo `HitPlans::flush`, `Store::flush_batch`, and `Store::settle_build` (`src/cas.rs`) to skip `flush_ahead_of_sync()` and use `SyncPolicy::DeferSteady`, keeping forced trims synced immediately and leaving periodic steady syncs to the next overlapped unit commit on `SyncWorker`.

Real-workspace A/B check (release binaries, isolated caches):

| check | 0.22.308 | 0.22.310 |
|---|---|---|
| 12-crate `mlua-sys`-style workspace: live `remove_dir_all` + `create_dir_all` on populated target | not stored (`a compiler listed ...`) | stored (`build_stored = 2`) |
| 12-crate `mlua-sys`-style workspace: cached script hit (`script_hit = +1`) + `rustc` listing `-L native=` | not stored (`listing -> listing`) | stored (`build_stored = +1`) |
| 12-crate `mlua-sys`-style workspace: repeat `jato build` (wall / `build_hit`) | `2,062.2 ms` / `0` | `28.9 ms` (`71.4x` faster) / `1` |
| Same-path target byte comparison (`fresh` vs `0.22.310` recreated-dir whole-build hit) | — | `29 / 29` real target files byte-identical (`0` differing; only `.jato-builds-v61` differs) |
| 11-crate private-cache whole-build publish after 5.2 s idle pause (wall / `elapsed_syncs` / `flushes` / `sync_us`) | `4,509.5 ms` / `+1` / `+1` / `+98,608 us` | `76.2 ms` (`59.2x` faster) / `+0` / `+0` / `+0 us` |

Tests added:

| test | without the change | with it |
|---|---|---|
| `stamps::tests::deferred_sync_skips_steady_deadlines_until_ceiling_or_force` | no deferred steady sync policy | defers elapsed and commit deadlines up to `DEFER_SYNC_CEILING`, leaves next regular writer due, honors `force = true` |
| `index::tests::deferred_build_commit_is_visible_without_steady_sync_and_honors_force` | build commits sync inline on elapsed deadline | deferred commit is visible immediately to fresh `RoTxn` with `0` syncs, next `SyncWorker` commit picks up overdue sync, `force = true` still syncs |
| `command::tests::restored_script_and_compiler_listings_merge_in_either_order_and_reject_conflicts` | compiler listing poisons `script_listings` and sets `differing` | merges in both script-first and compiler-first finish orders, accepts multiple agreeing compilers, rejects differing compilers, pre-script compilers, and second scripts |
| `a_build_script_that_recreates_a_native_dir_records_whole_builds_when_listed` | both live recreate and cached script hit fail to store whole build | both store whole builds, repeat build gets `build_hit`, stray file invalidates, and changing script input reruns script and recompiles crate (`default`, `JATO_NOTES=0`, `JATO_STORAGE=packed`, Rust 1.89) |
| `a_whole_build_publishes_without_waiting_for_a_steady_index_sync` | whole-build publish after 5.2 s pause runs `flush_ahead_of_sync` and elapsed sync | stores with `0` elapsed syncs and `0` flushes, hits immediately in a fresh process, and next unit compile picks up overdue sync (`default`, `JATO_NOTES=0`, `JATO_STORAGE=packed`, Rust 1.89) |

## 2026-12-20 · Jato 0.22.309

Measured on the shared host from 4 hours of harvested `jato why` logs (`04:00Z`–`08:00Z`) and live `jato stats --json` deltas on `0.22.307`:

1. Downstream `.rlib changed` misses accounted for **1,051 unit misses costing 16,905.9 s (4.70 CPU hours)** in 4 hours (`libshiftup_domain-*.rlib` alone drove 149 misses / 2,000.6 s, `libshiftup_db-*.rlib` 85 misses / 847.2 s). `strace -f` on both current `rustc` and Rust `1.89.0` confirmed that compiling a downstream `--crate-type lib` calls only `readlink` (`-1 EINVAL`) on transitive dependency `.rlib`s and all sysroot `.rlib`s — never `statx` or `openat` — while reading only the `.rmeta` beside them. Binaries and tests (`--bin`/`--test`) open and link `.rlib`s normally (`openat(O_RDONLY)` -> `access.read = true`).
2. Hashing probed-only `.rlib`s and sysroot archives drove **97.68 GB** of `hashed_bytes` over 38 minutes (`154 GB/h`) on `0.22.307`.

What changed:

- Added `ProbedFile { size, mode, links }` and `State::Probed(Option<ProbedFile>)` in `src/manifest.rs` (wire tags `18` and `19`, backwards-compatible with existing caches, zero-alloc pin scan kept in sync) and `Changed::Size` (`"size"`). `Probed(None)` records `readlink`-only regular files and checks kind and symlink status alone; `Probed(Some(..))` records `stat`/`statx`/`access`/`O_PATH` probes and checks kind, symlink status, link count, mode (including cross-umask restatement in `with_the_modes_here`), and byte length without opening or hashing the file.
- Updated `record()` (`src/command.rs`) so `Scope::Unit` records `State::Probed` when `access.probed` is set and the file was never read, executed, written, created, or removed. Added `State::merge_probed_file` and `verify_probed_file_size` across `Parts::add`, `record()` (including `carry()`), and `src/scripts_cache.rs` so `Probed(Some)` only upgrades to `State::File`/`Program`/`Update` after proving the recorded size matches the live file and digest. Updated `supplied_in_target`, `supplied_here`, `found_now`, `compiler_listings`, and `restored_probes` to treat `State::Probed` consistently with `State::File`.
- Added `GuardCheck::Probed = 8` and `GuardCheck::LinkProbed = 9` in `src/diag.rs` across `observed_plan_guards`, `GuardFile::referent`, `SharedGuards`, and `recheck_extern_guard` so `jato diag` checks probed non-target inputs by length/mode/links or kind/symlink without hashing, while `UnitInputs::target_files` stops adding probed-only `.rlib`s to `CheckPlan.target_deps` on unit hits.

Real-workspace A/B check on a 20-crate workspace (`leaf` -> 18 downstream libs -> `app`, release binary, isolated caches):

| check | 0.22.308 | 0.22.309 |
|---|---|---|
| `split-debuginfo='unpacked'` cold build `hashed_bytes` | `517.53 MB` | `489.58 MB` (`-27.95 MB`) |
| `split-debuginfo='unpacked'` after rebuilding `leaf` (distinct `.rlib`, identical `.rmeta`) — 18 downstream libs | `152.4 ms` / `0` hits / `18` misses / `0.85 MB` hashed | `130.3 ms` / `18` hits / `0` misses / `0.00 MB` hashed |
| `split-debuginfo='unpacked'` after rebuilding `leaf` — `app` (links `.rlib`) | `0` hits / `1` miss (`330.2 ms`, `out=48438`) | `0` hits / `1` miss (`348.8 ms`, `out=48438`) |
| Standard workspace cold `hashed_bytes` / repeat libs check | `515.98 MB` / `153.4 ms` (`0.18 MB` hashed) | `489.50 MB` (`-26.48 MB`) / `76.1 ms` (2.02x faster, `0.00 MB` hashed) |
| `bench/same.py` comparing whole-build target (`0.22.308` vs `0.22.309`) | — | `149 / 149` real files byte-identical (`0` differing; only Cargo's `.cargo-build-lock` absent on whole-build hit) |

Tests added:

| test | without the change | with it |
|---|---|---|
| `manifest::tests::probed_file_round_trip_check_and_merge` | no `State::Probed` variant or wire tags `18`/`19` | round-trips `Probed(Some)` and `Probed(None)`, checks size/mode/links/symlink/removal without hashing, verifies `with_the_modes_here`, `State::merge`, and `merge_probed_file` |
| `a_library_whose_dependency_archive_was_only_probed_hits_when_rebuilt` | downstream library misses when dependency `.rlib` changes beside identical `.rmeta` | downstream library hits with `State::Probed(None)` when `.rlib` changes bytes/length or is hard-linked (`nlink` 1 -> 2), misses when `.rlib` is removed or replaced with a symlink, and binary linking `.rlib` still checks bytes and relinks (`default`, `JATO_NOTES=0`, `JATO_STORAGE=packed`, Rust 1.89) |
| `a_compiler_probed_file_checks_length_mode_and_links_without_its_bytes` | macro-probed file hashes full bytes on every check | `stat`-probed file hits on same-length content edit, misses on length/mode/hard-link/symlink/removal changes; `File::open` + `fstat` still checks bytes; whole build merges probing crate + reading crate (`Probed(Some)` + `File`) cleanly; `jato diag` invalidates via `GuardCheck::Probed` when probed fixture changes length (`default`, `JATO_NOTES=0`, `JATO_STORAGE=packed`, Rust 1.89) |

## 2026-12-20 · Jato 0.22.308

Measured on the shared host from 2 hours of harvested `jato why` logs (`04:00Z`–`06:00Z`, 3,038 deduplicated misses):

1. `CARGO_TARGET_DIR` spelling switches (between unset, relative, and full target paths on workspace crates such as `shiftup_db`, `shiftup`, `shiftup_browser_worker`, `browser_journey`, `shiftup_telemetry`, and `shiftup_server`) caused 31 unit misses costing `343.1 s` when a told first compilation in the same checkout was rejected as a measure, and when multiple told candidates existed with differing `CARGO_TARGET_DIR` presence.
2. Whole-build `pinned_elsewhere` misses accounted for 71 whole-build misses in 2 hours (the second largest whole-build miss category after real source edits): every whole build whose crates had been shown the workspace elsewhere and proved portable (`JATO_WORK_AT`) still pinned `WORK` and every `WORK_AT` unit in `Parts::absorb`, forcing every other checkout through `start_from_cached` + Cargo + one-by-one unit hits instead of a direct whole-build restore.

What changed:

- Updated `Manifest::holds_but_for_its_place` (`src/manifest.rs`) so a same-checkout told result (without `MOUNT_AT` or `WORK_AT`) serves as a proof measure when only `CARGO_TARGET_DIR` differs and `said_no_more` holds, promoting the second build to portable `WORK_AT` + `SAID_ALIKE` for all three spellings and every other checkout. Added `same_place` to `OtherCheckouts` (`src/command.rs`) so `jato why` reports `"this checkout compiled the same sources ..."` instead of `"another checkout"`.
- Updated `search` (`src/command.rs`) to track `proof_same_target_dir` and upgrade `proof` when a later candidate's `CARGO_TARGET_DIR` presence matches the caller (resetting `job.measured_primary` cleanly on upgrade), so macros branching on `CARGO_TARGET_DIR` compile once instead of twice.
- Added `Job::is_clippy_build`, `Job::build_work_at`, and `Job::seen_env_in` (`src/command.rs`) and wired `seen_env_in(&store.dir)` across all 10 lookup, continuation, and seeding sites. `Parts::absorb` and `record` now keep proven portable `WORK_AT` Cargo units (excluding `#unproven`, `#first`, non-unit commands, and root-marking mountpoints) unpinned and record `(WORK_AT, Some(at))` on the whole build (preserving it across edits for retained parts, keeping `CARGO_TARGET_DIR=<TARGET>` unpinned via `target_dir_unhidden` when script-free and every target-watching unit was hidden or pinned, ignoring legacy pre-0.22.308 `(WORK_AT, None)` build entries in `settled_anywhere`, and never letting `WORK_AT` bypass `env_location` for other build variables). Callers with `JATO_HIDE=0`/`target`/`unproven`/`all`, `JATO_HIDE_LIBRARIES=0`, `JATO_MOUNT=0`, Clippy ancestor `clippy.toml`, or earlier Jato versions stay separate.

Real-workspace A/B check on a 25-member proc-macro workspace (release binary, isolated caches):

| check | 0.22.307 | 0.22.308 |
|---|---|---|
| 3rd-checkout `jato check` (wall / build_hit / build_near / unit_hits) | `334.5 ms` / `0` / `1` / `25` | `33.1 ms` (10.1x faster) / `1` / `0` / `0` |
| `bench/same.py` comparing 3rd-checkout `target/` (`0.22.307` vs `0.22.308`) | — | `184 / 184` real files byte-identical (`0` differing; only Cargo's empty `.cargo-build-lock` absent on whole-build hit) |
| Same-checkout `CARGO_TARGET_DIR` unset -> full -> relative (`JATO_WHOLE_BUILDS=0`, relative run wall / hits / misses / `place_proved`) | `814.5 ms` / `1` hit / `25` misses / `0` | `227.3 ms` (3.58x faster) / `26` hits / `0` misses / `25` |

Tests added:

| test | without the change | with it |
|---|---|---|
| `manifest::tests::holds_but_for_its_place_measures_same_checkout_when_only_target_dir_differs` | `holds_but_for_its_place` returns `None` when `placed().is_ok()` | accepts same-checkout told results with differing `said_no_more` `CARGO_TARGET_DIR`, rejects same value, extra paths, `None` `target_dir_said`, and hidden results |
| `manifest::tests::build_manifest_work_at_matches_only_when_portable_and_ignores_legacy_none` | build manifests have no `WORK_AT` matching | accepts legacy `(WORK_AT, None)`, matches portable `(WORK_AT, Some(at))` across checkouts only on exact match, preserves `env_location` on other watched build vars |
| `a_told_compilation_measures_another_target_dir_in_the_same_checkout` | second build in same checkout compiles told again | measures against first build, proves `SAID_ALIKE`, prints truthful `this checkout` `jato why`, and hits on 3rd spelling and other checkouts (`units`, `whole`, `wrapper`) |
| `a_compiler_prefers_a_measure_with_the_same_target_dir_presence` | scans newest differing candidate and compiles `tells` twice | upgrades to matching `CARGO_TARGET_DIR` candidate so `tells` compiles once for both unset and set callers |
| `a_whole_build_whose_hidden_compilations_proved_alike_is_put_back_whole_elsewhere` | Checkout 3 misses whole build and re-asks every `WORK_AT` crate | Checkout 3 restores whole (`build_hit`, `0` unit runs) for `build`/`check`/`clippy`, matches fresh build file-for-file and under `JATO_WHOLE_BUILDS=0`, rejects `JATO_HIDE=target`/`0`, `JATO_HIDE_LIBRARIES=0`, `JATO_MOUNT=0`, and ancestor `clippy.toml`, preserves `WORK_AT` across edits, and keeps independent `WORK_AT` crates on build-script `start_from_cached` (`default`, `JATO_NOTES=0`, `JATO_STORAGE=packed`, Rust 1.89) |

## 2026-12-20 · Jato 0.22.307

Measured on the shared 450 GiB host from live `jato stats --retention`, `jato stats --victims=all`, and harvested `jato why` logs (`0.22.305`–`0.22.306`):

1. `_regrets_newer` reached 754 regrets costing `12,494,450 ms` (`3.47 CPU hours`, `27.3%` of all regret CPU time overall and `51.6%` — `337.3 s` across 25 regrets — during the first 17 minutes of `0.22.306`). Two distinct groups were thrashing against static per-recipe limits:
   - Compact Clippy targets (`evals.d`, `shiftup.d`, `bdd.d`, `shiftup_devtui.d`, `libshiftup_evalstats.rmeta`, 10–40 KiB each, 0.7–5.1 s compile cost, `keep = 4.35–5.85`, 66%–96% regret rates) were ring-thrashing directly against the hard `VARIANTS = 24` ceiling across 14–26 active worktrees.
   - Heavy workspace `.rlib`s (`libshiftup_domain.rlib` up to `1,148 MiB` / `86.3 s`, `libshiftup_db.rlib` up to `446 MiB` / `29.0 s`, `keep = 2.45–3.32`) were pinned to 4–10 variants by the static `1%` (`4.5 GiB`) per-recipe byte budget.
2. When an empty lookup (`candidates.is_empty()`) found no live candidate and the hash-bucketed `tables.reasons` slot had been overwritten or the subsequent compilation failed without storing, `jato why` printed only `miss: no matching result in this cache` (50,380 harvested lines), hiding that a ghost of that command line was still in `tables.ghosts`.
3. Confirmed live `0.22.306` telemetry over its first 17 minutes (`24,519` hits, `527` misses): `check_plans` dropped to 367 writes holding the write lock for `6.2 s` total (`0.36 s/min` vs `1.0 s/min` before `0.22.306`).

What changed:

- Added `retain::variant_scale` and `retain::candidate_cap` in `src/retain.rs` plus `cas::variants_for_bytes_scaled` in `src/cas.rs`, wired into both local publish and remote adoption (`trim_recipe_variants`) and lock-free `Store::candidates` lookups. Per-recipe `Gone::Newer` evictions and regrets are tracked under a 33-byte `[b'n', ..recipe]` key in `tables.learned` using the existing `Learned` row format (ignored by `summary` and retired after `LEARNED_TTL_US` by `sweep`, compatible with older Jatos). Repeated regrets (`>= 1.5`) or high reuse (`>= 4.0` with `keep > 1.0`) scale both variant count (up to `MAX_VARIANTS = 96`) and per-recipe byte budget (up to `4%` of cache limit) up to 4x; sustained one-off turnover with zero reuse and zero regrets (`own.stored >= 48`, `newer.evicted >= 24`) halves the cap down to `0.5x` and self-heals on 2 regrets. Saved state remains capped at `incremental::VARIANTS = 3`, and `JATO_RETAIN=0` keeps baseline `VARIANTS = 24`.
- Added `recipe_key(recipe)` indexing in `tables.ghosts` (`retain::ghost`, conditional cleanup in `Ghost::remove`) and lock-free `retain::recipe_ghost` / `Store::recipe_ghost` reads over `&impl Reads`. Empty-candidate misses in `src/command.rs` (across own, shared-umask, and legacy unit recipes) and `src/tests_cache.rs` now append `(a result of this command line was held until … ago and given up …)` directly on the miss line even when the command fails and never stores.

Real-Cargo A/B check (30 variants × 3 passes = 90 `check` runs in an isolated cache, release binary, `JATO_WHOLE_BUILDS=0`):

| check | 0.22.306 | 0.22.307 |
|---|---|---|
| 30-variant ring (`90` checks: wall / hits / misses) | `13.32 s` / `0` hits / `90` misses | `6.37 s` (2.09x faster) / `53` hits / `37` misses |
| `_regrets_newer` / `_regret_newer_ms` / `superseded` | `60` / `3,044 ms` / `66` | `7` (-88.3%) / `178 ms` (-94.2%) / `7` (-89.4%) |
| Failing build after `gc 0` (`jato why` miss line) | `a prior result was evicted for cache capacity` | adds `(a result of this command line was held until 0 min ago and given up for room)` |

Tests added:

| test | without the change | with it |
|---|---|---|
| `retain::tests::variant_scale_expands_on_newer_regrets_and_shrinks_unregretted_churn` | fixed 1.0x / 24 cap | expands up to 4x on >= 2 regrets, halves sustained zero-reuse churn after 48 stores / 24 drops, self-heals, respects saved state and `JATO_RETAIN=0` |
| `retain::tests::recipe_ghost_reports_evicted_and_superseded_and_clears_on_republish` | no per-recipe ghost lookup | reports room and newer ghosts via `RoTxn`, preserves newer pointer across older removal, hides expired ghosts, clears on republish |
| `cas::tests::adaptive_variant_cap_stops_ring_thrashing_and_matches_lookup_cap` | capped at 24 variants and 24 lookup candidates | scales compact and large budgets cleanly, retains all 30 ring variants after 2 regrets, reads all 30 on lookup, reports `recipe_ghost` after eviction |
| `empty_lookup_miss_reports_recipe_ghost_even_when_command_fails` | miss line omits ghost when compile fails | miss line reports ghost age and reason on failing and succeeding builds (`default`, `JATO_NOTES=0`, `JATO_STORAGE=packed`, Rust 1.89) |
| `adaptive_variant_cap_stops_thrashing_past_baseline_limit` | 28-variant cycle thrashes at 24 | expands past 24 after 2 newer regrets and hits cleanly across all 28 variants |

## 2026-12-20 · Jato 0.22.306

Measured on the shared host from live `jato stats --json` (`0.22.304`–`0.22.305`):

1. `check_plans` had accumulated 145,046 index writes, 30,994 contended acquisitions, 5,604.2 s holding the global index write lock, 44,008.3 s (12.2 hours) waiting on it, and 4,254 index syncs (4,035.9 s), adding ~2,525 writes and 121 syncs in 20 minutes. Every unit hit past the 1-hour guard and every sibling worktree hitting a cached crate rewrote all three keys (`ws_key`, `repo_key`, `rmeta_key`), ping-ponging the shared `repo`/`rmeta` rows across concurrent worktrees even when nothing changed besides `recorded_at_secs` and `captured_target_dir`, and `DirectTestBinding` rewrote all three binding keys on every Cargo test run.
2. `diag_fb_upstream_plan` accounted for 2,717 of 4,421 `jato diag` Cargo fallbacks; among recent fallbacks carrying subreason counters, 135 of 176 (76.7%) were `diag_upstream_compiler_read`. Whenever a workspace had an opaque dependency alongside a `[patch.crates-io]` override or inherited patch (`opaque_unknown = true`), `jato diag` compiled Wave 1 and intermediate waves (taking up to 107 seconds on a large workspace) before `unverified_local_read` rejected a transitive read of an old target artifact and threw the wave outputs away. Separately, when a build/test plan referenced `--extern foo=…libfoo.rlib`, `live_dependency` verified `libfoo.rmeta` on disk without recording the `.rmeta` path in `verified_live_ws_deps`, causing false `compiler_read` fallbacks once `rewrite_extern_arg` switched `.rlib` to `.rmeta`.

What changed:

- Added `plans::REFRESH_AFTER` (`6 * 3600` s) and `plans::fresh_enough` in `src/plans.rs`, plus exhaustive field-by-field `same_content` and `covers_shared` checks on `CheckPlan` (`src/diag.rs`), `BuildPlan` (`src/direct_test.rs`), and `DirectTestBinding` (`src/direct_test.rs`). Same-checkout hits and misses skip rewriting unchanged keys for 6 hours instead of 1 hour; sibling worktrees skip rewriting shared `repo_key` and `rmeta_key` rows when a fresh unpinned sibling plan with no target-dir guard and no lost live `captured_inc_mark` already covers them; `DirectTestBinding` skips rewriting unchanged workspace, discovery, and repo binding keys; and zero-key updates return before encoding or taking the index write lock.
- Added `pre_wave_unverified_upstream` in `src/diag.rs` and `pre_compile_unverified_upstream` in `src/direct_test.rs` to decide `compiler_read` fallbacks before acquiring overlays, materializing CAS dependencies, or running Wave 1 whenever `has_opaque_dependency` is true and a transitive rebuilt (or CAS-shadowed) upstream crate has `!only_local_edges(name)` with either no local `--extern` path or an existing target artifact on disk. Direct `--extern` dependencies and all-local workspaces stay direct. Also recorded the `.rmeta` digest verified by `live_dependency` for `.rlib` references in `verified_live_ws_deps`, and allowed `unverified_local_read` to accept CAS-shadowed `expected_ws_rmeta` artifacts materialized into the plan's overlay when `only_local_edges` holds.
- Confirmed live `0.22.305` telemetry before starting `0.22.306`: `0` `now exists` misses across 785 live unit misses (`03:56:30Z`–`04:17Z`), and the shared 450 GiB cache trimmed smoothly in ~8 GiB steps (`478.28 -> 470.02 GB`) instead of 45–53 GB waves.

Real-workspace A/B check on a 25-crate workspace across two Git worktrees (release binary, `JATO_WHOLE_BUILDS=0`):

| check | 0.22.305 | 0.22.306 |
|---|---|---|
| Sibling worktree `wt2` first `check --workspace` (`check_plans` held time / keys per crate) | 6,605.6 ms held (3 keys/crate: `ws` + `repo` + `rmeta`) | 631.2 ms held (1 key/crate: `ws` only, ~10.5x less lock hold) |
| Warm repeat `wt2` `check --workspace` (2 runs, `check_plans` writes added) | 2,293 ms / 1,008 ms | 345 ms / 307 ms, 0 writes |
| `bench/same.py` comparing `wt2/target` (`0.22.305` vs `0.22.306`) | — | 178 / 178 files byte-identical (0 missing, 0 differing) |

Tests added:

| test | without the change | with it |
|---|---|---|
| `diag::tests::redundant_check_plan_writes_are_skipped_until_changed_or_stale` | rewrites all 3 keys on repeat and sibling worktrees | skips identical/covered writes until changed, target removed, or aged 6 h |
| `diag::tests::pre_wave_unverified_upstream_detects_opaque_and_transitive_reads_before_waves` | compiles waves before `unverified_local_read` rejects | detects transitive/opaque cases pre-wave; keeps direct `--extern` and all-local direct |
| `direct_test::tests::redundant_build_plan_writes_are_skipped_until_changed_or_stale` | rewrites ws and repo keys on repeat and sibling worktrees | skips identical/covered writes until changed, target removed, or aged 6 h |
| `repeated_check_and_test_cache_hits_skip_redundant_check_plan_writes` | rewrites plans on unit hits / bindings | 0 `check_plans` writes on warm check, test, and sibling repeats (`default`, `JATO_NOTES=0`, `JATO_STORAGE=packed`, Rust 1.89) |
| `diag_falls_back_before_compiling_waves_when_opaque_upstream_would_reject` | spawns Wave 1+ compilers before `compiler_read`, falsely rejects `.rlib` -> `.rmeta` | 0 direct `rustc` runs before `compiler_read` fallback; direct `--extern` and `.rlib` -> `.rmeta` stay `rustc-direct` |

## 2026-12-20 · Jato 0.22.305

Measured on the shared host from live `0.22.303` decision logs and `jato stats --retention`:

1. `gcc`/`as` and `clang` call `stat` on their `-o <obj>` output before creating or replacing it (`stat` + `open(O_CREAT|O_TRUNC)` when absent, `stat` + `unlink` + `open` or `stat` + `access` + `rename` when present). Every C/C++ object compiled into an empty target therefore recorded `State::RequiresAbsence` on its own `-o` path, and every C/C++ object compiled over an existing `.o` either tied its record to the old `.o` bytes (`State::File`) or failed with `tool_declined_probe` (46,233 cumulative declines on the shared host). Whenever a build script ran again in a populated target directory (`libgit2-sys`, `tract-linalg`, `zstd-sys`, `aws-lc-sys`, `olo-syntax`, `blake3`, `tree-sitter-*`, `smithay`, `libspa-sys`), unchanged objects missed with `<obj>.o now exists`: 690 misses (795.1 s) in 47 minutes of live `0.22.303` traffic (966 misses / 1,053.1 s across the full harvest). Whole builds from nothing with C objects also missed their first repeat in place for the same `State::RequiresAbsence` input, and backdated C edits ran the build script an extra time because the rewritten object record asked for its previous bytes.
2. When the 450 GiB shared cache hit its ceiling (`483.18 GB`), `evict_with_headroom` trimmed to `limit - limit / 10` (`405 GiB`), sawing off ~45–53 GB in one wave every 5 to 20 minutes under load (`482.56 -> 429.19 GB`, `473.03 -> 432.69 GB`, `455.49 -> 438.03 GB`), leaving ~22 GiB unused on average and driving 1,993 capacity eviction misses (10,216.0 s, 13.8% of miss compile time) in 47 minutes and 13,137 capacity regrets (307 GB) overall.

What changed:

- Added `tools::c_single_output` in `src/tools.rs` and `c_output` handling in `src/command.rs`. For a native tool whose executable is in `tools::c_family` (`cc`, `c++`, `gcc`, `g++`, `clang`, `clang++`, never an archiver) invoked with `-c` and a single explicit `-o <file>` (no `@` response files, not `-E`/`-M`/`-MM`/`-fsyntax-only`, not `-` or `/dev/null`), Jato omits that output path from recorded inputs only when observation confirms the command wrote a fresh single-link regular file (`written && created && !read && !updated && !executed && !exclusive_create && !appeared && link.is_none() && origin.is_none()`, prior kind `Absent` or single-link `File`, resulting single-link regular file). Any wrapper or compiler that reads `-o`, appends/updates in place, uses `O_EXCL`, or targets a symlink or hard-linked file still declines or records the exact check, and a build script that probes the object itself before invoking `cc` still observes and records that probe. Existing caches stay fully valid without an epoch bump.
- Added `cas::trim_target(limit)` in `src/cas.rs` and used it at all four publication/headroom trim sites (`3958`, `7424`, `7862`, `8637`). Small caches (`<= 10 GiB`) keep the 10% cushion (up to 1 GiB), while larger caches trim 2% capped at 8 GiB (so a 450 GiB cache trims ~8 GiB to 442 GiB instead of 45 GiB to 405 GiB, reclaiming ~18.5 GiB of usable cache capacity on average and shrinking each eviction wave ~5.6x).

Real-workspace A/B check on Jato's 84-crate workspace (40 C compilations in `zstd-sys`, `blake3`, and `libmdbx`):

| check | 0.22.304 | 0.22.305 |
|---|---|---|
| Cold `check` (empty target) -> rerun `zstd-sys`, `blake3`, `jato` build scripts in populated target (`JATO_CACHE_SCRIPTS=0`) | 5 tool hits / 35 misses (35 `now exists`), 14.68 s | 40 tool hits / 0 misses (0 `now exists`), 1.03 s |
| `bench/same.py` comparing `0.22.305` populated-rerun target vs fresh build from nothing | — | 748 / 748 files present, 0 missing/extra, 745 byte-identical (3 diffs are `jato`'s own `dep-bin-jato`, `.o`, and `.a`) |

Tests added:

| test | without the change | with it |
|---|---|---|
| `tools::tests::c_single_output_parses_compile_only_object_and_rejects_ambiguous_modes` | new | passes |
| `cas::tests::trim_target_bounds_large_cache_sawtooth_while_preserving_small_cache_cushion` | new | passes |
| `cas::tests::large_budget_trim_stops_at_bounded_target_instead_of_dropping_a_tenth` | evicts 11 entries (to 90 GiB) | evicts 3 entries (to 98 GiB) |
| `c_compiler_single_object_output_is_omitted_from_inputs_across_empty_and_populated_targets` (first whole-build repeat from nothing, populated rerun after backdated C edit, immediate repeat, corrupted `.o` overwrite, `assert_as_from_nothing`) | misses on `now exists` / re-records on first repeat | passes (default, `JATO_NOTES=0`, `JATO_STORAGE=packed`, Rust 1.89) |
| `c_compiler_output_omission_rejects_reads_updates_excl_links_and_script_probes` (read-before-write, append update, `O_EXCL`, pre-existing hard link, build-script own `exists()` check) | new | passes (default, `JATO_NOTES=0`, `JATO_STORAGE=packed`, Rust 1.89) |

## 2026-12-20 · Jato 0.22.304

Measured on the shared host over 2.4 hours of live `0.22.302` decision logs (`21:58` to `00:22 UTC`, plus the first 7 minutes of `0.22.303`):

1. `cargo clippy` compiles non-workspace dependencies and build-script C/C++/asm files with plain `rustc` and the same flags as `cargo check`/`build`/`test`, yet every dependency missed across `check` <-> `clippy` and across different `clippy -- <flags>` runs because unit recipes included rustup proxy breadcrumbs (`RUST_RECURSION_COUNT`, `RUSTUP_TOOLCHAIN_SOURCE`) and Clippy variables (`CLIPPY_ARGS`, and on Rust 1.89 `CLIPPY_TERMINAL_WIDTH`). In 2.4 hours, `no matching result` under `clippy` accounted for 8,497 Rust misses (15,609 s) and 2,436 C/C++/asm misses (2,611 s) — 18,221 s (~5.1 CPU hours) total, while also storing duplicate dependency entries in the cache.
2. Native tools (`cc`, `c++`, `nasm`) did not bind-mount `TARGET`, so `-I <OUT_DIR>`, `-o <OUT_DIR>/...`, and `LD_LIBRARY_PATH=<TARGET>/debug/deps:<TARGET>/debug` exposed the real checkout's `TARGET` path. Every C/C++ crate reading a generated header from `OUT_DIR` (`libgit2-sys`, `openh264-sys2`, `blake3`, `unrar_sys`, `tree-sitter-*`) pinned itself to `TARGET` (826 `cc` misses, ~1,400 s) or recorded `roots::ORIGINAL` on `<checkout>/target/debug` and `<OUT_DIR>`, missing once the recording checkout was deleted (657 `cc`/`c++` misses for 781 s, plus 44 `nasm` misses; 56 more `target/debug is gone` misses in the first 7 minutes of `0.22.303`).

What changed:

- `Scope::Unit` canonical recipes (`Job::keyed_env`, `RecipeEnv::Canonical`) now omit `RUST_RECURSION_COUNT` and `RUSTUP_TOOLCHAIN_SOURCE`, and for non-Clippy programs (`!is_clippy_program`) also omit `CLIPPY_ARGS` and `CLIPPY_TERMINAL_WIDTH`. `clippy-driver` keeps `CLIPPY_ARGS` and `CLIPPY_TERMINAL_WIDTH` keyed, while crates reading `option_env!("CLIPPY_ARGS")` (tracked via `rustc` dep-info) and explicit `JATO_KEY_ENV=CLIPPY_ARGS` stay separate. To avoid any cold-cache cliff on upgrade, `unit_candidates` and `search` also probe pre-0.22.304 legacy unit recipes (`RecipeEnv::LegacyOwn`, plus `RecipeEnv::LegacyCheck` for `default`/`override`/`toolchain-file` when `CLIPPY_ARGS` or `CLIPPY_TERMINAL_WIDTH` is present on a non-Clippy unit) so existing caches stay warm immediately and Clippy immediately reuses pre-0.22.304 check/build/test dependency entries.
- Enabled canonical `TARGET` bind-mounting (`Job::enable_mount`, `mount::tool_mount_safe`, `mount::rewrite_tool_arg`) for C/C++ compilers with `-ffile-prefix-map=` (`cc`, `c++`, `gcc`, `g++`, `clang`, `clang++`, adding `-ffile-prefix-map=<mp>=/proc/self/cwd/target`) and for `nasm`/`yasm` without `-g`/`-F`, rewriting target path arguments (`-o`, `-I`, `-isystem`, `-iquote`, `-idirafter`, `-include`, `-L`, NASM `-p`/`-P`, and bare target file args) and rewriting `LD_LIBRARY_PATH` to `<mp>` in `spawn_piped`. Added `mount::leaves_target` in `observe.rs` so safe in-target `../` header includes (such as `OUT_DIR/sub/../gen.h`) stay mounted while escapes and symlinks still trigger `LEFT_MOUNT`. Mounted tool runs buffer stdout/stderr (`run_piped_buffered`), demount `<mp>` back to `<real_target>` before writing to the caller (`emit_demounted`), and automatically clear outputs and retry unmounted (`TOOL_CHECK` in `session.rs`, `run_recorded`, and `RUN_OWN`) if `tool_needs_unmount` sees `LEFT_MOUNT`, any output containing `<mp>`, or capture overflow. Hardcoded literal absolute `#include` paths outside `<mp>` remain absolute inputs and still pin/invalidate; stdin pipes (`-`, `/dev/stdin`) and raw-path-emitting flags (`-E`, `-M*`, `-save-temps`, `--coverage`, `-gsplit-dwarf`) stay unmounted.

Real-workspace A/B check on Jato's 84-crate workspace (including 40 C files in `zstd-sys`, `blake3`, and `libmdbx`):

| check | 0.22.303 | 0.22.304 |
|---|---|---|
| `check` -> `clippy` (separate targets) | 0 Rust hits / 84 misses, 1 C hit / 39 misses (28.30 s) | 80 Rust hits / 4 misses, 37 C hits / 3 misses (26.38 s) |
| `clippy` -> `clippy -- -W clippy::all` (separate targets) | 0 Rust hits / 84 misses, 1 C hit / 39 misses (31.33 s) | 80 Rust hits / 4 misses, 40 C hits / 0 misses (14.71 s) |
| `0.22.303`-seeded `check` cache -> `0.22.304 check` | — | 81 Rust hits / 3 misses, 40 C hits / 0 misses (17.33 s; zero cache cliff) |
| `0.22.303`-seeded `check` cache -> `0.22.304 clippy` | — | 80 Rust hits / 4 misses, 37 C hits / 3 misses (31.73 s; immediate reuse of pre-304 check deps) |
| `check` in `c1`, delete `c1`, `check` in `c2` (40 C files) | 81 Rust hits / 3 misses, 33 C hits / 7 misses (7 `target/debug is gone`, 9.19 s) | 81 Rust hits / 3 misses, 40 C hits / 0 misses (0 `target/debug is gone`, 0 target pins, 7.25 s) |
| `bench/same.py` comparing `0.22.304` `c2` target vs fresh build from nothing | — | 748 / 748 files present, 0 missing/extra, 745 byte-identical (3 diffs are `jato`'s own `dep-bin-jato`, `.o`, and `.a`) |

Tests added:

| test | without the change | with it |
|---|---|---|
| `mount::tests::tool_mount_rewrites_safe_target_args_and_rejects_raw_path_flags` | new | passes |
| `command::tests::plain_unit_recipes_omit_clippy_and_rustup_breadcrumbs_with_legacy_fallback` | new | passes |
| `command::tests::legacy_pre_304_unit_records_are_reused_by_check_and_clippy` | new | passes |
| `plain_dependencies_and_tools_share_results_between_check_and_clippy` (`check` <-> `clippy` <-> `clippy -- -W`, `option_env!("CLIPPY_ARGS")`, `JATO_KEY_ENV=CLIPPY_ARGS`, `cc` dep) | misses across `check` and `clippy` | passes (default, `JATO_NOTES=0`, `JATO_STORAGE=packed`, Rust 1.89) |
| `cc_with_generated_out_dir_headers_shares_results_after_checkout_deletion` (`cc -g -Wall`, `OUT_DIR/sub/../gen.h`, stderr demounting, deleted first checkout, `nasm -P`, whole + unwatched) | misses (`tied to .../target` / `target/debug is gone`) | passes (default, `JATO_NOTES=0`, `JATO_STORAGE=packed`, Rust 1.89) |
| `cc_target_mount_retries_unmounted_on_escape_and_preserves_literal_absolute_includes` (escaping `../..` retry, literal `#include` failure after deletion, pipe-fed `cc`, `-MD -MF`) | new | passes (default, `JATO_NOTES=0`, `JATO_STORAGE=packed`, Rust 1.89) |

Not changed here: `scripts_cache` stays separate by `CLIPPY_ARGS` because build scripts can read arbitrary environment variables without dep-info; `nasm -g` (`rav1d`) stays unmounted because NASM 3.02 lacks `-ffile-prefix-map` and embeds debug paths into `.o`.

## 2026-12-19 · Jato 0.22.303

Measured on the shared host across 3 hours of decision logs (`18:10` to `21:07 UTC`, plus the first 10 minutes of `0.22.302` after `21:58 UTC`):

1. Compilers and linkers (`cc`, `c++`, and `rustc` invoking `cc` to link binaries, proc-macros, and build scripts) check `TMPDIR`, create and unlink scratch files (`ccXXXXXX.s`, `ccXXXXXX.res`, `ccXXXXXX.cdtor.*`), and `cc1`/`cc1plus` call `readlink` on `TMPDIR` and its ancestors. Every recorded unit therefore depended on the recording agent's ephemeral `TMPDIR` directory existing on disk. Once an agent retired and removed its `TMPDIR`, later builds missed with `<old-tmpdir> is gone`: 507 misses (`~494 s`) in 3 hours and 2,432 misses in a single 10-minute `olo-prepush` / `olo-main` burst after `21:58 UTC`.
2. Plain `rustc` compilations that load a procedural macro record `CARGO_PRIMARY_PACKAGE` (`"1"` vs unset) speculatively because a macro could read it without rustc emitting it in dep-info. Switching between `-p pkg`, `--workspace`, `check`, and `test` missed on crates whose macros do not read `CARGO_PRIMARY_PACKAGE`: 5,506 s (~1.5 hours of CPU) across 162 misses in 3 hours (108 same-checkout misses for 2,992 s and 54 cross-checkout misses for 2,514 s, concentrated in `shiftup_loops`, `shiftup_server`, `olo_rex_link`, `olo_xdg`, and `olo_protocol`).

What changed:

- Added `scratch_tmpdir` in `src/command.rs` for `Scope::Unit` compilers and native tools. When `TMPDIR` is a clean absolute path outside `WORK` and `TARGET` (and not an ancestor of them), is not named in arguments or in `manifest.env`/`JATO_KEY_ENV`, is an unmodified, unlisted, non-symlink directory, has at least one ephemeral created-and-removed descendant absent at exit, and every observed descendant under it is either an ephemeral created-and-removed entry or an absent path strictly inside an ephemeral created-and-removed scratch directory (as Rust 1.89's linker probes `rustcXXXXXX/raw-dylibs/lib*.so`), Jato drops `TMPDIR` and its strict unlisted non-symlink ancestors from `manifest.inputs` before workspace-twin generation. Any actual read, listing, probe, argument mention, or environment watch keeps `TMPDIR` as a normal input.
- Added `CARGO_PRIMARY_PACKAGE` invariance proofs for plain `rustc` (`Scope::Unit`, excluding tools, Clippy, `JATO_KEY_ENV=CARGO_PRIMARY_PACKAGE`, non-standard values, and `JATO_SHARE_PRIMARY=0`). Also omitted empty `CARGO_SBOM_PATH=""` from `Scope::Unit` recipes because Cargo 1.89 exports it empty only on primary packages (newer Cargo removed it). When an opposite-primary candidate holds on all other conditions (`Manifest::holds_but_for_primary` at the same location or on a portable `WORK_AT` record, or `Manifest::holds_but_for_its_place` across checkouts) and the new run produces identical `manifest.detail` (exit code plus marked stdout/stderr) and identical `primary_made` (`Raw` outputs in `TARGET` via `made_alike()`, excluding split-debuginfo programs) without `rustc` reporting `CARGO_PRIMARY_PACKAGE` in dep-info (`explicit_primary`), Jato stamps `JATO_PRIMARY_ALIKE="either"` (`PRIMARY_ALIKE`) onto the manifest. If a told run matched an existing portable `WORK_AT` record, it also promotes a copy of that portable record with `PRIMARY_ALIKE` via `Store::commit_beside`. On a cross-primary hit, `search()` restates `CARGO_PRIMARY_PACKAGE` in `manifest.env` to the caller's actual value so `Parts::absorb` and `diag` record the caller's selection accurately, while `Parts::absorb` and `overlay.rs` omit `PRIMARY_ALIKE`. Recipes on modern Cargo are unchanged, earlier Jato versions skip `PRIMARY_ALIKE` records cleanly, and `JATO_SHARE_PRIMARY=0` turns sharing off.

Real-workspace A/B check (`0.22.302` vs `0.22.303`):

| check | 0.22.302 | 0.22.303 |
|---|---|---|
| Jato 84-crate workspace (`40` C files), build under `TMPDIR=agent1-tmp`, delete `agent1-tmp`, rebuild in fresh target under `TMPDIR=agent2-tmp` | 60 hits / 64 misses (1 C hit / 39 C misses, 61 `agent1-tmp is gone`), 19.61 s | 121 hits / 3 misses (40 C hits / 0 C misses, 0 `agent1-tmp is gone`), 11.08 s |
| Proc-macro library `leaf`, same checkout across targets (`build -p leaf` -> `build -p app` -> `build -p leaf`) | `MISS -> MISS -> MISS` | `MISS -> PROVED -> HIT` |
| Proc-macro library `leaf`, 3 checkouts (`c1 check -p leaf` -> `c2 check -p app` -> `c3 check -p leaf` -> `c3 check -p app`) | `MISS -> MISS -> MISS -> MISS(primary)` | `MISS -> PROVED (WORK_AT + PRIMARY_ALIKE) -> HIT -> HIT` |
| `bench/same.py` comparing `c3` `build -p app` target (with cross-primary hit) vs fresh build from nothing | — | 28 / 28 files present, 0 missing/extra, 25 byte-identical (3 `.d`/`.rlib` diffs from CGU/path names) |

Tests added:

| test | without the change | with it |
|---|---|---|
| `command::tests::ephemeral_tmpdir_is_excluded_only_for_pure_scratch_use` | new | passes |
| `manifest::tests::a_primary_package_result_is_shared_only_when_proved_alike` | new | passes |
| `ephemeral_tmpdir_removal_does_not_cause_compiler_misses` (`cc`, `build_script_build`, proc-macro, binary, whole build) | misses on `<agent1-tmp> is gone` | passes (default, `JATO_NOTES=0`, `JATO_STORAGE=packed`, Rust 1.89) |
| `tmpdir_inputs_still_miss_when_read_listed_or_watched` (`-I $TMPDIR`, `option_env!("TMPDIR")`, proc-macro probing/listing `TMPDIR`) | new | passes |
| `proc_macro_crates_prove_and_share_results_across_primary_package` (same checkout, `RUSTC_WRAPPER=jato`, whole builds, `JATO_SHARE_PRIMARY=0`, cross-checkout combined `WORK_AT` + `PRIMARY_ALIKE`, portable `WORK_AT` `commit_beside` promotion) | misses across `CARGO_PRIMARY_PACKAGE` | passes (default, `JATO_NOTES=0`, `JATO_STORAGE=packed`, `JATO_TEST_NIGHTLY`, Rust 1.89) |
| `primary_package_sharing_stays_separate_when_outputs_warnings_or_env_differ` (code branch, stderr warning branch, `option_env!("CARGO_PRIMARY_PACKAGE")`, `clippy --no-deps`) | new | passes |

Not changed here: `scripts_cache` and `tests_cache` keep `TMPDIR` in their recipes because build scripts and tests are arbitrary executables; `clippy-driver` keeps `CARGO_PRIMARY_PACKAGE` separate; split-debuginfo executables stay unproved for `PRIMARY_ALIKE` until their deterministic comparison is added.

## 2026-12-19 · Jato 0.22.302

Measured on the shared host across two non-overlapping windows of decision logs (`00:46` to `10:46 UTC` and `18:10` to `21:07 UTC`, roughly 13 hours total):

1. Processes under `umask 0077` (Claude Code subshells and the nightly checkout) and processes under `umask 0022` (Antigravity and daemon jobs) shared no compiler results because the process mask is hashed into every recipe. In those 13 hours, one nightly checkout running under `0077` recorded 7,545 `no matching result` misses costing 5,512 s (1 h 32 min) of compilation time. Checking `rustc` (1.100 and 1.89, libraries, proc-macros, binaries, `clippy-driver`, `split-debuginfo=unpacked`, `ld.bfd` and `ld.mold`) and `cc`/`gcc`/`clang`/`as` across `0022`, `0077`, `0002`, and `0027` confirmed that output bytes are identical and every output mode follows `0666` or `0777` less the process mask.
2. Cargo and `rustc` add and remove hard links on library `.rmeta` files in the target directory while dependent crates compile. Across the same 13 hours of host logs, all 644 hard-link count misses were target `.rmeta` files, costing 6,645 s (1 h 51 min) of compilation time. The existing 31 ms retry check had succeeded on only 19 of 453 checked cases (`4.2%`, 13.4 s spent sleeping) because pipelined builds hold upstream links for seconds.

What changed:

- Compiler units (`Scope::Unit`, excluding archivers via `Job::is_archiver` and masks that clear owner bits via `valid_shared_umask`) now look up candidates under other masks after checking the caller's own mask: the common masks `0022`, `0077`, `0002`, and `0027`, plus any uncommon valid mask stored in a 64-bit mask under `AUX_KIND_PROBE` (`b"umasks"`, written only for uncommon masks). Candidates from other masks are checked newest-first and coalesced across concurrent builds under mask `0`. Before evaluating or restoring a cross-umask candidate, every recorded output mode is verified to equal `0666` or `0777` less the recording mask (with no special bits) and translated to the caller's mask while preserving Jato's high flag bits (`Output::remap_mode_for_umask`, `Manifest::remap_outputs_for_umask`). Any output with custom permissions keeps that candidate separate. Build scripts, tests, whole builds, and archivers remain separate by mask. Recipes are unchanged so existing caches work immediately, and `JATO_SHARE_UMASK=0` turns cross-umask sharing off.
- For a compiler (`Here::compiler`), a regular `.rmeta` file owned by the caller in the target directory (including `ORIGINAL` inputs whose path lies inside the target directory without `..`, via `effective_root`) is compared without its hard-link count (`same_links`, `is_target_metadata`), and the 31 ms retry path is removed. Any other file, and everything a build script, test, or whole build examined, still compares exact link counts. Before a whole build or build script absorbs a compiler hit, `Manifest::with_the_modes_here` restates both permissions and target `.rmeta` link counts to what is on disk so all parts of a build agree and whole builds keep exact link-count checks.

Real-workspace A/B check on Jato's own 84-crate workspace (with proc-macros and 40 C compilations for `libmdbx`, `zstd`, and `blake3`):

| check | 0.22.301 | 0.22.302 |
|---|---|---|
| `0022` cold -> `0077` warm | 0 Rust hits / 84 misses, 1 C hit / 39 misses (50.8 s) | 81 Rust hits / 3 misses (2 failing probes + target-pinned `jato`), 40 C hits / 0 misses (28.0 s); empty-target `0077` whole replay in 0.10 s |
| `0077` cold -> `0022` warm | not shared | 81 Rust hits / 3 misses, 40 C hits / 0 misses; `0755` binary, 0 leaked bits |
| `0077` built from `0022` cache vs fresh `0077` build (`bench/same.py`) | — | 797 / 797 files present, 0 permission diffs across all 797 files, 794 byte-identical (the 3 diffs are `jato`'s own build-script `.o`/`.a` and `dep-bin-jato`) |
| extra hard link on `libleaf.rmeta` before checking `app` | misses (`the hard-link count of ...rmeta changed`) | hits (0 misses) |

Tests added or updated:

| test | without the change | with it |
|---|---|---|
| `manifest::tests::output_modes_remap_across_umasks_when_standard` | new | passes |
| `command::tests::extra_umasks_are_remembered_and_archivers_stay_separate` | new | passes |
| `manifest::tests::target_metadata_link_count_varies_for_compilers_and_holds_strict_for_builds` | compiler rejects link count change | passes |
| `compilers_share_results_across_process_umasks` (`0022`/`0077`/`0002`/`0027`/`0007`, `RUSTC_WRAPPER`, `JATO_SHARE_UMASK=0`, `0177`, `ar` member modes) | misses across masks | passes (default, `JATO_NOTES=0`, `JATO_STORAGE=packed`, Rust 1.89) |
| `a_compiler_with_custom_output_mode_is_not_shared_across_umasks` | new | passes |
| `compilers_share_across_umasks_with_place_proof_and_split_debuginfo` | misses across masks | passes |
| `a_librarys_metadata_link_count_does_not_cost_a_compiler_hit` | misses on persistent extra `.rmeta` link | passes |

Not changed here: whole builds, build scripts, and tests remain separate by process umask; the 24-variant per-recipe cap stays as is while `0.22.301`'s `_regrets_newer` counters accumulate a full day of data (`31` hits / `295 s` in the first hour).

## 2026-12-19 · Jato 0.22.301

Measured on the shared host, reading only what Jato keeps of itself, after a day of 0.22.290 to 0.22.300: in thirteen hours 4,675 results were given up for room and made again from the same inputs, 3,666 of them with the same bytes. That is 4 h 9 min of compilation done twice and 111 GiB written twice, between 4 and 27 minutes of work in each hour. About one result in ten that was given up was made again.

Two things were wrong with what the cache learned.

1. It knew a class of records by its uses alone: how many of its records were wanted again for each one stored. A crate of a workspace under edit stores a result a minute, in every worktree, and uses one in forty of them again. By that measure its results were worth the least there is (a quarter of an ordinary result, the floor), so they went within minutes of being made, while the worktree that made them was about to ask for them from another target directory. Of the results those command lines gave up, two in three were made again. The eight most mistaken command lines:

| command line’s output | stored | used again | given up | made again | kept, against an ordinary result: before | now |
|---|---|---|---|---|---|---|
| a core library | 709 | 18 | 134 | 87 | 0.26 | 6.1 |
| a migrations library | 668 | 14 | 175 | 86 | 0.26 | 4.7 |
| a telemetry library | 714 | 20 | 144 | 83 | 0.25 | 5.5 |
| a library of the application | 717 | 17 | 137 | 83 | 0.25 | 5.8 |
| another | 746 | 20 | 149 | 79 | 0.25 | 5.0 |
| a worker library | 166 | 13 | 134 | 51 | 0.66 | 3.6 |
| a database library | 787 | 27 | 60 | 41 | 0.25 | 6.2 |
| a test program’s list of sources | 132 | 2 | 85 | 35 | 0.48 | 3.8 |

   The last column is the new measure on the same rows, computed outside Jato from `jato stats --retention --json`. Counts fade by half in three days, which is why they are not whole.

2. A command line keeps at most 24 results, fewer where they are large, and the one used longest ago goes for the newest. Those removals left no trace. In 19 hours 15,375 compiler results went that way, 2,482 GB, beside 41,297 that went for room, 1,243 GB: more than a quarter of the results removed and two thirds of the bytes, and nothing said how many of them were made again. Until a day before, hardly any had gone that way (17,260 in the life of the cache). Why the limit began to bind then is not established.

What changed:

- A class is expected to be used by the larger of two measures (`Baseline::keep`): its uses for each record stored, as before, and the share of the records it gave up that were made again, each against the same number for all records. The second needs sixteen removals in the cache before it says anything, and is drawn toward the kind’s share and then toward everybody’s by four records’ worth, as the first is. The report and the choice go by one function.
- A record that goes for a newer one of its command line leaves a ghost (`retain::superseded`, from `Links::trim_recipe_variants` where the publisher says when, `PendingLinks::remembering`). The ghost is marked in the high bit of the byte that holds its kind, which no Jato read before. Made again, it counts as a mistake like any other and on its own (`_regrets_newer`, `_regret_newer_ms`), and `jato stats` says how many there were and what they cost. Saved state leaves no ghost.
- `jato why` says when a result that was just stored is one the cache had held: how long ago it gave it up, for room or for a newer result, and whether the same bytes came out. Until now a miss for a result that had been given up read `no matching result in this cache`, like a command nobody had run.

No row an earlier Jato reads has changed, and no recipe. Old and new share a cache.

**A second mask in one target directory.** Found while looking at what the two populations of this host share: processes under `umask 022` and under `077` build side by side (11 and 17 of the Jato processes at one moment), and one worktree’s decision file showed the refusal below. A build script’s output directory that a compiler is told to search is recorded as a listing that the build’s own files answer for, and is made anew wherever the build is put back, under the mask of whoever asks. So Jato recorded such a build only where the directory’s mode was exactly what the command’s own mask gives, and a check under `077` in a target where a build under `022` had run the script was not stored: `a compiler listed an uncertain output directory`. Every later check there compiled its own crates again. Reproduced with a crate whose build script compiles C, three commands in one target: build under 022, build under 077, check under 077.

Such a directory is now compared by what its owner may do (`same_directory_mode`), for a recorded build as for a compiler, and recorded where its mode is one that making a directory gives its owner under any mask (`as_its_owner_made_it`). The directory holds nothing but what the build wrote, the record keeps no mode for it that restoring would reproduce, and a compiler goes by its names. The refusal says which of its four conditions it met.

| test | without the change | with it |
|---|---|---|
| `retain::tests::a_command_line_is_kept_for_what_giving_its_records_up_has_cost` | fails: kept 1.21 times an ordinary record, by uses alone | passes |
| `retain::tests::a_record_that_goes_for_a_newer_one_is_remembered` | no ghost | passes |
| `cas::tests::a_result_that_went_for_newer_ones_and_is_made_again_says_so` | nothing to say | passes |
| `a_command_under_another_mask_is_recorded_in_a_target_the_first_made` (end to end, three process masks) | fails: the check under 077 is not stored | passes |

Not reached, each with what was measured:

- Whether 24 results to a command line are too few. The new counters say how many of the results that went for a newer one are made again and what that costs. Decide from them.
- The mask is part of every recipe, so the two populations share no result at all. Their compiled bytes are the same and stored once, but each compiles everything the other has. A nightly checkout that builds under `077` beside worktrees under `022` had no matching result for a third of its compile time after misses. How much of that the mask explains is not measured.
- The first repeat of a build from nothing whose build script compiles C is not answered: its record says the object’s name was free, the target holds the object, the build goes on in place with nothing to compile and is recorded again. The third run is answered. Older than 0.22.290.
- A third of an hour’s compile time after misses went to one clippy of a main checkout with a release build for another machine inside it: 2,717 compilations with `no matching result`, 5,290 s of work. The count of results made again rose by 471 on the whole host in those twenty minutes. Of the rest nothing is known, which is what the new line in `jato why` is for.
- `CARGO_PRIMARY_PACKAGE` kept 13% of the compile time after misses apart (181 of 1,366 s in 45 minutes), `jato diag` went to Cargo four times in five (4,258 of 5,369), once after 107 seconds of its own work, and recorded builds alone hold 142 GB of files whose compiler results are gone.

## 2026-12-19 · Jato 0.22.300

One test of the default suite failed while 0.22.299 was qualified and passed when the suite ran again: the second checkout of `a_checkouts_crates_that_run_a_macro_are_shared_between_checkouts` found no result for six commands that the first checkout had stored under the same recipes between 0.7 and 3.3 seconds before, and found the results of seven others. The same had been seen twice before, once under Clippy on Rust 1.89 and once in another test while 0.22.298 was qualified, and each time the build was right and only not shared. This time the log was kept.

What it showed: of the first build’s four compilers of one wave, each of which had waited 2.5 seconds before its lookup, three had stored results that were lost and one a result that was there, as was everything stored after that wave; everything stored before it was lost. No record had been evicted, trimmed or retired, and the stray sweep takes objects, not records. That fits four processes that each put the index aside and started another: the records of three went into indexes that were put aside in turn, and the fourth’s index stayed. The test’s cache was gone by then, so the files were not seen.

The cause is three things in a row.

1. libmdbx keeps two mutexes in the index’s lock file. The last process to close an index destroys them, and truncates the file only if every commit is steady. Jato closes without a sync, so the file nearly always stays, with the mutexes gone.
2. A process that opens the index while another closes it waits for the first byte of the lock file. When the close ends, every process that waited is let in. One alone takes the file for itself and makes the mutexes anew. Two or more each find the other there and go on beside each other, and nobody makes them: a truncated file would have told them, a kept one does not. Every transaction of theirs is then refused (`EINVAL` from `pthread_mutex_lock`, `MDBX_PANIC` after it) until all of them have closed at one moment.
3. Jato counted `MDBX_PANIC` as damage to the index, moved the index to `damaged-<time>` and started an empty one, without a word. Processes that had the old file open went on writing to it.

So the whole index was lost for what was wrong with two handles. It takes a moment in which nobody has the cache open and two processes that arrive in it: compilers that Cargo starts together as the command before ends, under a Cargo that only starts the wrapper, where every compiler opens the cache twice (once to ask what is known of the compiler, once to look its command up). The cache this host builds with shows no `damaged-*` file: something there nearly always has the index open.

| | 0.22.299 | 0.22.300 |
|---|---|---|
| two to four processes held at the lock file’s first byte until the last user has closed (the new test) | fails in its first round: what the first process stored is not there | passes; nobody comes back after a close of this Jato, all of them after one as an earlier Jato made it |
| eight processes in two waves that open, look, close, open again and write, 400 rounds a run | 159 of 240 runs had a round in which a process could not use the index, about one round in 350 | 0 of 120 runs |
| six processes that open once and write, 5,000 rounds a run | 2 of 12 runs | not run |

What changed:

- The lock file keeps its mutexes where the last close leaves it in place (`JATO_MDBX_LOCKS_OUTLIVE_AN_UNSTEADY_CLOSE` in `lck_destroy`). Nobody holds either at that moment, whoever takes the file for itself makes both anew as before, and whoever joins it finds them usable. A joiner clears the hint that says the last user went in good order, so that only a last close in good order leaves one.
- A process that opens an index to share it starts one read transaction before anybody is given the handle. Where the mutexes are not there, as an earlier Jato leaves them, it closes the index and comes back after a wait no two processes share (`Env::open_mode`, `LOCKLESS_TRIES`, `apart`).
- `MDBX_PANIC` is no damage to an index (`jato_mdbx_is_corrupted`). Where an index is put aside for damage to its file, one process at a time decides and only an index that is damaged still when opened again goes (`locks/aside.lock`), and `damaged-<time>.why` says what was found.

Not reached: a process of an earlier Jato can still put the index aside, for as long as one runs on a cache. `damaged-*` files are not removed. A lock file of another format would still have the index put aside, which cannot happen while every Jato on a cache is built with the same libmdbx.

## 2026-12-19 · Jato 0.22.299

0.22.298 tried each crate again that had been compiled where it is for good, and one of the three that were asked about came back with a reason: the metadata of `shiftup-core` was “not what a compiler made of the same sources in another checkout”. Its lead had said that the crate has no build script, no `env!`, no `file!()` and no included file, and named its macros: four derives and one call of `tracing::warn!`. Every crate above it reads that metadata, so none of them could be shared either; in the ninety minutes before, the compilations that followed from it were 324 s of 3,475 s compiled after a miss on this host.

The cause is in the compiler and has nothing to do with where a checkout is. With Cargo alone, Rust 1.100.1, one target directory and one workspace, a library’s metadata after an edit is not what the same source makes from nothing:

| library | edits whose metadata differed from a compilation from nothing |
|---|---|
| twelve modules deriving with `serde`, `utoipa`, `sqlx` and `thiserror` and calling `tracing::warn!`, `cargo check` | 7 of 8 |
| the same, `cargo build` | 7 of 8, and 9 of 10 in another run |
| plain structs; built-in derives; `serde` alone; `thiserror` alone; generic functions; `#[inline]` functions | 0 of 6 each |
| `tracing::warn!` alone | 5 of 6 |
| a `macro_rules!` macro of another crate in the workspace that calls a second one, which declares a static | 3 to 5 of 6, with one module, two, four and twelve |
| a derive of a procedural macro in the workspace alone | 0 of 8 |

The smallest edit that does it adds a statement with one more call of such a macro. Taking one away, or changing a value, does not. The metadata then differs in length, by ten bytes in the smallest case and by 32 to 150 in the larger ones. Compiled again from the state it left, with nothing changed, the library’s metadata is the same every time (0 of 16), and two compilations from nothing agree. The pinned nightly (1.102) does the same; Rust 1.89 does not, for the smallest edit. I did not look for the place in rustc. So two checkouts that come to the same sources by different edits make different metadata, neither is wrong, and a comparison between them fails for nearly every crate that logs.

Jato measured a crate of a checkout by exactly that comparison. Now a compiler that was shown its workspace elsewhere and made something else than the other checkout’s, with nothing else against it, has what it made recorded before it is taken away, under a name for the place that no command asks by. It runs again where its workspace is, as it did before, from the state the first run saved. If the record of that run holds the first run’s metadata and programs byte for byte, the compiler went by neither the place nor the checkout: the first run’s record is stored again under the place’s name alone and is every checkout’s. That is the evidence the comparison with another checkout gave, two compilers at two unlike names making the same, with one difference: the second compiler starts from what the first kept. It rests on rustc running every macro again in every session, which I checked for a macro called like a function, a derive and an attribute on 1.89, 1.100.1 and the nightly (each ran once per compilation, four times in four), and which the suite now holds to: the three kinds each make a number of where their package is, the first run is kept, the second differs, and every checkout’s program prints its own number.

Four checkouts of a library that uses such a macro and a derive, with a library above it and a program, built with the installed 0.22.298 and with this change, each on a cache of its own. The first compiles from nothing, the second compiles another source first and comes to the same one by an edit, the third and fourth compile from nothing.

| | 0.22.298 | 0.22.299 |
|---|---|---|
| second checkout | library compiled twice, tied, remembered for a day; the two above compiled | library compiled twice, its first run every checkout’s; the two above compiled |
| third | library compiled, told at once; the two above measured by the first checkout’s, the same | library answered; the two above measured by the second’s, the same |
| fourth | library compiled again; the two above answered | nothing compiled |

Under 0.22.298 the two crates above were shared in the end only because the third and fourth checkout compiled the library from nothing, as the first had, and so read the same metadata. A checkout that comes to it by an edit reads its own and compiles them, as the second did, and that is what worktrees in use do. The table is a workspace of five small crates; the test runs it as units, in a whole build and under a Cargo that only starts the wrapper, for a build and a check. What the change does to the compile time on this host is not measured yet: it needs the release in use.

0.22.298 remembers for a day each command whose compiler made something else than another checkout’s. Left alone, the change would have reached those a day late. What is remembered now says what the second run was like, or that none was compared, and a memory of that difference which says neither is not in force: the command is measured once more, and what is found is written over it. It costs each such command one more compilation where the crate does make something of its place.

In the first hour of 0.22.298 on this host (15:02 to 16:04 UTC, 24 of Jato’s logs) 17 compilations were measured by another checkout’s result and 10 came out the same; 77 compilations ran a second time for any reason, the target directory’s included. The compilers that ran after a miss took 1,809 s. 819 s of that followed a source that differed from every recorded one, which no cache answers, and 195 s (11%) followed metadata or an archive of a library below that differed from another checkout’s: that is the most this change can take away there, and less where the library below was itself edited.

A second run under a supervisor that only holds the cache now takes up the state the first run saved, where the first run is kept: the process that ran the compiler hands over what the compiler said and what was seen of it before it takes the files away, which is also the word the supervisor needed to restate the state.

Three lines were added before the cause was known, and found it. A measured compilation that differs says how the sizes compare (“3517 bytes here, 3507 there”). A second run says whether it came out as the other checkout’s compiler had, as its own first run had, or as neither. And where a compiler could have been measured by a result of the same command that was of other inputs, the log says which input.

`a_library_made_otherwise_after_an_edit_is_every_checkouts_once_its_second_run_agrees` covers the four checkouts in the three modes; it expects the second run on Rust 1.100 and later and the plain comparison on 1.89. `a_first_run_is_not_kept_where_that_is_turned_off` covers `JATO_LOOK_TWICE=0`, and then a checkout without it that is measured once more over what was remembered and a fifth that is answered. `what_was_remembered_before_second_runs_is_measured_once_and_not_every_time` covers the other outcome: a library that does make a number of where it is, remembered as an earlier Jato would, measured once more, found out by its two runs, and compiled where it is at once in the next checkout for two days. `a_number_a_macro_makes_of_where_a_library_is_is_right_in_every_checkout` now runs for the three kinds of macro, and `a_library_that_is_another_only_where_it_is_shown_elsewhere_says_so` covers a crate that is the same in every checkout and another thing only where it is shown elsewhere. Unit tests cover the record stored beside the kept one and the kept one taken away, and the word after the place’s name.

One test of the suite failed once on Rust 1.89 while 0.22.298 was qualified, and passed when the suite was run again on the same tree: the third worktree of `crates_that_run_a_macro_are_shared_between_worktrees_of_a_repository` compiled one crate that should have been answered. What it built was right. 468 further runs of the test and six of the 91 tests around it did not show it again, and I do not know the cause.

Not reached: a crate above a library that was believed here is compiled once, told, and the next checkout measures it, so a whole workspace is shared from the fourth checkout on where it could be from the third. The record of the second run is kept beside the first run’s and holds an archive of the same objects under other names.

## 2026-12-19 · Jato 0.22.298

This release carries what was written up as 0.22.297 below, which was never published on its own. Its suites passed on the kernel observer and on packed storage and failed one test each in the other two, for the tests’ sake: one expected, on Rust 1.89, a line only the nightly compiler prints, and one read Cargo's `Checking` lines from the stream Jato's log lines were written to, where a line of the one landed in the middle of a line of the other (`follow` now keeps the log in a file).

Two more things kept a checkout’s crates from being shared after 0.22.291 to 0.22.296 made them shareable, and both were found by asking why three crates of a large workspace were still compiled in every worktree. Its lead confirmed that none of their sources asks where it is.

A result is a measure only while its checkout stands still. A compiler that is told where its workspace is, and loads a macro, asks for the real name of its source, and is given every library below by a full name. Jato keeps each such file twice in the result: by its place in the workspace or the target directory, and by the name it had (`ORIGINAL`). The lookup that asks whether another checkout compiled the same sources compared both, the second against the other checkout as it is now. So the result of a worktree that was deleted after its build measured nobody, and neither did one whose crate root was edited afterwards: the next worktree with those sources was told, compiled for itself, and left a result that was tied in turn. Where a worktree is made for a change and removed when the change lands, the next checkout with those sources had nothing to be measured by. Such an input is now passed over where the result says the same file by its place and says where it was made (`Manifest::restated_where_made`): the sources here are compared at their places, and the compiler here is measured by what the other one made, byte for byte, as before.

A crate that once had to be compiled where it is stayed there for good. Jato remembers a command whose measured compilation had to be made again, so that it is not compiled twice every time. For a crate that loads a macro the memory was written again every day it was used and never lapsed, and it said nothing of why. What made the second run necessary can be gone: a source that was edited, a macro of another version, and every rule the last seven releases changed. It is now kept for a day, twice as long each time the command is found out again, and a week at most; then one compilation is kept from its directory once more. Where nothing is there to measure it by it is told and nothing is lost, and where it comes out the same the crate is every checkout’s from then on. The memory holds the reason, which `jato why` and the log give with it, and is kept under a new name: what an earlier Jato remembered was found under rules that no longer hold, and is found out once more.

Qualified by `a_result_measures_another_checkout_whatever_became_of_its_own` (a first checkout edited, its library below made again, and deleted, each before a second one compiles what it had: measured and the same, a third answered; the edited and the deleted one fail without the change) and `a_command_compiled_where_it_is_is_kept_from_that_once_more_after_a_while` (told at once for a day with the reason, kept from it once more after that, every checkout’s afterwards, and a crate that goes on saying where it is found out once and left alone for two days), with unit tests of the schedule, the record and the inputs that are passed over.

An edit taken back was compiled again where each object keeps its debugging information in a file of its own (`split-debuginfo = "unpacked"`). rustc removes the name of such a file before it links the file there, and the observer records an attempted removal of a free name as a name that had to be free. The files are named for the run that made them and nothing takes them away, so they were still there when the sources were the first ones again, and the result that would have put exactly those files back was turned down for it: `…rcgu.dwo now exists (a build script found the name free and went by that)`, 24 of 28 such misses on this host since 06:00 UTC. The same held for a branch switched back to and for any target directory a result had been put back in before. A recorded build was not affected: it holds where its own file stands. A compiler’s result now holds over a regular file under the name of a codegen unit’s debugging information that the result itself writes (`Manifest::takes_the_place_of_a_unit_file`), for a compiler alone and for no other name. Qualified by `an_edit_taken_back_is_answered_where_each_object_keeps_its_debugging_information` as units, in a whole build and under a Cargo that only starts the wrapper, on Rust 1.89 too: an edit, its undo and the edit again, both answered with every archive, metadata and debug file as the first compilation left it, and a build recorded whole out of such answers that is put back in place and leaves the same files in an empty target. As units it fails without the change. The test found something else on the way: Cargo reads the list of sources it keeps beside a library or a program (`target/debug/lib<name>.d`) and on some runs leaves the file alone and on others writes the same bytes again: six of thirteen runs of this test left it, with the same sources and the same file each time. A build recorded in a target directory that already holds the file is then one that went by it, and is put back only where it was made. Nothing is wrong with such a record, but a new worktree gets nothing from it; it is in TODO.

Not reached: the misses for a library’s metadata that had another number of names when it was read (2.1% of the compile time after misses on this host since 06:00 UTC) are next.

## 2026-12-19 · Jato 0.22.297 (published as part of 0.22.298)

Sharing a checkout’s crates has a price that the last six releases left standing. A crate that may run code not the compiler’s is compiled under two command lines: one where the compiler is told where the workspace is, and one where it is shown the workspace at a place every checkout has, to be measured by what another checkout made. The two differ in the name of the workspace, in `--remap-path-prefix` and in every path below it. rustc writes eight bytes for its options at the head of the state it saves and turns down state that carries others. So a worktree whose crates were measured, which is every worktree but the first from 0.22.291 on, compiled each crate from nothing at its first edit: the edit makes sources nobody compiled, the compiler is told, and the state on disk was saved by the one that was shown. The reverse cost the same: a checkout that had compiled its own sources and then took another’s was measured without its state.

State from another checkout has been handed on since long before with the option bytes of the command that takes it, learned by having the compiler compile a crate of one line twice. Everything else in the state names files by their aliases, and the compiler checks every result in it against the sources before it uses one. The state a checkout saved itself under its other command line is the same case with less in it: only the name of the workspace differs. So before a compiler of such a crate runs, the newest finished state in its directory is looked at. Where it carries exactly the bytes the compiler writes for this command line shown the other way, it is given the bytes for this one, in a copy that takes the file’s place under the session’s lock. Both sets of bytes come from the compiler, never from a record. A compiler that is told looks only where one that was shown elsewhere is remembered for that crate and directory, by an empty file beside the crate’s state, so the edit loop of a checkout that is never measured asks nothing and compiles no crate of one line. The first version kept that note as a row in the index. The table those rows share holds 4,096 of them for every feature that keeps one, and a note for every crate of every worktree would have pushed the others out; the suites were stopped a third of the way through and the note moved. A compiler that had to run a second time where its workspace is takes up what its first run saved a moment before. State that is put back from the cache into a checkout that saved it gets the bytes too, since it may have been saved either way.

Qualified under the pinned nightly, where the compiler says when it turns state down and verifies every result it takes from it: a library measured and then edited, edited again, a library that compiled its own sources and is then measured, whose output from that state has to be byte for byte what the other checkout’s compiler made from its own, a program, a library that keeps `env!("CARGO_MANIFEST_DIR")` and runs twice, state put back after its directory went, and `JATO_SAVED_STATE=0`; as units, in a build recorded whole and under a Cargo that only starts the wrapper. The test fails on 0.22.296 at the first edit.

A workspace of 25 members that derive with `serde`, three checkouts, the two versions in alternation three times, on the host under a load of about 90. Times are what the members’ compilers ran, summed, which moved far less with the load than the clock did:

| | 0.22.296 | with the change |
|---|---|---|
| first edit of the lowest member in a checkout that was measured | 8.9, 9.0, 8.3 s | 3.4, 3.8, 3.7 s |
| second edit there | 3.9, 4.2, 3.4 s | 3.3, 3.8, 5.0 s |
| measured, in a checkout that compiled other sources before | 8.1, 9.7, 8.1 s | 3.4, 3.8, 5.1 s |

Processor time of the whole command for the first edit: 12.6, 12.8 and 12.1 s before, 7.5, 8.2 and 8.2 s now. These crates are small; the difference is the whole of a crate less what an edit touches, and grows with the crate.

Not reached: a compiler that runs a second time under a supervisor that only holds the cache is started again by the process that ran it, without a word to the supervisor, and compiles from nothing that once. `jato diag` still takes state from a target directory only under the bytes of Cargo’s recorded run.

## 2026-12-19 · Jato 0.22.296

What 0.22.294’s new lines said first, once the fleet had used them for eighteen minutes: of 4,971 s of compiling after a miss, 1,303 s in 44 misses read `the environment variable CARGO_TARGET_DIR changed (the nearest result is another checkout's)`, more than any other line but a real edit. The largest crates of one workspace were among them, compiled again in checkouts that had the same sources. The lead of that project said how its commands set the variable: not at all for what a builder types, `target` in the script every builder and gate lints with, and the directory’s full name in the gates and four other scripts. All three mean the directory Cargo used.

A compiler that loads a procedural macro is recorded with `CARGO_TARGET_DIR` as its build had it, because a macro reads a variable without the compiler saying so. That kept the three apart twice over. A result made under one was not found under another. And a result whose compiler had been told where its directory is, in another checkout, was not taken as one to measure by where the variable differed: the lookup turned it down for the variable before it compared a source. So a checkout that named the directory another way compiled every such crate told again, and each of the three ways needed its own two compilations of the same sources, one told and one measured, before a third checkout was answered.

Three things changed. The end of the directory’s name is now given to a compiler that is kept from its target directory as the full name always was: as the place the directory is shown at. Both name the directory, and the result is one for both. That holds only where the end leads to the directory from where the compiler runs, as it did from where Cargo was started: Cargo reads such a name from its own directory, and code in a compiler reads it from the compiler’s. For a crate Cargo keeps elsewhere, and for a build started further down in the workspace, it leads somewhere else, and those stay as they were. A compiler that was told, in another checkout, is one to measure by whichever of the three ways its build named the directory. And where the two compilers differed in having the variable at all and made the same, the result says so and answers all three.

The first version of this gave every hidden compiler the variable, set or not, so that all three were one from the start. A test with a macro that says whether the variable is set showed what that costs: a build that did not set it was answered `true` by a result that had been measured against one for which it was set. Whether a variable is set is something code goes by without a letter of its value, and nothing the compiler wrote shows it. So a variable that is not set stays not set for the compiler, a result answers builds that have the variable as its compiler had it, and only a measurement across the difference makes a result one for both. A source that asks for the variable with `env!` or `option_env!` has its compiler run again where the directory is, with the variable as the build had it, whatever the build said. A result of a compiler that was told answers, in its own checkout, only a build that says exactly what its build said: the first version would have let one made under the full name answer a build that says the end.

The same sources in four checkouts of a 25-member workspace that derives with `serde`, the first build with the variable not set, the second with `target`, the third with the full name, the fourth not set again. Under 0.22.295 the second and third each compiled all 25 members again, told, with that line, and the fourth measured them: three told compilations of everything and one measured, with the next checkout under `target` or the full name still to measure its own. Now the second measures all 25 against the first, and the third and fourth are answered for every member. The crates Cargo fetched that load a macro, 64 of them here, are still compiled once for each way of naming the directory, by the rule above: once for a cache, not once for a checkout.

A miss for the variable now says how each side named the directory: `it was not set then and names a directory from where Cargo was started now`. `JATO_SAY_TARGET=0` leaves the variable alone everywhere.

What this does not reach. A build recorded whole keeps the variable as its command had it and is put back whole only for a command that says the same; for another, its compilations are answered one by one. Two builds in one checkout that name the directory two ways each compile a crate with a macro told. And the first compilation of any sources is told, as before: the measurement needs two.

## 2026-12-19 · Jato 0.22.295

Why the large libraries of one workspace are compiled in checkout after checkout, found before 0.22.294’s new lines had been read from the fleet at all. What the cache has learned of each command line said it first: the archive of one of that workspace’s libraries was stored 535 times, by a count that halves in three days, and used again not once, and five more like it twice at most, where the metadata a check makes of the same crates is stored four times and used ten. In four hours the cache replaced 757 compiler results an hour for having more than its number of the same command line, 105 GiB an hour. The compilers running on the host showed what the archives have that the metadata has not: `-C debuginfo=1 -C split-debuginfo=unpacked`, with saved state.

A compiler with saved state names every object it writes for the one run that wrote it, with seven letters it draws at random. That was known, and an archive is compared without them. Under that profile it also writes each object’s debugging information to a file of its own beside the archive, named for the run, and each object holds that name and an eight-byte number made from it. Two runs over the same source wrote the same metadata, byte for byte, and 26 objects and 26 debug files that each differ in exactly those two places. So no two runs make the same archive, and a compiler above is recorded with the archive it found. In the second checkout the lowest library was measured, came out the same and was stored as every checkout’s, with its own bytes. The library above it had been compiled in the first checkout with the first checkout’s archive below it, found another here, and was compiled as nobody’s but this checkout’s. Each new checkout shared one layer more, and the sources moved on before the top was reached.

The same sources in four checkouts of a 25-member workspace with that profile: the second checkout measured two members and compiled 23 with `…/libm00-….rlib changed (the nearest result is another checkout's)`, the line 0.22.294 added; the third measured two more, the fourth two more (12.1, 10.6 and 8.3 s after 33 s for the first).

A compiler that was measured and came out the same now takes the other checkout’s archive and debug files in the place of its own, before anybody hears of what it made: the files named for the run first, under names nothing has, the archive last, and nothing unless all of it is still kept. Its record says it wrote those. What it made is not lost by that: its metadata is the other’s byte for byte, and the metadata holds the hash of everything the archive was made from. The library above then finds the very file it was compiled with elsewhere and is measured too. A program whose own objects are named that way is never the same twice, so it is not measured: it is told where its workspace is, and its miss says so. With the fix the second checkout measured 24 of the 25, the program being the one, and the third and fourth were answered (12.5, 5.9 and 6.2 s). File for file, all 235 archives and 911 debug files that belong to libraries are the same in the four target directories, every debug file an archive names is beside it, the program prints the same in each, Cargo alone finds nothing to do in any, and the same command again goes on from its record with nothing asked for.

Before anything is taken, the files that go are read once more for where this checkout is, by the real names of its workspace and target directory and by the name it was shown them under. The compiler was told neither. Had it found out and written one down, the other checkout’s files could hold the other checkout’s name, which nothing here would look for, and then this compiler’s files stay as they are. An edit afterwards in the checkout that took the files, and the same edit in a third checkout, which is measured by the second and takes its files in turn, leave the same archive and debug files in both; a round in which the first checkout edits first leaves the second with the first’s two runs and nothing of its own.

Three things it does not reach. A crate that was measured in a checkout and is then edited there is compiled from the beginning that once: its compiler is told this time, under another `--remap-path-prefix`, and rustc turns the state on disk down for that. 0.22.294 does the same, and this release makes it matter for more crates in the one checkout that measures, in exchange for every later checkout being answered. Each checkout still links its own programs and tests under such a profile, because nothing measures them. And a library that is compiled again from the same sources after its result was given up is another file to everything above it, though no compiler above opens it: they read the metadata beside it and only ask about the archive. Recording what was only asked about by what asking shows would mend that for every profile.

One of the four suites of 0.22.294 failed once, on Rust 1.89: in `a_checkouts_crates_that_run_a_macro_are_shared_between_checkouts` the second checkout found no result at all for two crates under Clippy with only the wrapper, where the first checkout’s should have been. The test alone then passed six times of six and the suite again whole. The failing lines did not say what the first checkout had done, and now they do.

## 2026-12-19 · Jato 0.22.294

What the fleet’s own explanation files say of ninety minutes of use: Cargo ran for 2,803 s in 28 commands, and the compilers whose results were stored ran for 5,505 s, most of it in five crates of one workspace that take a minute or more each. Of 59 misses of those five crates in under seven hours, 32 were put down to “it is tied to” another checkout and 5 to a changed file, and ten checkouts compiled the largest of them within seventy minutes. That reading was not to be trusted. A result that is tied elsewhere is turned down for its place before anything else of it is looked at, so the reason was given whether or not the sources were the same, and nothing said afterwards whether a compiler was shown its workspace elsewhere, whether what it made was the same, or why it was told. A compiler that had to run a second time where its workspace is left no line at all outside a log nobody keeps (24 of them in ninety minutes).

A miss now says which it was. Where another checkout compiled the same sources and this compiler is not told where its workspace is, it says that what it makes is every checkout’s if it comes out the same, and the stored result says that it did. Where the sources are the same and the compiler is told all the same, it says why: the setting, the remembered second run, the variable the source asks for, the name of the other checkout that is too like the place. Where the sources differ, the miss is put down to the file that differs, with a note that the nearest result is another checkout’s. A second run says why it was needed. Three counts go with it (`place_proof`, `place_proved`, `place_told`) beside `hidden_again`.

The same sources in four checkouts of a 25-member workspace showed the last case at once: the second checkout compiled all 25 members told, because the first checkout’s name had as many parts as the place under the lab’s own cache. No worktree of the fleet is named that way (five parts against seven), so that is the lab’s and not the fleet’s. With checkouts at other depths the second was measured, all 25 members came out the same, and the third and fourth were answered. One crate was compiled in every checkout all the same, a fetched one: sqlx-macros writes a library that programs load and uses another procedural macro, so what it writes cannot be looked at for the name of a place, it had to run a second time where its target directory is the first time, and its result is tied to the checkout whose build made it. The miss now says so. Each new checkout also has Cargo asked for 104 of the build’s 270 compilations again and runs four build scripts again, 5.8 to 9.8 s where putting the build back whole takes about one.

Also measured, for what to do next. A first build from nothing of that workspace took Cargo 13.7 to 15.3 s alone, Jato 21.6 to 24.1 s, and Jato with whole builds off 15.5 s. Cargo’s own timings put 8.3 s of the difference on one build script, aws-lc-sys, which starts a C compiler, its parser and an assembler several hundred times: 91,000 of the 150,000 calls the kernel reported in that build came from those programs, mostly the loader opening their libraries, and the one thread that looks at each call was the bottleneck for every compiler running beside them (242 Rust compilations took 114 s in sum against 77 s). Nothing in the fleet compiled C in six hours, so that waits. Commands alternating after an edit on the same workspace: Cargo 69.2 s, 0.22.292 160.2 s, 0.22.293 110.8 s for 23 commands, the difference to Cargo being the first build and about half a second a command.

## 2026-12-19 · Jato 0.22.293

A command that followed another in one target directory cost far more than Cargo’s own check. On a workspace of 274 packages the second round of check, Clippy, test build and build took 12.2, 2.7, 18.5 and 0.7 s under 0.22.292, where Cargo alone takes 0.2 to 0.3 s each, and in a new clone the second round cost more than the first: 33.7, 10.7 and 32.4 s. The cause was one rule. A compiler that loaded a procedural macro, or whose source asks, has seen whether Cargo told it that its package is primary, and what it made may depend on that. Cargo does not remember what it told, so a command that came after another had every such compiler left out, its files taken away and Cargo asked for it and for everything that read what it wrote: 61 to 71 compilers, 124 to 274 compilations, at every change of command. Over three rounds 0.22.292 asked the cache again for 603 results it had just made.

A recorded build now says what each such compiler was told, for which package, and what each command line told each package, and four rules say when another command tells the same. A command line is known by its kind, its workspace, its working directory and the words Cargo plans with. The same words in the same place make the same packages primary, for check, build and Clippy alike, which ask for the same targets. A build keeps what a test with the same words made primary: a package a test has a target of is one the build selects, and it has a library or a program the build asks for by name. A command that names no package makes primary only members, so a crate kept outside the workspace that was not primary stays so, where every member is below the workspace. A build or a test never asks for a description alone. A changed manifest, lock file or list of targets voids all of it. The fork that did the work tested eleven pairs of commands with a program that prints what each library’s compiler was told.

Reviewing it against how Cargo picks its packages found two cases the rules got wrong, each confirmed with a failing test first. Cargo reads one-letter flags written together, so `-vp name` names a package as `-p name` does, and only the second was seen: a fetched crate named that way stayed as the earlier command had left it, not primary. And a package kept outside the workspace’s directory is a member where its own manifest names the workspace and a member depends on it by its path. Plain Cargo lists it among the members, and `build --workspace` makes it primary, while nothing below the workspace says so. A compiler’s package is now taken for kept outside only where its own manifest names no workspace.

After an edit a command went on from the newest build in the target whatever it was: a build after `edit; test` took away the library the test had just made, and a test after `edit; check; clippy` rested on Clippy’s build and had Cargo asked for 195 units of code. It now weighs the other commands’ builds by what it asked for when it last ran there.

All four suites passed on that tree, and qualifying it on the sample with the commands in other orders then found one order it made slower than 0.22.292: after `build; test; clippy; check`, an edit and a test, the check took 24.7 s where 0.22.292 takes 0.7 s. The new look before a start in place counted, for a check, only what the check had compiled itself as lost by resting on another build, and it compared compilations by their names without the hash. The descriptions of the 246 dependencies were Clippy’s, made before the first check, so none of them counted, and by name the metadata a test’s build keeps beside each archive passed for them. The check rested on the test’s build for the sake of one program the test had made again, Cargo was told that 246 descriptions were missing, and none was found in the cache, where Clippy’s results are kept under another recipe. Results were right, file for file. A candidate is now weighed by what the command asks Cargo for: its own compilations and what they read, through one another and through build scripts. Compilations are compared by their files, and by name only where Cargo planned the build again. Where the record would go on in place, nothing asked for may be lost. The suite’s project has four crates, where a wrong weight costs a crate: the regression test compares what Cargo is asked for with what Cargo alone makes, and the rule now says to time such a change step by step on a large workspace.

Three contenders started together at 08:28 UTC, 64 CPUs under a load average of 34 from other work, `CARGO_BUILD_JOBS=16`, `JATO_BUSY=0`, 29 commands in two checkouts with three edits: Cargo alone 73.7 s, 0.22.292 148.9 s, this tree 93.5 s. First round in the first checkout 28.2, 0.6, 24.3 and 1.6 s (0.22.292: 28.2, 11.1, 25.2, 2.1; Cargo: 17.1, 0.4, 14.5, 0.6), second round 0.7 s each (0.22.292: 17.4, 1.6, 21.5, 6.0), third 0.1 to 0.2 s. After an edit 0.6 to 1.5 s a command against 0.6 to 1.4 s for 0.22.292 and 0.2 to 1.1 s for Cargo: this tree is no faster there. New clone 7.8, 1.5, 8.6 and 1.2 s, where Cargo needs 16.2 and 17.9 s for the check and the test build, then 0.5 s each but for one Clippy of 5.2 s, 3.8 s of which was publishing its record behind a sync of the index. The run at 07:00 UTC, before the correction and with four test suites running beside the three, gave 83.8 s for Cargo, 291.3 s for 0.22.292 and 107.5 s for the tree: the second round of 0.22.292 in the new clone took 33.7, 10.7 and 32.4 s then and 5.2, 1.3 and 5.2 s now. Single runs differ that much with the load. The commands in other orders (`order-lab`: 22 commands in two checkouts, three edits) took 67.9 s on the corrected tree, 144.3 s before the correction and 132.8 s under 0.22.292, each measured at another time; no command after the first build and the first Clippy of a checkout took more than 1.5 s, and the target was file for file that of a build from nothing, 5101 of 5101. What remains over Cargo is the first build from nothing, 11 s on a check of 17 s, and about a second after each edit.

File for file against a build from nothing with `JATO_NEAR=0`, 5084 of 5087 files are the same: the three are `debug/heavy.d`, which differs under 0.22.291 too, and two transcripts of a build script whose length depends on where the target is. With every compilation asked for alone in another target, both versions hit and miss the same.

## 2026-12-19 · Jato 0.22.292

0.22.291 was installed at 05:44:57 UTC. In its first 19 minutes on the shared host 64 commands ran: 9 builds were put back whole, 6 started from an earlier build, 18 were recorded and 27 could not be, 42% against 92% under 0.22.290. Of those 27, the lines that still said `without a single prior writer` were all in 0.22.290’s words, from builds that had begun before the installation. Ten were new: `…/target/debug changed while the build ran (first recorded by "build_script_build", conflict from "zbus", directory -> directory)`, all in three checkouts of one project. Five hours of 0.22.290’s reasons held not one of them.

Two parts of one build had stated two modes for one directory. 0.22.291 lets a compiler’s result answer where the group and world bits of a file or a directory of the build are others than where the result was made, because a compiler acts as the owner and passes no mode on. On this host 33 target directories are 0755, three are 0700 and one is 0775, each as the mask of the process that first made it. A library compiled in a 0700 target now answered in a 0755 one, which is what the change was for, and its record went into the build’s as it stood, saying `target/debug` was 0700. The next part, compiled in place, said 0755. A build compares what its parts say of a file with one another, and what it records is compared bit for bit when it is looked up, because a build script may have copied a mode. So the build was not recorded, and every command there asked for every compilation again, as before 0.22.291. Two more cases followed from the same cause and were confirmed with tests before the fix: a build whose parts all came from one other mask was recorded with modes that are nowhere in its target, and was never put back; and a build script’s record that had taken in its C compiler’s record never answered for that script again, so the script ran each time Cargo asked. Nothing was built wrongly: every record that was written says modes under which each of its parts holds.

A record that answers a compiler is now restated with the modes that are there before the build or a build script takes it in: for each file and directory of the workspace and the target directory whose mode differs from the record’s in nothing the owner may do, one look at the file. Whatever a lookup would turn down is left as it was recorded. The cost is one `lstat` for each such input of each result that answers, of names the lookup has just examined.

The first run of the release suites passed in full three times, 619 unit tests and 746 in `tests/cargo.rs` by default, with `JATO_NOTES=0` and with `JATO_STORAGE=packed`, and failed two tests on Rust 1.89. Neither failure is of this release: with eight tests started together 0.22.291 fails the first in 9 of 28 runs and this tree in 10 of 28, and the second in 3 of 24 and 0 of 24.

`a_scripts_cargo_can_rebuild_with_a_transitive_library_in_place` asked for a whole build back on its fourth build. The crate its script’s Cargo compiles was two files, a source and a text it takes in, and the oldest Cargo lists the files a unit was made from in an order no two of its runs share. Printing the file after each build showed it: `src/note.txt` then `src/lib.rs` after one build and the reverse after the next. A list that Cargo read and then wrote anew with other bytes has the record say that the script runs again, as it should, so each build in place is a toss, and the test fails when two tosses in a row fall wrong, one time in four. That it passed in every earlier release suite was luck. The crate is one file now, as it already was in the test beside it, which says why.

`alternating_clippy_keeps_confirmed_script_outputs` got three of four whole builds back, and not in 48 runs that printed more. The record there says that a build script found a name free, and holds in the target that has the file only on a proof that Cargo confirmed the script’s outputs in place. The proof took in Jato’s own executable: where it is, which file, its length, when it was written, and when its entry last changed. Jato hard-links its executable into its state directory the first time it runs for one, which changes the last of those. Every test that sets a home directory of its own made such a link to the one executable all tests share, and a test that stood between two commands then lost its proof. Cargo goes by a wrapper’s length and the times it was made and written. The proof now goes by the same and by which file it is. A test with an executable of its own makes a second name between two commands: three whole builds of four before, four after. Outside the suite the cost was one Cargo run in every built target whenever a new state directory first used the installed executable.

Looked at why the cache had gone from 470 GB to 442 GB within twenty minutes of the installation, with 1,372 records given up. It is the saw it has always cut: a publication over the limit trims to nine tenths of it, and under 0.22.290 the same samples show 444.6 GiB at 00:19 and 410.8 GiB at 00:21. Noted as its own piece of work: a twentieth of the limit is empty on average.

Olo reported a crash report left in a worktree on 0.22.290: `jato diag --clippy` hit an incremental compiler error, tried again with fresh state and was right, and `rustc-ice-*.txt` stayed in the checkout. The first lines named the cause: `Found unstable fingerprints for shallow_lint_levels_on`, the compiler finding lint levels changed where nothing it tracks had. Under `--no-deps` a clippy-driver that Cargo does not tell its package is primary is the plain compiler: it sets other options and knows none of the linter’s lints, so `#[allow(clippy::too_many_arguments)]` means something to the one and nothing to the other. rustc keeps the two apart by the options it saved its state under. `jato diag` compiles a workspace crate that is not the one asked about as a dependency, without the marker, and gave it the state Cargo’s linted run of that crate had saved, with the option mark rewritten to this command’s, as it does for a state that differs in nothing but where the workspace is. A plan whose linting changes with the selection now forgets the mark and the state it was recorded with, as one whose lint arguments change already did, and takes state only from an overlay made under the same options. Reproduced with two crates, `clippy --workspace --no-deps` and then `diag --clippy --no-deps -p` of the one that depends on the other: one retry before, none after. A compiler that `jato diag` starts now leaves its crash reports in a directory of the overlay, unless the person says where they go, and reports older than a week are taken away there.

Compared the target a development loop left with one made from nothing, on the 274-package sample with 0.22.291 and a cache limit of 2 GiB: two rounds of check, Clippy, `test --no-run` and build in a clone that started from another checkout’s record, an edit, three commands and Clippy again, against the four commands in an empty target with a cache of its own at the same commit. 4,933 files were in both and none differed; both programs printed the same. The looped target held 168 files more, the check-mode metadata and libraries of the crates that run a macro: the last command of the other sequence, a build that started from the test build’s record, had taken them away, and Clippy asked for again there took the build’s libraries away in turn (182 files). Nothing is wrong in either target. It is the cost named in the entry below, seen in files: each change of command removes what the command before made of those crates. The 26 recorded builds and 2,285 compiler results of the loop took 1.39 GB together, so the limit was never reached: a recorded build shares its files with the results it was made of.

## 2026-12-19 · Jato 0.22.291

Checked 0.22.290 in use. In its first 104 minutes on the host the shared cache answered 197,251 compilations and missed 16,595 (92%, from 78% the day before) at the same 450 GiB limit. 1,653 records were given up for room, 16 a minute against 400 a minute before, and 123 of them were made again (26 with the same key), which cost 483 s of compilation. The leads of the two largest projects reported no wrong result and no slowdown.

Looked at what was still missed. A day of `jato why` logs put 2% of the time spent on misses on “changed permissions”: one target directory was `drwxrwxr-x`, the targets of agents that run under `umask 077` are `drwx------`, and one build compiled 892 units again (1,136 s) for that alone. A compiler’s recorded mode is now compared by what the owner may do with a file or directory, and by its special bits, where the file is the caller’s own and in the workspace or the target directory. The first version did that for every record, and the suite refused it: a cached test that asserts a file is `rwxr-xr-x` passed after the file became `rwxr-x---`. A test can read a mode and a build script copies a file with its mode, so what either examined is compared bit for bit as before, and a recorded build with it. A build script that copies a file into `OUT_DIR` now has a test of its own: with the mode changed for others only, an empty target gets the copy a build from nothing makes. The mask of the process is still part of the recipe: builds under 077 and 022 share nothing, 0.6% of the time on misses, left for later.

Measured the shared writer. In 50 minutes 10,664 publications waited 719 s for the index writer and held it for 359 s, 248 s of that in 381 steady syncs of 0.5 to 1.2 s each. A sync waits for nothing in its own process (`own_writers_us` in the `[index-sync]` line, always zero in the lab) and spends its time in the one `fdatasync` libmdbx makes under its lock: a trace of a lab build showed 51 of them, most under 100 ms, one of 1.57 s and one of 0.69 s. The file is not the cause. A private 256 MiB file given 64 random 4 KiB writes and an `fdatasync` five times a second while four builds ran took 11 ms at the median, 72 ms at the ninth decile and 5.1 s at worst, and much the same without copy-on-write (65 ms, 168 ms, 4.4 s): the filesystem stalls every sync on the machine now and then, and every other writer of the cache waits behind the one that holds the lease.

A writer about to save a compiler result or a plan now writes the index’s pages out first where a sync is due within a second or sixteen commits, holding nothing, one process at a time, and a sync that falls due meanwhile waits for the next commit. Four cold builds of a 274-package workspace started together on one private cache, release binary, eight jobs each, the same binary with and without the write in six alternating pairs (64-thread EPYC 9354, Btrfs with `compress=zstd:1`, Linux 7.3.4, Rust 1.100.1, load 40 to 105 from other work): the writers waited 125 s between them without it (median 119 s, 50 to 239 s) and 35 s with it (median 40 s, 5 to 54 s), held the writer for 27.7 s and 10.1 s, and spent 22.8 s and 6.0 s in syncs. Waits of a second or more fell from 30 to 11 a run. The builds themselves took as long as before (medians 55 s and 57 s): they wait for compilers, not for the index, and the gain is in what a command waits for after Cargo.

Took a census of the index file by table. Of 23.6 GB, 21.9 GB were diagnostic and test plans: 640,227 rows of 24 to 48 KiB, written under each checkout, each repository and each product, 2 GB more every day. A plan is turned down fourteen days after it was made, but only by whoever reads it, and the plans of a checkout that is gone are never read. Nothing had ever removed one.

Gave the plans a hundredth of the cache’s limit (256 MiB to 8 GiB, `JATO_PLANS_MAX`). A new table says when each plan was last written, and the oldest go first, with any written more than fourteen days ago. A first version gave every plan an earlier Jato had left the time it was found at. On a copy of the host’s index that kept 112,000 test plans in a form no longer written and removed every plan of the last eleven days, so the plans left by an earlier Jato are now read once for the time they say, and those that say none count as the oldest. Reading 640,000 plans is no work for a compiler that Cargo waits for: a build’s supervisor does it while Cargo runs, 128 plans at a step, taking the writer only when it is free, and a writer of plans looks at sixteen and removes eight.

Ran that on a private copy of the index through the table functions alone, with a sync every 128 commits as in use (same host, load near 60). The first look took 6,360 steps and 560 s, 471 s of it reading plans from a cold file, and held the writer for 47 s in all. Removing 519,168 plans (16.3 GB) took 16,223 more steps and 77 s. Over all 22,583 steps the writer was held 4.2 ms a step on average, for 10 ms or more in 657 steps, 100 ms or more in 65 and a second or more in 3. What was left were 121,059 plans in 4.6 GB, none written more than 1.7 days before, and the times took 47 MiB. The file stayed as long as it was: libmdbx uses the freed pages again and shortens the file only at its end.

In the first fifteen minutes of 0.22.290 on the host, 40 of 44 whole builds that missed were not recorded. `jato why` gave three reasons, all for a compiler that reads the names in a build script’s output directory before it compiles, which rustc does with every `-L native=` a script names: “without a single prior writer for …/out/include” (aws-lc-sys, zstd-sys), “… for …/out/flag_check” (blake3, zstd-sys) and “listed other entries in …/out” (tree-sitter grammars, unrar_sys, Jato itself).

Reproduced each in a small project. The first is a name that is a directory: the check rebuilt the listing from the build’s outputs with every name a regular file, and where the script was answered from its record nothing had written the name at all. The second is one object the script’s C compiler wrote three times, once for each flag the `cc` crate asks about, which made three writers of one file. The third is `flag_check.c`, which `cc` writes only where there is none. A script that runs again in a target that was built before finds it, its C compiler reads it and nobody writes it, so it is an input of the build in the target directory, and no output explains the name. After a build that is not recorded Jato has Cargo make every compilation again, so each of these repeated on every command.

Explain a listed directory name by name. A file is a finished compiler’s, or one build script’s: the script’s own, its tools’ however often they wrote it, or its record’s. A directory is explained by a kept file below it that was there before the reader started, of the script that made the directory where one did in this build. A regular file the build examined and did not write is listed as found, and the record asks for the directory with exactly the names it found beside its own. That uses the state a listing of foreign names already had, so the whole-build version stays at v60 and a unit record means what it did. A build that starts from such a record carries the condition, compares it with what its own compilers found, and declines when the names under a compiler it kept have changed. A directory the build did not make, in which a script that ran again wrote where it had written before, goes through the same proof.

Tested a script that makes a directory with files, one that does what `cc` does (a flag check three times, two objects, an archive it removes first), the same in a target Cargo built before Jato, and a file two scripts wrote. Each recorded build is its record where it was made, is put back whole in an empty target, is file for file what a build from nothing with a cache of its own makes there (a library’s archive by name, since it names its objects anew in each session), has every one of Cargo’s compilations answered alone in another target directory, and holds after an edit. The file two scripts wrote keeps its build from being recorded, and the reason names it.

Two clones of this repository at different depths with one cache each, 0.22.290 and this version at the same time, release builds, dev profile, `--locked --offline`, eight jobs, `JATO_BUSY=0` (Linux 7.3.4, Btrfs, EPYC 9354, 64 threads, load between 52 and 64 from other work). `check` then `build` in the first clone and then in the second took 29.3 s, 44.5 s, 7.3 s and 5.3 s with 0.22.290, which recorded none of them, and 29.4 s, 33.0 s, 3.5 s and 6.8 s with this version, which recorded all four: the second clone’s check started from the first clone’s record with 32 of 80 compilations made again, because what they wrote names where it was made. The same two commands again in each built target took 9.8 s and 16.8 s in the first clone and 1.2 s and 12.6 s in the second with 0.22.290, and 0.2 s to 0.3 s each with this version. With each target emptied, `check` was put back whole (747 files) in 0.1 s and 0.5 s, and `build` went on from it in 0.5 s and 0.7 s; 0.22.290 answered every compilation alone there in 0.6 s to 1.0 s and recorded nothing. Over the fourteen commands 0.22.290 counted 14 builds it could not record, and this version none, with 12 recorded and 2 put back whole.

On this host 23% of all compile time on misses in the two hours after 0.22.290 went to results tied to another checkout, nearly all of it crates of a workspace that run a procedural macro, built in about 26 worktrees: two thirds of it libraries with code in builds, tests and runs. Their results said `compiler read a shared library from the build, keeping its workspace location`, because a macro knows the directory the compiler runs in.

Show such a compiler its workspace at a fixed place, `<cache>/mnt/work`, beside the target directory at `<cache>/mnt/target`: bound there in the same namespace, started in the same directory below it, every variable and argument that names the workspace naming that place. The observer puts each name back before it records it and follows it on the real tree. A name that goes above the workspace, a relative link that leads out of it, and the workspace named by where it really is all mean the compiler saw other files than it would have, and it runs again where it is. So does one whose source asks for a variable that names the workspace for more than including a file, known at the dep-info line, and one whose output or diagnostics hold the name of the place. Nothing it says is passed on before that is decided.

That was not enough. The suite’s own `a_proc_macro_can_fold_its_consumers_locations_without_opening_any_file` printed the lengths of the place: a macro that makes a number of the name writes no name. Nor did it take an artificial macro. The metadata of a crate that embeds its path holds a hash of the path and not the path, and had been shared. So a compiler is now shown its workspace elsewhere only to be compared. The lookup has to find a result of the same command made in another checkout by a compiler that was told where its workspace is, with every input the same here. What the hidden compiler makes has to be that result’s metadata and programs byte for byte. Both are the same from one compilation to the next; an archive names its objects otherwise each time and goes by the metadata beside it, which holds the hash rustc makes of every body. The same: the result is recorded with `JATO_WORK_AT` in its variables, as one made with the target directory hidden carries `JATO_MOUNT_AT`, and answers in every checkout. Not the same: the compiler runs again where it is, and the command is remembered for a week. The first checkout compiles as 0.22.290 did, the second is compared, the third and later are answered. A single checkout never pays anything, and no result that is ever put back differs from what a compiler made where its workspace was.

Equal bytes from two places prove nothing about code on which the two places agree. A result is a measure only where its workspace’s path differs from the place in length, in the number of its parts and in its last part, and its target directory’s from that directory’s place in length. A checkout whose path is exactly as long as the place, with a macro that takes the length, stays told and is right.

Clippy was not hidden at all at first. Cargo starts it with the compiler’s name as its first argument, and hiding wanted an option there. With a `clippy.toml` in the workspace 0.22.290 ties every Clippy compilation of a checkout’s crate to its checkout, macro or none: Clippy opens the file by the full name `CARGO_MANIFEST_DIR` gives it. Every crate of a checkout is now compared under Clippy. Clippy then looks for its settings in every directory above. Above the place is not above the workspace, so a search that came up through the workspace and finds nothing above either is recorded as the search above the workspace that it stands for. Where a directory above the workspace or above the cache holds such a file, Clippy is told where it is from the start.

The record of a whole build said nothing of this. 0.22.290 started from a build this version made in another checkout and kept the compilations that had been hidden. A build now names its checkout for each of them, as it did when the compiler was told. In another checkout they are asked for again: this version is answered from the cache and 0.22.290 makes its own.

Measured on a workspace of 31 crates: a macro crate, 29 libraries in three chains of five and six, six that use all three chains and five that say where they are, each with 60 structs deriving `Serialize`, `Deserialize` and a macro of the workspace, and a program. Dev profile, Rust 1.100.1, Linux 7.3.4, Btrfs, EPYC 9354 (32 cores, 64 threads), eight jobs, whole builds on. Three clones of one repository at different depths on one cache, check, Clippy, build and test in each, 0.22.290 and this version running at the same time with a cache each, load 88 to 119 from other builds, one run. The first clone compiled the same under both: 32, 32, 31 and 60 compilations. The second clone compiled everything under both, 30, 30, 30 and 59, and this version compiled five of them a second time (nine for the tests): the crates that say where they are. Its compilers took 28.3 s, 34.6 s, 47.3 s and 72.4 s against 23.5 s, 32.8 s, 43.1 s and 57.2 s, and the commands 13.6 s, 17.6 s, 18.1 s and 30.2 s against 12.7 s, 11.5 s, 19.3 s and 27.2 s. The third clone compiled 6, 6, 6 and 10 against 30, 30, 30 and 59: 3.2 s, 4.9 s, 6.3 s and 6.5 s of compilers against 19.1 s, 19.3 s, 32.1 s and 38.9 s, and 9.8 s, 3.7 s, 16.3 s and 12.5 s of wall time against 11.3 s, 9.5 s, 11.3 s and 16.6 s. What the third clone still compiles is the five crates that say where they are and the program above them. Its build took longer than 0.22.290’s with a fifth of the compiling: each of its six records waited three to five seconds for the disk while the other contender and a test suite wrote, which one run under that load does not let me separate from the change.

The first measurement of this found a second fault. Cargo starts a library’s compiler when the library below has said where its metadata is, and that file has other names for a while. A hidden compiler says nothing before it has ended, so the library above found the metadata with another number of names than the first clone’s compiler had, the tied result was no measure, and a chain of libraries was compiled in every clone: 28 of 31 in the third clone’s build. A result that is only a measure is no longer held to the number of names a file had.

Before the comparison, measured what holding a library’s metadata back costs when every library is hidden in every build, which no build does now: alone, load near 20, three runs, median wall time told and hidden, 4.66 s and 4.94 s from an empty target with four jobs, 4.04 s and 4.66 s with sixteen, 4.35 s and 5.00 s after an edit with four, 3.88 s and 4.42 s with sixteen (6% to 15%); with four builds at once on eight places for each, both at the same time, load 60 to 88, six paired runs, 14.32 s and 14.34 s from an empty target and 15.28 s and 15.43 s after an edit. That cost is now paid once, by the second checkout that compiles a version.

Checked both versions against each other on one cache in three checkouts, compilations one at a time and whole builds, check, Clippy, build and test, each filling the cache first. 0.22.290 misses every result this version made hidden, by `JATO_MOUNT_AT` or `JATO_WORK_AT`, in the checkout it was made in and in another, and takes the ones made where the workspace is. This version is compared with what 0.22.290 made in another checkout and finds it the same for the crates that do not go by where they are; it takes everything 0.22.290 made in the same checkout and none of its tied results elsewhere. A whole build this version recorded is put back by 0.22.290 in the checkout it was made in, with compilations in it that were hidden and found the same as told ones. Each program printed the paths of its own checkout every time, and no file in any target named a mountpoint.

Measured the commands a person uses one after another, in one target and then in a new clone, with Cargo alone, 0.22.290 and this release side by side on the 274-package sample (64 threads, load 60 to 120 from other builds; three rounds of check, Clippy, `test --no-run` and build, an edit, a round, an edit, check and test; then two rounds and an edit in a clone). Cargo alone: 83 s in the first checkout, 91 s in the clone, every command after the first round 0.2 to 2 s. 0.22.290: 442 s and 139 s. Its builds of this sample could not be recorded, so nothing in the target was known to Jato, every freshness record was reported missing to Cargo, and each command asked for every compilation again: 250 to 320 answers from the cache and 8 to 26 s a command, for as long as the target lived. That is the load the host has been under. This release records those builds: 318 s and 138 s, and from the third round on a command is put back in 0.1 to 1.6 s. What is left is the first two rounds, the first command after an edit (124 compilations asked again, 11.6 s, where Cargo takes 1.3 s) and the clone (a check started from the record in 30 s with 162 answers). The cause is one rule: a start from another command’s record makes every compilation that ran a macro again, and takes its files out of the target first, because a dependency can become a primary package without its fingerprint changing. Between check, Clippy, build and test with the same packages selected none can. That is the next piece of work, with two smaller ones found on the way: a recorded build never holds in its own target where a C compiler looked at its output’s name before writing it, and a dependency is compiled once for check and once for Clippy because their recipes differ in three variables rustc does not read.

## 2026-12-18 · Jato 0.22.290

On a host with 64 threads and five projects building at once, load stood near 110. Over ten minutes 7,769 compilations took 17,424 CPU seconds, and 948 dependency crates were compiled more than once. `jato why` in ten worktrees gave about 4,500 misses: 62% said a prior result was evicted for capacity, 18% that its output named another worktree’s target, 20% had no result. The cache held 481 GB of its 450 GiB limit and admitted 280 GB in an hour.

Took a census of the index by kind of record (`jato stats --holdings`, 7.6 s, read only). 266 recorded whole builds held 392 GB that no other kind of record held, 331 GB of it named by exactly one build each. 16,102 compiler results held 50 GB between them, and 308 records of saved compiler state 23 GB, none older than ten minutes. Nothing had been idle for a day. A recorded build was scored by its metadata, so every one was kept for 24 hours whatever it held. Compiler results were the only records left to give up, and giving one up returned nothing where a build still held its files: the record that lets any checkout reuse a dependency went, the bytes stayed, and the crate was compiled again.

Score every record by what it is worth for the room only it takes: idle time times the bytes its removal returns, over the time to make it again and its expected use. A compiler result is not charged for a file a recorded build holds. The build is, in full where a compiler result is the other holder. Two results with the same files stop keeping each other after three days. A cache of up to 512 records is scored whole. A larger one is sampled by key, 512 records at a time. A sample sees a seventieth of this cache, and a record that holds gigabytes is one in a hundred: the worst of a sample is poor, but the poorest of the cache are mostly elsewhere. Keep the 64 worst records that samples came across and did not give up, and rank each new sample together with them. A first sample gives up its worst four at most and one that has the pool sixteen. A publication takes up to eight more samples for its share of the cushion. The oldest-first window remains for a cache in which every record was used within the last minute.

Learn expected use. Count each record’s uses, the first of them even within the five minutes that otherwise pass between writes. Remember for each command line and each kind how many records were stored, used again, given up and given up by mistake, fading by half in three days. A command line whose records are used again is kept up to 16 times longer and one whose records never are goes up to four times sooner. Each record given up for room leaves a ghost for three days, 400,000 at most. A record published later with the same key, the same command line and output bytes, or the same command line and files read, makes the ghost a mistake, and a mistake counts as a use the record would have had. Matching by key alone missed a library rebuilt in a populated target after its first build in an empty one: the compiler examined other names. Matching by bytes missed the same library rebuilt with saved state. The files read matched.

Writing the time of a first use as well as counting it put a build behind the one recorded from it in the same write: the next build looked at the older of the two first and started from it. A first use within five minutes of a record’s time is counted and leaves the time alone.

A recorded build is used once by the build that follows it in its checkout, so only its mistakes count for its command line. Saved compiler state was recorded as costing nothing and is now weighed as half the compilation it is of.

Ranked a snapshot of the same index with the new score (39,273 records, 3 s). Freeing 200 GiB took 45 recorded builds idle for up to eight hours, 98 records of saved state and two compiler results, a 2.4 GiB program and a 206 MiB library. 16,885 compiler results and 217 builds stayed.

Trimmed 45 GiB from a private copy of the index as contending publishers would, without committing (35,552 records, release build). 35 publications took 474 ms between them under the writer lock, 86 ms at worst, and gave up 45 records: 22 recorded builds idle between 1.7 and 10.8 hours, seven hours at the median, 22 records of saved state and one compiler result of 0.1 GiB. Asking what would go next (`jato stats --victims`) takes 40 ms and reads a snapshot: it never holds the writer lock.

The new tables (`entry_notes`, `learned`, `ghosts`, `ghosts_by_at`) are opened by this version alone. A new recorded build writes everything it names into the row an earlier Jato scores, so that version stops keeping it for a day too. Tested a result whose files a build holds, builds that share files, a used command line beside unused ones, the three kinds of mistake and their controls, a sampled cache of 1,500 records with fresh ones, ghost and note expiry, a record removed without its note, the pace of a trim over a cushion with and without scoring, and a 12 MiB cache through eleven revisions of a megabyte each with the first revision made again.

Measured three changes separately during development.

A C compiler can wait for one building the same file elsewhere. If lookup already checked a workspace input and found different bytes, include their digest in the choice of queue. This changes only scheduling. Each request still has to pass its own checks.

Compared release builds before and after the queue change in simultaneous Git clones of a Rust app linking C via `cc`. Each version shared a private cache across its clones. Ran `run --quiet -p app --locked` with two jobs, dev profile, debug and incremental off, script and whole-build caching and direct execution off. Checked the program’s answer each time. Linux 7.3.4, Btrfs, EPYC 9354 (32 cores, 64 threads), 251 GiB RAM, Rust 1.100.1, GCC 16.2.1, load 124–149.

With different header edits, waits fell from 11 to zero over 11 pairs of two checkouts with 160 C functions. The slower compiler finished 98 ms earlier at the paired median, though the slower Cargo command took 22 ms longer. Reversing the versions with three checkouts and 800 functions, waits fell from 14 to zero over seven pairs. The slower compiler and Cargo command finished 542 and 472 ms earlier, respectively. For identical edits the two versions had the same waits and hits, and elapsed times moved both ways.

Sixteen restored compilers filled a queue that no publication could take. A writer can now take the oldest units that fit under both limits. A unit’s two plans stay together. A retry keeps its place ahead of later changes to the same key.

Compared release builds before and after splitting the queue on a chain of 18 packages and one binary. Each pair used simultaneous fresh Git clones, separate caches and targets, four jobs, offline locked dev builds without debug, incremental or whole-build caching. Edited the seventeenth package with an old timestamp. Linux 7.3.4, Btrfs, EPYC 9354 (32 cores, 64 threads), 251 GiB RAM, Rust 1.100.1, load 88–90.

Over 11 pairs of checks and seven pairs of builds with the versions reversed, both kept 288 compiler hits. All 288 plan updates joined publications, saving 18 separate transactions. Ran each linked program and checked its answer. Paired medians fell by 6 ms for checks and 31 ms for builds. Total check time rose slightly.

Split the time after Cargo returns into the wait for compiler requests, publication of pending plans, and any remaining wait for an index sync. The concurrent benchmark now reports the counters of each active index writer and accepts `--command check`.

Ran two groups of three simultaneous Git checkouts per mode with the limit on simultaneous compilers enabled and disabled. Used a private empty shared cache per group, two jobs per checkout, dev profile without debug or incremental, Linux 7.3.4, Btrfs, EPYC 9354 (32 cores, 64 threads), 251 GiB RAM, Rust 1.100.1. A workspace check of 24 packages with different flags had 75 misses per group at load 106–122. The largest wait to join recorders was 3,178 ms and the longest whole-build publication took 3,378 ms. Neither flushing plans nor joining the sync took a whole millisecond.

In one group without the compiler limit, a sync took 3,188 ms out of 3,223 ms holding the index lock for publications. Writers waited 6,382 ms in total. These waits can overlap and can end before the supervisor joins the sync worker. The benchmark now includes the phases of each whole-build recording alongside the time after Cargo.

Linked the last package with matching flags, a 32 MiB cache limit and load 99–107. Each group had 50 compiler hits and 25 misses. All twelve programs passed. The largest remaining sync wait was 8 ms. These measurements locate delays and give no estimate of speedup.

Repeated both experiments with the combined changes, recording each target’s longest writer wait and hold and the phases of whole-build recording. At load 109–120 the twelve checks took a median 277 ms after Cargo, with 116 ms publishing and 94 ms cleaning up. The largest wait for compiler requests was 1 ms. At load 104–107 the twelve linked builds took a median 222 ms after Cargo, with 94 ms publishing and 17 ms cleaning up. All programs passed. The numbers of hits and misses were the same as before.

A workspace build was refused with “changed while the build ran (… listing -> listing)” for the output directory of a library two or more below the crates named. With a directory to each unit, Cargo 1.100.1 gives rustc `-L dependency=` for every transitive library, and rustc lists each before it opens the source. Cargo starts a dependent on the library’s metadata, so the listing can lack the archive that a later dependent sees. Only the scan of the shared `deps` directory was left out of the inputs. The scan of a library’s own directory is now left out the same way. A build script’s output directory, told by the `run` directory beside it, and every listing made after the source is read stay inputs.

Reproduced with a library of 2,000 functions below two libraries and a program, dev profile, incremental off, Linux 7.3.4, Btrfs, EPYC 9354 (32 cores, 64 threads), Rust 1.100.1, load 60–87. Before the change the build in an empty target was refused for “a compiler listed an uncertain output directory”, the build after an edit for the differing listings, and the middle library missed for “the entries of … changed” once the target was cleaned. After it all three are recorded and answered, with notes and with `JATO_NOTES=0`, and on Rust 1.89. Two macros listing one library’s directory still keep a build from being recorded when a file nobody of the build wrote appears between them, in an empty target and in a built one. A compilation recorded earlier with a listing taken during the write can still answer beside a complete one and refuse one build. It misses in the next.
A second worktree compiled dependency crates again that the first had compiled from the same files. In a copy of a project using serde, tracing, time and itertools, three of 30 compilations were tied to the first target directory: one includes a file from `OUT_DIR`, two run a derive. Compilers inside the target mount are now given the mountpoint’s name in their variables. Output is held back until dep-info shows whether a macro ran or the source asked for such a variable, and in that case until the output has been examined for the name. The copy then took all three from the cache, 26 hits of 30 lookups against 23 before. The program of the checkout itself still compiles once per checkout, because a macro knows the directory it runs in.

The whole suite then failed in 14 tests. Two causes. In a build that is watched whole, the process that starts a compiler read the crate’s sources and outputs to decide whether the name had been used, and ended a compiler whose run it discarded: its reading was taken for Cargo’s own, which leaves nothing to start from after an edit, and the ended compiler left saved state half written. The supervisor now does the looking and a discarded compiler runs to its end. The other cause was the record. It named each variable as the compiler had been given it, with the mountpoint, and every reader that takes `OUT_DIR` for a place in the target directory or compares a record’s variables with the caller’s went wrong, `jato diag` among them. Records name their variables as Cargo set them again. One entry beside them says where the compiler was shown the directory, and only the lookup reads it. Unit recipes did not change: results of this and of earlier versions are found under one recipe, and that entry keeps each from answering for the other.

Weighed the misses in 400 recent logs of the shared cache by the time compiled after each, 166,045 s in all: no matching result 30.8%, evicted 30.3%, a result tied to another workspace 10.5% (1,309 compilations), changed inputs 6.2%, a result tied to another target directory 5.8% (2,543 compilations), C objects 6.5%, whole builds 8.2%, a directory listing 0.3%. The same registry build scripts miss as evicted and later as unknown, so much of the first figure is eviction too. On a 274-package sample (axum, tokio, sqlx, reqwest, clap; dev profile, 16 jobs, units only, EPYC 9354, Btrfs, Rust 1.100.1, load 126) built by 0.22.279 and by this version at the same time, a build from nothing took 59.3 s and 59.1 s. A second copy elsewhere compiled 65 crates tied to the first target directory again with 0.22.279, 75.9 s of compilation and 34.4 s in all, and one with this version, 6.2 s and 26.1 s. That one is a macro crate that uses a macro. The crate of the checkout was compiled in both. Two clones of this repository at different depths gave the same picture: the second misses only `jato` itself. Hiding the workspace was tried and left for the next release: a bind of the workspace loses its parents, and nearly every library of a checkout would hold its metadata back. 0.22.279 and this version took turns on one cache of 400 MiB in three clones, twelve commands with edits: every build succeeded, 825 results were evicted by the two between them, nothing was damaged, and each read the other’s results.

After a switch from check to build or test, Cargo can confirm a script’s files by reading the same run markers without running the script. Verify the current build under Cargo’s profile locks. For a warm build with at least 512 inputs, check the current files first and retry the original conditions if needed.

A procedural macro can list a directory one script filled. Match every name and type to a file the script supplied before the first compiler started. Keep the script’s conditions on the directory and the old files. Verify a replacement by content, permissions and link count, including an object unlinked before writing and an archive replaced by rename. A changed file can require the script to run again. Exercised two nested musl targets with Zig and a warning that changes size.

Measured the changes separately during development. All comparisons used Btrfs on Linux 7.3.4, an EPYC 9354 with 32 cores and 64 threads, 251 GiB RAM and Rust 1.100.1. Used simultaneous pairs of private Git clones, targets and caches for the first three experiments.

- On two packages using `cc` 1.13.0 with four jobs, dev and test profiles, `-p cgram --lib --locked`, test result caching off and load 110–117, the first repeat of a test build after a check hit in seven of seven pairs, up from none with 0.22.279. Each test ran. The repeat saved 47 ms at the paired median. The sequence from a cold checkout through that repeat took 29 ms longer.
- Added `include_str!` inputs to the same workspace. Ran `check --locked -p cgram --lib` with four jobs, dev profile, three warmups and a test at the end. At load 136–157, checking 2,839 inputs and preparing a hit saved 3 ms over 41 pairs and 2 ms over 51 pairs in reverse order at the paired medians. At 8,983 inputs the checks saved 4 ms but elapsed time rose by 1 ms.
- With two packages, a generated search directory, two jobs, offline dev builds, debug and incremental off and load 96–107, all seven restores hit, up from none. All 35 compared files agreed with a fresh build in each pair. The restore saved 129 ms at the paired median. Cold builds took 81 ms longer and edits 55 ms longer.
- Alternated plain Cargo and Jato before and after archive capture in separate targets and caches. Eight edits to a single package with 32 modules after the initial build, offline dev test compilation with one job, then ran each test binary. Medians were 412, 669 and 555 ms at load 104–111. With kernel observation they were 347, 539 and 526 ms at load 101–106. This does not establish a speedup.

## 2026-12-18 · Jato 0.22.279

A test prebuilt with different flags could lose all its dependencies to an older build from another checkout when even one compilation read `CARGO_PRIMARY_PACKAGE`. Count only products that survive rechecking the marker and its consumers. Prefer a complete local build when it saves more compilations than the older record could supply. Cargo still selects the packages. Verified the value in an executable after a workspace member became a dependency, in an empty target and on switching back.

Compared release builds against 0.22.278 in simultaneous Git clones on Linux 7.3.4, Btrfs, Rust 1.100.1, EPYC 9354 (32 cores, 64 threads), 251 GiB RAM. Used private targets and caches, the test profile with four jobs, no debug info or incremental compilation. Recorded both flag variants in one checkout, edited a manifest and a library in another, prebuilt with `-q --message-format=short --no-run`, then ran a filtered test twice in the default format.

On seven packages at load 119–150, two libraries read the marker. First runs made 28 compiler lookups across seven pairs, down from 84. Median paired time rose 127 ms for the prebuild and fell 960 ms for the first run. The three commands together were faster in five pairs by a median across all seven of 543 ms. On 33 packages at load 117–147, one library read the marker. Lookups fell from 250 to 10 in five pairs. The three commands were faster in all five by a median 2,698 ms. Both versions reused the build on every immediate repeat.

## 2026-12-18 · Jato 0.22.278

A macro listed a dependency's output directory. With a new file in an otherwise empty target, Cargo and compiler-only reuse printed its name on Rust 1.100.1. A whole-build hit printed an empty line. Check every listed name and kind against the completed outputs the reader could see. Keep dependencies on their writers, and check for additional entries on lookup. Retire older whole builds. Tested separate output directories and Rust 1.89's shared directory. Verified files made by a live script, a restored script and tools including a C compiler reading from a pipe. A compiler that just crossed the directory to write an object had been counted as a second reader of its contents. Verified that case with an assembler on a private search path. The November 14 nightly clears the added file itself, which the restore now lets it do.

Reproduced a repeated refusal in a populated target with two parallel nested Cargo builds for x86-64 and Arm64 musl. Cargo listed a transitive library’s directory to clear it, then a compiler listed the replacement. Check both observations before excluding any names. With a changed warning file that only the nested Cargo unlinked, require another script run. The reproduction hit on the second run without the warning change and the third with it. A separate Zig archiver replacing an archive it read still prevented storage.

When a script runs again during a package test, up to 16 missing files from a previous command can stay missing. Check every reader, including units already due for rebuilding. Leave out a compiler with its consumers only if none is needed by this command or a script. Match a missing published library to a recorded compiler output and verify a missing Make rule against the library it names. Recheck target inputs under Cargo’s locks before changing files.

Built Git workspaces of 19 and 161 packages, ran one package’s tests, backdated a source edit watched by a script, and removed files of another package. With just its published library and Make rule missing, the smaller case kept 164 of 229 files identical, up from 44. With its compiler outputs missing too, it kept 146. In the larger case, Jato avoided restoring four files and touching 1,560 others. The test put back alone matched a clean build apart from Cargo locks. Checked individual compiler hits, the next workspace build, a backdated error and controls with a replacement, a symlink and a needed dependency.

## 2026-12-18 · Jato 0.22.277

A script or compiler can return to Cargo after committing even when a periodic sync has to retire the last references to a few files. Transfer the writer lock with the files. A worker either reserves all the names it needs or finishes under that lock. Leave a batch that may have to acquire the writer again on the caller, since a later publisher can itself be waiting for the worker. Verified the last reference during a paused handoff, raw and packed files, two occupied cleanup slots and the boundary at 64 names per group on Linux.

Compared release builds on Linux 7.3.4, Btrfs, Rust 1.100.1, EPYC 9354 (32 cores, 64 threads), 251 GiB RAM. Ran two five-package Git clones together with private 8 MiB caches and targets, one job each, dev profile without debug info or incremental compilation. Each script wrote 2 MiB and generated source. In 11 pairs at load 76–154 with sync due on script publication and a 160 ms delay in both private binaries, median paired times fell by 331 ms from cold, 489 ms after script edits and 348 ms after backdating inputs. On the script edit a compiler started a lookup during 44 of 54 delayed syncs, up from 26 of 55. Later publications spent a median 177 ms more waiting.

Nine pairs with unmodified binaries at load 102–151 showed mixed wall times. Each version removed 1,557 objects. All 240 programs across both comparisons gave the right answers, including in separate and emptied targets. In a separate seven-package test with nine delayed-sync pairs and incremental compilation at load 122–153, handing off 131 of 131 scheduled syncs during edits reduced cumulative saved-state publication time by about three seconds per build without a consistent change in elapsed time.

## 2026-12-18 · Jato 0.22.276

After a build script or saved state commits, a worker can finish a scheduled index sync while Cargo continues. The script binding and state origin are visible with the result. The worker holds the writer lock until the sync ends. Replacing an entry that keeps all its objects can use this path too. Checked the last reference separately, with a real file to remove. Forced syncs and retries stay with the writer.

Compared release builds on Linux 7.3.4, Btrfs, Rust 1.100.1, EPYC 9354 (32 cores, 64 threads), 251 GiB RAM. Ran two five-package Git clones together with private caches and targets, dev profile, one job each, no incremental compilation or debug info. For 11 pairs at load 94–137, made sync due at each script-led publication and added 160 ms to it in both private binaries. Median paired build time fell by 972 ms from cold, 903 ms after changing the scripts and 943 ms after backdating their inputs. The last edit put a median 237 ms more waiting on later publications. The compiler started a lookup during 44 of the candidate’s 55 syncs on that edit and none of the earlier 55. Repeats and emptying the original target each gave 11 whole hits per version. Verified the program after each step, including a separate target.

With unmodified binaries and whole builds disabled, five pairs on eight packages with scripts and five with incremental state at load 99–126 showed no consistent change in wall time. Renewing saved state often dropped the last reference to an object and still waited for sync.

## 2026-12-18 · Jato 0.22.275

When a script ran again, a package test deleted libraries that an earlier workspace command had left in place. Keep verified units and their freshness files where Cargo found them if they need no rebuilding. Exclude them from the new record. A library that the test used can still have a workspace-level copy and a Make rule the test never needed. Leave those out of the restore too. On Cargo 1.89, remove the second name for a build script that must run again.

Compared two release builds before the search-input fix on Linux 7.3.4, Btrfs, Rust 1.100.1, EPYC 9354 (32 cores, 64 threads), 251 GiB RAM. Ran the same sequence once per binary in simultaneous 161-package Git clones with private targets and caches, three jobs, load 94 at the end. Checked the workspace, tested one package, then backdated a change to a source file read by another package’s build script and tested again. Unchanged files in the target rose from 50 to 1,121 of 1,198. After a workspace build the candidate kept 1,572 of 1,649. Both sequences restored only the 55 files in the isolated cold test apart from two empty Cargo locks. A later workspace command still failed on a backdated error in a package the test had skipped. Checked individual compiler hits in the original target and another, including the expected miss for an embedded absolute output path.

## 2026-12-18 · Jato 0.22.274

When Cargo filled an unset variable from `[env]`, the whole build could lose the condition that the caller had left it unset. With a later shell override, 0.22.271 through 0.22.273 kept printing the default in six of twenty checks of an application variable. Plain Cargo passed all twenty. Jato now records when the caller left the variable unset and skips older whole builds. Checked compiler, script, declared macro and runtime reads, with and without forced defaults. On Rust 1.89 and 1.100.1 the new binary passed 72 checks each in targets first built by 0.22.273, including changes of value, a return to the default and an empty target.

A runtime change to `RUST_LOG` could select an older checkout over a local test prebuild. Compared 0.22.273 and this release candidate side by side in separate Git clones with private targets and caches. Each pair changed a manifest and source in a new checkout, ran `test -q --no-run`, then a filtered test twice with different log levels. Checked each test’s output. On Linux 7.3.4, Btrfs, EPYC 9354 (32 cores, 64 threads), 251 GiB RAM, Rust 1.100.1, load 86–105, test profile with four jobs, no debug info or incremental compilation, ran 11 pairs with seven packages and seven with 33. The candidate reused the build on all 36 runs. Median paired prebuild time rose by 66 and 45 ms respectively. Median paired time for all three commands fell by 594 and 1,139 ms, faster in 10 of 11 and 6 of 7 pairs.

rustc can write its Make rules before rejecting a type or failing to link. Jato left private directory names in these rules because the products were missing. After an error, correct only the compiler’s observed dependency file. For a missing product, require the same prerequisites as the rule for that file. A syntax error that leaves an old file in place must leave its contents untouched. The failed command still goes uncached. Compared status, both streams and the dependency file to rustc in 28 cases each on Rust 1.89 and 1.100.1. All 56 matched, as did 36 more standalone cases on 1.100.1.

A batch of 1,024 old objects already used up to four workers in one reserved slot. A trim that dropped 602 objects, or one that found a few names had been reclaimed, removed the remaining files one at a time. Use the workers from 128 files up. All finish before the reservation ends. Checked a short last partition with both raw and packed objects reclaimed by another writer.

On Linux 7.3.4, Btrfs, Rust 1.100.1, EPYC 9354 (32 cores, 64 threads), 251 GiB RAM, load 109–129, compared one, two and four workers concurrently in private stores, rotating order over six trials. Used the unoptimized test build and a mix of raw and packed names with 4 KiB files. Including closes, four workers beat one in all six trials at each of 128, 256, 602 and 960 files. At 602 the median fell from 1,772 to 667 ms. At 64 it rose from 123 to 138 ms.

Both binaries measured here preceded the fix for temporary compiler probes. Compared release builds with 0.22.273 in simultaneous Git clones, separate caches and targets, dev profile without debug info or incremental compilation, two jobs, load 100–140. A script generated 192 files of 4 KiB and the program’s answer. After three builds, set a 2 MiB limit and edited again. Across nine pairs with both publication slots available, seven with both occupied and seven more occupied with packed storage, the median trim removed 601 names. Removal finished sooner in all 23 pairs. The respective paired median savings were 842, 678 and 628 ms. Closing took 4, 17 and 7 ms longer. The builds finished sooner in 22 pairs. Checked the files and the executable, including after deleting and rebuilding the executable.

Used `bench/concurrent.py` with five simultaneous builds in separate targets, distinct flags, a shared 2 MiB store per version, dev profile without debug information, four pairs per setting (load 113–137). Verified every executable. With normal compiler admission the last build finished earlier in all four pairs, a paired median saving of 0.94 s. With the limit off, three pairs finished earlier, median saving 0.62 s. Index waits varied in both directions.

## 2026-12-18 · Jato 0.22.273

When the cache writer was occupied, eight linked libraries could fill the background workers even after hashing and compression had finished. Let up to 16 staged results per build wait for publication separately, sharing those places with checks. Limit each linked result to 32 files and 8 MiB. Take a worker again before replacing an evicted object or saving incremental state. In the regression test all 16 libraries finished staging while the writer was held. The previous version stopped at eight. Restored the chain in an empty target and checked the program’s answer.

Both binaries measured here preceded the fix for temporary compiler probes. Compared release binaries with 0.22.272 on Linux 7.3.4, Btrfs, Rust 1.100.1, EPYC 9354 (32 cores, 64 threads), 251 GiB RAM. Used Git clones and separate targets and caches, dev profile without debug information or incremental compilation. Ran both versions together. In 11 edits to the first of 19 libraries plus a binary, one Cargo job, held each cache writer until the 16th library started. The new version used fewer index writes in 9 pairs (median 7 to 6, load 118–165). Time was close, a 6 ms paired median saving over about nine seconds. Every edit recorded all 20 units. Both versions restored all of them in a new target after the last edit and printed 1240. Without the competing writer, 11 more edits used 20 writes each on both versions, with a paired median saving of 100 ms over 9.5 s (load 137–164).

A two-job check mixed 11 small linked libraries, one with a 9 MiB input embedded in its output and eight metadata checks (load 128–150). Only the 11 small libraries joined the checks in the waiting batch. In four edits with each writer held for 3.2 s, cumulative writer waits fell by a paired median of 1.21 s. The waits overlapped. Elapsed time changed by less than 1 ms, and by 2 ms in four edits without the hold. Median time joining workers after Cargo returned was at most 1 ms in each group. Verified 20 hits in a fresh target, diagnostics and program output.

Before the final worker refactor, ran `bench/concurrent.py` with five builds of an eight-library chain and its program, distinct flags, six pairs per setting, load 106–126. Paired median time fell by 35 ms with compiler admission and rose by 100 ms without it.

## 2026-12-18 · Jato 0.22.272

A same-size C edit changed a static archive but left the old value in a cached Rust library. We had dropped reads under library search paths when the compiler had explicit dependencies. Keep the files rustc actually reads and the names a macro lists, including generated source and a second listing of Cargo’s shared dependency directory. Rust 1.89 scans that directory before it reads the source, while other compilers still add files. Separate that scan from the macro’s listing. Match the compiler’s profile even when a script made its own target several directories down or a build for a named machine also searches the host’s profile. Tested with cc, Zig, shared and separate tool caches, and with whole builds off. In seven trials the program printed 25 after the edit, as Cargo did. With whole builds off, Cargo still accepted a target already stale on 0.22.271. A fresh target fixed it with the same cache.

A compiler given a stable output directory for incremental compilation wrote that directory into the Make rules beside its outputs. Removing the stable name cost all 11 saved objects in the nightly reuse test. Keep it for the compiler and put Cargo’s names back on the left of the rules for files the compiler wrote. During an edit spell, watch the output directory for that purpose alone. Test escaped prerequisites, literal environment values, backdated times, short writes, linked files, a second checkout and a separate target. A build script that compiles a temporary probe and removes the directory also needs the alias. A literal absolute lookup there cost a hit even without incremental compilation. For standalone rustc leave the requested directory alone when the dependency filename is implicit without a crate name, explicitly chosen or linked. Compared 76 standalone cases, including symbolic and hard links. Bumped the whole build and affected compiler recipes.

Compared release builds on Linux 7.3.4, Btrfs, Rust 1.100.1, EPYC 9354 (32 cores, 64 threads), 251 GiB RAM. Used Git clones with private targets and caches, dev profile without debug info, four jobs, load 69–79. Ran check, build, Clippy and library tests on 13 packages with and without incremental compilation, plus an incremental build of 161 packages. All 2,725 dependency files matched Cargo’s 545 across five runs per case (per compiler, whole build, each restored to an empty target, and a build without the bind mount). Restores matched the corresponding Jato build apart from Cargo’s empty lock files. Also checked 50 path and edit cases each with small and large files.

Compared busy edits with 0.22.271 in two three-package clones, incremental dev profile, two jobs, no debug info or whole builds. Ran both versions together in both orders for 34 pairs per command at load 69–79. Repeated scans found 2,210 incorrect output names on the old version and none on the new one. Median paired differences were −1.33 ms for check, −0.33 ms for build, +1.29 ms for Clippy and +1.18 ms for test.

## 2026-12-18 · Jato 0.22.271

Two checkouts used one target. On unchanged builds, two recorded script runs took turns replacing the executable and its warning. Let Cargo confirm the latest run of this exact command in place. Require all inputs and outputs to match and reject inherited fingerprints. The regression test checks the answer and warning, replaces a generated file with backdated bytes of the same length, then switches checkouts with backdated script and compiler inputs.

Compared release binaries with 0.22.270 on Linux 7.3.4, Btrfs, Rust 1.100.1, EPYC 9354 (32 cores, 64 threads), 251 GiB RAM, load 129–168. Ran both together, each with a private cache, executable and two Git clones sharing one target. A script generated 8 MiB for one binary. Switched clones, repeated once for confirmation, then measured 13 pairs per command in the dev profile with two jobs, debug info and incremental compilation off. Checked the generated bytes and warning each time and the answer on build, test and run. The previous version replaced 4–6 files (8–24 MB) per repeat. The new one replaced none and finished first in all 65 pairs. Median paired savings were 652 ms for check, 951 for build, 581 for Clippy, 254 for test and 521 for run. In a separate check, adding and removing a hard link to Jato each required fresh confirmation.

## 2026-12-18 · Jato 0.22.270

When the cache writer stalled, eight checks waiting to publish occupied every recording worker. Give staged metadata a separate allowance of one batch (16). Keep the limit on background hashing, the recipe locks and the byte limit on each transaction. A single-job Cargo regression now reaches the seventeenth crate with the writer held, then restores all 17 results in a fresh target and runs diagnostics without falling back.

Compared release binaries with 0.22.269 on Linux 7.3.4, Btrfs, Rust 1.100.1, EPYC 9354 (32 cores, 64 threads), 251 GiB RAM, load 128–155. Ran both together in private Git clones and caches. Edited the first of 15 libraries in a chain ending in a binary, 11 pairs per command and condition, dev profile, one job, no debug info, incremental compilation or whole builds. Held each cache’s writer for the first 3.2 s. Median checks staged before the first write rose from 8 to 15 for check and 8 to 13 for Clippy. Median paired savings were 752 and 964 ms respectively, each faster in 9 pairs. Without the hold, median differences were under 1 ms. Both versions recorded all 16 results on every edit. After the last edit, each reused all 16 in a new target and the program printed 1236.

## 2026-12-18 · Jato 0.22.269

A hit that wrote nothing still created a temporary file to sample the target filesystem’s time. On Linux Btrfs, read the kernel’s coarse realtime clock and step back one nanosecond before checking inputs. Keep the filesystem sample for other existing targets. Tested the second boundary, watched for file opens and creations across 64 samples, and checked edits made during a restore and immediately afterwards.

Compared release binaries with 0.22.268 on Linux 7.3.4, Btrfs, Rust 1.100.1, EPYC 9354 with 32 cores and 64 threads, 251 GiB RAM. In 500 trials at load 116 the anonymous file cost a median 1.02 ms. The clock read alone cost 0.81 µs, excluding the filesystem check.

Ran both versions together in private Git clones with separate targets and caches, four jobs, dev profile without debug info or incremental compilation. Warmed the workspace, selected one package and edited a separate branch of the dependency graph before each pair. In order of check, build, Clippy on all targets and library tests, median paired savings were 3.9, 3.0, 3.2 and 4.0 ms on seven packages without scripts (101 pairs each, load 102–115). On 61 packages with 13 scripts they were 1.5, 3.3, 9.7 and 7.2 ms (71 pairs each, load 104–138). Both versions hit in all 688 pairs and 0.22.269 finished first in 461. Ran the tests each time and checked their output. Editing a selected dependency then caused the same number of compilations on each version.

## 2026-12-18 · Jato 0.22.268

On Linux, let the callers waiting for one compiler check and restore a published result together. Every reader checks its own inputs. After a miss, a reader requests an exclusive lock to compile. If two readers miss, a reader that drops its lock to get the exclusive one checks again when the index has changed. Also fixed a duplicate compilation when another build published a matching result during the first lookup. The regression pauses that lookup after reading its candidates. A separate test queues five checkouts with two different included texts and one missing file and checks the warnings, outputs and failure.

Compared release binaries with 0.22.267 on Linux 7.3.4, Btrfs, Rust 1.100.1, EPYC 9354 with 32 cores and 64 threads, 251 GiB RAM. Ran `bench/concurrent.py --same-flags` on eight libraries in a chain and a program that checks the answer, dev profile with incremental compilation and debug info off. Each version built six copies with fresh targets and one private cache per trial. Ran the versions together for six trials with the default compiler limit and six without it at load 80–121. Ran every program. Both versions recorded 45 compiler hits and 9 misses per trial. Combined waits fell in all 12 pairs, by a median 505 ms with the limit and 368 ms without it. The waits overlap. The last build finished sooner in six pairs. With distinct flags, three pairs per setting and four copies at load 89–94, both had 36 misses and no compiler hits each time.

In seven alternating pairs at load 108–118, six checkouts waited for the same compiled program. Paused the first reader for 500 ms during its second lookup. On 0.22.267 no other reader got a hit during the pause. All five did on 0.22.268 in every pair. Each program printed the changed included text.

## 2026-12-18 · Jato 0.22.267

The first cache cleanup waiting for all three slots could sleep on one while both others became free. The regression held that slot and released each alternative in turn. It timed out with the previous code. On Linux, queue returning batches before they ask for a slot. Only the first checks again, once per millisecond while all three are busy. Release the queue before asking for the index writer. The recheck of index ownership, reservations for each name and limit of three batches stay in place.

Compared release binaries with 0.22.266 on Linux 7.3.4, Btrfs, Rust 1.100.1, EPYC 9354 with 32 cores and 64 threads, 251 GiB RAM. In nine simultaneous pairs of dev builds with two jobs, debug info and incremental compilation off, a script generated 192 files per edit. Each private cache shrank to a 2 MiB budget for the fourth build, which retired 602 objects. Held all three slots until a batch queued and kept the dedicated one for an extra 500 ms. Median slot wait fell from 501 to 1 ms at load 94–117. Ran each program after every build and again after deleting and rebuilding the executable.

Without delayed slots, ran four rounds of five simultaneous builds per version and compiler limit setting using `bench/concurrent.py` on the same project with distinct compiler flags, a 2 MiB budget and the default limit or `JATO_JOBS=0`. At load 73–98 only five batches waited in all 80 builds. Every program checked its answer. The elapsed times were mixed.

## 2026-12-18 · Jato 0.22.266

Check whole builds in parallel from 512 inputs. Count the caller as a reader, use up to four below 2,048 inputs and scale up to 24 above that. If a helper cannot start, the remaining readers drain the queue. A panic invalidates the check. With thread creation refused, the caller alone checked all 9,695 items in a queue test. A Cargo regression runs the program after backdating edits at both ends of a 512-file set and outside the checkout.

On 1,440 inputs, 61 randomized trials per setting at load 54–56 gave median elapsed and CPU times of 12.0 and 11.6 ms serially, 8.2 and 11.2 ms with four readers and 8.0 and 12.6 ms with eight. Used an instrumented release build for this comparison.

Compared release binaries against 0.22.265 in simultaneous pairs of Git clones with private targets and caches. Used the same commands and settings as in the 0.22.265 trial below on the same host at load 102–125. Both versions hit after all 852 unrelated edits. Median paired savings in ms for check, build, Clippy and test were as follows.

| Packages | Scripts | Inputs | Pairs per command | Check | Build | Clippy | Test |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 61 | 13 | 1,418–1,626 | 71 | 5.0 | 4.3 | 4.8 | 3.7 |
| 16 | 6 | 799–884 | 81 | 3.5 | −0.2 | 4.0 | 4.4 |
| 16 | 6 | 3,850–3,935 | 61 | −0.7 | 0.9 | 2.5 | 1.7 |

In another 23 pairs per command on 16 packages, each edit changed the selected chain and looked older than the outputs. Both versions rebuilt the same number of units and the tests printed the new answer. Results were mixed, with 50 of 92 commands faster.

## 2026-12-18 · Jato 0.22.265

A warm hit still replaced the two reports for `jato why`. Each rename could take over 20 ms on busy Btrfs. Reuse a private report only when its key and file attribute match and no reader, writer or child still holds it. Otherwise publish a new file as before. A misplaced workspace report used to show another checkout’s build. Check its token before displaying it.

Ran 192 builds and checks across two targets and both Jato versions while reading 384 reports. Each read showed one command. All 64 programs ran with the expected output. Both versions could read the final target report.

Compared release binaries with 0.22.264 in simultaneous pairs of Git clones with private targets and caches. Warmed the workspace, selected one package and edited a different chain before each pair. Used `check`, `build`, `clippy --all-targets` and `test --lib` with four jobs, `--locked`, dev and test profiles without debug info or incremental compilation, `JATO_EDIT_WINDOW=0`, `JATO_BUSY=0`, direct test execution and test caching off. Linux 7.3.4, Btrfs, Rust 1.100.1, EPYC 9354 with 32 cores and 64 threads, 251 GiB RAM, load 120–130.

In 61 pairs per command on 61 packages with 13 scripts, median paired savings were 14, 24, 4 and 18 ms in command order. Jato finished sooner in 205 of 244 pairs. Swapped sides on four packages without scripts. Over 101 pairs each, savings were 15, 14, 7 and 19 ms, with 349 of 404 faster. Both versions hit on all 648 unrelated edits, rebuilt the same units after a final edit to the selected chain and printed the changed answer in the tests.

## 2026-12-18 · Jato 0.22.264

A script read a sibling’s generated file without asking Cargo to watch it. After a workspace build and a package selection, a clean restore printed `first` where a clean Cargo build printed `absent`. Decline a whole record with that dependency, whether the consumer ran or came from its record. Keep the verified files of a nested Cargo and the programs its script ran. Retire earlier whole records with v52. Compiler records stay usable.

For a fresh package selection, match each script’s program and generated files to its run. Check which run fingerprints and saved directives Cargo read before leaving a script out. Two scripts writing identical files can give the compiler different values through the environment.

Compared release binaries in simultaneous pairs of Git clones with private caches and targets. The workspace had 12 chains of five libraries, one shared library and 13 build scripts. Ran each workspace command, selected the last crate of one chain, then edited a module in each other chain in turn. Used four jobs, dev and test profiles without debug info or incremental compilation, `--locked`, `JATO_EDIT_WINDOW=0`, `JATO_BUSY=0`, direct test execution and test caching off. Linux 7.3.4, Btrfs, Rust 1.100.1, EPYC 9354 with 32 cores and 64 threads, 251 GiB RAM, load 52–69.

All 44 unrelated edits hit, up from none. Over 11 pairs each, median paired savings for check, build, Clippy with all targets and the library test were 93, 87, 118 and 89 ms against 0.22.263 and 9, 8, 35 and 8 ms against Cargo. A check on an earlier candidate at load 80 took 6 ms longer than Cargo over 33 pairs. Editing the selected chain rebuilt five, five, six and five units respectively on both Jato versions. The test printed the changed answer.

In a separate 41-package Git workspace with 11 scripts, broke an unrelated module and backdated the edit. Restored the package in an empty target, asked for its compilers individually and built it with an empty cache at the same path. All 65, 72, 72 and 69 restored files matched. Cargo also created empty locks.

## 2026-12-18 · Jato 0.22.263

An edit to one package used to send another package back to Cargo once per edit. When Cargo finds a selection fresh in a complete workspace build without scripts or recorded removals, Jato now records just the compilations it needed. Keep all their producers and every source probe made this time. Leave the other package’s files in place. In an empty target the first attempt restored four extra library copies and their Make depfiles. Keep a published copy only where it was used. A regression exercises that distinction even when the new selection needs every compilation.

Compared optimized binaries in simultaneous pairs of Git clones of 41 packages, ten chains of four libraries with one common dependency. Each pair used private caches and targets, four jobs, the dev and test profiles without debug info or incremental compilation, `--locked`, `JATO_EDIT_WINDOW=0` and `JATO_BUSY=0`. Ran the workspace command, then chose one package, then edited a module in each of the other nine chains in turn. Used `check`, `build`, `clippy --all-targets` and `test --lib` in separate trials. The workspace test build used `--no-run`. Direct test execution and test result caching were off. Linux 7.3.4, Btrfs, Rust 1.100.1, EPYC 9354 with 32 cores and 64 threads, 251 GiB RAM, load 51–55.

All 36 unrelated edits hit, up from none. In command order, median paired savings against 0.22.262 were 47, 56, 89 and 70 ms. In another nine pairs per command against Cargo they were 11, 12, 34 and 9 ms. Editing the selected chain rebuilt four, four, five and four units on both Jato versions. The test printed the changed answer.

Compared each restored package with individual compiler lookups and a fresh cache at the same path. All files matched except Cargo’s empty locks. An escaped path used individual lookups for check and build and matched all 38 and 46 files. In a Clippy trial with warnings, the package replayed its own and its dependency’s warnings, leaving the other package’s out. All 82 workspace compiler lookups hit. Four libraries changed from primary packages to dependencies for the package command. Those four compiled once in the individual lookup trial, then all six lookups hit.

## 2026-12-18 · Jato 0.22.262

Release checks now run on the build server. Removed the workflow and its publication scripts. A push only updates the repository. Each release still needs both Linux archives and their checksums.

A busy writer held up the next crate on a check and every seventeenth compiler hit on a worktree restore. Let Cargo proceed after a metadata check has captured its files, observations and plans. Keep the recipe locked through commit. On hits, let one full batch of plans wait for a busy writer after the reply. Keep successive replacements in order, including an oversized update. A regression overwrites a library’s metadata in place after its consumer finishes, while publication is blocked. A fresh target gets the original bytes and the next direct diagnostic succeeds.

Compared optimized binaries against 0.22.261 in simultaneous pairs of Git clones with private caches and targets. Each edit changed a constant at the start of an eight-library chain and the expected array length in its program. Ran `check -p unit7` and `clippy -p unit7 --all-targets` with `--locked`, `JATO_WHOLE_BUILDS=1`, `JATO_BUSY=0`, four jobs and the dev profile with debug info and incremental compilation disabled. The final direct diagnostic and program passed on both sides of each series. Linux 7.3.4, Btrfs, Rust 1.100.1, EPYC 9354 with 32 cores and 64 threads, 251 GiB RAM, load 101–118.

With each private writer locked for 185 ms at a time with 4 ms gaps, the candidate finished sooner in all 11 pairs for each command. Median paired savings were 942 ms for check and 757 ms for Clippy. Median publication counts fell from ten to six for both. In 11 pairs each without that extra writer, median paired savings were 15 ms and 23 ms. A separate 21-unit Git worktree with one Cargo job reached all 21 compiler hits before the writer was released, up from 17.

## 2026-12-18 · Jato 0.22.261

After a build script looked for a file and created it, a Rust edit could make Cargo accept the previous script run. Jato still asked Cargo to accept it a second time. Count the first acceptance when Cargo alone reads the unchanged run marker and retains the same script, inputs, programs and products. Require a file directly under `OUT_DIR` and a single script that probed the name. The original absence condition still holds for a fresh target.

Paired optimized builds against 0.22.260 on 15 fresh pairs of Git clones of a two-package workspace using `cc` 1.13.0. Each ran `test --locked -p cgram --lib` from scratch, after adding a backdated Rust test, then twice more. Each side had a private target and cache, four jobs and the default test profile. With `JATO_DIRECT_TEST=0` and `JATO_CACHE_TESTS=0` all 120 test binaries ran. On Linux 7.3.4, Btrfs, Rust 1.100.1, EPYC 9354 with 32 cores and 64 threads, 251 GiB of RAM and load 118–149, the median first repeat fell from 99 ms to 21 ms. It hit in all 15 trials, up from none. Both versions hit on every second repeat. The edit and first repeat together took less time in 13 pairs, with a median paired saving of 56 ms.

## 2026-12-18 · Jato 0.22.260

The 374 compilations in the previous entry had two causes. A library in the target differed from the package’s recorded build, so Jato started from another command. Asking Cargo to regenerate just that library and its observed readers still left 246 compilations. Cargo’s fingerprint log showed why. Other commands had rebuilt dependencies byte for byte with later times than the libraries and build scripts made from them.

Jato now verifies the rest of the build under Cargo’s profile locks and leaves out the writers and readers of replaced compiler products. For an edit in that same target, verified libraries and build-script products can take the time of a newer verified dependency. No timestamp decides whether a file is valid. Cargo still sees its original source freshness markers. Regression tests cover a watched file changed between the two times, a backdated edit, a second hard link and a missing marker alongside a changed library.

On the 158-package clone, the test after Clippy and two other packages’ tests asked for two of 680 compilations. One was the new test and one the library. One replay of the saved target and cache took 12.6 s, the repeat 2.8 s and an empty-target restore 2.9 s. These were test-profile runs with eight jobs, Rust 1.100.1, Linux 7.3.4, Btrfs, an EPYC 9354 with 32 cores and 64 threads, 251 GiB of RAM and load 76 to 93.

An independent build with a fresh cache left 6,344 corresponding files. Of 710 differences, 680 were cache mount paths in dependency files and 25 were random object suffixes. Two native archives had identical members in different orders. The rest were Rust archive metadata, warning order and executable metadata. The warnings, source locations, code and data agreed. In a controlled replay with script caching and seeding off, a changed library, an identical newer build dependency and an edited assertion, all 928 individual lookups hit. `bench/same.py` matched all 6,344 files in place and all 6,342 restored files. Cargo creates the other two lock files.

## 2026-12-17 · Jato 0.22.259

The Olo lead sent a measured build an hour after 0.22.258 went in: an agent edited one test in one file and ran `jato test -p` for that package with a test’s name, in a target that had built and run the same tests minutes before. 387 s inside Cargo, and `jato why` said `starting from an earlier build … 508 of its 680 compilations to make again … with 103 build scripts to run again`, and below it `inputs=1 script_programs=1 … borrowed=196 consumers=310 scripts_with_changed_inputs=1`. One compilation read the file. One build script read it too, under another name. The other 506 were made again for a rule.

The rule was from 0.22.28. What a build script prints reaches compilers through Cargo, in their environment and arguments, so a compiler can depend on a script without opening anything the script wrote. A test build that rested on another command’s build once put an old program back that way. Since then a script that had to run again took every compilation with it that the command had taken over from another: nothing in a record says which of them the script has a say in. In a target where `check`, `clippy` and `test` follow one another that is most of what a test build stands on, and everything of its own that is made from those went with them.

Cargo knows which they are. A script that has to run again has its program left out, Cargo finds the program missing, and from there it makes again everything the script has a say in, in the order of its own plan and without looking at a single file time: the script’s run, the compilations of its package, whatever is made from those, and the scripts of packages that link to it. It does that for another command’s compilations as for this one’s, wherever it asks about them. So nothing is left out for a script any more beyond its program and whoever read its files. What is left to decide is the other command’s compilations that Cargo did not ask about: the script may have had a say in one of them and nobody made it again. Those go out of the record when the build is recorded, with the scripts whose programs they made, what those scripts examined and what Cargo keeps of the units. The command that made them has its own record of them.

That closed a second fault, which the small workspace showed before the first. The other command’s script that had read the edited file was no longer run by anybody, and its program was gone from the record, but what it had examined stayed: the new record named the file as it had been before the edit. It held nowhere. The same command again started from the earlier build again, every time, until the other command had run.

On a workspace of seven crates made to the same pattern (a check of the whole workspace, a test build of one package, an edit to a file that a build script of a third crate reads; this machine, load about 100): the test build after the edit has 4 of 16 compilations to make again where it had 12, with one build script to run again where it had 4, and the same command again is a hit in 37 ms where it built again in 203 ms. `jato why` says how many compilations of the other command went out of the build.

Then on a clone of the workspace it came from, with the Olo lead’s leave (158 packages; `jato test -p` of that package has 680 compilations and 124 build scripts; 64 cores, 251 GiB, Btrfs, 8 jobs, a cache of its own, load 76 to 134 from other projects’ builds). The commands as the lead listed them, in one target: the package’s tests three times, an edit to a crate below it and the tests again, Clippy for that crate and the tests of two other packages, each twice, a test added to the file and `jato test -p` with its name. 0.22.258 and the fix ran the whole of it side by side, each in a checkout, target and cache of its own, and then the last steps again from one saved copy of the state. 0.22.258 says the report’s line to the letter, `508 of its 680 compilations to make again … with 103 build scripts to run again` over `borrowed=196 consumers=310`, has Cargo ask for 451 units and takes 26.8 s and 34.5 s in two runs with every one of them answered from the cache. The fix says `4 of its 680 compilations to make again … with a build script to run again`, has three units compiled and takes 17.9 s and 18.5 s, and 42 s in a third run at load 110: nearly all of it is the test crate itself and its link. On the Olo host, where the 508 were not all to be had from the cache, the old rule cost 387 s. Everything before that step is the same to the second in both: 432 s and 436 s from nothing, 15 s and 14 s for the first edit, 104 s and 103 s for Clippy, 77 s and 75 s for the other packages’ tests.

That build qualified both ways on the clone. Asked for one at a time in an empty target with the same cache (`JATO_WHOLE_BUILDS=0`, 30 s), all 928 compilations, build scripts and C compilations are answered by a record and none is made, and the 6,344 files that leaves are the files of the build under test to the byte. Against a build of the same sources from nothing with a cache of its own (456 s), 680 dependency files name the other cache’s directory, where Jato mounts the target for a compiler, and five files hold something else: an assembler’s archive, the library and the static library compiled from it, what Cargo keeps of that compilation, and the test program linked from them. The target under test holds 3,402 files more, the other commands’.

I had the cause half wrong when I wrote to the lead. The script that has to run again there reads nothing of the edited file. It is the script of a crate that has an assembler build a library, and the archive it leaves is not the same twice: two runs, the same length, other bytes. Each command’s record holds the archive it saw and the library compiled from it. A hit of one command puts its own back, and the next command’s record then describes a target that is gone, which is the `in-place validation failed … output_kind=rlib output_change=contents` at the head of the report. One script whose output differs was enough to take 508 compilations along under the old rule. Under the new one it takes the script and three compilations. It should take nothing, since the library differs in bytes alone, and that is written down.

Three more things the sequence showed, all of them in 0.22.258 as well and all written down. The step after Clippy and the other packages’ tests took 100 s in both: neither of the package’s own records could be placed (`nothing to start from: the earlier build's outputs could not be placed here`), the build went on from the other command’s record, and Cargo compiled 374 units from the leaves up and ran 70 build scripts for real, with 159 C compilations. I do not know yet why Cargo held them for stale. The command after every build from nothing misses once and has Cargo find nothing to do, 2 to 3 s there: where the `cc` crate’s archiver removed a file that was not there, the record says the file has to be absent, and the file is the record’s own output. And in a checkout that was copied, so that the target counts as one several workspaces have used, the same command over and over is answered by two records in turn, each putting 247 MB back.

Three scenarios, each of which fails on 0.22.258: the script only the other command runs, with the same command again, its record put back in an empty target and the other command after it, which must fail where the script’s new answer does not compile; a library of the other command’s that the test build uses, made again for what its script says now beside a crate whose script nothing changed for, with both records put back alone; and the old scenario for an unrelated test build with a script that says its piece to the script of a package that links to it, in a variable and no file.

Also not done, and written down. The other command’s files that go out of the record are taken out of the target directory too, as a build from nothing would not have them, and the other command puts them back from the cache on its next run: 56 of 103 files on the small workspace. They could stay where they were found. And a `test -p` of a package misses after an edit to a crate it does not need, where its record rests on a build that holds the crate: Cargo runs once to find nothing to do.

## 2026-12-17 · Jato 0.22.258

Two things were left after 0.22.257 on the 158-package workspace. A script that runs again started in directories from which everything it had written was taken away, so its Cargo asked for every compilation and linked every program again: 265 s for an edit that Cargo alone answers in 113 s. And the Olo lead sent the `jato why` of the first release build before a push under 0.22.257: 587 s, and `not stored: … removed …/out/lib….rlib (owner=nested_cargo path_class=script_out read=0 probe=1 update=0 removal=1 capture=captured proof=changed_bytes)`.

The second first, because it is the smaller. A script’s Cargo takes the archive of a changed crate away before its compiler writes the next. In a target directory that no record of this version describes nothing says what the old bytes were, and the build was refused because a file had changed under it. Nobody had read the file: the Cargo asked whether it was there and removed it. For the compiler that wrote there afterwards the file was missing, as it is in a build from nothing, and that is what the record now says: missing, and an output. The same for a name that Cargo gives anew to what a compiler wrote.

The first took most of the day. Four things had to be so before a script’s Cargo could keep its target.

Whose input a file is. A script’s Cargo asks about every source file of the crates it builds: is it there, when did it change, where does its name lead. Those questions were recorded as the script’s own, so every edit to such a crate made the script one whose inputs had changed, and a script whose inputs have changed finds nothing of what it wrote. They are that Cargo’s asking now and no input of the script. The script runs again all the same, by another rule: a build script whose own Cargo’s compilations are to be made again runs again, because nobody else could have that Cargo make them.

What may stay. Where that rule is the only reason, the build goes on in the target directory it was made in, the record took no fingerprint from the target and nothing is planned again, the script’s Cargo keeps what it holds in its profiles. What the compilations to be made again wrote is left out with every copy of it, and what the script’s own programs wrote elsewhere. Whoever read a kept file that will change is made again too, and that is asked again until nothing more follows.

What may not. Three tests that had passed for many releases failed at once: `was built again and ran where the one before it had`. Their script starts the program its Cargo builds, and the program leaves a file beside itself. Kept in place, the next program would have found that file. A record now says which of the build’s files each script, or anything it started, ran as a program, and nothing is kept where one of those is to be made again: a build script of that Cargo’s own, or a program the script starts. A build script of that Cargo’s that ran again in place leaves in its unit’s directory only what it wrote or looked at this time.

The marks. The new scenarios compare the whole target directory with one built from nothing, and two of them failed on files that had nothing to do with the edit: `.d` files and programs that named `…/mnt/target/inside/debug/…` on one side and `…/mnt/target/debug/…` on the other. A compiler that a script’s Cargo starts is told by the nearest `CACHEDIR.TAG` which directory its files are named from. Cargo writes that file only into a directory it makes itself, through a directory with another name that it moves into place, and no record ever held it. After a build was put back whole the directory was there without its mark, the next compilation in it was named from the directory above, was looked up as another command and written with other bytes. That was so in every release that put such builds back. The marks below the top of the target directory are recorded now, are never taken out of a directory that stays, are put back with anything else below them and left for Cargo to make where nothing else is.

The other script. The finished binary went on in place in the target that had been built and measured, and not in a new one. An edit straight after the first build there was left to Cargo, 261 s and 313 s, and two more builds followed, 168 to 214 s and 9 to 10 s, before one went on. `in-place validation failed … change=added` named no path. With the path in the line it was a directory that another build script makes for a Cargo of its own, and that script had not run again. The record of a build in an empty target says of such a directory that it was not there. It is taken for the script’s own where that Cargo’s compilations lie below it as recorded, under that Cargo’s locks, and until now only for a script that runs again or where nothing has changed at all. With more than one such script, as soon as one of them ran again the other’s directory stood for a file that should not be there. A script that does not run again and keeps every file it wrote has its directory now as it has where no script runs, each of its files checked in its place.

Two more were behind it. The record after such a run said of the script that had run that it found its directory, which is true of that run and not of a build from nothing, and named the directory for that Cargo’s compilers alone: the next edit was left to Cargo again. A script that ran again for its own Cargo’s compilations alone made its directory where there was none still, and the record goes on saying so. And the record named the empty directory that a build script of that Cargo’s writes to as one the build needs, which nothing puts back into an empty target. The refusal says which path it was now, and why a directory is not taken for its script’s.

Records say more than they did, so whole builds are recorded again once (v51).

The same clone as for 0.22.257: 158 packages, 3,639 compilations in one `jato check --workspace`, four build scripts that build daemons for other machines with zig. 64 cores, 251 GiB, Btrfs, 16 jobs, a cache of its own, Cargo alone at the same time in a target of its own, load 67 to 119 from other projects’ builds, one run a line:

| `check --workspace` after an edit | 0.22.257 | 0.22.258 | Cargo alone |
| --- | --- | --- | --- |
| to a crate the nested builds compile and their script watches | 265 s, then 13.6 s, then 0.7 to 1.1 s | 129.5 s, then 7.8 s, then 1.0 s | 126.7 s, then 1.2 s |
| the same again | | 138.1 s, then 4.7 s, then 0.47 s | 134.8 s, then 1.1 s |
| and a third time | | 87.0 s, then 5.4 s, then 0.43 s | 84.1 s, then 1.4 s |
| to a crate the nested builds compile, which their script does not watch | 159 s, then 6.9 s, then 0.37 s | 106 s, then 8.1 s, then 1.0 s | 3.1 s, then 1.7 s |

For the first edit 15 of the 3,639 compilations are made again where 0.22.257 made 225 again, four units are compiled where it compiled eight, and recording takes 2.1 to 2.8 s where it took 32 s. What is left over Cargo’s own time is about 3 s.

The last line is where Jato and Cargo differ on purpose, and it is still 106 s against 3 s. The script does not name that crate among what it watches, so Cargo alone leaves the four daemons as they were, older than their sources. Jato has the script run again because its compilers read the file. It is the Olo lead’s to decide whether the script should name the crate. A line in the checklist is for saying so in `jato why`.

The upgrade is not free. In the target 0.22.257 had built: 186 s with every unit asked for once and 39 s of it recording, 218 s because the nested Cargos had written their saved compiler answers anew and their scripts ran once more, 18 s for zig’s directory, then 1.2 s. Each has a line in the checklist.

In a new target directory of the clone with all of it, load 35 to 92, without Cargo alone beside it: 179 s for the first build with almost every compilation answered from the cache, an edit straight after it to the crate the nested builds compile 116 s with 15 of the 3,639 compilations made again and 3.2 s of recording, then 8.6 s, then 1.05 s; the edit again 132 s, then 13.2 s, then 0.54 s.

Qualified on the clone two ways, before the last three changes and again after them. Before: the same sources built from nothing with a cache of its own, 982 s, against the target the measured builds had left. 36,348 files each, none on one side only, 42 that differ. Eighteen are what build scripts printed while their C compilers finished in another order. One is a source file that a build script writes differently every time it runs. Twenty-three are the metadata of that crate and of the three edited ones, with what is compiled from them: rustc, compiling a library again from its saved state after an edit that changes nothing in its metadata, leaves the metadata file as it was, and a compilation of the edited source from nothing writes another, 2,501 bytes against 2,503 for a crate of three lines without Jato. Then every compilation asked for one at a time in an empty target at the same place, from the cache the measured builds had filled: 4,051 answered by a record that matched and 4 not, each the few lines of C++ a driver writes to try flags on. The target that came of it against the measured one: 36,348 files each, 21 differ, all of them what build scripts printed.

After the last changes, with the finished binary, 8 jobs and a load of 100 to 130: the same sources from nothing with a cache of its own took 1,540 s. Against the target the builds above had left, 36,348 files each and none on one side only, 50 differ. Fourteen are what build scripts printed. One is the source a build script writes differently each time. One is a file in which another build script writes down the number of jobs, which I had changed from 16 to 8 between the two builds: Cargo runs no script again for that. Thirty-four are the metadata of those two crates, of the edited one and of what is compiled from them. One at a time in an empty target at the same place: 4,050 answered by a record that matched and the same 4 not. My comparison of that tree went wrong. I had moved the measured target out of the workspace, the script took the workspace to be where the tree lay, and both trees were gone before I saw it: the comparison of trees for one at a time is the earlier one. A new target directory with whole builds on, 8 jobs and a load of 120: 391 s, then 14.6 s, then 2.2 s.

The oldest Cargo. The gate with Rust 1.89 failed six of the new scenarios, the first time they ran there. That Cargo keeps a unit’s files under other names and what a script said beside the script’s directory, and it writes the compiler answers it saved and the list of files a unit was made from in an order no two of its runs share. The comparison of two targets has to know that. A crate of two files in a target no record describes has its list read and written anew with other bytes half the time, and its script then runs again as the rule says: the scenario for an archive taken away has a crate of one file now. One of the six was Jato’s. That Cargo makes a directory for each profile’s libraries and tells every compiler to look there, and where it builds for a machine it was told, the one for this machine holds nothing. A compiler made again listed it, the record after a script had run again for its Cargo’s compilations named it as a directory the build needs, and nothing puts an empty directory back: the build started from its record where it should have been put back. Such a directory is no input where it holds nothing and lies in a profile that Cargo keeps. The eight scenarios pass there three times running.

Seven scenarios in the suite, each comparing the target file for file with a build from nothing in a cache of its own after every step, and putting the build back in an empty target: a changed crate of a script’s Cargo, a text a crate takes in and a change that looks older than what was made from it; a target built before Jato knew of it, with a changed crate; a build script of that Cargo’s that writes another file each time it runs; a Cargo told which machine to build for, edited twice, put back whole with both marks and edited again; a test build, which starts from its record; a second checkout, which starts from the first one’s record, has everything compiled and keeps it from then on; and two scripts with a Cargo of their own each, one in a directory it makes itself for a machine it names, with a changed crate of the one straight after the first build, then of the other, the build put back and an edit after that. Four unit tests: the rule for a script’s own Cargo and where it is light, what a Cargo took away unread, a unit named at any depth, and the marks.

Not done: a test build still starts from its record and has the script’s Cargo ask for everything, and so does an empty target or another checkout. After a build that went on in place the same build again is not put back at once where a script made a directory: Cargo is asked once more, 4 to 13 s there with nothing to compile, and the build after that is put back in half a second.

## 2026-12-17 · Jato 0.22.257

The Olo lead wrote that nobody there repeats a whole-workspace check, that builders run `-p` commands, and that the one build they wait for is the release build before each push: 441 s and 446 s the last two times, `not stored: … removed …` both times. I measured on a clone of that workspace with a cache of its own: 158 packages, 3,639 compilations in one `jato check --workspace`, 203 build scripts, four of which start Cargos of their own in directories they make in the target and build daemons there for other machines with zig. 64 cores, 251 GiB, Btrfs, 16 jobs, load 37 to 97 from other projects’ builds, one run a line.

0.22.256 never recorded a check there in a built target. A repeat with nothing changed took 100 to 133 s, every time, where Cargo alone takes 0.9 to 2.7 s. Five things were wrong, each behind the one before.

The allowance. A script’s Cargo gives each program it links a second name and removes the first before the linker writes it again. Jato reads such a file before it goes, to say afterwards whether what was written is the same. One build could read 128 MiB that way and no single file of more. Those four scripts link four programs of 50 MB and six smaller ones, 273 MB together. No build was recorded. The allowance is 2 GiB now, counted over the files and not for each, and the refusal says which check failed.

The profile for this machine. Where the directory a script made is itself its Cargo’s target directory and that Cargo is told another machine, what it builds to run here, build scripts and procedural macros, is in a profile directly below the directory. By its place that reads like a profile of the outer Cargo. The check that says the directory is the script’s doing went by the compilations further down and took the compilers of this profile, which had looked the directory up on the way to their own files, for strangers. The build could not go on in its own target.

What a script printed. A script’s Cargo keeps what each build script it ran printed. Four crates there compile C through zig and print a line for each compiler in the order they finish, another order every time. Cargo reads the old file and writes it anew, which no record can put back, so the record says that script has to run again. It ran again, found the file of the run before, and the next record said the same. What a script’s Cargo kept of a script’s printed lines now goes with everything else the run wrote.

The file a script found. What a script that ran again wrote before and not this time is taken away. A driver for C compilers writes a few lines of C to try flags on, and only where the file is not there. Run again it found the file and left it, and Jato took it away while the record said the script had read it. That record held nowhere, and every build after it began with Cargo looking at everything: 135 s, 208 s, 218 s with nothing changed. The file stays where the script went by it. The first fix only saw a script that opened the file. On the clone the script was answered from its record of an earlier run and opened nothing, so now the record that answers says what it went by.

Readers by bytes. Who is made again because a script runs again was found by the bytes of what the script wrote, since Cargo copies what a compiler wrote before another opens it. Those few lines of C are the same in every crate. A script of a nested build that ran again had four tree-sitter grammars’ scripts in the outer build run again with it, and everything made from them: 770 of the 3,639 compilations and 515 units in the outer Cargo, where Cargo alone compiles three. A file that a compiler or a script of the build wrote is now known by where it is, and only what nobody of the build wrote by its bytes: 228 compilations and nine units.

The same on the clone with all of it, against Cargo alone in a target of its own at the same time:

| `check --workspace` | 0.22.256 | 0.22.257 | Cargo alone |
| --- | --- | --- | --- |
| nothing changed | 100 to 133 s | 0.36 to 0.38 s | 0.84 to 0.91 s |
| empty target, compilers answered from the cache | not measured | 187 s, then 6.5 s, then 0.56 s | not measured |
| edit to a crate no nested build compiles, 59 units | not recorded | 5.6 s, then 3.7 s, then 0.36 s | 5.0 s, then 0.89 s |
| edit to a crate the nested builds compile, which their script does not watch | not recorded | 159 s, then 6.9 s, then 0.37 s | 3.0 s, then 0.9 s |
| edit to one their script watches | not measured | 265 s, then 13.6 s, then 0.7 to 1.1 s | 113 s, then 1.4 s |

The third line is not the comparison it looks like. Cargo alone compiles three units and leaves the four daemons as they were, because the build script that carries them does not list that crate among what it watches. Jato has the scripts run again because their compilers read the file. I told the Olo lead. An edit to a crate that the script does watch has both build the daemons again. At the same time, under a load of 110: Cargo alone 113 s and four units, Jato 265 s and eight, 32 s of it recording, then 13.6 s, then hits in 0.7 to 1.1 s against Cargo’s 1.4 to 1.9 s.

Three things stay slow there, and each has a line in the checklist. A script that runs again starts in directories from which everything it wrote was taken away, so its Cargo asks for every compilation again and links again, 143 s of the 159. The run after a build in which a script ran is not yet a hit: zig leaves a directory of its own outside the target that the record cannot put back, and one more run of 4 to 7 s settles it. And the first build after a new Jato in a built target has Cargo look at everything once, as before.

A change to the build script of a crate that a script’s Cargo builds is still not recorded the first time (`was built again and ran where the one before it had`). In a small project the build after it was recorded and the two after that were hits.

Four scenarios in the suite. A script’s Cargo with a profile for this machine below the directory its script made: again, put back, edited, and a check that rests on it. A script of that Cargo that never prints the same twice. A script that writes a file only where there is none, run again by Cargo, and then answered from its record in a target whose build wrote the file. Two crates whose scripts write the same bytes. Each fails without its change. Five unit tests: the allowance, the refusal, the rule for readers, and the profile for this machine and its lock. The last two show that the profile is found and held; nothing in the suite fails without the lock, which keeps a Cargo at work there from being overlooked.

## 2026-12-17 · Jato 0.22.256

A wrong answer, found while measuring. A smaller look-alike than the 150-crate one: six libraries in a chain, a program, and a build script that starts two Cargos of its own in directories it makes in the target. Check, build, Clippy and a test build, twice. An edit to what the script’s Cargos build, and the four commands twice more. Then a function in the middle library that Clippy objects to, and `jato check`, `jato build`, `jato clippy --workspace`. Clippy printed nothing and checked two crates. Cargo alone prints two warnings and checks four. 0.22.254 did the same, and the answer was recorded: asked again, Jato put it back as a hit.

The target said how. Clippy’s unit of that library had its metadata from before the edit and a freshness record timed four milliseconds after it, which is when the check before it had put its files back. Cargo trusts a freshness record by its time, so it took the library for linted.

Three steps led there. A check that rests on Clippy’s build takes Clippy’s compilations into its own record as another command’s, and Cargo’s freshness records of them as files Cargo wrote. When a source changes and the check starts from that record, Clippy’s compilations are out of date, and the new record leaves them out, but it carried their freshness records along, since nobody had removed them. A later check that starts from that record puts every file of it back with one new time, those freshness records among them, beside whatever metadata Clippy last wrote there. And Clippy, resting on that check as an up-to-date build, counted the records as verified and did not have Cargo look again.

The change is in the two places. A record keeps what Cargo keeps of a unit, its freshness record and what a build script printed, only where a compilation or a script the record keeps wrote for that unit, or where Cargo looked into the unit’s directory in this build. And where a build starts from a record, the freshness records of another command’s compilations that are to be made again are left out with them. Whole-build records are now version 50, because any record from before can hold the one without the other. Compilations are found as before.

I tried the upgrade on the target 0.22.255 had left in that state, with its cache. 0.22.255 answered `jato clippy` with a hit and no warnings. The new build found no record to trust, had Cargo look at every unit, checked eight crates and printed both warnings.

The fix alone was slow in one place, and it showed what the orphaned records had been covering. On the 150-crate look-alike Clippy took 25.8 s, 3.9 s and 4.7 s in three rounds with nothing changed, where 0.22.255 took 0.45 s, 0.09 s and 0.07 s. Its build was never recorded there (`not stored: inconsistent observations` of a freshness record the script’s Cargo keeps), so every Clippy rested on the check and, with no records of its own units vouched for, had Cargo compile all of them again. It went unrecorded because Jato told the script’s Cargo that its freshness records were missing while two such Cargos ran at once. The other change in this release, which I had ready, ends that: a command rests on a build whose script made a directory for a Cargo of its own when the directory is known to be the script’s, and then answers for that Cargo’s freshness records, so it is not asked for its compilations again. With both, the three Clippy rounds took 0.07 s each, every build was recorded, and the 32 commands took 89 s against 95 s for 0.22.255 and 36 s for Cargo alone (64 cores, Btrfs, load 50 to 70 with the release gate running beside it).

File for file: the target those 32 commands left, against the same sources built from nothing in the same place with a cache of its own. 4,866 files in both and none in only one. 4,562 identical. 302 library archives differ in the random name of the session’s code unit and its mention in `lib.rmeta-link`, and two build-script transcripts in the lines the script’s Cargo printed while it waited and how long it took. My first comparison was against a copy in another directory and was wrong to make: 623 dependency files differed, because a compiler’s own `.d` file names the cache’s mount point. That is noted to fix.

Two tests. One asks what the check’s record holds: Clippy, a check that rests on it, an edit, the check again, and that record put back in an empty target. Without the change two of Cargo’s freshness records are there with nothing beside them. The other is the look-alike made small, with the two Cargos, through the edit and the function Clippy objects to, mended afterwards. It passes without the change too: with a Cargo home of its own every build is recorded, and the wrong answer needed one that was not. I could not make the suite show the answer itself, and say so in the test.

The first push of this release failed one of GitHub’s four test jobs in a test from the release before: forty links while the first is replaced. Two of 20,000 answers there were not the file, and the test did not say what they were or whose. It counted the kernel’s own answer and Jato’s in one number. It now asks each separately. Followed one link at a time the name leads to its file every time, a refusal for too many links is never passed on, and anything else the kernel says of a name whose link is being replaced is reported with a failure and is not one. With the fallback taken out the test fails on this machine as before (17 refusals passed on, of 26). What the runner’s kernel said is still not known, and is noted to find out.

## 2026-12-17 · Jato 0.22.255

With 0.22.254 out I ran a larger look-alike through the commands a person uses, one after another in one target: 150 library crates in a chain, each using the one before it and the one seven back, a program, and the build script with a Cargo of its own. Check, build, Clippy and test, twice, then again after each of three edits. Jato took 153 s and Cargo alone 36 s. Repeats with nothing changed were faster than Cargo (30 to 180 ms against 150 to 250 ms). Everything that had to run was slower: a check from nothing 13.2 s against 4.6 s, a check after an edit to the last crate 0.7 to 1.5 s against 0.2 s.

The edit first. Cargo ran one compiler and took 0.2 s alone. Watched, the kernel reported 24,000 of its calls, and Cargo waited for each. A count by call and program showed two kinds and one program: Cargo itself, 11,950 `statx` calls and 11,680 opens. The `statx` calls had an empty name: Rust reads a file by opening it and asking the descriptor how long the file is. The library in watched programs made that call in the open because it could not note a name, and Jato did nothing with the report. The opens were of freshness records. Cargo opens the record of a crate once for every crate that uses it, 152 times for the first crate of the chain, and each was reported because Jato may answer that the record is not there, to have Cargo make it again.

The compiler was next: 3,300 reported calls for the program’s crate, 2,727 of them `readlink`. rustc asks for the real name of each library, and the C library’s `realpath` asks about every directory from the root down from inside itself, where the library in the program does not see the call. 196 questions about `/home` in one compilation.

Three changes, all in that library, none in what is recorded. A question about a descriptor is made from the address the filter lets through, without a note. `realpath` has a stand-in that asks the same questions in the same order, each noted. And a freshness record is opened in the open until Jato has let that thread open that name once. I first had the library ask Jato once in each program whether it would ever decide anything there. That answer is no good in a built target, where Jato decides about every record by name. What does hold is that Jato decides by who opens a record and what the record is, so what it let through once it lets through again. A refusal is not kept, a name relative to the working directory is not kept, and another thread is another reader.

The stand-in for `realpath` gives the C library’s answers on 120 names: links by name and from the root, links that go round, forty links and forty-one, names that end in a separator or a dot, names that are not there, and names of 4,500 and 6,000 bytes. It allocates, which nothing else there does: the answer when it is asked to, and room for a name longer than a kilobyte. A working directory whose own name is too long to open is left as a known difference.

Measured on the build server (64 cores, 251 GiB, Btrfs, load 20 to 35), each contender in its own copy with its own cache, in alternation. The compilation with 150 libraries: 390 reported calls instead of 3,300, 56 to 71 ms instead of 102 to 108. Cargo’s part of the edit: 440 instead of 24,000. The check after the edit: 0.43 s, 0.71 s before, Cargo 0.20 s. The check from nothing: 9.6 and 10.3 s, 13.2 and 14.1 s before, Cargo 4.4 and 4.9 s. The whole round of commands: 95 s, 153 s before, Cargo 36 s, though my own test build ran beside that one and a few of its steps show it.

The first push failed on GitHub’s runners in one new test, and nothing was published. The test had asked that a build of a sixteen-crate chain after an edit be told of twice what the kernel reports. Here that is 4,479 calls to 873. On Ubuntu 24.04 it was 2,798 to 2,375 with the stable toolchain and 2,320 to 2,778 with 1.89: some 1,900 more reported calls for the same build with the same compilers. The tests of each of the three changes by itself passed there. What a program is asked about before it has loaded, and what a linker does, differ from one system to the next, and a test of totals takes all of that in. The test now checks two chains after the same edit, one of four crates and one of sixteen, and asks that what the twelve further crates add is told: 660 told to 48 reported here, 468 to 313 with the library of 0.22.254. What Ubuntu’s 1,900 calls are is an open item.

The second gate then failed once, in the stored-in-one-file run, in the test of `realpath`: what was recorded of a link forty links from its file said “too many links” in the run the kernel reported, and a file in the other. Neither run was wrong about what it had been asked. The kernel follows forty links, and it keeps its count when it starts a walk over, which it does when a name on the way is replaced or thrown away meanwhile. A loop that replaces the first link of a forty-link chain with one that says the same had `stat` of the fortieth refused 903 times in 287,650 here (Linux 7.3.4), 752 times for the thirty-ninth, 502 for the thirtieth and never for the twentieth. Jato looks at every name it records, so a chain of more than twenty links could be recorded as failing, and a record compared with it as changed. Asking again was the first fix, up to eight times, and the third gate failed in three of its four runs in the test written for it: under load the kernel refused the same chain up to fifteen times running (measured: 440 single refusals in 263,306 walks, and 42 runs of two to fourteen). A refusal for too many links is now not believed at all. Jato follows the name itself, one link at a time, asking the kernel about one name at a time and never through a link, and counts to forty as the kernel does. A second test holds that walk against the kernel’s for names that end in a separator, go up through a link, go round, and lead nowhere. The first test replaces a link over and over while it asks 20,000 times; with the walk taken out it fails.

What is left is written down. A note costs three calls of its own, and the check from nothing sends 315,000. Recording a small compilation costs 10 ms. Listings are still reported. And the larger part of the 95 s is not watching at all: commands that follow one another in one target still have Cargo asked about every compilation in places, which is the next piece of work.

## 2026-12-17 · Jato 0.22.254

What 0.22.253 left open was the built target. In the look-alike of Olo’s workspace a change to a crate that the build script’s own Cargo builds had `nothing to start from` in two commands in a row. Each time Cargo was asked for every compilation of the earlier build again. The first build was not stored (`removed …/out/oa`), so the second repeated it. That is the shape of Olo’s report, where each of the two commands had 1,357 crates made again.

Two things kept such a build from going on where it stood. `jato build` goes on from the build in the target when a script has to run again, but the directories the script had made for its Cargo were recorded as missing, and nothing said they were its own. A test build never went on in place with a script to run again at all, whatever the script: a plain script that reads one changed file had Cargo asked for everything.

The live check already knew how to prove such a directory: by what the script’s Cargo compiled below it, held exactly as recorded, under that Cargo’s profile locks. The in-place continuation now uses the same proof, for the script that runs again and for no other, and a test build whose live check stops at a script that has to run again goes on in place like any other build. Nothing is taken from the target that an in-place continuation did not take before. The script finds its directories, its Cargo is asked for the inner crates again and gets the unchanged ones from the cache.

In the look-alike the edit now costs one build: `jato test --no-run` says `continuing in-place from recorded build in 13 ms`, is stored after 1.1 s, and the next `jato test` puts the complete build back and runs its tests in 99 ms. `jato build` is stored after 0.8 s and put back in 22 ms. With 0.22.253 the first command there was not stored and the second asked for everything again. A directory the script looks for and that somebody made, or the script’s own file replaced by another, still leaves the build to Cargo.

Two tests of a script that writes over a file it examined (`repeated_test_selection_keeps_real_compiler_probes_fresh`) now see the build go on in place where it was started from the record. Either way takes the same files from the target: what the script wrote and did not look at.

Three unit tests asked for a lock the instant its holder let go: the compiler places’ statistics, a session’s publication lock and the analyzer targets’ expiry. A program another test is starting holds a copy of every open file until it runs, so on a busy machine each failed about one run in four. They wait for the lock now, as the fourth did in 0.22.253. Thirty unit runs in a row pass.

Verified with `cargo fmt --check`, locked all-target `cargo clippy -- -D warnings`, all 4 skill installer checks, and full `cargo test --locked` (536 unit, 642 Cargo, 40 fresh mount checks + safe mounted Cargo and standalone controls) across default, `JATO_NOTES=0`, `JATO_STORAGE=packed` (with upstream `mold` and pinned nightly), and Rust 1.89.0.

## 2026-12-17 · Jato 0.22.253

Olo’s release run on 0.22.250 built its suite in an empty target in 1,831 s, and the next two commands in that target each had 1,357 crates made again, the first `proc-macro2`. Both said `target/armadad now exists (of 1 recorded)`. Its `armadad-carried` build script makes `target/armadad/<triple>`, writes two wrapper scripts there and starts a Cargo with that directory as its target. Only the first line of `jato why` was kept, so what kept the build from being checked where it stood is not known; Olo keeps the whole report from now on. A look-alike with Zig, cached compilations and an edit, run with the public 0.22.250 binary, checks the second command in place in 60 ms.

The look-alike showed two faults of the same family. A build put back whole had no `.cargo-lock` in the nested profiles, since no record holds Cargo’s lock files, and a profile without one is left to Cargo. `jato build` then delegated the whole target. `jato test` asked Cargo for the script again: its Cargo made part of the nested build again, the build was not stored (`removed …/out/inner`), and the next command built again. A restore now makes the empty lock where it put files back, and the next command is checked in place in 5 to 7 ms. And no build could start from a record whose script had made a directory: the nested compilers’ outputs lie below a name the script found free, and `restore_parts` refused them all (`a restored output would change a script input`). In an empty target those compilations are now left out with what the script wrote, and the script runs again where it finds nothing.

A third change did not survive its tests and is not in this release. In a populated target I had the start take away the script’s directory, and the objects a `cc` script had written after looking for them, so that the script would find the names free again. Three existing tests say why that is wrong: a script that Cargo runs again must find what is live in the target, as with Cargo alone, and the directory rule removed a directory somebody else had made beside the inner target. The build in such a target is Cargo’s to make. What is still missing is its record. After a change to a nested crate the look-alike has nothing to start from in two commands in a row: Cargo is asked for every compilation again, the first build is not stored (`removed …/out/oa`, the nested Cargo taking its previous program away before it links), and the second is. That is the shape of Olo’s report, and the next thing to mend.

One unit test failed once in fifteen runs: analyzer targets were not expired because a program another test was starting still held a copy of their locks. The test now waits for it.

Verified with `cargo fmt --check`, locked all-target `cargo clippy -- -D warnings`, all 4 skill installer checks, and full `cargo test --locked` (536 unit, 641 Cargo, 40 fresh mount checks + safe mounted Cargo and standalone controls) across default, `JATO_NOTES=0`, `JATO_STORAGE=packed` (with upstream `mold` and pinned nightly), and Rust 1.89.0.

## 2026-12-17 · Jato 0.22.252

The retained reports showed what still kept Olo’s builds with a nested Cargo from being recorded. Zig’s cache manifests under `~/.cache/zig/h` did it fifteen times in eight days: eleven changed after `zig cc` read them, three were opened for update with no first digest and one past the 32 MiB allowance. Two of those builds on Dec 16 had run 478 s and 101 s. A linker replacing its previous probe (`libudev-sys`, `check_udev_hwdb_new`) did it seven times, the 128 MiB allowance for objects a nested build replaces four times (one build asked for 409 MB in 3,690 files), and a nested Cargo rewriting a script’s `run/stdout` once.

Each has one build script changing something only it had examined. That script is the command that changed what it had read: run again and not stored. The rest of the build is kept, as test builds already kept it for a probed file in `OUT_DIR` and 0.22.251 for a nested Cargo’s `.rustc_info.json`. The file stays in place, is no output, and the record is one to start from with that script run again. This now covers a file in a build script’s output directory in any whole build, a file a nested Cargo asked about before writing it anew, and a file outside the workspace and the target that one script read and then changed or could not be shown to have left alone. A second link, a second script, a stray and a file Cargo or its compilers examined are refused as before. `jato why` names the first such file with the details a refusal gave and counts the rest. The object allowance is 1 GiB; reads ran at 0.2 to 1.9 GB a second in the reports.

Reproducing with Zig 0.16.0 and with plain Cargo turned up three older faults. A file a build script’s process opened by an absolute path inside the workspace is kept under both names, and the copy under the absolute name belonged to no script: a change to it left `nothing to start from`. That covered every file read through `CARGO_MANIFEST_DIR` and every crate a nested Cargo builds. The copy now goes to whoever examined the file. A program the script built and then started counted as a build script built again where the earlier one had run, though all the script wrote before had been left out; it is that script’s output and goes by the same rule. And the 0.22.251 item, `removed …/out/inner` after an edit to a nested crate, went with the first: the build now continues from its record.

By hand on the final binary: a nested Zig build of six C files was recorded at every step through two C edits, their repeats and an empty target. A nested Rust program that leaves a file named for its version left only the current one after each edit, and the build after each edit was put back whole. A 40-crate nested build took 1,148 ms for an edit in a leaf crate and 32 ms for its repeat with a debug build of this version, against 729 ms unrecorded and 366 ms with the installed release build. The installed 0.22.251 reproduced each refusal first.

A continued nested build is not yet put back whole in an empty target: the script’s Cargo found `examples` and `incremental` there from its earlier run, and the record says so. It starts from the record with the script run again. A populated target that no record vouches for still ends in `removed …/out/inner`.

Verified with `cargo fmt --check`, locked all-target `cargo clippy -- -D warnings`, all 4 skill installer checks, and full `cargo test --locked` (535 unit, 640 Cargo, 40 fresh mount checks + safe mounted Cargo and standalone controls) across default, `JATO_NOTES=0`, `JATO_STORAGE=packed` (with upstream `mold` and pinned nightly), and Rust 1.89.0.

## 2026-12-17 · Jato 0.22.251

Two builds that were running when 0.22.250 was installed at 06:11:22 UTC were left unrecorded: `~/.cargo/registry/index/index.crates.io-…/config.json` had changed while they ran, and the file’s time was the install’s to the second. One was a six-minute Olo test build. A build that ended three minutes after the 05:00 install said the same. `cargo install` looks the locked versions up for yanks and writes that file again each time. With `--offline`, the same prebuilt target installed the same binary and left the file alone. The installer now publishes that way: its own build has just fetched every locked crate. The installer test records the arguments of each Cargo the installer starts.

Four more of the day’s unrecorded Olo builds were each the first after an install to run a build script that builds another target with Cargo, at 00:20, 02:01, 05:03 and 06:18 UTC: `changed target/armadad/aarch64-unknown-linux-musl/.rustc_info.json, which had been read (owner=nested_cargo path_class=rustc_info … proof=size_or_mode)`. Cargo knows a compiler by its wrapper’s path, size and times as well as by its own, so a new Jato makes every Cargo discard its saved compiler answers and write the file again. A copy of the same Jato binary moved over the old one reproduced it in a small project: the script’s Cargo wrote a new fingerprint and the outer build was refused.

Keep such a build. Only one script’s Cargo may have touched the file, reading it before it wrote it anew, with nothing removed, linked, updated in place or executed. Where the file is one the recorded build this one started from made, the two are one build and the record holds the file as it was left. Otherwise the file stays where it is, is no output, and the record says its script has to run again, as test builds already say of a probed file in `OUT_DIR`. No recipe changes and older records keep their meaning.

By hand on the fixed binary: the build after a replaced Jato continued in place from the recorded one and was stored, its repeat was put back whole, the same again with the file deleted brought back the new fingerprint, and an empty target started from the earlier build with the script run again. With `{}` written over the file by hand, the build was stored, its repeat said the file `needs its build script to run again` and continued in place, and the one after was put back whole. A script that read the file itself is still refused, and so is a second script at the same file.

An edit to the crate the inner Cargo builds, in a populated inner target, is still unrecorded (`removed …/out/inner`). It did not appear in the retained reports and stays an open item.

Verified with `cargo fmt --check`, locked all-target `cargo clippy -- -D warnings`, all 4 skill installer checks, and full `cargo test --locked` (535 unit, 637 Cargo, 40 fresh mount checks + safe mounted Cargo and standalone controls) across default, `JATO_NOTES=0`, `JATO_STORAGE=packed` (with upstream `mold` and pinned nightly), and Rust 1.89.0.

## 2026-12-17 · Jato 0.22.250

On 0.22.249 a search through `target/native-link`, a link to `../native`, linked 22 from a decoy beside the cache mount where plain Cargo and an unmounted build linked 11. A real search directory holding a relative library link did the same, and linked 44 from a fallback search when there was no decoy. A chained link, a dangling link, an `--extern` path, a link a build script made in `OUT_DIR` and a linked standalone `--out-dir` failed the same way. The chained case recorded only `alias -> native-link`, with no `..` anywhere.

Follow each redirected argument below the target one component at a time, links included. Keep the compilation on its original paths when a step leads above the target, when a chain loops or cannot be read, or when an output path leaves the mount. Check the immediate entries of each searched or written directory the same way. Links that stay inside the target still mount. Separate older results that read a relative link below the target without changing other keys.

Listing a directory of 20,000 entries took 5.5 ms on this host’s Btrfs, and the first version asked about the output directory several times per compilation. Each directory is now listed once, under the stricter rule when it is both searched and written.

The upgrade check ran on the final tree against the installed 0.22.249 with its cache. A direct link, a chained link and a library link in a searched directory each linked 22 and replayed 22 from that cache, then built and replayed 11 after the fix. A clean control gave 11 throughout. Verified with `cargo fmt --check`, locked all-target `cargo clippy -- -D warnings`, all 4 skill installer checks, and full `cargo test --locked` (535 unit, 636 Cargo, 40 fresh mount checks + safe mounted Cargo and standalone controls) across default, `JATO_NOTES=0`, `JATO_STORAGE=packed` (with upstream `mold` and pinned nightly), and Rust 1.89.0.

## 2026-12-17 · Jato 0.22.249

Reproduced the `rav1d` recording refusal with a cached script that replaced an archive in `OUT_DIR`. Keep the old file as a script input and bind a later compiler’s read to the restored output. Verify the file across staging and reject conflicting writers or overlapping reads. Live `rav1d` verification awaits deployment.

All 112 focused checks passed, with 14 unit and 14 Cargo tests each on default, `JATO_NOTES=0`, `JATO_STORAGE=packed` and Rust 1.89.0. The build replayed with the original file in place. Changing its contents, permissions or link count prevented replay. Verified with `cargo fmt --check`, locked all-target `cargo clippy -- -D warnings`, all 4 skill installer checks, and full `cargo test --locked` (533 unit, 635 Cargo, 40 fresh mount checks + safe mounted Cargo and standalone controls) across default, `JATO_NOTES=0`, `JATO_STORAGE=packed` (with upstream `mold` and pinned nightly), and Rust 1.89.0.

## 2026-12-17 · Jato 0.22.248

Check a relative `--out-dir` against the target after joining it to the compiler’s working directory. Keep paths literal when the suffix contains `..`. A parent in the configured target itself still permits a mount.

All 116 focused checks passed, with 16 unit and 13 Cargo tests each on default, `JATO_NOTES=0`, `JATO_STORAGE=packed` and Rust 1.89.0. Both parent paths produced the same executable output as rustc on repeated runs. The safe relative path also hit after clearing the destination. All four mount controls passed, including Cargo and standalone compilers reading a file visible only through the bind mount. Verified with `cargo fmt --check`, locked all-target `cargo clippy -- -D warnings`, all 4 skill installer checks, and full `cargo test --locked` (532 unit, 634 Cargo, 40 fresh mount checks + safe mounted Cargo and standalone controls) across default, `JATO_NOTES=0`, `JATO_STORAGE=packed` (with upstream `mold` and pinned nightly), and Rust 1.89.0.

## 2026-12-17 · Jato 0.22.247

Track each editor’s original folder URIs and their Cargo workspace roots. Apply removals before waking the editor and check active owners before sending a batch. Cancelling the entire batch lets queued queries resume without waiting for a reload.

All 112 focused checks passed, with 21 unit and 7 Cargo tests each on default, `JATO_NOTES=0`, `JATO_STORAGE=packed` and Rust 1.89.0. Tests covered shared roots, moved and deleted symlinks, diagnostic and reference filtering, and unload after the idle grace period. Real rust-analyzer 1.100.1 published E0499 in every mode. Verified with `cargo fmt --check`, locked all-target `cargo clippy -- -D warnings`, all 4 skill installer checks, and full `cargo test --locked` (531 unit, 633 Cargo, 40 fresh mount checks + safe mounted Cargo control) across default, `JATO_NOTES=0`, `JATO_STORAGE=packed` (with upstream `mold` and pinned nightly), and Rust 1.89.0.

## 2026-12-17 · Jato 0.22.246

Keep rust-analyzer document versions increasing across closes and reopens. Translate current diagnostics and clears to each matching editor’s version. Drop stale updates and suppress unversioned pushes after a buffer switch or reopen.

All 104 focused checks passed, with 19 unit and 7 Cargo tests each on default, `JATO_NOTES=0`, `JATO_STORAGE=packed` and Rust 1.89.0. Four clients checked routing across divergent edits, disk changes and reopens. Real rust-analyzer 1.100.1 published E0499 in every mode. Verified with `cargo fmt --check`, locked all-target `cargo clippy -- -D warnings`, all 4 skill installer checks, and full `cargo test --locked` (529 unit, 633 Cargo, 40 fresh mount checks + safe mounted Cargo control) across default, `JATO_NOTES=0`, `JATO_STORAGE=packed` (with upstream `mold` and pinned nightly), and Rust 1.89.0.

## 2026-12-17 · Jato 0.22.245

Keep a compilation on its original paths when a target argument walks through a parent directory. Separate old results with parent steps in target-relative inputs. The observer had translated the mounted path back to the project even when the linker read a different archive.

In three empty-target upgrade checks, the old builds returned 22 from a decoy, 44 from a fallback search and 22 from a build script’s search. All three returned the expected 11 after the fix. All 104 focused checks passed, with 15 unit and 11 Cargo tests each on default, `JATO_NOTES=0`, `JATO_STORAGE=packed` and Rust 1.89.0. All four mount controls passed. A safe Cargo compilation read a file visible only through the target bind mount. Verified with `cargo fmt --check`, locked all-target `cargo clippy -- -D warnings`, all 4 skill installer checks, and full `cargo test --locked` (528 unit, 633 Cargo, 40 fresh mount checks + safe mounted Cargo control) across default, `JATO_NOTES=0`, `JATO_STORAGE=packed` (with upstream `mold` and pinned nightly), and Rust 1.89.0.

## 2026-12-17 · Jato 0.22.244

Keep the requesting editor’s original text digest through both rust-analyzer queues. Reject stale reads before lookup or dispatch. During startup, cancel requests by client and ID and drop messages from detached clients.

All 100 focused checks passed, with 18 unit and 7 Cargo tests each on default, `JATO_NOTES=0`, `JATO_STORAGE=packed` and Rust 1.89.0. The fake server paused initialization and workspace loading separately. Seven stale reads stayed out of the backend and syntax cache. Of three clients using the same request ID, only the attached client that kept its request saw it run. Verified with `cargo fmt --check`, locked all-target `cargo clippy -- -D warnings`, all 4 skill installer checks, and full `cargo test --locked` (525 unit, 632 Cargo, 40 fresh mount checks) across default, `JATO_NOTES=0`, `JATO_STORAGE=packed` (with upstream `mold` and pinned nightly), and Rust 1.89.0.

## 2026-12-17 · Jato 0.22.243

Look up syntax results using the requesting editor’s buffer. Track each document’s revision across switches, closes and reopens so a late reply cannot enter the cache even after the original text returns. Editors with identical text still share reads. Check each editor’s text separately before retrying and never replay writes.

All 96 focused checks passed, with 17 unit and 7 Cargo tests each on default, `JATO_NOTES=0`, `JATO_STORAGE=packed` and Rust 1.89.0. The fake server held replies across editor switches, edits and closes. Verified with `cargo fmt --check`, locked all-target `cargo clippy -- -D warnings`, all 4 skill installer checks, and full `cargo test --locked` (524 unit, 632 Cargo, 40 fresh mount checks) across default, `JATO_NOTES=0`, `JATO_STORAGE=packed` (with upstream `mold` and pinned nightly), and Rust 1.89.0.

## 2026-12-17 · Jato 0.22.242

Look past missing entries when checking another command’s build in the same target. Search at most 16 history rows and verify at most one candidate for each of eight commands. A lookup error or a failed check ends the search for that command.

Switching between ordinary and locked builds and between plain and JSON test builds kept the current executables without extra compilation or delegation. All 104 focused checks passed, with 8 unit and 18 Cargo tests each on default, `JATO_NOTES=0`, `JATO_STORAGE=packed` and Rust 1.89.0. Verified with `cargo fmt --check`, locked all-target `cargo clippy -- -D warnings`, all 4 skill installer checks, and full `cargo test --locked` (523 unit, 632 Cargo, 40 fresh mount checks) across default, `JATO_NOTES=0`, `JATO_STORAGE=packed` (with upstream `mold` and pinned nightly), and Rust 1.89.0.

## 2026-12-17 · Jato 0.22.241

Use the same key to read and save test observation backoff. After a full run listed `/proc`, a filtered test in the same binary still recorded and replayed. A backdated fixture edit invalidated the pass. Rebuilding preserved the other filter’s backoff. Report the scope of skipped observations and classify incomplete ones.

All 120 focused checks passed, with 14 unit and 16 Cargo tests each on default, `JATO_NOTES=0`, `JATO_STORAGE=packed` and Rust 1.89.0. Verified with `cargo fmt --check`, locked all-target `cargo clippy -- -D warnings`, all 4 skill installer checks, and full `cargo test --locked` (521 unit, 630 Cargo, 40 fresh mount checks) across default, `JATO_NOTES=0`, `JATO_STORAGE=packed` (with upstream `mold` and pinned nightly), and Rust 1.89.0.

## 2026-12-17 · Jato 0.22.240

Reserve 16 MiB for native tools to snapshot settled outputs up to 2 MiB each when the shared 128 MiB cannot cover a read. Charge each attempt to one pool and keep the combined limit of 8,192 opens. Report charges by caller.

Reproduced a 2,192-byte object with 3,810 bytes left, below the 4 KiB minimum. In a Cargo fixture, `cc` replaced an identical object after the script used 128 MiB. The repeat hit and a changed object invalidated it. Live verification on ShiftUp awaits deployment.

Verified with `cargo fmt --check`, locked all-target `cargo clippy -- -D warnings`, all 4 skill installer checks, and full `cargo test --locked` (519 unit, 629 Cargo, 40 fresh mount checks) across default, `JATO_NOTES=0`, `JATO_STORAGE=packed` (with upstream `mold` and pinned nightly), and Rust 1.89.0.

## 2026-12-17 · Jato 0.22.239

Report why Jato could not verify a target file that a program read and replaced without a prior probe. Exercise a nested Cargo rewriting `.rustc_info.json` alone and after its parent script read it. Verify that an identical rewrite still records and replays. Distinguish a missing original digest from a byte mismatch.

Verified with `cargo fmt --check`, locked all-target `cargo clippy -- -D warnings`, all 4 skill installer checks, and full `cargo test --locked` (516 unit, 629 Cargo, 40 fresh mount checks) across default, `JATO_NOTES=0`, `JATO_STORAGE=packed` (with upstream `mold` and pinned nightly), and Rust 1.89.0.

## 2026-12-17 · Jato 0.22.238

Report the final reason an edit could not continue from a populated target. Carry the failed check and redacted input or output fields through candidate selection. Verify that a usable older build or a different Cargo command suppresses the decline. Exercise verification and delegation for both builds and launches, preserving the existing counters.

Verified with `cargo fmt --check`, locked all-target `cargo clippy -- -D warnings`, all 4 skill installer checks, and full `cargo test --locked` (515 unit, 628 Cargo, 40 fresh mount checks) across default, `JATO_NOTES=0`, `JATO_STORAGE=packed` (with upstream `mold` and pinned nightly), and Rust 1.89.0.

## 2026-12-17 · Jato 0.22.237

Reserve 16 MiB per build for final whole-build comparisons of external files larger than 4 KiB. Keep initial reads and script checks within the shared 32 MiB. Reproduce a 19,105-byte comparison with 16,638 bytes left and charge the entire read to the reserve. Cargo fixtures restored builds with 129 unchanged 128 KiB indexes, or 96 with script caching. Changed bytes, replaced files, extra links and exhausted budgets still prevented reuse.

Verified with `cargo fmt --check`, locked all-target `cargo clippy -- -D warnings`, all 4 skill installer checks, and full `cargo test --locked` (515 unit, 624 Cargo, 40 fresh mount checks) across default, `JATO_NOTES=0`, `JATO_STORAGE=packed` (with upstream `mold` and pinned nightly), and Rust 1.89.0.

## 2026-12-17 · Jato 0.22.236

Once the cache meets its hard limit, spare small results while the search for larger candidates can advance. Recheck the oldest 4,096 rows before using a saved position in a run of compact entries. Exercise shared objects, rollback, clock changes, explicit GC and filesystem headroom.

In each deterministic MDBX fixture, four trim cycles at the same limit reclaimed 896 MiB of simulated object data in total. With compact entries already skipped during optional trimming, the saved position reduced rows scanned per GiB reclaimed from 177,016 to 47,059 with 16,384 compact entries and from 288,108 to 65,783 with 24,576. Small evictions fell from 385 and 769 to one each.

Verified with `cargo fmt --check`, locked all-target `cargo clippy -- -D warnings`, all 4 skill installer checks, and full `cargo test --locked` (513 unit, 622 Cargo, 40 fresh mount checks) across default, `JATO_NOTES=0`, `JATO_STORAGE=packed` (with upstream `mold` and pinned nightly), and Rust 1.89.0.

## 2026-12-17 · Jato 0.22.235

Run clean binary edits directly at normal verbosity. Verify the recorded package, profile, colours and progress row before using them. Print the announcement only after publishing the executable. Let Cargo report warnings and failures. Compare pipes and terminals against Cargo 1.89.0 and 1.100.1, including quoted arguments, concurrent edits and a failed write after publication.

Verified with `cargo fmt --check`, locked all-target `cargo clippy -- -D warnings`, all 4 skill installer checks, and full `cargo test --locked` (509 unit, 622 Cargo, 40 fresh mount checks) across default, `JATO_NOTES=0`, `JATO_STORAGE=packed` (with upstream `mold` and pinned nightly), and Rust 1.89.0.

## 2026-12-17 · Jato 0.22.234

Distinguish seven dependency failures and six guard failures when a focused test returns to Cargo. Report the original failed check without reopening files. Keep the existing totals and count each new reason in the reserved space of the stamp header. Verify compatibility with older readers, unchanged index transaction IDs and a direct launch with a cached helper.

Verified with `cargo fmt --check`, locked all-target `cargo clippy -- -D warnings`, all 4 skill installer checks, and full `cargo test --locked` (506 unit, 617 Cargo, 40 fresh mount checks) across default, `JATO_NOTES=0`, `JATO_STORAGE=packed` (with upstream `mold` and pinned nightly), and Rust 1.89.0.

## 2026-12-17 · Jato 0.22.233

Explain why replacing a nested compiler input prevented recording. Keep the access kind for observed generated files during the build. Distinguish tools by invocation even when their event windows coincide. Exercise probes, reads, overlapping tools and writes by the parent script. Check that searches for missing files and identical rewrites can still be replayed.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 503 unit tests, 614 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-17 · Jato 0.22.232

Extend quiet direct runs to edits in existing modules and included data. Check up to 64 changed files against one compiler’s observed inputs, linked plan and recorded dep-info. Compare the full edit again after compilation and recheck inputs on fallback. Bind the target’s edit hint to the unit, paths and contents. Exercise backdated partial reverts, shared inputs, edits during linking and Cargo rebuilding just the selected binary on both target layouts.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 502 unit tests, 613 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.231

On Linux, exchange the two executable names after a direct edit, publishing the public binary last. Clean up only known regular files and the empty stage directory. Keep the compiler’s library links when the entire directory matches the verified dependency set.

Measured the review build with `bench/loop.py`, 12 path libraries and two jobs. Changed one integer in `src/main.rs` and timed `run -q -p loopbench` through cleanup and program exit in the incremental dev profile. Used one Git checkout with independent targets and caches, release Jato and `JATO_LOG`. After one cold run and four warm-up edits per command, repeated all six orders four times. Verified 87 commands and 87 independent public launches. All 48 measured Jato edits ran directly.

| Command | Median ms | Mean ms | Min ms | Max ms |
| --- | ---: | ---: | ---: | ---: |
| Cargo | 98.3105 | 117.7055 | 88.469 | 515.652 |
| Jato 0.22.230 | 108.3420 | 116.3146 | 94.945 | 296.470 |
| Jato with exchanges and verified links | 102.9140 | 118.8394 | 87.747 | 316.121 |

The candidate median was 5.01% lower than 0.22.230. Paired wall times improved by a median 4.9660 ms against Jato (16/24 wins) and trailed Cargo by 2.9080 ms (8/24 wins). The candidate had the highest mean. Retained its first two rounds at 316.121 and 314.826 ms and the second round for Cargo at 515.652 ms and 0.22.230 at 296.470 ms.

Median pre-checks fell from 7.9955 to 6.8360 ms and publication from 7.7945 to 2.0320 ms. Wall time outside the compiler, including cleanup, improved by a median 6.5530 ms paired (23/24 wins). The host ran x86_64 Linux 7.3.4 on an AMD EPYC 9354 with 64 logical CPUs, Btrfs and rustc and Cargo 1.100.1. One-minute load ranged from 44.06 to 46.78 with median 46.78.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 501 unit tests, 606 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.230

An external compiler index opened for update can remain unchanged. Report the original size, recording scope and exact check that prevented verification. Distinguish a changed stamp, an exhausted comparison budget and a measured byte difference without opening the file again.

A Cargo build opened 129 indexes of 128 KiB each and exhausted the final comparison budget in separate script and whole-build runs. Verified hard links, a missing initial digest and an actual edit.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 498 unit tests, 606 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.229

A native link ran out of snapshot space before reaching a 2,672-byte object. Allow 128 MiB of generated output snapshots per build. Reserve bytes and attempts together across all scopes. Keep the previous ceiling of 8,192 opens and charge failed opens too. Retain the 16 MiB file limit and the separate budgets for nested Cargo, index updates and final comparisons.

A Cargo build read, unlinked and identically replaced the small object after 36 MiB of larger objects. The repeat hit. Verified separate refusals after 128 MiB and 8,192 empty objects, plus a failed open, a hard link and changed bytes.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 497 unit tests, 605 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.228

Extend quiet direct edits to package-local binary roots. Match the compiler argument, `CARGO_BIN_NAME`, linked plan and Cargo outputs. Honor `default-run` only for an unambiguous selection. Verify sibling binaries and keep their fingerprints intact. Defer aliases, changed target inventories and uncertain feature selections to Cargo.

Measured the review build before tightening the sibling filter to check both kind and name. In `bench/loop.py` with 12 path libraries and two Cargo jobs, changed one integer in `src/main.rs` per round and timed `run -q -p loopbench` in the incremental dev profile. Cargo and release-mode Jato used one checkout with separate targets and caches. Jato wrote `JATO_LOG`. Excluded one cold run and four warm-up edits per command, then alternated which went first across 12 pairs. All 12 Jato edits ran directly. All 34 commands and 34 independent launches of the public executables produced the expected output.

Median wall time was 92.4825 ms for Cargo and 100.3130 ms for Jato. Jato took 8.6080 ms longer at the median of paired differences and was faster in 1 of 12 pairs. Kept the 401.986 ms outlier, including 372.425 ms in the compile phase.

Median Jato phase times in ms were 2.7170 for live lookup, 1.5905 for locked preparation and lookup, 7.6355 for pre-checks, 72.2005 for compilation, 2.1775 for post-verification and 7.4685 for publication. The direct edit from pre-checks through publication took 90.8320 ms at the median. The host ran x86_64 Linux 7.3.4 on an AMD EPYC 9354 with 64 logical CPUs, Btrfs and rustc and Cargo 1.100.1. One-minute load ranged from 72.44 to 75.70 with median 72.44.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 496 unit tests, 604 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.227

For a quiet native dev run after an edit to `src/main.rs`, verify the local Cargo build, launch and linked compiler plan together. Compile privately with the checkout’s real paths. Check the source set and recheck inputs and outputs before replacing the executable. Invalidate only the binary’s Cargo fingerprint. Further edits revalidate the original build. No unobserved result enters the cache.

Measured the review build before removing path remapping. The `bench/loop.py` fixture used 12 path libraries, two Cargo jobs and `run -q -p loopbench` in the incremental dev profile. Only an integer in `src/main.rs` changed. All three arms used the same checkout with separate targets and caches. Both Jato versions were release builds with `JATO_LOG` enabled. Excluded one cold run and four warm-up edits per arm. Repeated all six orders four times for 24 rounds. All 24 candidate edits ran directly. Verified the output of all 87 commands and 87 independent launches of the public binaries outside the timed commands.

| Command | Median ms | Mean ms | Min ms | Max ms |
| --- | ---: | ---: | ---: | ---: |
| Cargo | 105.235 | 111.4895 | 84.891 | 171.989 |
| Jato 0.22.226 | 229.365 | 237.3885 | 193.293 | 314.600 |
| Jato with direct edits | 118.304 | 123.6180 | 99.241 | 181.110 |

On this workload the candidate median was 48.42% lower than 0.22.226 and 13.069 ms above Cargo. The candidate was faster than 0.22.226 in 24/24 rounds and faster than Cargo in 5/24. The median paired differences were −113.9105 ms and +9.3205 ms respectively. The host ran x86_64 Linux on an AMD EPYC 9354 with 64 logical CPUs available, Btrfs and rustc and Cargo 1.100.1. One-minute load ranged from 56.02 to 56.34 with median 56.20.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 495 unit tests, 600 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.226

Let a waiting plan or script update take one small publication for the same index. Apply each request in order, reply after commit and retry separately on rollback.

In six paired trials alternating which version ran first, each version queued 96 plan updates and 96 script invalidations, each ahead of a 4 KiB publication. Commits fell from 384 to 192. From releasing the writer lock to both callers returning, the pooled median went from 653.5885 to 604.789 µs. The six trial medians in µs were 1203.498, 604.149, 609.194, 669.5235, 810.882 and 417.371 on 0.22.225, and 803.637, 1479.435, 540.2495, 537.130, 589.074 and 582.879 with the change.

Timing was mixed. The plan median fell from 842.401 to 569.620 µs, the script median rose from 567.039 to 711.163 µs and the 48 publication-first controls went from 641.499 to 706.743 µs with 48 commits each. No syncs ran. These measurements support no general latency claim. The host ran Linux 7.3.4 on x86_64 with 64 logical CPUs, Btrfs and one-minute load averages of 66.83 at start and 68.69 at finish. Both builds used Rust 1.100.1’s unoptimized test profile without debug info or incremental compilation.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 494 unit tests, 595 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.225

When a program examines a file before replacing it, keep the first attempt to capture its old contents separate from the evidence used for reuse. Report the observed owner, operations and failed check without reading the file again.

Verified the reports for a 17 MiB archive, a change that preserved the file size, a hard link and a nested Cargo replacing a configuration file in its target directory. Snapshot limits and cache records stay the same.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 493 unit tests, 595 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.224

A diagnostic could ask Cargo to check a missing target and then fail to learn the plan because it passed the root manifest explicitly. Accept either spelling of `--manifest-path` when the command runs at the root and names that same manifest. Keep member defaults and feature selections separate.

Report the count and a bounded sample of known missing targets in JSON and `jato why`. Checked a named integration test, a partial package with ten missing targets, and direct rustc and Clippy repeats after Cargo fallback.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 491 unit tests, 594 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.223

A Clippy check could find a library compiled by rustc and miss the next library in the chain. Follow newly discovered dependencies in bounded batches. In a cold worktree, use the exact metadata path and digest a compiler read to find a displaced plan. Check the producer’s inputs and dependencies again, including when Clippy recorded the same name with different bytes. Keep the original Clippy selection for linting.

Covered a backdated type error, a missing producer, another feature set and a cold sibling worktree. The cache format stays the same.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 490 unit tests, 591 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.222

Match Cargo’s capture hint when a directly launched Rust test harness exits with an unusual numeric status. Ask Cargo for the spelling only when needed. Claim a parallel test and decide whether it will run under the same lock. A later failure can no longer cancel an earlier test that a worker already claimed.

Hash a short final BLAKE3 subtree on the calling thread so all readers can share the longer one. Check the serial digest, short reads and embedded checkout paths at the split.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 489 unit tests, 588 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.221

Direct test edits could drop a dependency warning on failure or print rustc’s trailing count alongside Cargo’s summary. Read rendered JSON diagnostics from both compiler paths, preserve source messages with spans and identify the failed target, including example harnesses. Emit diagnostics in dependency order after ruling out a Cargo fallback. Keep successful compilations only when their producers succeeded.

Store styled warnings in direct test units and apply Cargo’s colour choice at display time. Ask Cargo to render a plain build warning when the next destination needs colour. Raised the direct test unit epoch once, from 18 to 19.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 487 unit tests, 586 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.220

Build the release before taking the install lock. Cargo still publishes the binary and tracks the package. Each Linux command takes a lease on its executable and releases the install lock at startup. Compilers, build scripts, tests, watchers and the analyzer can keep using the same image after publication. A shared gate can still defer publication across several commands.

Rust 1.89 exposed a missed whole-build record when two compilers tried the same scratch name under a temporary directory above the workspace. Bind the observed directory lifetime to the workspace-relative input as well as the absolute one. Keep the absence checks and the dependency on the creator. Exercise a named directory, an ancestor supplied like `TMPDIR` and an explicit path through `..`.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 486 unit tests, 581 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.219

Two unrelated compilers sometimes chose the same scratch name on Rust 1.89. One saw a directory and the other required absence. Keep live evidence from the same build, check event order and directory identity, and link the losing compiler to the creator for invalidation. Each standalone compiler keeps its original conditions. Bumped the whole-build epoch to v49. A pair of procedural macros forces the overlap and checks that editing the creator reruns the other compiler. A directory listing or an existing directory cannot use this proof.

Alternated a direct rustc invocation with each wrapper on the same 150-function library and 24 included files, with matching path remaps, debug off and no incremental state. The emitted metadata matched on all 20 edits after warmup. With file notes, median wall time was 83.5 ms for rustc, 106.6 ms before and 103.2 ms after. Kernel-only medians were 82.5, 105.9 and 104.2 ms. The small differences between wrappers do not establish a speedup. Rust 1.100.1 on Linux 7.3.4, Btrfs, EPYC 9354 with 64 logical CPUs, load 21.5–22.3, release wrappers without LTO.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 485 unit tests, 581 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.218

After an integration test went from failing to passing, the direct compiler printed an extra unused dependency warning. Cargo had requested silent reporting. Share mode extraction with diagnostic plans and keep it in linked plans. A separate linked plan version retires older entries that kept only the forced lint.

Tested binary and integration edits on stable and Rust 1.89, including warnings, denied lints and another clean edit. Stable suppressed the unused dependency warning. Rust 1.89 preserved the explicit lint error. The two toolchains matched their Cargo exit codes in all 32 comparisons.

The pinned nightly rejected incremental state in the first qualification runs. Its option mark changed when rustc reported JSON artifacts. Pass the same diagnostic arguments to the probe, the compiler and its retry. The focused nightly check then accepted the state in the original and sibling checkouts.

An intermittent Rust 1.89 refusal in the sibling script test recurred in two of 14 pairs. The winning compiler created and removed a scratch directory. The second saw it before choosing another name. The script checks remained within budget. Include both commands’ log evidence in future assertion failures and keep the original reuse requirements. The build still declines this conflict pending proof of who wrote the temporary directory.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 484 unit tests, 580 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.217

Direct test failures could leave out Cargo’s hint for rerunning a selected target. Use the parsed selector, print the actual command for an abnormal exit and let Cargo handle ambiguous serial selections. A custom test appends one line per invocation to check that reporting the failure never runs it twice.

Compared exit status and the last error line against Cargo for 95 commands on each of stable and Rust 1.89. All matched. Comparing the full failure output also found eight cases where Cargo gave extra advice about turning off capture. That remains open.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 484 unit tests, 579 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.216

A `run` request with `--future-incompat-report` became a valid `build` and launched a program. A repeated `--no-fail-fast` launched a test. Invalid target selectors could compile an unrelated target before Cargo rejected the command. Keep execution-only validation ahead of direct dispatch and any prebuild. Compared cold and warm diagnostics, status and output with Cargo and verified arguments after `--` and after the first program argument. A local comparison covered 420 repeated-option cases and 80 further run cases.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 484 unit tests, 578 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.215

A test terminated by SIGTERM and a test returning 143 looked identical to the dispatcher. Preserve the process status until the failure policy is known. Leave serial aggregation to Cargo. Direct and parallel runs now return 101 after a signal or a failed `--no-fail-fast` run.

Compared 95 real test invocations each on stable and Rust 1.89. Both sets matched Cargo’s exit codes, including library, binary, integration, example and custom test targets. The focused regression also exercises explicit exits of 42 and 143 and forwards `--no-fail-fast` as test data.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 484 unit tests, 577 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.214

A quiet direct test could join its progress text to the first line a program printed. Pass the quiet option last, following Cargo, only for a Rust test harness. Keep arguments on custom test programs intact. Check both terminal settings before a launch or replay and give Cargo the final say on ambiguous options.

Compared arguments and launch announcements in 38 cases each on stable and Rust 1.89. Both duplicate quiet spellings kept the rerun hint. A conflicting pair of terminal defaults now rejects an unqualified command even after a successful explicit quiet launch.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 484 unit tests, 576 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.213

A second quiet flag could reach the launch path without Cargo validating it. Pass conflicting invocations to Cargo before choosing a stored result. Keep valid repeated verbose flags, option values and arguments after `--` intact.

Compared exits on Rust 1.89 and stable with 180 verbosity cases and 15 global option cases on each. Verified that invalid options never ran the warmed program or test.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 484 unit tests, 573 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.212

A rejected compiler version query returned 101 through `jato run -q` where Cargo returned 42 and printed nothing. Pass missed queries from a workspace driver through the observed build, keeping the process status Cargo sees. Recognize only the initial process diagnostic for this wrapper, before any compilation or script. A warmed target can supply the same error without invoking the driver again.

Exercised both compiler queries, a warning before the error, the CLI and environment settings, recovery, a signal and a compile error. A backdated change in the library reached the program on the next run.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 484 unit tests, 572 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.211

A test that checked whether its script had seen an earlier header changed from false to true after adding a runner. A workspace wrapper rejecting a compiler probe also removed a script fingerprint before Cargo selected any crate. Verify the live script and its run records under the profile locks. Only a runner added in a new settings file observed solely by Cargo can use this check. When a wrapper changes the compiler probe file, leave that file to Cargo and recheck the other units. The transition publishes no whole build.

Covered a rejected runner, wrapper recovery, diagnostic checks between test and run, backdated edits and a script that reads the new setting. Also checked the fallback with early fingerprint checks off. The log reports direct dispatch only when the custom runner check allows it.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 484 unit tests, 569 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.210

Check a linked test’s compiler inputs and depfile with the verified regular files already in its fingerprint. Keep the full ordered digest stream and separate checks for editor buffers, links and files added by the edit. A 640-file binary caught backdated changes through a second name and in an include first seen by the linked test. Ten Cargo cases passed in each configuration.

For a binary including 4,096 files, median wall time on a repeated edited test fell from 59.9 to 34.3 ms. A clean diagnostic fell from 58.0 to 43.4 ms and a repeated type error from 65.0 to 51.2 ms. Child CPU time changed from 83.7 to 66.5 ms, 74.8 to 75.3 ms and 82.1 to 85.0 ms respectively. Used 12 alternating pairs per case in separate Git projects with one local dependency, Rust 1.100.1 dev, two jobs, test result caching off, optimized Jato, Linux 7.3.4 on a 64-thread x86-64 EPYC 9354, Btrfs and load 4–5.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 484 unit tests, 566 Cargo tests and 40 fresh mount checks. Two parallel Rust 1.89 tests first declined a build on conflicting observations of compiler temporary directories. Both passed on the full repeat. The cause remains under investigation. All four skill installer checks passed.

## 2026-12-16 · Jato 0.22.209

Check file attributes and source stamps in batches of up to 4,096. Read uncached contents in order and ignore speculative results past the first change. Share one bounded table of exact source names per pass with the same checks for tests and diagnostics. A 640-file library exercised a backdated edit, failed test, type error and repair. Nine Cargo cases passed in each configuration.

In the loop project with one library and 4,096 included files, warm diagnostics took 20.5 ms, down from 40.9, and a direct test took 21.1 ms, down from 43.3. With 12,288 files the medians were 54 vs 137 ms and 43 vs 106 ms. CPU time in the larger case rose from 136 to 146 ms for diagnostics and 105 to 107 ms for tests. With 32 files both commands stayed below 8 ms. Used 12 alternating pairs after four warm-ups per case, isolated Git projects, test result caching off, Rust 1.100.1 dev with two jobs, optimized Jato, 64-thread x86-64 EPYC 9354, Linux 7.3.4, Btrfs and load 5–13.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 483 unit tests, 565 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.208

Parallel readers carry the first and last bytes of their ranges. Join those pieces before applying the location guard, including unequal splits and partial blocks. A build script placed its checkout path across the middle of a 32 MiB binary. Verified the warm hit and the bytes at both new locations. Eight Cargo cases passed per configuration.

In the one-library loop workspace a script generated a 64 MiB binary naming the checkout across the midpoint. Alternated optimized builds over 12 edits each, verifying the output bytes, program and repeat build. Rust 1.100.1, dev, two jobs, 64-thread x86-64 EPYC 9354, Linux 7.3.4, Btrfs, load 14.1. Median staging dropped from 46 to 17 ms and wall time from 108 to 80 ms. Child CPU rose from 116 to 133 ms. The repeat took 7.2 ms on both.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 481 unit tests, 564 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.207

In a cold 12-library check, reading LLVM and rustc_driver took 106 ms. Divide a large input at BLAKE3 subtree boundaries and read exact ranges on the same open file. One file per process can enlist up to three extra readers. Preserve the checks for a changed file or a wrong length. Verified short reads, an edited tail, the file position and serial BLAKE3 parity across uneven subtrees. Eight focused Cargo tests passed in each configuration.

Alternated optimized builds before and after this change, 12 trials of each for one and 12 libraries from bench/loop.py. Each trial used an empty private cache and target, checked twice, built, and verified both the binary and the run output. Rust 1.100.1, dev, two jobs, 64-thread x86-64 EPYC 9354, Linux 7.3.4, Btrfs, load 23.1 to 24.0. Median first check fell from 410 to 326 ms for one library and 717 to 634 ms for 12. Child CPU rose from 412 to 420 ms and 900 to 904 ms. Repeat checks held at 5.8 and 8.1 ms.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 480 unit tests, 563 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.206

An input conflict used to name only the file. Hold a build script on a file lock between a dependency and the final binary, then change a shared `include_str!` input. The binary prints the new text. The build stays out of the cache and the reason now names `leaf` and `app` with `file -> file`. Nine focused tests passed in each observation and storage configuration. Command names are kept once per contributor, using the existing consecutive input numbers. This changes only the explanation. Forty-eight earlier repetitions did not reproduce the intermittent Rust 1.89 scratch directory conflict, which remains open.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 478 unit tests, 563 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.205

The linker can see its previous executable. Substituting the future test digest for that file left no usable key until after the link. Separate files from upstream library artifacts for both materialization and hashing. Also leave workspace compiler wrappers to Cargo. In a real project, a wrapper that forwarded the compiler and arguments received a leading flag on an edited test. Covered both environment settings, a configured wrapper, a rejecting driver and ordinary Clippy. A repeat now reuses the linked unit and a backdated test-only include still changes the outcome.

Alternated optimized Jato builds on two copies of the two-library loop project, 12 edits and one repeat per edit, dev, two jobs, test result caching off. On 64 logical x86-64 EPYC 9354 CPUs, Linux 7.3.4, Btrfs, Rust 1.100.1 and load 14 to 16, repeat medians fell from 139.2 to 15.5 ms with incremental compilation off and from 138.5 to 14.6 ms with it on. First edits remained within 3 ms of their earlier medians. All 24 repeats reused the test unit. A separate run that changed the log path each time missed correctly. Verified an edited test could read each new path at compilation.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 478 unit tests, 562 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.204

On a repeat with the same target, share the script marker check across adjacent generated headers from that script in the same directory. The live check holds profile locks, checks every parent and compares every output. Keep the individual checks for replacements and unowned paths. Exercise changed contents, mode, removal, a link and an additional header.

Alternated two optimized builds in separate copies of the two-library loop project, 16 warm `test --bin` runs each, with test result caching and direct test compilation off. On a 64-thread x86-64 EPYC 9354, Linux 7.3.4, Btrfs, Rust 1.100.1, dev, two jobs, load 23.5 to 29.4, the medians for 2,048 and 8,192 headers went from 35.6 to 23.7 ms and 95.7 to 47.5 ms. With direct execution also off, they went from 65.1 to 52.2 ms and 122.9 to 76.9 ms.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 478 unit tests, 560 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.203

Replaced Jato at the same path between two successful tests. With direct test execution disabled the second Cargo updated its compiler cache. On the next test Jato ran a previously fresh script again. It reported four existing headers where Cargo kept the original zero. Two copies of the same executable also reproduced it.

Bind the confirmation of script paths to the wrapper name and file identity. Use a separate confirmation epoch so Cargo can verify the retained outputs and refresh its own cache without a new whole-build recipe. An upgrade from the previous format now reported zero on the first run and both repeats, at the same path and a new one. Cover the transition with a script that probes and creates a header.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 478 unit tests, 559 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.202

The same profile appeared thousands of times in the paths of generated headers. Borrow the ordinary profile name from the first component and collect only distinct lock names. Test deep and non-UTF-8 paths, cross profiles, rejected parents and all three lock names.

Alternated optimized builds over the same test after Cargo accepted its generated headers, twelve repeats per version with direct launch enabled and test caching off. At 2,048 headers the median fell from 35.0 to 32.3 ms and at 8,192 from 102.2 to 89.7 ms. Checked the test result and build hit on every repeat. Linux 7.3.4, Btrfs, x86-64 EPYC 9354, 64 logical CPUs, load 19 to 20, Rust 1.100.1, dev with two jobs.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 478 unit tests, 558 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.201

Five build scripts opened 775 distinct files for update. They requested 28,709,125 bytes of initial reads. The page minimum alone raised that to 32,615,860 bytes before final checks. Share only an initial digest from this build. Charge a page to reopen each file, check its identity and reject links. Read the bytes again at completion. The new run saved 1,960 initial reads, reserved 25,106,541 bytes and declined zero checks. A test with two scripts updating 7 MiB of common indexes now stores the build and catches a backdated change.

One private Git clone and cache per version. Primed Zig 0.16.0 with Cargo, then ran test with `--lib --no-run` in an empty target, followed by the selected test. Each script built aws-lc-sys 0.46.0 for x86_64 and aarch64 musl. Linux 7.3.4, Btrfs, 64-thread x86-64 EPYC 9354, load 10 to 39, nightly-2026-11-14, ten Cargo jobs, dev with debug information, nested release at opt-level 1, no incremental or direct test execution. The earlier build took 67.50 s and reran the scripts in 61.93 s, changing both reported directory probes. The new build took 68.94 s and both repeats matched Cargo, in 461 and 143 ms. Unwrapped Cargo took 19.08 s, 28 and 29 ms. The initial builds ran under different loads.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 477 unit tests, 558 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.200

Cargo asks rustc different questions for Clippy. When an edit followed a switch, the new compiler cache could send every library back through fingerprint checks. Recognize the exact file from the last recorded selection, verify both ownership records and all retained outputs under the profile locks, then leave it in place for Cargo. Discard the old direct launch authorization. A manual cache change or a script that reads the file remains a reason to decline.

Alternated optimized builds in the 12-library loop project with 12 program edits and 12 library edits per version. For each edit ran check, Clippy with all targets and no dependencies, build, and quiet run. Verified each binary and output. On a 64-thread x86-64 EPYC 9354, Linux 7.3.4, Btrfs, Rust 1.100.1, dev, two jobs, load 21.5 to 22.9, median time for the four commands fell from 621 to 513 ms after a program edit and from 704 to 604 ms after a library edit. The run took about 11 ms in each case.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 476 unit tests, 557 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.199

At 512 inputs a parallel comparison could discard the current digest of a changed file that Cargo only probed. A continued build then inherited the old digest, causing a second miss. Carry the verified digest with the difference, in its original namespace. Use it for in-place edits, partial restores and target seeding. No extra file read or full path table is needed.

Reproduced a redundant Cargo invocation after an edited build in four sequences starting with an all-target check, test compilation, binary test compilation or Clippy. Each unchanged repeat now hits. The regression also backdates the include and checks that the affected test fails.

The first Rust 1.89 run declined a build because observations of a rustc scratch directory disagreed. Both tests in the fixture passed, but the assertion about reusing the earlier build failed. The disagreement did not recur in 48 instrumented repetitions with four running together. Kept the original assertion and the refusal on conflicting observations.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 476 unit tests, 556 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.198

A test link observed the old executable at its output path. The next file check looked for metadata from that same test, so even an unchanged repeat ran rustc. Use the same artifact checks for staging, hashing and building the compiler graph. Verify reuse after two links and change a test-only include without increasing its length or time.

Alternated two optimized Jato builds over 18 edits each in the 12-library loop project. Each edit ran check, test with `--no-run`, the test executable and two file checks. On a 64-thread x86-64 EPYC 9354, Linux 7.3.4, Btrfs, Rust 1.100.1, dev, two jobs, load 26.7 to 27.7, the median repeated file check fell from 52.6 to 12.6 ms. The first check took 59.5 and 62.2 ms respectively.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 475 unit tests, 555 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.197

A fresh linked compilation decoded the old workspace plan even though it only uses that copy on a cache hit. Remove this read and the extra plan clone. Put source paths and digests in the compact body with the other input lists. Verify both older layouts, truncated inputs, conflicting lists and a backdated edit of one of 256 included files after restoring the target.

Alternated optimized builds on the 12-library loop benchmark with 1,024 extra `include_bytes!` inputs, x86-64 EPYC 9354, 64 logical CPUs, Linux 7.3.4, Btrfs, Rust 1.100.1, dev, two jobs, load 13.4. Across 22 edits per build median unit recording fell from 28 to 25 ms. Edit and run took 423 and 420 ms. The new binary ran an unchanged test from the earlier plan. Both versions caught edits to the expected result.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 475 unit tests, 554 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.196

On one edited program the kernel reported 2,707 readlink calls, mostly from rustc and GCC walking each prefix of the same directories. Borrow file names from the observer’s buffer for the duration of each check. Preserve `..` through a symbolic link. Test a script that repeatedly probes a hidden directory and changes one link between builds.

Alternated optimized Jato builds on x86-64 EPYC 9354, 64 logical CPUs, Linux 7.3.4, Btrfs, Rust 1.100.1, dev profile, two jobs, load 20.7–24.8. For 26 edits to the 12-library loop benchmark, median edit and run was 192.4 ms before and 191.1 ms after, with 102.3 ms for an unwatched edit. For a separate script resolving a path 720 times, 25 edits at load 22.5–23.4 took 214.1 ms before, 210.4 ms after and 54.4 ms with plain Cargo. The change saves allocations. Most of the observation cost remains.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 474 unit tests, 553 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.195

Built a binary with a compiler warning and a build script warning. Switched `--quiet` on and off without changing the project. A quiet call could print both the script warning and the warning count. Going back to regular output could omit both. Reuse the verified files and let Cargo print any messages the recorded transcript cannot supply. Check direct run and test launches, including the lookup that can run while another build holds the target.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 474 unit tests, 552 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.194

A real run and a single binary test omitted a successful compilation warning on both cold and warm launches. With a verified transcript, show the diagnostics once before the program starts. Forward compiler warnings in quiet mode too. Borrow plain lines while recognizing Cargo progress and take care to skip the prebuild executable list.

A test compiled with `--no-run` after an edit can introduce a warning without refreshing the launch settings. Remember rendered diagnostics on linked units. With whole builds off, a runner can also lack the build transcript. A workspace test reproduced an omitted build script warning after an edit. Consult the script output already read for the linked plan and ask Cargo to show the warning when needed. Declare the test cfg in the inherited configuration fixture so unexpected flags are errors and its clean repeat exercises direct execution.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 474 unit tests, 549 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.193

On a real Cargo crate, a failed run or test with a 9 MiB compile_error! exited 101 with no diagnostic. A short error duplicated progress. Keep non-progress output for failures, spill large streams to temporary files and bound the line used to recognize progress. Tested a complete error in both commands and in JSON, including the final build status.

A separate check with 6,200 warnings left no plan for the next edit because rustc printed over 4 MiB on one pipe. Shared the existing 8 MiB total between stdout and stderr. That edit now checks directly. At 11,200 warnings the oversized result is still declined. The old oversized assembler fixture now fit, so I exercised both pipes together at exactly one byte over the limit and checked delivery of both. The Cargo regression compares all 550 long warnings after restoring to an empty target, then checks a deliberate edit error.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 474 unit tests, 545 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.192

Use the first verified source or dependency mismatch to avoid decoding incompatible rustc records. Stamp table misses cost another check. Positive reuse still checks the whole record. Exercise both kinds of undo and a metadata retry.

Alternated optimized Jato builds before and after the change on the 12-library `bench/loop.py` fixture with 512 tracked `include_bytes!` files. Cargo dev profile, two jobs, x86-64 EPYC 9354, 64 logical CPUs, Linux 7.3.4, Btrfs, rustc 1.100.1, load 23.36–28.81. Across two runs of 24 pairs each, median program edit and run went from 348 to 342 ms, library edit and build from 366 to 361 ms. On 32 additional library-only pairs at load 30.21–32.13, adding the dependency check to the source check reduced median time to the first compiler miss from 10.4 to 2.9 ms and median build time from 371 to 363 ms.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 472 unit tests, 542 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.191

A one-line edit to Cargo’s saved build-script output reproduced `other` and `marked_unverified` on the next Rust edit. Identify the four files in both Cargo layouts. Report whether path substitution gave different contents or the comparison failed. An unreadable, oversize or malformed file still rules out reuse.

Retain the actual digest of a settled file after a mismatch. A second comparison with the same stamp, roots and encoding now reads zero bytes, including when the next record matches. Exercise a backdated transcript in a real build and recheck the label without logging the private text.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 472 unit tests, 540 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.190

Three parallel build scripts opened the same Zig indexes for update. Jato reserved three reads per open even when the whole build needed only one final check of each path. Reserve each attempted read separately for files larger than 4 KiB. Include failed attempts and keep the minimum charge on the initial check. Every result still requires the original digest and a new comparison.

In three trials per version, primed Zig 0.16.0 with Cargo before building in an empty target and private Jato cache in each Git clone. Each script built aws-lc-sys 0.46.0 for x86_64 and aarch64 musl. After `test --lib --no-run`, the two test invocations previously took 41.5 s and 40.6 s at the median. Repeated compilation changed the scripts’ answers about whether a directory existed. The new build kept the original answers in all three clones. Median times were 284 ms and 101 ms. Each run reserved 25,426,803 of 33,554,432 bytes. Used optimized Jato, nightly Rust 2026-11-14, three jobs, dev without debug info, nested release at opt-level 1, no incremental compilation or test caching, EPYC 9354 with 64 logical CPUs, Linux 7.3.4, Btrfs and load 10–45.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 471 unit tests, 539 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.189

A file check after building 28 packages could still report a missing test harness. Setting the dev and test debug levels to zero caused the test build to skip every diagnostic plan. Accept an explicit match for this one setting and retain the checks on other profile overrides, Cargo configuration and panic strategy.

Two private 28-package workspaces reproduced the fallback on 0.22.182. Both checked directly after the change. The regression covers matching levels 0 and 1, unequal levels, and a type error confined to the binary’s unit test. The separate test for a different debug-assertions setting still sends the check through Cargo.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 470 unit tests, 538 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.188

An unsupported C++ flag caused a failed probe to check an existing object with `readlink`. The next compiler checked the same regular file and replaced it. Both the build script and the enclosing build declined to record the result. Require one ordered probe and keep the first writer’s original file check. A second writer alone cannot establish it. Exercise script caching on and off, two replacements with the same bytes, a missing file and an edit of equal size.

A private project using unrar_sys 0.5.8 and cc 1.2.67 reproduced the refusal on every build after switching to an empty cache with a populated target. The new build recorded the first compiler’s check. The first unchanged repeat took 20 ms, a Rust edit 410 ms, the following repeat 10 ms and undo 20 ms. With kernel observation and script caching off, those steps took 20, 210, 10 and 20 ms. Each configuration ran once in its own Git clone and checked the resulting program at each step. Linux 7.3.4, Btrfs, EPYC 9354, 64 logical CPUs, load 7–14, nightly-2026-11-14, two jobs, dev profile with debug level 1 and incremental off.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 470 unit tests, 537 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.187

`jato run` could search the same history three times after an edit. The ordinary and quiet forms share a recipe and now use one lookup before locking. The locked lookup remembered only the first changed file, and the earlier check for a current program tried every build. Both now track up to four different source files that failed a full input check. The four pairs of digests take 256 bytes and use the existing stamp table. An observed mismatch can exclude a candidate from exact reuse. It cannot accept a candidate or remove it from consideration as a starting point.

In two sessions with 24 alternating edits apiece, the median time from start to a reported application miss fell from 31.1 to 6.4 ms. The median `run` time fell from 235 to 219 ms, faster in 35 of 48 pairs. The median paired saving was 23.3 ms. Library `build` time barely moved (247 to 246 ms). Both binaries used release settings with LTO off. The fixture used a program and 12 local libraries from `bench/loop.py`, two jobs, Rust 1.100.1, dev profile and separate Git repositories, caches and targets. The two binaries alternated first place. Each step checked the program’s output. Linux 7.3.4 on Btrfs, EPYC 9354, 64 logical CPUs, load 19–48.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 469 unit tests, 536 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.186

A parallel cross-build for two musl targets reran after Cargo had built all the test programs. A native tool had created hundreds of directories in its own cache. Their absence before the first build prevented Jato from keeping the current target. In a second reproduction two scripts tried to create a directory. Only one of them succeeded. On an unchanged repeat both reported failure because the first result had been lost.

Check a directory only after observing its creation. Admit up to 8,192 directories and 65,536 direct entries per verification. Check that the path has no links and that the directory retains its identity, permissions, names and types. Leave the original condition in the record, including on every script that tried to create a shared directory. Check generated files and all other inputs separately. Let Cargo confirm the live target before any replay. Exercise new names, missing and moved directories, permission changes, script edits, symlinks, a changed output, a second file probe and an empty target.

In three runs per version with fresh Git clones and private caches, two scripts each built aws-lc-sys 0.46.0 for x86_64 and aarch64 musl in parallel with Zig 0.16.0. After `test --lib --no-run`, the previous build reran both scripts on both repeats and printed different answers from Cargo about whether the directories had existed. This change matched Cargo on both repeats, an edit, a repeat and an undo. Median first and second repeat times went from 33.70 and 32.75 s to 301 and 113 ms. Plain Cargo took 23 and 21 ms. The initial build took 78.82, 69.58 and 53.10 s respectively. These are separate timings under differing load. Linux 7.3.4, Btrfs, EPYC 9354 with 64 logical CPUs, load 20–52, nightly-2026-11-14, three Cargo jobs, dev without debug information, nested release at opt-level 1, no incremental or direct test execution.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 469 unit tests, 535 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.185

Reproduced a refusal to record a warm build of mlua 0.10.5 with mlua-sys 0.6.8 and vendored Lua 5.4. The script removed both header and object directories. The archiver read the new objects after the compilers returned. Track replacement order only for paths that need it. Require every old regular file and the same set of output names. Compare the staged object with the compiler result and the observations after unlink. Retain the original directory condition if an enclosing build starts with a script hit.

Exercise a switch to Cargo JSON messages, repeated compiler writes, a real archive and a changed object of equal size. Refuse partial directories, extra names and a read of header contents before replacement.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 468 unit tests, 533 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.184

A parent script can create a nested target before starting Cargo. The directory then exists on the repeat even when the build can safely keep it. Report what stopped the subsequent comparison. Retain the first changed script input when selecting compilers, so explaining the failure needs no second scan of script dependencies. Check that adding a separate directory examined by the script produces an input category and keeps its name out of the summary.

Count the bytes and accumulated time of bounded output snapshots on the existing per-build budget. Reuse a known digest without counting a read. Test the budget, a mode mismatch and a hard link under a simulated coarse clock.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 467 unit tests, 531 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.183

Undoing a type error ran Clippy again when the prior success named its location. Keep one local verdict per outcome and apply the same checks on the compiler, inputs, location and requested files to either. A regression folds the manifest path, undoes the error, then changes only a file included by the compiler. Both rustc and Clippy reject that last edit and report the error outside the requested file.

On Linux 7.3.4, Btrfs, EPYC 9354 with 64 logical CPUs, Rust 1.100.1 and load 58–59, alternated optimized Jato builds in private Git clones, each with four programs and their four libraries. Used four jobs with incremental and debug information off in the dev profile. After two warm pairs, repeated a type mismatch and its undo 28 times for one source file under `diag --clippy --no-deps`. Verified E0308 each time and a clean result on every undo. The former code started Clippy 56 times and the new code needed no compiler in the measured pairs. Median time for the error fell from 62 to 7 ms and for the undo from 50 to 7 ms.

With 128 programs and 128 libraries, checking discovery paths and decoding plans dominated a verdict hit. Split inventories with at least 512 guards and focused batches of at least 96 plans. Only parallelize a plan batch of single frames with known sizes below the remaining 16 MiB allowance. Hand the results back in encounter order. Check the remaining budget for every accepted plan against a serial walk.

On the same machine, toolchain and profile with load 45–46, alternated 32 more error and undo pairs on one file with both verdicts cached. Median time went from 26.5 to 22.3 ms for the error and 26.9 to 21.3 ms for the undo. Median CPU time changed from 39.9 to 42.2 ms and from 41.2 to 41.1 ms. This measured the parallel work before adding the exact per-plan budget comparison.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 467 unit tests, 531 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.182

A repeat after each Rust edit asked Cargo to accept the same assembler outputs again. Preserve the earlier confirmation only for the current command in its intact target. Check the old record and its exact set of paths under the profile locks. After Cargo runs, compare the scripts and their input and output records, run markers and removals. A script run, a replan or a new target still needs its own verification.

Ran 24 rounds with the optimized binaries and plain Cargo concurrently in three independent Git clones, with private caches and targets and three jobs each. The dev build used aws-lc-sys 0.47.0, debuginfo, no incremental compilation, nightly Rust 1.102.0 (5f4effd57), Linux 7.3.4, Btrfs, EPYC 9354, 64 logical CPUs, load 16.5–18. Checked the executable after every library edit and every repeat. Median first repeat fell from 129 ms to 35 ms, with 24 hits in place of 24 Cargo passes. Plain Cargo took 21 ms. Edited builds took 281, 282 and 105 ms respectively. Editing still has substantial observation and recording costs.

Checking a generated header could require a readlink call for each component of its absolute path. On Linux, openat2 with O_PATH and RESOLVE_NO_SYMLINKS lets the kernel check the path and return a descriptor for metadata. Keep the canonical path comparison as a fallback. Tested links at the file and above it, missing files, parent components and a configured target link.

Compared the main lookup change in three Git checkouts at once, checking every executable after an edit and after the first repeat. Linux 7.3.4, Btrfs, EPYC 9354 with 64 logical CPUs, nightly Rust 1.102.0 (5f4effd57), dev profile with debug info, incremental off, three Cargo jobs per checkout. With aws-lc-sys 0.47.0 over 28 rounds at load 43–49, median repeat times were 41 ms before, 31 ms after and 25 ms for plain Cargo. Edited builds took 356, 348 and 139 ms. With 2,048 generated headers over 16 rounds at load 39–42, repeats took 108, 45 and 20 ms and edits took 400, 330 and 131 ms. Extended the same check to nested directories and script confirmation.

Checked the 81-package Git history against separate builds. All 827 files agreed after the backdated source edit, the change to the script’s input and the manifest change, accounting for mount paths and dependency order. Checked compiler reuse and reversed command order in a separate checkout.

The previous stable CI job ran the default suite, the kernel observer and packed storage in sequence. Those three steps took about 29 minutes. Run the two alternate configurations alongside the default suite on independent Linux runners. The commands and release prerequisites stay the same. This adds two toolchain setups and two test binary builds.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 465 unit tests, 530 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.181

A recording walked shared path components on each comparison, built Git prefixes for unrelated names and split some paths at their roots four times. Carry the original root and suffix through both passes. Use a stable component key for 128 to 65,536 observations within 4 MiB of path bytes. Test the exact order against Rust paths, including equivalent spellings, dot components, non-UTF-8 names and fallback sorting.

Rotated three optimized builds in all six orders on Fedora, Linux 7.3.4, Btrfs, EPYC 9354 with 64 logical CPUs and Rust 1.100.1. Used private Git clones, caches and warm targets, four jobs and the dev profile without debuginfo or incremental compilation. Changed one input and verified the program each time. With 8,192 data files read by a build script and script caching off, 24 rounds at load 40–45 gave median whole-build input times of 51.5 ms before, 38.5 ms after the sort and directory changes, and 35 ms with shared classification. Median elapsed time went from 529 to 516 ms. In 30 rounds of client edits in a 139-package chain at load 40–49, input medians were 24, 22.5 and 20 ms. Overall medians were 561, 553 and 555 ms.

On the same host with nightly Rust 1.102.0 (5f4effd57), measured recording across 32 edits to a client of aws-lc-sys 0.47.0 in three concurrent Git clones, three jobs each, load 37–39, dev profile with debug info and incremental off. Checked the program on each edit and repeat. Reserving space from the verified base and merging each observation with one table lookup reduced median input carry time from 17.6 to 11.7 ms. Checking possible search depths first reduced the ancestor scan from 6.0 to 2.6 ms. Median elapsed time was 320 ms before and 317 ms after. Plain Cargo took 133 ms. Repeats took 29, 31 and 24 ms respectively.

Compared the 81-package history with fresh private builds. All 827 files matched after each of a backdated edit, a script input change and a manifest edit. Checked unit reuse and reversed the order of check, Clippy, build and test in another checkout.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 463 unit tests, 529 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.180

Switched an integration test from the default selection to a dependency feature and back. The test expected the default program, but the alternate still occupied the public path and ran instead. Changing an environment variable used only by the default program also left the alternate as the sole candidate. Reproduced both failures with whole builds on and off. Bind each test selection to the executables Cargo supplied. Recheck the digest, package and features before choosing a plan.

Cargo 1.89 supplies these paths only when compiling the test. The first attempt lost three passing test cache hits. Match the launched harness to its locally observed compiler plan and record the executables without adding to the runtime environment. Keep separate executable digests through plan ranking.

A focused test also decoded binaries from other packages and walked their libraries. Keep the aliases from every summary, then expand only binaries from possible owners of the selected test. Alternated optimized builds for 32 rounds on a private Git workspace with 72 binary packages, each with a separate library. Linux 7.3.4, Btrfs, EPYC 9354 with 64 logical CPUs, Rust 1.100.1, dev profile, incremental and debug info off, four jobs, load 33–37. Checked each test marker and the invoked binary. The selection change alone reduced median unchanged time from 64 to 31 ms and test edits from 232 to 200 ms. Repeated all 32 pairs with the final binary checks, a separate clone, target and cache for each build, and load 22–23. Median unchanged time fell from 55 to 25 ms, and editing the test and running it from 196 to 163 ms. Every measured test used direct execution. In the dependency-only reproducer, switching back now uses the original program directly. Changing a compiler environment variable used by the program still sends the test back to Cargo.

A clone of a just-linked program could wait for dirty pages. In 16 alternating edit pairs, copying a 4.5 MB program from memory cut median staging from 12.5 to 3 ms but raised writes from 84 to 156 MB in total. Asking for writeback on the recorder thread moved much of the wait earlier. Start the hint alongside input checks, after returning to Cargo. Bound it to one observed executable of 1–16 MiB per active recorder, skip ordinary library files and avoid following links. The clone and its checks stay the same.

Used optimized builds on Fedora, Linux 7.3.4, Btrfs, EPYC 9354 with 64 logical CPUs and Rust 1.100.1. Each private Git workspace had 12 libraries, two jobs and a warm dev build with incremental compilation. The copy trial used a 512 MiB memory budget and load around 71. With the default cache and load 11–13, ran 36 alternating pairs of program edits and reversions, checking every result. Median wall time for editing and running went from 208 to 203 ms, time after Cargo from 22 to 18 ms and staging from 10 to 6 ms. Edits wrote 187.6 and 188.1 MB respectively by child process block accounting. Reversions took 43 and 42 ms.

Linux CI declined to cache a build that wrote the same object four times. Reproduced the refusal with a 200 ms window for coarse timestamps and a 260 ms pause after the second write. One replacement went unrecorded, so the next compiler found bytes the earlier record could not explain. Capture a bounded digest while the writer is stopped after a metadata probe. Keep it with that observation, including a failed attempt. Jato recorded all 32 native compiler calls across both observation modes, both script cache settings and a source edit after each restore.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 461 unit tests, 529 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.179

Reproduced a build script calling the same native tool three times. It checked for a file and wrote identical bytes on every call. Cargo reported no, yes, yes. The old cache reported no three times. After the fix, both working directories and both settings for script caching agreed with Cargo. Reused a target and cache from 0.22.176, then tested a fresh target with just that output present. The tool reported yes three times in each case. A separate aws-lc-sys 0.47.0 build recorded the script even when the assemblers replaced the same output.

Repeated a library test in a Git workspace with 138 chained libraries and one client. Two passes over the dependency lists took 74 ms of 138 ms on a typical unchanged run. Group each consumer’s files once, keep its own archive and metadata digests, and release the index before starting a compiler or test. The original plans unpacked to 9.45 MB of JSON, with medians of 9.8 ms to decompress and 25.0 ms to parse over eight runs. Store the largest lists in binary form. Retain the checksummed selection summary and check the body against it. With the format change isolated, an older plan handled a passing test edit, two failures after an upstream change and both reversions.

On Linux 7.3.4, Btrfs, EPYC 9354, 64 logical CPUs, stable Rust 1.100.1, load 35–37, dev profile without debuginfo or incremental compilation, ran the optimized binaries in rotating order with private caches, warm targets, four jobs and a fixed log path per checkout. Each of 40 measured runs per variant checked the exact command and a passing test. Medians were 153 ms before, 84 ms with lookup changes and 56 ms with compact plans too. The respective 90th percentiles were 176, 96 and 64 ms. A separate run during cache cleanup had a 1.34 s outlier, so keep the host load and cleanup state with these numbers.

Both CI compilers produced the right three answers but declined to cache the two replacements on a coarse clock. Disabling multigrain timestamps reproduced both declines locally. Keep the immediate rewrite check and let the first file settle in the separate cases that require two verified tool records. All cases passed with coarse timestamps.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 457 unit tests, 528 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.178

A macro emitted the lengths of its working directory and manifest directory. With the old cache a copied checkout printed 77 twice where Cargo printed 79 twice. Moving the target exposed the same issue with its environment variable. The compiler had read the macro library but the expansion contained no path. Keep both locations when that read occurs and check the target variables including their absence. Direct plans now compare expanded paths with the caller's environment.

Selecting a library directly before building its consumer also left the primary package marker set in the cached code. Record which compiler parts can observe the selection, leave them out with their consumers when it can change and let Cargo supply the actual marker for unit lookup. A compile-time assertion covers both directions of the switch with and without earlier files in the target.

Checked copies, a path with spaces, a separate target, reuse back at the origin, a macro re-exported by a library and a cache made before the fix. Whole builds repaired the old target. With single compilations alone Cargo kept a fresh fingerprint, so the upgrade notes call for a fresh target in that mode.

On a Git workspace with 80 libraries and a program, all 827 files matched independent builds after a backdated edit, a change to a build script input and a manifest change. In another worktree with whole builds off, all 80 libraries hit and the program linked again. Also ran check, Clippy, build, test and run in two orders and moved back and forth between revisions.

Stable CI exposed a failure when switching from check to test. Without a target mount, rustc observed its output directory by absolute name. Removing the last old file also removed that directory and broke the next direct diagnostic. Preserved the directory when the new package selection leaves out its compiler. Reproduced all three failures locally, then checked both mount settings.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 455 unit tests, 527 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.177

Replaced one linked archive with an earlier copy and left its metadata intact. Direct diagnostics accepted a removed function and rejected the current one. Record the raw archive checksum from the same observed compiler outputs as the metadata. When the pair does not match, recheck the producer. Compared both errors with a fresh Cargo check and covered the case where only the metadata remains. Retired earlier direct verdicts and metadata.

Collected target files once per unit. Sort stably with the last observation first, then let each plan filter before choosing among duplicate names. Tested distinct targets and compilations, incremental directories, symbolic links, generated inputs, worktrees and transitive dependencies after a unit hit.

Instrumented two optimized builds on a Git workspace with 138 libraries and a client. Alternated six rounds of four distinct client edits per version in one private warm target and store, reversing the order each round. Dev profile without debuginfo or incremental compilation, four jobs, rustc 1.100.1, 64 logical EPYC 9354 CPUs, Btrfs, Linux 7.3.4, load 40–45. Checked each executable. Median combined target dependency processing fell from 6.48 to 4.82 ms and total plan preparation from 20.09 to 17.96 ms. Median build time was 542 and 537 ms respectively.

Indexed each consumer’s direct and transitive files once. Keep companion files and explicit externs with no observation. Check each live file once per producer, then compare each consumer’s record separately to find stale dependents. Exercised changed upstream metadata, companions, missing files, aliases, worktrees and stale plans.

Alternated optimized builds in six rounds, reversing the order each round, on a warm private Git workspace with 138 chained libraries and one client. Each round ran five file diagnostics per mode and version, including one type error, a fix and unchanged repeats. All 120 requests stayed direct and gave the expected verdict. On 64 logical EPYC 9354 CPUs, Btrfs, Linux 7.3.4, rustc 1.100.1, load 29–33, four jobs, dev profile without debuginfo or incremental compilation, median selection fell from 91 to 9 ms for checks and 92 to 10 ms for Clippy. Median wall times fell from 219 to 135 ms and from 224 to 138 ms respectively. The log path changed on every request. That environment difference prevented verdict reuse.

Repeated the same experiment without logging at load 52–65. For the twelve unchanged requests per mode and version, median wall time fell from 138 to 55 ms for checks and from 146 to 53 ms for Clippy. Across the eighteen edits per mode and version, medians fell from 254 to 200 ms for checks and 267 to 181 ms for Clippy. All 120 requests again stayed direct and gave the expected verdict.

Both CI toolchains also observed the archive by its absolute name. Reproduced the extra guard with target mounts off. Recheck only an explicitly linked compiler input, validate all the other guards and compile the consumer again under observation. Run the stale and missing archive test with both mount settings.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 454 unit tests, 522 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.176

Replaced a library after recording its raw checksum. The direct test recorder paired it with the replacement’s session-independent digest. The new test checks that race and a previously verified mapping for the missing original. Check both digests against the same file stamp or recover a known digest by raw checksum. Retire direct test plans and units that could have carried a mixed pair. Exercised Cargo tests with linked libraries, multiple worktrees, a patched dependency and nightly incremental verification.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 452 unit tests, 521 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.175

A retained build merged an old input each time it appeared in a compiler’s list. It also looked up the file and any additional names for each reader. Merge once for retained compilers and share the new positions, keeping the separate observations from Cargo and scripts. Restored two readers of the same absolute input after a client edit, backdated a change to that input and checked both values in the executable.

Alternated optimized binaries over six rounds of four distinct client edits per version on a Git workspace of 138 libraries and a client, reversing the order each round. Both used the same warm private target and store, dev profile without debug info or incremental compilation, four jobs, Linux 7.3.4 on Btrfs, rustc 1.100.1, 64 logical EPYC 9354 CPUs, load 75–92. Verified the client after every edit. Median whole-build recording fell from 49.5 to 40 ms and median build time from 604 to 582.5 ms. A second 24 edits per version at load 29–34 reduced median recording from 37 to 28.5 ms. Median wall time was essentially unchanged at 507 and 509 ms.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 451 unit tests, 521 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.174

For each build rejected on a workspace file’s contents, remember the required digest under the build key and relative path. The first difference during a later lookup can rule out other records for that same edit. Any candidate left in play still passes full verification. All records remain available for partial restores. Tested serial and parallel checks, restoring an older edit and changing a dependency while keeping the edited file identical.

On a Git workspace of 138 libraries and a client, alternated optimized binaries for six rounds of four distinct leaf edits each, reversing the order each round. Both used the same warm private target and store, dev profile without debug info or incremental compilation, four jobs, Linux 7.3.4 on Btrfs, rustc 1.100.1, 64 logical EPYC 9354 CPUs, load 47.7–52.5. Ran and checked the client after every edit. The median time to report the miss fell from 37.7 to 4.0 ms and the median build from 604.5 to 559.5 ms. On 21 of the 24 edits the first rejection ruled out all 23 older builds.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 451 unit tests, 520 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.173

Two Cargo builds used Zig to compile C for separate musl targets. Zig opened 160 unchanged indexes for update. The files totalled 2.5 MB, but allowing for the script and whole build to check them again exhausted the 4 MiB budget. Reserve up to 32 MiB per build across all tools and checks. Keep the 128 KiB individual limit and the page minimum per attempt. The regression mixes 192 tiny indexes with 192 larger ones. It backdates a change to the last file and also tests a write during compilation.

Compared optimized executables in three alternating pairs of Git workspaces with private targets, homes and stores. Each release build used two jobs and ran two inner Cargo builds for x86_64 and aarch64 musl. Zig 0.16.0 compiled 80 C files per architecture against 184 headers, with its indexes already warm. On Linux 7.3.4 and Btrfs with 64 logical EPYC 9354 CPUs, load 6–19 and nightly rustc 5f4effd57, median first builds took 6.28 s each. Six unchanged repeats per version fell from a median 5,445 to 38 ms, three outer edits from 5,489 to 165 ms. Checked the outer program and the embedded values in both inner binaries after every request. A separate header edit changed all 160 indexes and still required compilation. Later repeats after that edit exposed a separate linker reading an old object before removing it.

An outer script created the inner target before invoking Cargo. The next build found the directories present and could try to recheck every compiler. Keep a directory in place only under locks on the observed inner profiles, with the calling script’s markers, matching readers and all retained outputs checked. Ask Cargo to confirm the script there. Recheck the same profiles before answering later requests in place. Preserve the original absence checks for restores. Share the parent check across adjacent headers while verifying each file. The profile test now holds a duplicate descriptor across unlock to reproduce a race with parallel forks.

Compared optimized builds before and after this change in three paired Git workspaces, alternating order. An outer dev build invoked an inner release build for the host triple with 4,200 generated headers, two jobs, individual script caching, private targets and stores. Linux 7.3.4 on Btrfs, 64 logical EPYC 9354 CPUs, load 29–36, nightly rustc 5f4effd57. Checked the running program after every step. Median first repeat fell from 498 to 236 ms. Six later repeats per version took 512.5 and 53.5 ms at the median. Six edits to the outer crate took 606.5 and 347.5 ms. A backdated edit to the inner library changed the result in every run. A checkout name containing spaces still used Cargo for the whole build.

A linker opened its previous object before unlinking it. Capture that inode while it is still available and only if its stamp had settled before the read. Verify the replacement under the same name with one script, one link, matching permissions and identical bytes. The nightly Cargo can also remove a script executable and run an identical replacement supplied by a compiler. Recheck it as an executable input. The tests change the object, its permissions, its link count and the script that supplies the program.

Repeated the two-architecture Zig comparison above with the same 32 MiB allowance on both sides. Three alternating pairs at load 2.7–6.0, 12 builds per workspace. Verified the client and all 160 strings in the inner programs each time. Every header edit changed 160 indexes and prevented storage. Across six edits per version, median edit time was 9.78 s before and 9.70 s after. The first verifying repeat cost 5.45 s and 5.63 s. Each workspace repeated the command once more after the first edit. That median fell from 5.41 s to 16 ms. The next outer edit fell from 5.67 s to 167 ms. The remaining cost is getting to the first verified build.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 450 unit tests, 519 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.172

A script compared its manifest or output directory with a name and emitted just one digit. Reusing the digit in a second worktree gave the wrong executable and could hide a failed assertion in a focused test or diagnostic. Record the script at its literal locations. Mark its part of a whole build for Cargo to run again after a move, even if no output contains the path. Apply the same restriction to plans that use script output. Keep the manifests Cargo read when selecting a test in the sibling, including dependencies reused without a local compiler invocation.

Test changes of target alone and of checkout, including a script in a dependency, with individual script caching and partial restores switched on and off. Check that clean targets at the original location still reuse generated files and diagnostics.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 450 unit tests, 516 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

Both CI toolchains sent a cold sibling test back to Cargo. Keep the first failed check from plan ranking and report its category without file names or values. Both reported an observed library archive under the target. Reproduced locally with target mounts disabled. Cleaning removed an archive the compiler had referenced by its absolute name. Require a direct run after a dependency edit on the intact target. After cleaning, allow Cargo only for the identified archive check. Exercise the cold direct run separately without a library dependency and still require Cargo for the missing generated file.

## 2026-12-16 · Jato 0.22.171

Most kernel reports arrive with no earlier file notes to collect. Try one nonblocking receive before preparing the full batch. Reject a malformed or oversized datagram in every open recording, including a compiler inside a build script. Previously only the whole build was rejected. Exercise both the first and a following datagram. Read shorter remote names in smaller pieces, still across page boundaries, and skip rebuilding already clean absolute link paths.

Compared optimized binaries on a Git workspace of 138 libraries and a client. Four alternating rounds, 44 distinct leaf edits per version, dev without debuginfo or incremental compilation, four jobs, one warm isolated store and target, Linux 7.3.4 on Btrfs, rustc 1.100.1, 64 logical EPYC 9354 CPUs, load 53–57. Ran and checked the client after each edit. Median time fell from 728.5 to 701.5 ms. A separate comparison alternated the new binary with Cargo on the same edits in separate warm clones, 18 pairs after warm-up at load 9–12. Jato took 563 ms and Cargo took 130.5 ms at the median. One watched compilation still sent over 15,000 calls through the kernel.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 450 unit tests, 513 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.170

On a leaf edit, the restore path checked the same sources twice for plans that were already in the workspace index. Compare serialized plans under their full workspace keys. A byte match can skip copying. If two profiles compete for the same slot, the winner still has to pass its guards. Tested both orders with a current and a stale local plan.

Alternated optimized builds in four rounds with the order reversed each round, 44 distinct edits per version. A Git workspace with 138 libraries and a binary used one warm private target and cache, four jobs, dev without debug info or incremental compilation, rustc 1.100.1, Linux 7.3.4 on Btrfs, 64 logical EPYC 9354 CPUs, load 36–38. Verified the program after each edit. Median plan time fell from 20 to 9 ms. Total medians were 624 and 616 ms, with one round slower.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 449 unit tests, 513 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.169

Over 867 seconds on a shared cache, 126 steady syncs accounted for 60.7 of 69.7 seconds holding the writer. A supervisor can now return a committed compiler result or diagnostic plan to Cargo while a single worker finishes the scheduled sync. Hand the worker the existing lock and join it before reporting final timings. A test pauses the worker and checks that a reader can see the row while a second writer waits. Retries, forced syncs and removals finish inline.

Alternated optimized binaries on Btrfs, Linux 7.3.4, 64 logical EPYC 9354 CPUs, rustc 1.100.1, dev without debug info or incremental compilation, four jobs and fresh Git clones. Two pairs of 138-library chains at load 17–39 ran check, edit, repeat, build, edit and repeat. The worker took 21 of 22 syncs. All eight unchanged runs hit and all programs printed the edited value. With a 160 ms delay added privately to each sync and 130 libraries at load 9–20, three pairs gave median edit checks of 10.31 and 10.21 s. During one sync the next compiler started in 6 ms and finished its plan before the writer became free.

With three builds at once, two trials each with and without compiler slots at load 17–19 gave 12.10–12.50 s before and 12.35–14.01 s after. Overlap helps the compiler that owns a slow sync. Other writers still wait and this sample shows no concurrent speedup.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 448 unit tests, 513 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.168

A build script started a second Cargo for a release build. After a source edit, a direct check used the release settings and missed a development-only compiler error. A feature enabled by the script could hide the same error. Keep observing these compilers for the enclosing build, but only let the caller’s Cargo supply direct plans and launch targets. Retire older bindings.

Checked nine nested builds varying release settings, features, package selection and cache modes. In all nine the new binary declined the direct check. With five stores populated by the old binary, ordinary diagnostics returned the planted error through Cargo. In a 24-library fixture an edit reused 23 unchanged library compilations and the repeated build hit.

A second false pass came from a workspace library compiled for a build script. Cargo can mark both host and target compilations as primary while giving them different panic strategies or debug assertions. Keep an ambiguous link as evidence for its consumers and ask Cargo for the target plan. Checked direct, transitive and procedural macro dependencies, then verified a second edit used the corrected plan. A blanket refusal for vendored dependencies also sent unrelated edits back to Cargo. When the workspace list omits a dependency’s edges, use the verified lockfile to rule out host paths, merging all versions of each name. Missing evidence still sends the check to Cargo.

On Linux 7.3.4, Btrfs, 64 logical EPYC 9354 CPUs, rustc 1.100.1 and load 17–28, alternated optimized builds before and after isolating nested and host plans. Each used four fresh Git fixtures with private targets and stores. A dev build started a 36-library x86_64 Linux release build at opt-level 0 without debug info, four jobs. Ran each program. Across twelve edits per version there were 35 compiler hits per edit, 48 total index writes each and 522 versus 517 µs total writer wait. Median elapsed times were 666 versus 634 ms for edits, 18 versus 16.5 ms for twelve unchanged repeats and 1813 versus 1843 ms for four cold starts. This run gives no evidence of a writer contention improvement.

The first attempt at separating nested builds also missed direct test bindings when Cargo dispatched tests without a supervised build. Three tests caught the regression. The wrapper now verifies its immediate Cargo belongs to the active test runner before recording those units.

### Direct plans

The diagnostic and direct test plans for one linked unit now share a bounded table of current observations. Each checks its own script binding and expected digests. Keep paths byte exact and check again for each root, kind and compilation. Changed a build script’s input after a direct test failure, verified that diagnostics rejected the old plan and checked the new test result.

Compared optimized builds before and after on Btrfs, EPYC 9354 with 64 logical CPUs, rustc 1.100.1. Alternated separate Git repositories, targets and stores with whole builds disabled, then ran the binary each time. In a two-target dev package with 650 script inputs and two jobs, tracing one edit counted 3,250 then 1,950 metadata calls on those inputs. An unchanged repeat still made 650 on each. One-minute loads ranged from 55.7 to 57.3.

With 33 workspace packages reading 1,056 shared files, four jobs, dev without debuginfo or incremental compilation, and loads of 77.7–80.2, five rounds of editing 32 libraries gave 170 linked units per version. Median preparation fell from 13 to 10 ms per unit. Total elapsed time for the edits was 6.60 then 6.87 seconds. The reduction in lookups did not establish a wall-time gain.

### Learning local dependencies

Cargo can start a dependency’s script in a nested package and its compiler from the calling workspace. Use that workspace to record both. Ask Cargo for missing plans for local libraries outside the member list during the first fallback, including a library with a custom name. `jato why` reports why Jato skipped plans, with one crate name per reason.

Checked a binary and path library with two scripts. Disabled script caching on the first check, enabled it on the second and ran `diag` before and after an edit. With whole builds off, on, or turned on between checks, all three edits used Cargo before the fix. All three now use rustc directly and pass again with `--no-fallback`. Checked an older-looking edit to the nested script’s input against a same-named file at the workspace root.

### Alternating Clippy and check

Clippy and check could miss after each other solely because Cargo saved different compiler answers. Once Cargo has accepted a script’s generated files, allow just the top-level `.rustc_info.json` to switch between two verified local builds. Check its ownership, the previous bytes and every other output first. Count the file and its bytes in the restore report. Exercise an outside edit, a build script that reads the cache and an older-looking source error.

Repeated the rav1d 1.1.0 assembly comparison twice on Btrfs, EPYC 9354 with 64 logical CPUs, one-minute loads 70.5–97.5 and 72.1–106.2. Each trial started three Git clones together with separate targets and caches, nightly-2026-11-14, incremental dev with line tables and three jobs per clone. The second trial included the reporting change. Both checked the program after each build and every archive stayed unchanged. Times in seconds list the previous prototype, this change and plain Cargo in order. Only the starts were synchronized.

- First cycle of check, Clippy `--no-deps`, build and test took 141/144/135 and 138/138/121.
- Three more cycles took 1.78/0.80/0.85 and 4.04/1.76/1.26. Whole-build hits rose from four to eight of twelve in both trials.
- Five calls per command grouped together took 1.19/0.66/1.13 and 1.86/1.14/1.97. Hits rose from sixteen to twenty of twenty in both trials.

### Repeating a build with generated files

A script checked for a file before creating it. Jato could switch to an older build in which the file already existed, or rerun the script after someone removed just the published executable. Keep the current run for Cargo to verify. When a matching compiler product survives, require Cargo to republish the missing copy. In a four-build comparison, the program and build warning now agree with Cargo before and after that removal.

A repeat can skip Cargo once Cargo has kept the generated files in place. Verify the original command, both roots, the script markers, every other input, all outputs, removals and diagnostics. Keep the original probes for fresh targets and partial restores. A check can save that evidence without recording a program to launch.

Compared the previous build, this change and plain Cargo on a program calling rav1d 1.1.0 with assembly. Three Git clones started together on Btrfs with separate caches and targets, 64 logical CPUs (EPYC 9354), one-minute load 34.7–77.6, nightly-2026-11-14, incremental dev with line tables, three jobs per clone. Four cycles of check, Clippy `--no-deps`, build and test were followed by five checks, five Clippy calls, five builds and five tests. Every build printed the expected version, every test passed and no archive changed. Of the final twenty calls, whole-build hits rose from zero to sixteen. Elapsed totals were 2.70 s before, 1.13 s after and 1.57 s for Cargo. Only four of the twelve alternating warm calls hit (2.23 s before, 2.11 s after, 0.65 s for Cargo). Warm rounds ran at different times.

### Reusing dependencies for Clippy

A switch from check to Clippy with `--no-deps` threw away the evidence for every compiler and build script. Keep verified rustc markers, recheck Clippy decisions and unknown marker layouts when the selection changes, and still teach missing diagnostic plans. An unverified, backdated error in a dependency and a denied lint on the primary package both reach the caller.

Ran check, Clippy `--no-deps`, build and test four times on a program calling rav1d 1.1.0 with assembly. Three Git clones started together with private stores and targets on Btrfs, 64 logical CPUs (EPYC 9354), one-minute load 10.9–30.5, nightly-2026-11-14, incremental dev with line tables, three jobs per clone. Each build printed the expected API version and every test passed. The first Clippy invocation went from 18 rechecks and 42.85 s to no rechecks and 0.28 s. Across the last twelve commands, archive changes fell from 11 to zero. Elapsed totals were 16.40 s before, 1.64 s after and 0.69 s with Cargo alone. Those warm cycles ran at different times. All twelve new calls still went through Cargo.

### Changing selections

A library changed during a build after a test run. The new build still carried an unselected test linked against the old library, so Jato could not record it. Follow the old library’s readers, including copies Cargo published, and leave unrequested readers out of the record. Preserve their files in an occupied target. If any current compiler opened the old executable, the dependency still has to verify.

An isolated project with rav1d 1.1.0 cycled through check, Clippy, build and test four times. Three build recordings previously failed on the retained reader. All sixteen commands stored with the change. The assembly archive still changed on selection switches.

### Generated files

A dependency inspected a file in OUT_DIR, deleted it, wrote one more byte than it found, and asked Cargo to rerun it every time. After two commands and a clean, seeding placed the first file before the script ran. The resulting program reported two bytes where Cargo produced one. Keep such names free during partial restores and seeds, including rust-analyzer startup. Leave their writers and readers to Cargo.

A compiler that read the new bytes after the script replaced a file also caused a storage refusal. Keep the original input on the script, verify the staged file against the compiler’s read, and record the compiler’s dependency on the output. Use the earliest observed start across all readers. Retire earlier whole builds and target lists.

Check both script cache modes, a clean target and a partial restore after editing the caller. The patched rav1d workspace no longer reported conflicting observations of its archive in four rounds of check, Clippy, build and test. Three recordings still failed because a compiler from the preceding selection depended on a replaced Rust library.

### Focused diagnostics

A workspace check followed by a check of one package fell back to Cargo when a mandatory dependency disabled defaults even if the dependency had no default feature. Follow those edges in Cargo’s metadata when comparing the two selections. An explicit `default = []` still matters because a crate can test `cfg(feature = "default")`.

In a three-package workspace, check an edit with rustc and Clippy after the wider check. Verify that the focused check asks Cargo to resolve an empty or populated default feature and that a second edit produces the expected type error.

### Replacing generated archives

A script can inspect its old archive, remove it and assemble a new one. A different live archive invalidated even the independent parts of a build. Under Cargo’s lock, keep the actual single-link file for the new script run when the script, its output and every reader have been left out. A retained reader, another link or a different output path still blocks reuse. If the file was absent when probed, accept a changed file only in place with all retained outputs verified. A missing library alongside an altered generated header must still rule out a partial restore.

Reproduced on a patched rav1d 1.1.0 with assembly and both bit depths enabled. The 45 object payloads matched across check and Clippy but their order differed. Keep the exact archive digest. Three cycles of check, Clippy, build and test on a warm nightly target exposed another cause of repeated assembly. The build script program had no hash in its filename, so Jato overlooked a verified run of the same script in another command. Count that executable only at its exact path, including package and hash, when the build saw it run. Verify a test selection that follows a JSON prebuild and still needs to see the first probe result.

A second failure surfaced on an unchanged repeat. A script reported the length of its four-byte input, then replaced it with three bytes. Running the script at every request changed the answer. When Cargo’s run marker and the exact replacement survive, keep the script’s result in this target and preserve its original requirement for restores. Matched plain Cargo on seven builds including two replacements, a downstream edit and a fresh target. Check the fixture with script caching on and off.

### Saving compiler output

A compiler can finish writing metadata long before the filesystem is ready to clone it. Use the bytes already in memory for root inspection when saving a newly built binary of at most 256 KiB. Keep the content digest, file identity check and choice of raw or compressed storage. Continue sharing larger files. Check the exact bytes, names and stored sizes around the limit.

Alternated optimized Jato before and after the change with plain Cargo on Linux 7.3.4, Btrfs, AMD EPYC 9354, 64 logical CPUs, stable Rust 1.100.1, dev profile, incremental off, independent targets and caches. Each check compiled a consumer that validated every metadata file with a type-level assertion. Across 24 edits to one library with 32 modules, one job and load 67 to 71, median check time went from 146 to 139 ms, versus 83 ms for Cargo. Across 12 edits to a library with 24 dependants, four jobs and load 59 to 66, the medians were 1,009, 811 and 310 ms. Summed unit staging time per wide check went from 65 to 5 ms. Other work varied under load. A trial including files up to 1 MiB gave no overall improvement on 18 test builds, so the copy limit stays at 256 KiB.

### Symbolic link lookups

The library sent a note for a file probe but left every symbolic link lookup to the kernel. Let it send the link name with a distinct operation tag. Leave descriptor-only lookups, process-relative names in `/proc`, long paths and failed sends to the kernel. Verify both directions of reuse with a real build script that also checks a short return buffer and a missing file.

On stable 1.100.1, a script read a link 4,096 times on each edit. That loop took a median 61.6 ms before and 25.3 ms after, compared with 8.6 ms under Cargo. The complete test build took 433, 397 and 232 ms. A second run without the script took 374, 372 and 228 ms. Alternated optimized builds of Jato and Cargo for 12 edits after warmup, one job each, incremental off, separate targets and caches. Each edit changed a library with 32 modules and the test checked the result. Linux 7.3.4 on Btrfs, AMD EPYC 9354, 64 logical CPUs, one-minute load 56 to 62.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 445 unit tests, 513 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-16 · Jato 0.22.167

A script built a second executable with Cargo in a populated target. With a fresh cache every subsequent build declined the same fingerprint. Record the exact old file as a condition after verifying that the new bytes and permissions match. Account for both names when Cargo unlinks the compiler output and replaces its public hard link. Restrict this to observed Cargo operations under one script. Leave other tools and changed inputs to Cargo.

The regression failed before the change and passed with the new checks. It changes a byte in the child executable, backdates it, edits the child's source and backdates that too. Separate runs with an 18 MiB payload exercised both script modes on stable and nightly. The configuration case still declined a recording when the command overwrote what it had read.

In the first version of this change, a debug application in a three-package workspace carried a release binary using an 18 MiB static payload. After warming the target and switching to an empty cache, all 12 unchanged requests hit on both toolchains. Stable 1.100.1 with script caching off took a median 117 ms before and 9 ms after, versus 18 ms for Cargo. Nightly 2026-11-14 with script caching on took 120, 9 and 18 ms respectively. Eight edits to the outer application were slower. The stable medians were 252, 264 and 89 ms. Nightly took 251, 275 and 99 ms. The outer build rechecked its script at every edit. Alternating optimized builds of Jato, independent targets and stores, two jobs each, incremental off, all programs checked. Linux 7.3.4, Btrfs, AMD EPYC 9354, 64 logical CPUs, one-minute load 13 to 20.

With script reuse fixed, all 16 edits continued in place with just one compilation each. The same comparison at a one-minute load of 81 to 85 gave stable medians of 223 ms before, 12 ms after and 23 ms for Cargo on unchanged requests. Nightly took 256, 12 and 21 ms. Edits still cost more than Cargo on this small application. Stable took 280, 273 and 98 ms, nightly 269, 292 and 104 ms. Both toolchains hit all 12 repeats, stored all eight edits and produced the expected program output throughout.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 435 unit tests, 496 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-15 · Jato 0.22.166

A Cargo build script asked an assembler wrapper for two object files with different 16-digit prefixes. Its executable printed `first first` where Cargo printed `first second`. The wrapper tested the name without writing it into the object. No scan of that object could establish that the names were interchangeable.

Keep the exact filename in each native recipe. Drop the extra scan and destination rewrite. The regression checks the resulting program, stderr, an unsuccessful invocation with an attached output argument and hits for identical calls. A real C build keeps a hit in another checkout when the names agree.

A second child command issue affected Cargo launched by a build script with script caching off. The executable's identity made the script's reads look like the outer Cargo's own bookkeeping. Keep the script's identity for kernel calls and library reports. With configuration in a file the inner Cargo rewrites, a change from `first` to `other` previously printed `first` twice. The private workspace now prints all three successive values on stable and nightly with both script modes.

On an integration test, alternate plain Cargo and optimized Jato before and after the child attribution change. After warm-up, the medians over 12 edits were 205, 326 and 319.5 ms. With a script making 4,096 readlink calls, the medians were 239.5, 462.5 and 448.5 ms. Each built test passed. These timings include the cost of observation and still leave scope to improve it. Rust 1.100.1, test profile, one job, incremental off, private targets on Btrfs, Linux 7.3.4, AMD EPYC 9354 with 64 logical CPUs. One-minute load ranged from 18 to 34 and 34 to 46 respectively.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 435 unit tests, 495 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-15 · Jato 0.22.165

On a second build, a C compiler running in the output directory treated its object as local to that command. Its caller lost the initial digest. Other objects and archives exceeded the snapshot limit. Follow the target directory when capturing the old file, stream it under a separate budget and retain the condition of a single nested writer. The assembly tests failed before the change. They check a warm target with an empty cache, an object changed without changing size, and repeated probes in an external target.

A private Git project built aws-lc-sys 0.47.0 with nightly-2026-11-14, two Cargo jobs, unoptimized Jato on Linux x86_64, 64 logical CPUs (EPYC 9354) and Btrfs. Each profile switched to a new cache twice without changing its target, once before and once after a Rust edit. Each time the first build stored and the unchanged repeat restored all outputs in place. Repeat wall times were 40 and 50 ms for release with earlier-build selection disabled, 50 and 50 ms for dev with debug information and default selection. One-minute load ranged from 41 to 51. Each invocation ran and checked the resulting program. The largest debug archive was 14,521,522 bytes. These checks cover the small project, with other builds running on the host.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 435 unit tests, 493 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-15 · Jato 0.22.164

A compiler waiting for another build's answer used to wait for the next index sync and cleanup too. Release the recipe lock once the result and its files are committed. Exercise first publications and refreshes under the sync hook. Check a group with a leader and followers, an aborted transaction and a publisher that has to stage a missing object again.

Six paired trials of `bench/concurrent.py` started six builds of the same eight-library Git workspace per version in independent targets. Occupying cleanup slots for two seconds during the first probe exposed the delay. The median time from the first probe miss to the first hit fell from 2.88 s to 0.61 s. Median summed elapsed time for six callers fell from 37.40 s to 24.97 s. Median time to the last completion moved from 6.28 s to 6.10 s. The publisher still did the cleanup.

Both versions ran together with alternating private caches. Each built program passed. Rust 1.100.1, unoptimized Jato, dev builds without debug or incremental code, one Cargo job per build, whole-build caching off. AMD EPYC 9354 with 64 logical CPUs, Linux 7.3.4, Btrfs, one-minute load 52 to 60.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 435 unit tests, 491 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-15 · Jato 0.22.163

In a private Cargo project, 0.22.153 kept reporting PermissionDenied after a directory became searchable. The file was missing. Preserve the lookup error on both manifest checks and in direct guards. Changing the permissions back and forth now agrees with a clean Cargo build. A passing test that distinguishes a non-directory component from a missing name runs again when the error changes.

A second fixture uses a three-member workspace, a static archive and bindgen 0.72. The script could stat a library it could not read, search inaccessible directories and request a rerun on changes to TARGET. Verify those observations separately. Direct Clippy now handles two edits to the consumer. Changing the header and restoring its timestamp sends the command to Cargo, which reports E0061.

A library in the workspace could stay fresh in Cargo after losing the observation of its build script. A check that learned the consumer would then send the very next edit through Cargo to learn the library. Include missing libraries with build scripts in the existing request, using Cargo's inventory. Cargo still picks the units. Neither a name nor a timestamp can supply the observation.

In six private workspaces with warm targets, the first edit needed Cargo twice before this change and never afterwards. Both improvements were checks. The four Clippy cases ran directly on both versions. A separate test renames the library and backdates an input to its build script. Direct checking steps aside and Cargo reports the resulting type error.

Alternated Cargo and optimized Jato before and after the change on a private 32-module Git project with rustc 1.100.1. Each edit rebuilt the library and its integration test, which then ran and checked the value. With one job, dev profile and incremental compilation off, median build times over twelve edits after warm-up were 269, 416 and 422 ms. With a script making 4,096 readlink calls per edit the medians were 387, 938 and 886 ms. Linux 7.3.4 on Btrfs, AMD EPYC 9354, 64 logical CPUs, load 62–75. The measurements include other builds on the host.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 434 unit tests, 491 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-15 · Jato 0.22.162

When all cleanup slots were in use, every waiting batch slept on the same one. Even after the other two became free the whole queue could run serially. Use one more byte of the lock file to let each waiting batch try all three at the front of the queue. Release that byte before trying to enter the index. The same object reservations still protect each name.

In a Linux lock test, twelve threads queued behind three occupied slots. Each held its reservations for 25 ms. With 1,024 distinct names per thread the median last completion across six alternating pairs fell from 399 to 247 ms. At 64 names it fell from 380 to 212 ms. The test measured queueing with a fixed delay, without filesystem removal. Unoptimized Rust 1.100.1 on Btrfs, AMD EPYC 9354, 64 logical CPUs, one-minute load 114 to 108.

One paired run of `bench/concurrent.py` with six builds of an eight-library workspace exercised only one queued cleanup on either version. Both waited 2.06 s behind a deliberately occupied slot. The builds shared the first compiler probe, so this test could not measure a queue of independent batches. Wall times were 12.11 and 12.06 s. Both used private caches on the same machine, load 69 to 77, dev without debug info or incremental compilation, one job per Cargo.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 434 unit tests, 486 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-15 · Jato 0.22.161

With edits in one package and a missing module in another, a bare diagnostic checked only the first and passed. The same happened when the second module became a dangling link or pointed into the first package. Keep the Git path to select its owner separately from the files a compiler can still read. Verify removals from test targets, a move between two members and both link changes against the compiler errors.

Explicit diagnostic arguments could also follow a link into a second package and miss a broken call in the first one. Keep the name under the importing package for a file link and for a directory link in the requested path. Resolve a parent component after a link using the destination directory. Check the same edit with a file argument and a directory argument.

A module called `target` and an unrelated `CACHEDIR.TAG` could hide two more errors. Look for the cache signature before skipping a directory. A request for an empty directory now stops with an incomplete check instead of reporting results from unrelated edits.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 433 unit tests, 486 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-15 · Jato 0.22.160

A repeated Cargo build had no exact compiler returns after clearing an isolated store. All twelve command recipes in a smaller reproduction matched, but rustc had asked about fresh temporary paths for archives, metadata and dynamic libraries. Preserve the exact observations and count demand separately on empty local lookups. Checking the existing explanation needs no writer or extra stored keys.

Built and ran a program depending on ten local libraries with build scripts. After collecting its private store to zero bytes and rebuilding in an empty target, the new counter showed 21 compiler, ten script and two probe requests. Exact returns were zero, ten and two respectively.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 433 unit tests, 481 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-15 · Jato 0.22.159

A build took 252 seconds to publish 18,740 outputs. Across the whole command, its writers waited 66 seconds and held the index for ten. The log had no totals for the time spent on file removal and closing files after releasing the writer. Report those separately, with the count, wait and hold times for retirement leases. A Cargo regression compares the summary with the log.

Sort each verified spill by shard before splitting it into ownership checks. Four interleaved runs per implementation retired 18,740 private 4 KiB files per run, half in each naming scheme, in 19 leases. Shard opens fell from 4,722 to 801 every time. Median cleanup was 18.17 s before and 13.43 s after, with ranges of 0.62–22.66 and 0.70–52.38 s. The timing spread precludes a speed claim. The harness used unoptimized Rust 1.100.1 on Linux 7.3.4, Btrfs, 64 logical AMD EPYC 9354 CPUs, one-minute load 119–141.

A resumed batch used one of the two shared slots while its dedicated slot stood idle. A second unrelated publication then had to keep the index writer or reacquire it for cleanup. A regression reproduced the failed handoff. Prefer the dedicated slot and retain the previous three-slot bound and digest locks. The test verifies that both unrelated publications can release their writer, a fourth cannot, and a conflicting name stays protected until the first batch exits.

A resumed group of 1,024 objects could use only two of the four deletion workers. Use all four when available. Keep the queue bound and hold a single reservation until every thread exits. The test checks both storage names across worker boundaries and writes replacements after removal.

On Btrfs, six synchronized three-way trials in separate private caches retired 4,096, 6,144 and 8,192 files of 4 KiB twice each, half with each naming scheme. Each trial used a different launch order. Four workers finished ahead of two six times. Median elapsed times were 8.44 s for two workers, 4.78 s for four with one reservation and 4.62 s for two pairs with two reservations. The single reservation leaves both ordinary publication slots available. Unoptimized Rust 1.100.1, Linux 7.3.4, 64 logical AMD EPYC 9354 CPUs, one-minute load 97–130. This measures cleanup alone.

Under contention, reserve room first and then alternate optional batches with ordinary publications. Count progress against the amount to free at the start of the cycle. A surge of new content can still require additional cleanup to keep at least half the usual cushion. Explicit collection and filesystem pressure take precedence.

Exercised the private index with 4,096 entries of eight 1 MiB objects each and 400 contended publications per sequence. Used accounting entries without writing payloads. In eleven sequences, three publications each inserted 1 to 562 entries instead of one. The longest consecutive run of trims in each sequence changed from 59–75 publications to 15–17. Including the idle drain, evictions fell from 15,059 to 14,292. The largest batch rose from 2,072 to 2,216 files. The hard limit required immediate removal on 49 publications instead of 44. A time-based delay had sometimes let cleanup grow with the queue.

Also ran six simultaneous dev builds per version with `bench/concurrent.py` on Btrfs with rustc 1.100.1, EPYC 9354, 64 logical CPUs and load 115. Preloaded private caches with generated files from 48 packages and built and ran a program using eight smaller ones, one Cargo job per build with no incremental state or debuginfo. Three initial comparisons did not defer a batch. With a competing writer taking the private lock for 12 ms at a time, both builds of Jato removed four entries and 324 files across 116 writes. One publication skipped a batch. Summed writer wait was 4.38 s before and 3.53 s after, and wall time was 18.94 s and 18.66 s. One comparison on a busy host demonstrates the scheduling change, with little difference in wall time.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 432 unit tests, 481 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-15 · Jato 0.22.158

Moving an explicit watch directory away left the watcher attached to its old inode when Cargo checked during the gap. A replacement containing a compiler error went unnoticed until another edit inside the workspace. Watch external root names in their immediate parents, filter siblings before queuing and rebuild the recursive watches on replacement. The Cargo dependency alone recovered in the original reproduction. Both paths now have coverage, including a later edit and silence from the departed tree. A second reproduction swapped a symbolic link to an external directory. Watching the final link and its resolved path now follows the swap, then detects edits inside the new tree. The suite also changes a symbolic link to a file.

A missing object in the nearest build hid an older usable one. Tell a refusal before staging from a later failure and retry the bounded search once. Drop the old read transaction, exclude the rejected key, take a new restore time and check inputs again. A three-crate executable reproduced the missed recovery and checks both changed inputs.

In a Git workspace of 40 libraries and a program, backdate a library change, lose its cached archive, then backdate a program edit. The old code asked for all 40 libraries again. The retry restored 404 files and passed two compilations to Cargo. The program returned 881 and a repeat hit. Against a clean clone with a separate cache, bench/same.py matched 372 of 413 files directly. The remaining 41 dep-info files agreed after replacing each cache’s private mount prefix. All 40 libraries hit when requested separately. An additional clean build with a new empty cache at the exact prior location matched all 413 files in bench/same.py directly. This checks work avoided. Host load differed too much for a timing comparison.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 427 unit tests, 481 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-15 · Jato 0.22.157

A one-second diagnostic budget could expire in Git status before the second command ran. Give each step a separate marker. Always check the timeout report, and if the intended step has not started, exercise it with a four-second budget. Verified both paths with an added 1.35 s delay in the first command.

Keep the 16-pair probe limit separate from publication. Make each verified identity available immediately, discard the scratch directory and group only encoded records for later checks. Flush at 128 rows or 64 KiB, writing a larger record on its own. A busy writer still skips the optional update.

Ran two paired trials of optimized Jato in separate Git workspaces on Linux 7.3.4 x86_64, Btrfs, 64 logical EPYC 9354 CPUs and rustc 1.100.1 at load 82–90. Each had a private target and cache, 65 libraries of 80 modules, incremental dev checks, no debug info and two Cargo jobs. Swapped the two positions. After learning the workspace and checking one package, the first direct workspace request verified 64 identities in five writes before and one after in both pairs. Elapsed time went from 3.13 to 3.13 seconds and from 10.07 to 7.43. Child CPU seconds were 7.64 and 7.65 in the first pair, 9.61 and 7.57 in the second. Both sides synced once in the second pair, taking 6.51 and 1.27 seconds, so the elapsed gain depends on storage load. Median focused edit times over eleven edits were 88 and 89 ms, then 111 and 108 ms. All deliberate type errors appeared and repairs passed.

A matching leaf verdict used to discard a private copy of every upstream metadata file. Keep the verified digest and source path until a compiler needs the search paths. Recheck the copies before starting that wave and return to Cargo if the source vanished or changed. The regression checks for unused copies on a real workspace and for a same-size replacement between validation and use.

Two paired trials started optimized Jato builds together in both orders, with separate Git workspaces, targets and stores. Each ran 32 diagnostic requests on 41 libraries with 24 modules per generated package, including three deliberate type errors. On Linux 7.3.4 x86_64, Btrfs, 64 logical EPYC 9354 CPUs and rustc 1.100.1, incremental dev, debug 0 and two Cargo jobs, one-minute load ranged from 96 to 131. In each trial eight unchanged workspace checks left zero copies instead of 320 in total. Median wall time went from 98 to 43 ms and from 1,198 to 157 ms. The 11 package edits per trial went from 104 to 102 ms and from 451 to 400 ms. The first wide direct check still needed the copies and took 1.65 versus 1.64 s and 13.54 versus 14.59 s. Host pressure varied substantially.

A burst of unchanged checks rewrote the last-use timestamps of the same diagnostic and test records. Use the time from the already opened file. Refresh a verified hit after ten seconds or a quarter of the shortest relevant cleanup interval, whichever comes first. An unavailable timestamp or a clock moving backwards also triggers a refresh. Keep all digest, input and executable checks.

Two paired trials on a 41-library Git workspace (24 modules each) ran optimized Jato against the previous implementation concurrently, reversing start order in the second trial. Across the last 48 warm `jato diag --json --workspace` calls of each 64-call trial, timestamp updates fell from 3,888 to 80 each time. Median wall times went from 38.61 to 36.34 ms and from 39.38 to 37.61 ms. Linux 7.3.4 x86_64, Btrfs, 64 logical EPYC 9354 CPUs, one-minute load 92–122, rustc 1.100.1, incremental dev with debug info off, two Cargo jobs and private caches.

A small metadata file can wait for writeback when cloned. Across eight pairs on freshly written 4 KiB files, a clone took a median 7,486.5 µs and a byte copy took 18 µs (one-minute load 108–111). Copy at most 64 KiB directly, rejecting unexpected sizes. Keep staged-file checks and keep cloning larger files.

Two paired optimized runs reversed start order. Each ran 24 return visits to six file selections in a 14-library Git workspace with an excluded path patch. All ran directly and reported the expected type error once per trial. Median wall time went from 170 to 161 ms and from 139.5 to 123 ms. CPU time was mixed. Linux 7.3.4 x86_64, Btrfs, 64 logical EPYC 9354 CPUs, one-minute load 96–112, rustc 1.100.1, incremental dev with debug info off, two Cargo jobs, three Jato jobs and private caches.

The original test still expected two transactions. The revised test requires both sets of compiler probes to finish in one write and a repeat to need no probes. Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 427 unit tests, 480 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-15 · Jato 0.22.156

Switched an existing target to an empty cache on stable and nightly Rust. Across two Jato versions and both toolchains, Cargo described a missing build-script fingerprint. Watching the directory showed no rename, creation or removal. Cargo rewrote the same bytes. `jato why` and `JATO_LOG` now distinguish Jato’s request from a file disappearing on disk.

Keep the old event prefix and add the policy, the size of its verified set and the number of build-script fingerprint reads. Cover a new cache on the same target and a nested build with a backdated source edit. The observation and verification rules stay the same.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 424 unit tests, 480 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-15 · Jato 0.22.155

A patch can be fresh after its build-script observation is gone. Learning only the consumer then left a missing upstream plan on the following edit. Include local override names in the first request for observations, preserving known library plans and the bounded message to the supervisor. Cargo still selects the packages and handles all freshness decisions. Library names alone can never authorize reuse.

Exercised 12 private Git cases with rustc 1.100.1. After learning the consumer, the first edit ran directly in 12 cases, up from four. A backdated input that broke the library still forced verification and produced E0308. In six-package workspaces with chrono-tz 0.10.4 and tracing-core as excluded patches, checked nine files with check, Clippy and Clippy without dependencies. Both check and Clippy previously needed Cargo again after an edit and on its repeat. All three now completed both directly. An error injected into the patch failed in every configuration, then passed after repair.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 424 unit tests, 479 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-15 · Jato 0.22.154

A sync completed just before a whole second could be followed by another barely four seconds later. Store the full completion timestamp in reserved header space alongside the old seconds field. Use the latter when another writer changed the second. Keep the writer and process mutex through sync. Check the boundary through a second cache handle and exercise clock reversal, the shared commit limit and retry.

Ran 187 paired private Git builds (initial build, 185 script-input edits, unchanged repeat) on Btrfs with rustc 1.100.1, EPYC 9354, 64 logical CPUs and load 88–110. Each used two Cargo jobs, dev without incremental or debug info, four generated files and a 600 MiB cache. Time-triggered syncs went from 36 to 33. Median build times were 686 and 667 ms. Device load varied and log lines can follow the sync by some time. In a further 106 builds at load 84–94, reading the shared timestamp after each run gave eight intervals between successful timed syncs. The shortest was 5.009 s.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 423 unit tests, 478 Cargo tests and 40 fresh mount checks. All four skill installer checks passed. On Rust 1.89 the Git discovery test saw the first marker when the second command had yet to start. It passed six isolated repeats and the full rerun. Delaying Git status in a separate fixture reproduced that marker with the correct timeout error.

## 2026-12-15 · Jato 0.22.153

Both existing cleanup slots can stay occupied for seconds on a busy device. Rechecking up to 1,024 digests in a new transaction bounded the work, but the writer could still unlink an entire batch itself. On Linux, after an unsuccessful reservation, pass groups of at least 64 names to the existing recheck path. Let a resumed batch reserve a free slot or queue for a third, limited to 1,024 names, before it asks for the writer. Preserve the check for new references, exact object locks, exclusion of old writers and fallback under descriptor pressure.

Ran paired private Git builds with both ordinary cleanup slots held, rustc 1.100.1, dev profile without incremental compilation, two Cargo jobs each and separate 28 MiB caches on Btrfs (EPYC 9354, 64 logical CPUs). Each pair ran an initial build, 12 edits to a build script input and an unchanged repeat. With 1,536 generated files per edit and load 92–119, each side removed 16,918 objects. Cumulative writer time for the resumed batches went from 15.407 s to 0.029 s. With 352 files and load 92–96, each removed 3,186 objects. Time spent deleting under the writer went from 3.66 s to zero. Median wall times for the publishing build were similar (5.27 and 5.24 s, then 3.11 and 3.14 s). Checked each executable, sampled generated bytes and verified all four final hits.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 422 unit tests, 478 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-15 · Jato 0.22.152

A crate split across many codegen units often exceeded the 32-file limit for grouped publication. Allow fully prepared incremental sessions through 256 files and charge every file above 32 against the group budget. The 16 members together can add at most 256 extra files. Check 256 and 257 files, collisions and the original private files after abort.

Paired private Git projects on Btrfs, EPYC 9354 with 64 logical CPUs, rustc 1.100.1, dev profile with incremental enabled, debug info off, 64 codegen units and three jobs per project. Each edit changed 12 libraries with 44 modules each. With repeated 65 ms writer holds and 2 ms gaps, seven edits at load 135–147 used 140 index writes before and 90 after. Median build times were 7.51 and 7.16 s. Without imposed waits, eight edits at load 99–107 used 207 writes each, with medians of 1.18 and 1.20 s. Both versions restored all 13 compiler results to fresh targets and every binary gave the expected answer.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 421 unit tests, 478 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-15 · Jato 0.22.151

A cached build script listed migrations and Cargo checked the directory while resolving an included file. The two observations shared one record. After a migration edit, carrying the old listing forward for Cargo prevented the new build from being saved. Keep the directory probe alone when the script ran again and no retained reader needs that listing.

A small project reproduced the missing store after adding a migration. A separate 108-unit SQLx project added three migrations, rebuilt four units and reused all 927 output files after a web edit. Removing a migration also produced a reusable build.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 421 unit tests, 478 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-15 · Jato 0.22.150

A restored build script first looked for a header and then generated it. Jato treated a later compiler's read as a conflict, dropped the whole record and reran the script on an unchanged build. The script saw its own file and generated different code. Preserve the initial condition and the compiler edge when event order, bytes, mode and single link all agree. Decline ambiguous reads and subsequent replacements.

In a private 11-crate Git workspace, the repeat kept the original program result with zero of 11 compilations to make again. After removing the target, all 97 files were restored. Default, kernel-only and packed runs agreed. A separate Cargo project checked an identical file placed in a fresh target before the build.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 421 unit tests, 477 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-15 · Jato 0.22.149

Remove large batches of reserved names with up to four workers. Keep the reservation until every thread joins and keep all deferred file closes on the caller. An unreserved publication or a small batch still uses one thread.

Paired optimized builds of a Git project generating distinct 4 KiB files per edit, on Linux x86_64 Btrfs, 64 logical EPYC 9354 CPUs and rustc 1.100.1. Both used the dev profile with incremental off, two Cargo jobs and a private 28 MiB cache. Checked the binary and sampled the generated files after every build.

With automatic storage, 13 edits at load 73–85 each retired 1,538 files. Median removal time fell from 240 to 120 ms and 12 builds finished sooner. Total elapsed time rose from 39.6 to 42.1 seconds, including one sync that took 6.88 seconds against 3.15 in the control. Swapped positions for 12 packed edits retiring 2,050 files each at load 89–107. Median removal time fell from 4.93 to 1.87 seconds and total elapsed time from 208.7 to 179.4 seconds. These trials measure cleanup under load. They do not predict the time of an individual build.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 420 unit tests, 476 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-15 · Jato 0.22.148

One missing compiler file in a retained test build could make Cargo run unrelated build scripts again. A script that looked for its previous header changed the result. Reproduced the change on build, run, test, check and Clippy. Recover up to sixteen absent compiler files and markers in the latest verified local selection. Require an owner, include affected consumers, verify every kept file and check the replacements after Cargo runs. A changed header still prevents this recovery. Explain refusals by stage and output kind without printing paths.

Compared one dev prebuild and one test build in separate targets after a one-line library edit and removal of six outputs in a 52-crate Git worktree. Both ran together with three Cargo jobs each on Linux x86_64, Btrfs, 64 logical EPYC 9354 CPUs and rustc 1.100.1. At load 77–81, the test requested 52 compilers on 0.22.143 and six with the fix. Wall times were similar (0.83 and 0.87 seconds in one trial each). Only the fixed build matched plain Cargo on the generated value. The following edit used two compiler requests. Also checked a 49-crate history against clean builds and ran the selections in reverse order in another worktree.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 419 unit tests, 476 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-15 · Jato 0.22.147

A one-second diagnostic deadline did not cover a slow Git command, admission to a compiler slot or the compiler identity probes. A delayed Git status or repository-root lookup held the command for 6.48 or 5.01 seconds on a private Git fixture. The same waits returned incomplete verification in 1.01 seconds each after the change. Test both rustc and Clippy, reap blocked probe groups and keep a failed pair from losing a sibling’s verified result.

Compare optimized development builds against 0.22.145 on Linux x86_64, Btrfs, 64 logical EPYC 9354 CPUs and rustc 1.100.1. Run paired independent Git checkouts with private caches, incremental dev profile, no debug info, two Cargo jobs and 65 libraries of 80 modules each. Swap the two positions in the second trial. Each 32-step sequence reported 29 direct calls, caught all three injected type errors and recorded 720 verdict hits.

At load 113–127 and 127–145, the first direct workspace checks took 38.35 and 42.97 seconds before, 26.74 and 34.04 seconds with grouped probes. The medians for eleven focused edits were 195 and 92 ms before, 298 and 97 ms after. Eight unchanged workspace checks per trial had medians of 201 and 125 ms before, 200 and 124 ms after. The first direct check still spent considerable time inside the compiler.

A tool that read an index and then opened it for update lost its record even if the file never changed. Verify the same original file before any possible write and at completion, within the existing read budget. Exercise both script settings and concurrent changes. In a private nested Cargo fixture, twelve builds using Zig 0.16.0 for x86_64 and aarch64 musl produced the expected native execution and cross output. The nested Cargo sometimes probed an existing fingerprint before rewriting it, which still prevented whole-build storage.

Kept the boundary test for script link probes. Dropped an experimental short path read after it improved only nine of sixteen paired samples and showed no consistent end-to-end gain.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 418 unit tests, 470 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-15 · Jato 0.22.146

A capacity scan that always started at the oldest entry could keep finding thousands of small objects ahead of larger, cheaper entries. Keep the previous scan position with the pending trim. Always score the oldest entries and use at most the second half of an extended scan to continue. Exercise an expired position, a changed budget and recently used entries.

In a private index with 12,800 small records and 32 entries charged 32 MiB each, recovering at least 1 MiB took 32 transactions, 262,144 rows scored and 2,048 removals. Continuing the scan took three transactions, 21,024 rows and 129 removals. This measures work in the index. It excludes the time to remove files and wait for disk writes.

Plan updates can share the transaction of a waiting publisher. Exercise both families of compiler plans, script inputs, full groups, other indexes and rollback. Verify delivery only after commit.

On Linux x86_64 Btrfs with 64 logical EPYC 9354 CPUs and rustc 1.100.1, alternated two optimized binaries in separate Git repositories and caches. Each ran five dev workspace checks with six jobs and whole builds disabled. Each check used a new worktree and target, with eight of 24 libraries edited. All restored the other 16, ran direct diagnostics and caught deliberate type errors. Both finished with passing workspace tests.

| Writer load | Host load | Median check, 0.22.145 | Median check, 0.22.146 | Total index writes before and after |
| --- | --- | ---: | ---: | ---: |
| No extra writer | 137–180 | 4.86 s | 4.67 s | 60 → 58 |
| Private writer locked 25 ms, released 2 ms | 148–174 | 5.66 s | 3.12 s | 50 → 32 |

In each set of five checks all 80 plan refreshes joined a publication and none had to retry. The additional writer was synthetic. Concurrent host traffic and time spent in cleanup also varied.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 415 unit tests, 465 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-15 · Jato 0.22.145

### Named file checks

Linux accepts a filename with `AT_EMPTY_PATH`. Jato skipped the call on the flag alone. A test that checked for an absent file returned its previous pass after the file appeared. This happened with both `fstatat` and `statx`, with library notes on and off. Observe the name before handling the empty case. Retire previous compiler, script, build, execution, plan and test records because they cannot say which probes were skipped.

Verified 24 upgrades from 0.22.144 with build scripts, procedural macros and test binaries. Used empty and populated targets, ordinary paths and paths with spaces, script caching on and off, and default, kernel-only and packed runs. The upgraded binaries noticed each new file. Removing the files restored the expected successful results.

On x86_64 Linux with 64 logical EPYC 9354 CPUs, Btrfs, rustc 1.100.1 and load 99–105, alternated Cargo with optimized 0.22.144 and 0.22.145 in a 32-module Git project. Used private targets and stores, one job, a nonincremental dev test build and eight edits after warm-up. Verified that Cargo ran both compilations and ran the resulting integration test after every edit. Median build times were 390 ms with Cargo, 521 ms with 0.22.144 and 526 ms with 0.22.145. This sample includes other host activity and does not isolate the cost of the extra metadata observations.

In a separate 49-crate Git workspace, compared 507 files against a clean build after each of three changes. A backdated source edit, a build-script change and a manifest edit all matched. Also checked a second worktree with the commands in a different order and switched commits both ways.

Built the real `aws-lc-sys` 0.47.0 dependency before and after upgrading. Both builds recorded. Checked the generated header and exercised source edits, undo and test execution. On a populated target, Cargo still had to validate the script that checked for absent paths before creating its headers. The repeated build kept all 14 compilations.

### Focused diagnostics

One package could pay for the guards and sources of every unrelated candidate in its workspace. Follow compiler arguments and observed target inputs through every upstream variant before checking guards. Preserve other names for local dependency detection. An unchecked plan cannot answer a request. Stream the full lookup if decoded plans reach 16 MiB or metadata recovery adds candidates.

Use a regular source's fingerprint, mode and hard link count for the matching observations and coverage check of that one plan. Check symlinks, target inputs and editor buffers separately. A warm 13-package Git workspace with 20 modules per package needed 1,307 statx calls under strace, down from 1,874 on the same request before sharing these checks.

On the same machine, paired two optimized binaries in separate Git workspaces with 65 libraries of 80 modules, private stores, incremental dev checks without debug information and two Cargo jobs each. After three warm-up steps, all 29 calls to `jato diag --json` stayed direct and caught three deliberate E0308 errors. Each pair started together for every step.

| Median wall time in ms | Warm package (7) | Package edits (11) | Warm workspace (8) |
| --- | ---: | ---: | ---: |
| 0.22.144, load 97–105 | 164 | 132 | 179 |
| 0.22.145 in that pair | 85 | 89 | 145 |
| Cargo check, load 96–106 | 36 | 79 | 77 |
| 0.22.145 in the Cargo pair | 20 | 93 | 152 |

The initial workspace check in the Cargo pair took 1.73 s with Cargo and 23.59 s with Jato. Jato spent 6.79 s in index syncs including 4.60 s in the final publication. Its first direct workspace repeat spent 20.18 s running the dependency waves before the verdict cache was warm. These single sequences varied under concurrent filesystem load.

### Cache replacements

Report old variants and saved compiler sessions removed on publication separately from capacity evictions and explicit retirements. Count only committed removals and charge shared objects to the last reference. Keep the existing stamp and counter offsets. Verify grouped publication, rollback and a real state renewal across checkouts.

The first Rust 1.89 suite stored all 13 compiler results in the simultaneous publication test but declined the whole build. Two observations of a temporary rustc directory disagreed. The refusal did not recur in 16 isolated runs or 24 instrumented runs alongside two other compiler tests. Kept the consistency check and the original assertion.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 412 unit tests, 465 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-15 · Jato 0.22.144

### Alternating diagnostic selections

Checking a workspace, one file, then the workspace again could repeatedly send diagnostics back to Cargo. A compiler cache hit with matching output skipped the new package selection. When both selections were present, the candidate with the same stem and digest could hide the requested variant before ranking. Save the new selection and consult the verified inventory on a collision. Still require Cargo when the requested selection has never been observed.

On x86_64 Linux with 64 logical EPYC 9354 CPUs, Btrfs, rustc 1.100.1 and load 105–129, ran the two debug builds without debug info side by side. Each used its own seven-package Git workspace with two Cargo jobs, incremental dev checks and a private store. Rotated between the workspace, one library file and two files for 14 edits per mode, including three E0308 failures. After the first three selections, direct completions rose from 1/11 to 11/11 in each mode. Median wall times in milliseconds went from 493 to 267 for check, 425 to 321 for Clippy and 801 to 318 for Clippy with `--no-deps`. Both builds detected all nine errors. These are single sequences on a busy host.

A source tree without Git had only one local slot. On a collision give the additional plan a key that includes the complete selection digest and verify it on read. Keep the ordinary key and up to seven more selections per stem. When refreshing lockfile guards, update the exact verified slot.

Repeated the same paired check without Git at load 94–102. After warm-up, direct completions rose from 0/11 to 11/11 in each mode. Median times in milliseconds were 180 and 59 for check, 358 and 268 for Clippy, and 399 and 178 for Clippy with `--no-deps`. Both versions reported the nine errors. The baseline for this pair already included the Git fix.

Count a missing upstream plan once per Cargo fallback, under the reason for its first missing edge. Keep unavailable direct-only requests separate. Check the existing counter positions and the new labels.

### Native build probes

A compiler can produce an object that an assembler checks and removes before writing its replacement. Requiring that intermediate file in an empty target lost a whole build. Verify the order of the compiler replies and the enclosing script's observations. For separate tool records require the exact raw object, mode, single link and same script. Keep all original conditions. Exercise a script replacing a just-built object and four compiler invocations sharing one output, with the script cache on and off.

Also ran the real `aws-lc-sys` 0.47.0 dependency with rustc 1.100.1 on the same host at load 85–97. Two separate Git projects used two Cargo jobs each in the incremental dev profile without debug info. Both builds restored the empty target, with normal observation and again with kernel observation and packed storage. Verified generated header bytes, program output on edits and undo, and the test result. In a populated target both still ran Cargo to verify a header that had been absent before generation.

In one paired release-profile run on the same host, used nightly-2026-11-14, workspace feature unification, two jobs per Git checkout, incremental off and `JATO_NEAR=0`. At load 80–124 the two cold builds took 97.60 and 96.15 seconds. After cleaning each target the earlier build required `out/flag_check` and took 27.60 seconds. With the change Jato restored all 617 files in a command taking 1.51 seconds. Both programs printed the expected result. This case still needs a Cargo check of the prior header when the target is populated.

### Shared writers

After a grouped commit the compilers that refreshed diagnostic plans or script bindings still waited for the publisher to sync. Pause the writer just after commit and require all seven peers to read their rows before releasing it. This timed out before moving the replies to commit. Keep any aborted group on the independent retry path.

A publication claiming an object under removal blocked until both concurrent removal batches finished. Stop two batches under different reservations and show that the publisher can safely claim the first object as soon as its owner finishes. Keep the second reservation effective and the exclusive fallback for failures.

Allow a small saved session to join an existing publication when every private object is ready. Keep a collision with an unindexed file out of the group. Exercise both replacement and origin binding, a change to the budget, a failed commit and a concurrent link.

On a shared x86_64 Linux host with 64 logical EPYC 9354 CPUs, Btrfs and rustc 1.100.1, ran four paired trials of `bench/concurrent.py` at load 125–138. Each side built two copies of a 13-crate Git workspace at once, with three Cargo jobs per copy, incremental dev profile, eight codegen units and debug info off. Used unoptimized Jato builds, separate caches, no whole builds and no minimum duration for saving state. Both sides saved 104 sessions and verified all programs. Publisher leases fell from 215 to 201, retries from four to zero and aggregate writer wait from 13.12 to 7.50 seconds. Median wall time was 5.88 seconds before and 5.96 after. The reduction in waits did not yield a measurable end-to-end gain here.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 410 unit tests, 462 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-15 · Jato 0.22.143

### Cleanup after publication

A single large publication could hold the writer through thousands of removals. Keep the reservation path when all names fit. Otherwise split large groups after commit and sync. Take a fresh read transaction inside each new lease. A row in either encoding, or any uncertainty about the name, prevents deletion. Exercise a raw and a packed object reclaimed before cleanup, an interrupted transaction and two occupied cleanup slots.

A separate regression stopped the leader after committing, before sync. A second compiler timed out waiting for a row that was already visible. Send the group replies at commit while keeping the existing rollback and retry paths.

On a shared 64-thread EPYC 9354 Linux host on Btrfs, used rustc 1.100.1 and unoptimized test binaries without debug info. Each private index had one publisher retiring 9,217 files and seven competitors committing eight times apiece. In six simultaneous pairs at load 107–136, median aggregate wait for the competitors went from 23.70 seconds to 168 ms. Median completion through the last writer went from 3.43 to 3.23 seconds, lower in four pairs. In four alternating pairs at load 118–130, median aggregate wait went from 3.02 seconds to 31 ms. Median total time went from 433 to 440 ms. Every retired file was gone. This measures a large retirement in isolation. Sync times varied widely.

### Compiler metadata links

Recheck a compiler candidate after a temporary extra link to target metadata disappears. Wait only after exhausting alternatives. Always start the check over, including earlier source files. Cover concurrent source edits and a persistent third name. A queued publication with a different budget or a pending retirement conflict retries alone, before modifying the shared transaction.

On a shared 64-thread EPYC 9354 running Linux on Btrfs, ran two copies of a four-crate Git workspace together with rustc 1.100.1, two Cargo jobs each, incremental dev builds without debug info and whole builds off. The machine load ranged from 132 to 147. A script wrote source under OUT_DIR. Over 32 fresh targets per version, the two downstream libraries hit 63 of 64 times with the change and 59 of 64 without it. Median build times were 1.864 and 1.842 seconds respectively. This small test showed no net speedup. In a second run where the program also used the length of OUT_DIR and the target names alternated in length, both versions declined all 64 downstream hits. All 24 sampled test runs printed the expected values.

### Shared publications

Keep external script records and observations. Skip new diagnostic associations for external Cargo packages and test transitions with a previous workspace binding. Retire two groups under one bounded set of file name reservations. Release partial reservations on a conflict before trying the larger group alone.

On a shared 64-thread EPYC 9354 Linux host with rustc 1.100.1 and debug builds of Jato without debug info, alternated six fresh dev targets per version after warm-up. A Git package used three Cargo jobs, serde, serde_json, anyhow, blake3 and a local build script. Each revision changed the source and some changed the script input. At load 96–111 both runs restored the same 53 scripts and the programs agreed. Script index writes dropped from 52 to 5.

In 14 alternating pairs of eight writers on Btrfs at load 102–114 at the endpoints, two of 112 publications each retired two groups of 224 or 880 objects. Median aggregate writer wait fell from 2,307 to 151 ms. The slower publisher could still spend longer removing files. Median elapsed time through the final forced sync rose from 608 to 918 ms, with seven pairs faster. Check the tradeoff on ordinary shared builds.

### Direct checks of shared files

A single source shared by several binaries was checked again on every file diagnostic if a binary reached it through a parent directory. Keep both the spelling and the resolved name. Check the normal directories and final file before saving and on reuse, including the directory left by each parent step. Limit extra guards to 4096 paths and 1 MiB of names, and decline to cache unresolved, redirected and out-of-tree routes. Exercise a directory replaced by a symlink after a passing diagnostic and focused test.

A broken sibling manifest brought a file diagnostic back to Cargo before rustc ran. It was counted as a compiler failure. Check the diagnostic reason and counters in the same real Cargo project. Reserve the failure count for a direct compiler exit without diagnostic JSON.

Skip empty metadata for selected binary leaves and leave an unchanged incremental option marker in place. A shared module still gets checked for every selected binary after an edit.

On a shared 64-thread EPYC 9354 Linux host, rustc 1.100.1, dev profile, four Cargo jobs and unoptimized Jato binaries without debug info, alternated Cargo and two Jato builds in separate Git workspaces. Each had one library and 12 binaries using the same source. After warm-up at load 126–134, 16 unchanged file diagnostics reused 208 verdicts instead of 16. Median wall time was 49 ms after and 359 ms before. Cargo check took 23 ms. Across ten alternating rounds of type errors and fixes in this source and a test helper, all three tools reported the expected outcomes. At load 120–145, median time for a repaired shared source rose from 466 to 553 ms while the helper dropped from 921 to 593 ms. The repeat improvement does not establish a general speedup after edits.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 408 unit tests, 459 Cargo tests and 40 fresh mount checks. The Rust 1.89 default suite and all four skill installer checks passed.

## 2026-12-15 · Jato 0.22.142

A second checkout containing the same absolute include as the first passed after the referenced source acquired a type error. This affected both whole builds and individual compiler results. Reproduced with `include!`, `include_str!`, `concat!` and `#[path]`. A script could construct a path at runtime and get the wrong result even when it only asked whether a file or directory existed.

Record absolute accesses before resolving the name, keeping Cargo’s own package discovery separate from its children. Verify both paths where possible. Preserve original names in a containing build, skip only the redundant search above the workspace for these inputs, and let an identified script run again on a location change. Retire records with rooted inputs and the earlier whole builds and diagnostic plans.

Even checking both copies let a program using `file!()` print a different name from a fresh compile in the new checkout. A compiler can also fold that name into a constant. Require the original location for those compiler inputs. The generated-source test now expects two hits and one compile across checkouts, then three hits after removing the second target. The generated text remains portable.

A second group of copies hid changes behind a symlink query, a read-write open, a directory descriptor or a change of working directory. Carry observed lookups through child records. A standalone probe of a target directory still has to find it. A whole build in that exact target can supply it with an output below it. Verify directory listings separately from directory existence.

A procedural macro can ask whether the source rustc just read is a link. Record that question even when it failed. A guard on the file’s old contents also sent ordinary edits back through Cargo. For a compiler with the same verified workspace input, keep the absolute link and attribute checks, then let direct diagnostics check the edited source. Both the clean edit and the edit with a type error used rustc directly in a two-package test.

Skip incompatible script and test records without retiring them as damage. Exercise rejection of the old format alongside key verification for current candidates.

When the caller had already opened descriptor 217, the compiler could lose fast observation. Hand over the socket’s own descriptor in that case, keeping the caller’s file open. Exercise the collision in a child process.

With the next socket pair on descriptors 218 and 219, a real rustc launch failed with `Bad file descriptor`. Installing the target directory on 219 had replaced the endpoint needed to start observation. Hand the child the other endpoint of either socket pair when necessary. The same test now starts rustc and observes its metadata output.

The first local runs passed, but both public test runners failed 26 cases. Reproduced the failures by turning off private target mounts. A single path could have both a raw digest and one with target names replaced. Keep those distinct during validation. Pass compiler paths through the working directory or the held target where available. An absolute archive path can also be the subject of `include_bytes!`, so losing the original can still require recompiling the consumer.

When only a compiler’s observed metadata dependency has changed, run a fresh direct compiler after validating the remaining guards. Leave the original plan in place and skip cached verdicts, metadata and incremental state for this check. A simultaneous manifest change still requires Cargo.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 401 unit tests, 454 Cargo tests and 40 fresh mount checks. Rust 1.89 and a separate default suite with private target mounts disabled passed. All four skill installer checks passed.

Both CI hosts then reported one missed incremental seed. Locally the cross-worktree test had used the pinned nightly even with mounts off. Exercise a second check with the ordinary compiler and no mount. After removing the original target, a changed upstream signature must still produce E0061 in the second worktree. Skip cached diagnostics and compiler outputs when the old metadata path fails validation. For a metadata check with only Rust library dependencies, let the compiler validate saved queries after the old target is gone. Keep a fresh session if the old target survives or the compiler loaded a procedural macro.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 401 unit tests, 455 Cargo tests and 40 fresh mount checks. Rust 1.89 and all four skill installer checks passed.

## 2026-12-15 · README

Added the Redline pixel art banner and rewrote the introduction around a check in a fresh worktree. Verified the x86_64 release checksum and ran the CLI in two worktrees with separate targets and a private cache. The second check restored the complete build. Confirmed that changing a file a test read invalidated a cached pass. The opening now covers parallel tests and shared rust-analyzer alongside build reuse.

## 2026-12-15 · Jato 0.22.141

A shared cache spent 104 of 201 seconds of writer time deleting files during one capacity trim. After commit and required sync, reserve every digest in a bounded batch using Linux open file description locks. Retain a shared lock against older writers. Another writer can insert unrelated results, but must wait before adopting a reserved name, including a link prepared ahead of the transaction. Published rows never overlap those names. Probes and optional updates skip contention.

One later batch took 23.3 s to remove 2,646 names under the writer. In three trials of two disjoint groups of randomized addresses on Linux, splitting locks across eight inodes cut median reservation time for the second group from 185 to 25 ms at 2,646 names and from 2,956 to 261 ms at 8,192 names (one-minute load 85 to 83). Fall back to serial removal when space for the reservations runs out.

Measured on Fedora 44, Linux 7.3.4, EPYC 9354 with 64 logical CPUs, Btrfs on NVMe. A private Rust 1.100.1 test-profile harness without debug information alternated 20 pairs of runs with and without releasing the writer. Eight threads each made 14 transactions, testing 16 new names each time with 2 ms between transactions. Two transactions removed 640 files of 4 KiB each in ten pairs, or 2,646 files each with every fourth file 192 KiB in ten pairs. One-minute load ranged from 69 to 100 at the endpoints.

Median p99 writer wait fell from 169.9 to 21.2 ms, lower in all 20 pairs. Elapsed time including final forced sync fell in 11 pairs. Its median fell from 188 to 115 ms for the smaller retirements and rose from 436 to 538 ms for the larger ones. Deleting in parallel can cost time even when unrelated writers get through sooner.

Two containers both running Jato as process 1 exposed a second collision. One could lose the index at open with EAGAIN. On Linux assign writable clients independent data and reader lock bytes under the kernel’s file locks. Keep each real PID for fork checks. Replacing a crashed client immediately reproduced two abandoned snapshots where only one should remain. Reclaim the previous owner's slots before registering the replacement. The test leaves a peer reading an older snapshot throughout and then verifies the new value.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 396 unit tests, 439 Cargo tests and 40 fresh mount checks. Rust 1.89 passed the same suites and all four skill installer checks passed.

## 2026-12-15 · Jato 0.22.140

Concurrent library installations could overwrite another process's staging file in a shared cache. An equal-length damaged library also passed verification. Both cases failed in tests for the old code. Verify the embedded bytes with a bounded read, then use an independent staging file and rename. An open reader keeps the old inode.

An edited script left the whole build staging the same files a second time. Remember at most 16,384 unmarked object digests from committed scripts that share the build's roots. Require a fresh match to each output and keep the original observation and missing-object checks. Six alternating pairs of edits in a Git project with 1,024 generated files reduced median whole-build staging reads from 1,042 to 18. Total time rose from 10.1 to 10.9 s. Plain Cargo took 1.7 s. Median cleanup of obsolete files before Cargo ran took over 3 s in both Jato runs. This was an optimized build, Rust 1.100.1 dev, two jobs, incremental off, Fedora x86_64 Linux 7.3.4, Btrfs, EPYC 9354 with 64 logical CPUs and load 81–130.

A deep generated header needed one directory open per level before removal. Use one link-free lookup below the open target on Linux and retain the component walk for older kernels and long paths. Stop collecting ancestors at the first repeat. Across 12 alternating pairs on the same machine at load 134–141, opening 12,288 seven-level parents through a configured target symlink and collecting the directories took a median 336 ms before and 68 ms after. This measurement excludes unlink time.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 391 unit tests, 439 Cargo tests and 40 fresh mount checks. Rust 1.89 passed the same suites and all four skill installer checks passed.

## 2026-12-15 · Jato 0.22.139

A compiler replacing an older variant would end a group of waiting writers. Retain up to 32 pending unlinks from up to 16 older entries while composing a group. Check every incoming reference against those digests in both storage layouts, including references without a staging file. Stop at a conflict, a spill or a capacity trim. The names still come off disk under the writer lock after commit. An abort still leaves each caller its own staging files.

Tested two optimized builds on separate copies of a ten-library Git workspace and its consumer. Each edit changed every library before `jato check --workspace --locked` with five jobs, whole builds and incremental compilation off. A private writer held the lock for 200 ms at a time with 2 ms gaps. Across 12 alternating pairs, the same 132 compilations and 120 unlinks took 132 commits before grouping and 39 after. Retries fell from 95 to zero and summed writer wait from 18.4 s to 3.5 s. Median wall time went from 943 to 846 ms. In the 25 preceding pairs without an imposed wait, both took 265 commits. Wall time varied from a median 480 to 432 ms. An earlier version at 40 ms of contention reduced commits from 132 to 50 across 12 pairs but wall time rose from 450 to 511 ms. Load was 85 to 100 on 64 logical EPYC 9354 CPUs, Fedora x86_64 Linux 7.3.4, Btrfs, Rust 1.100.1 dev. A shorter queue does not guarantee a faster compile.

An in-place mismatch could report only that the target inputs matched and no bytes had been hashed. Capture the failing check where it runs, tag the output by kind and producer, and identify why a partial build left compilations out. Pass workers the output indices and reuse a path buffer instead of first allocating one full path per output. In a Git project with 12,933 generated files and 12 alternating pairs of program edits, median output verification fell from 9 ms to 6 ms. Removing one generated file still required the build script to run. The new trace identified the missing script output. Same machine and compiler, two jobs and load 105 to 142.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 387 unit tests, 438 Cargo tests and 40 fresh mount checks. Rust 1.89 passed the same suites and all four skill installer checks passed.

## 2026-12-15 · Jato 0.22.138

A diagnostic for a file shared by a library and a binary could report success even if the binary failed. A successful library plan only proved that the library saw the file. The binary could spell its path differently, have no plan after a failure or start reading it after its last successful check. Resolve the same targets as the first Cargo check for these files. Require a plan for each, including every selected harness with `--all-targets`. Still require compiler evidence that the files were covered. An exact integration test, example or bench is checked by its own target even if another target includes its source.

On 0.22.137, 13 of 16 checks of broken shared modules and 15 of 24 checks of broken named targets passed incorrectly. Both rustc and Clippy caught all 64 errors across the three sets of cases after the selection change. Further checks found two gaps in coverage. Retry with the wider direct selection when a clean check missed a helper whose parent uses `cfg(test)`. For a module path containing `..`, resolve the path rustc wrote in the depfile on disk so a symlink keeps its meaning.

A symlink could hide a named target when Jato resolved the requested path. Adding a package or a second source file could also drop a target declared outside the usual directories. Index the requested paths against Cargo's target roots and keep the compiler's spelling for module resolution. Across 36 requests on 18 Git projects with a deliberately broken test, example or bench, 0.22.129 missed 32 errors and 0.22.137 missed 24. A separate Cargo target confirmed each failure. With this change both rustc and Clippy reported all 36 errors. Each also caught 27 of 27 errors with more than one target rooted at a file, including aliases and package and workspace selections.

A second focused test copied the same program into the same place after removing the previous copy. Set the previous dependency directory aside under the test lock. Restore a unit from there only after the ordinary plan and input checks, verifying both copies, the complete set of filenames, sizes and modes. Drop the compiler's dependency list, as an ordinary restore would. Leave mismatches to the existing staged restore. Never offer the old directory to the linker. A concurrent check uses an isolated directory.

Only publish a separate pipeline link when rustc signals metadata before finishing a library. A completed unit already has its own metadata. On a four-crate chain an early compile error still stops the final test, and all four restored units leave the pipeline directory empty.

In ten alternating pairs on a 48-library Git workspace, repeating a passing test immediately after a program edit took a median 436 ms before and 208 ms with reuse. CPU time went from 46 to 41 ms. After editing a library the respective wall times were 1,697 and 1,691 ms, after editing the program 1,356 and 1,388 ms, after undoing the library change 379 and 362 ms, and on the next warm run 432 and 453 ms. Only the immediate repeat consistently had the wanted program in place. These were instrumented optimized builds on an EPYC 9354 with 64 logical CPUs, Fedora x86_64 Linux 7.3.4, Btrfs, Rust 1.100.1 dev with two jobs, load 107 to 132.

Also rotated nine triples of default clones, buffered copies up to 128 KiB, and buffered copies up to 12 MiB on the same fixture before removing redundant pipeline links. Load ranged from 97 to 150. For the 7.3 MB program, median time copying into the cache after a program edit went from 11.26 to 2.06 ms with the larger bound. Restoring after a revert went from 1.11 to 1.77 ms. The unchanged run varied from 37 to 45 ms across these builds even though none copied a file. Kept clones while measuring the storage cost of the additional writes.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 386 unit tests, 437 Cargo tests and 40 fresh mount checks. Rust 1.89 passed the same suites and all four skill installer checks passed.

## 2026-12-15 · Jato 0.22.137

A check of the entire workspace enabled an extra feature through a sibling. A later check of the app alone used that feature and silently missed a type error. Store the selection of packages and development dependencies with each primary compiler plan. Use the observed Cargo inventory, check each manifest and prefer matching plans. Keep a common identity for graphs of workspace crates without features. A separately rooted path dependency can still prove an exact upstream artifact.

Another incorrect result came from a library built for tests. Cargo compiled it without a harness but under the test profile, with different assertions or a different panic strategy. Decline to learn from these invocations when the settings can differ. Check the manifest, Cargo configuration and environment. With whole builds enabled and disabled, the three fixtures caught all 76 expected type errors. The previous code missed 41.

A file check after `test --lib --no-run` could pass an error under `cfg(not(test))`. Require the matching ordinary plan when only the harness covered the file, or ask Cargo to check it.

Six spellings of inline test attributes, including nested predicates and comments, bypassed file checks with whole builds enabled and disabled. Look for the test identifier in an attribute before narrowing the target list. In a separate 48-library Git workspace with default features, all 49 direct diagnostics stayed direct, including eight errors and repairs. Median repeat latency was 105 ms before selection checks and 104 ms after. The median after a library edit was 1,391 and 1,046 ms, and after a repair 555 and 696 ms. These are eight alternating pairs on an EPYC 9354 with 64 logical CPUs, Fedora x86_64 Linux 7.3.4, Btrfs, Rust 1.100.1 dev with two jobs, optimized Jato, load 167 at start and 181 at finish.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 385 unit tests, 430 Cargo tests and 40 fresh mount checks. Rust 1.89 passed the same suites and all four skill installer checks passed.

## 2026-12-15 · Jato 0.22.136

A sequence of small cache entries could fill the entire eviction window. If at least eight of the 64 candidates were under 64 KiB in a cache with larger entries on average, score up to three more windows. Preserve the score, freshness cutoff, hard budget and number of evictions per batch. Cap the additional output-list probes at 64. Count rows scored and later entries actually removed, and report the largest file count attributable to a single retirement.

On private Btrfs caches with eight writers and 768 small publications, retiring a tenth of the initial budget after a burst of 2,560 small objects took 81 file removals instead of 651. With small and large objects interleaved both methods removed 88. Six alternating pairs for each ordering used 3,328 objects of 4 or 384 KiB on a 64-thread EPYC 9354, Fedora x86_64 Linux 7.3.4, Rust 1.100.1 debug without symbols. One-minute load was 106 at the start and 105 at the end. The median paired time in unlink fell by 64 ms on the burst. Total time varied by seconds with steady sync.

Compiler traces can now name the type of the first mismatched input, its root and the kind of change without repeating its path. A four-package Git fixture generated a file in a build script and changed it across builds in two target directories. The trace separated the location pin from a later change in upstream metadata. A successful later candidate emits no mismatch.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 384 unit tests, 425 Cargo tests and 40 fresh mount checks. Rust 1.89 passed the same suites and all four skill installer checks passed.

## 2026-12-15 · Jato 0.22.135

An unchanged procedural macro read a declared variable and compiled its length into an executable. Eight of 14 builds returned the previous length after changing target or value. Hash the literal names and values for declared compiler variables, guard whole builds and target history with their locations, and ask Cargo to recheck a populated target when the declaration changes. The same sequence passed with whole builds on and off. A direct diagnostic with a changed value reached Cargo and caught the array length error.

A backslash or newline in an environment name left the compiler watching the wrong variable. A 13,963,764-byte dependency file skipped the check entirely. Read the whole file through a bounded buffer and unescape names. Decline recording for unsupported records, oversized comments, files over 64 MiB or a file that changes while read. Version affected manifest conditions independently so ordinary builds keep their results.

A build script used the length of a watched path. Moving the path with the checkout or target returned the old length in five of 24 builds. Pin both roots for script and whole-build inputs and refuse earlier entries missing those guards. Distinguish the loader’s implicit search list from a compiler or script reading the same variable as data. Two empty directories loaded identical libraries, yet changing their names left three stale results in 18 builds.

Two direct modes also compiled edited sources with their previous search paths. In one fixture, seven of 72 checks returned the wrong result across direct diagnostics, tests, Jato checks and a plain Cargo control. Include the caller’s search paths and home directory in the direct plan and result keys. All three sequences passed after the changes.

A fresh target could still pick up a stale executable. Lookup rejected the requested build, then a second search seeded Cargo from a different command with the old search path. Check the caller’s library path on those records too. Retire old whole-build records and target histories because a stale seed can have been recorded again.

The compiler wrapper removes the C tool directory Jato prepends to Cargo’s PATH. Comparing the two strings lost the dependency of a source reading PATH. Both an in-place hit and an empty-target restore printed the value from the first build. Check PATH when a compiler reads it and keep caller values that another crate overrides.

The PATH probe then passed with both empty and populated targets. Plain Cargo 1.100.1 also kept the previous LD_LIBRARY_PATH in a populated target when no source changed. With whole builds disabled Cargo made the same decision before invoking any compiler. With whole builds enabled Jato verified the new value and rebuilt.

A leaf build script overrode a variable used by the app. Both a warm build and an empty-target restore returned the earlier app value. All six combinations agreed with plain Cargo after preserving the caller’s dependency. Declaring LD_LIBRARY_PATH explicitly also refreshed the populated target in the delegated case.

A Cargo configuration supplied a declared macro input absent from the shell. Nine of 30 builds printed the old length after changing the configuration. Recheck populated targets and avoid seeding from another command for declared inputs. All 30 passed. On Rust 1.89, Cargo’s own library path additions hid a usable diagnostic plan. Record the caller’s environment in the parent even for a build with whole builds disabled.

Plain diagnostics missed a type error after a successful check or build with a temporary configuration, a feature switch or a release profile. Only learn diagnostic plans when the supervisor recognizes a compatible Cargo invocation and Cargo started the compiler. Skip learning on unsupported options even when the compiler result comes from cache.

The compiler-only build supervisor initially watched a script separately. That hid the native compiler wrappers, so the next check missed the compiled C object. Keep compiler wrappers active for ordinary builds and preserve observation of a new external target. The build-to-check and check-to-build cases both hit again.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 381 unit tests, 424 Cargo tests and 40 fresh mount checks. Rust 1.89 passed the same suites and all four skill installer checks passed.

## 2026-12-14 · Jato 0.22.134

A changed test can introduce an environment read that embeds no path in the final binary. Keep the result local when the new dependency information, observed inputs, diagnostics or output require its original roots. A negative path scan returns one false flag per root. Reading that list as a match for every test had disabled reuse of portable edits in another worktree.

Require every file named by the current compiler plan before publishing a test unit into its working directory. The missing-metadata test caught a partial hit before the fix. Verify sizes and digests through open files, keep the index open for the subsequent test and publish a complete replacement together. Keep the original warning bytes beside bounded metadata, and check the type, length and digest before replay.

On x86_64 Linux 7.3.4, Btrfs, EPYC 9354 with 64 logical CPUs and Rust 1.100.1, compared optimized builds without LTO in private Git projects using two jobs. With four libraries and 384 warnings, eight alternating pairs at load 127–132 cut median direct test replay from 36.5 to 24.3 ms and diagnostic replay from 33.1 to 22.7 ms. Both replays preserved the warning stream.

With 12 libraries, measured 12 pairs and then 18 more with the starting order reversed at load 98–128. The median paired change for an unchanged test was 11.4 ms less elapsed and 5.1 ms less CPU. Times after edits varied substantially across the two runs. The paired median was 0.1 ms slower for a program test and 15.4 ms slower for a library test, with 1.1 and 1.5 ms less CPU respectively. Keep measuring the compile and link path separately.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 377 unit tests, 414 Cargo tests and 40 fresh mount checks. Rust 1.89 passed the same suites and all four skill installer checks passed.

## 2026-12-14 · Jato 0.22.133

A restored library can be fresh after both its diagnostic plan and its script observation have gone. Rechecking only the library then failed to learn a plan on six successive requests. When Cargo selects the dependency, ask it to revisit the script compilation as well. Keep a renamed library’s package in the recovery hints. Cargo still chooses which dependencies to build.

Exercised chrono-tz 0.10.4 and tracing-core as excluded patches in private Git projects. Removed just the library plans and the script observation. After one Cargo pass, five requests per configuration ran directly with rustc 1.100.1, a changing temporary directory, Clippy with and without dependency linting, an extra feature and nightly 5f4effd57. The Cargo regression also checks a backdated script input that breaks compilation and its repair.

An unrecognized device with two identical fresh stamps could still reuse stale bytes on a new kernel. Check the filesystem of the open stamp cache before trusting fresh timestamps. A tagged archive still uses its file’s clock, while derived keys keep their digest bytes.

The first local runs passed on Btrfs. Both CI compilers caught six fixtures asking for reuse before the clock had settled. Let the fixtures reach a cacheable timestamp before learning the digest. A previous writer could have cached the first of two same-tick writes. Give settled file stamps their own keys even after an upgrade, including archive digests and text or Cargo dep-info marked with the roots.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 371 unit tests, 412 Cargo tests and 40 fresh mount checks. Rust 1.89 passed the same suites and all four skill installer checks passed.

## 2026-12-14 · Jato 0.22.132

Capture both plan families at each restored compiler and write them together in bounded groups. Drain them before returning even on a failed build. Parallel tests can share the pending writer queue and combine recency updates. Simulating two writes with identical fresh stamps exposed reuse of the first digest. Both the in-process and mapped caches now skip these stamps on Linux before 6.13. A separate check is needed for filesystems with coarse clocks on newer kernels.

On x86_64 Linux 7.3.4, Btrfs, EPYC 9354 with 64 logical CPUs, used Rust 1.100.1 and optimized binaries without LTO. Six alternating pairs of two-job checks in Git worktrees restored all 19 compiler units with whole builds off. At load 107–122, median plan writes fell from 19 to 2. At load 122–131, with each private writer held for 25 ms and released for 2 ms in a loop, median index wait fell from 219 to 27 ms. Both versions reported the next type error.

In eight alternating pairs at load 123–134, eight test programs finishing together behind a held writer used one publication instead of eight. Median command time was 225 and 232 ms. All nine repeats hit eight tests each with zero index writes.

Kept serial removal and the existing 64-handle limit. Tested private batches on the same machine, debug binaries without debug symbols, 4 KiB objects with both storage suffixes. Across six alternating pairs at load 119–134, four workers reduced median time for 4,096 removals from 2,393 to 185 ms. At load 70–90 across eight pairs the median rose from 224 to 671 ms and CPU from 163 to 390 ms. With one worker at load 86–90, increasing the handle limit to 1,024 raised median time including closes from 256 to 933 ms across eight pairs.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 369 unit tests, 411 Cargo tests and 40 fresh mount checks. Rust 1.89 passed the same suites and all four skill installer checks passed.

## 2026-12-14 · Jato 0.22.131

Reproduced a passing check, Clippy run and focused test after removing a method behind a registry re-export. The compiler could follow the old dependency back into Cargo’s target even after the local library was rebuilt separately. Keep the observed dependency when the object store lacks its file, check the compiler’s actual reads before using a verdict, and verify the test fallback even with whole builds disabled. A mixed project with an unrelated registry dependency kept both edits direct in each mode.

Compared eight alternating pairs of optimized builds without LTO on x86_64 Linux 7.3.4, Btrfs, EPYC 9354, 64 logical CPUs, load 90–94. In a Git workspace with an app and 96 local libraries of 47 modules each, median unchanged direct check fell from 115 to 95 ms and Clippy from 118 to 105 ms. The same Clippy trace used 10,344 statx calls after sharing file checks, down from 13,291. Median checks of an app edit took 214 and 213 ms. In an eight-library workspace unchanged checks took 17 and 15 ms.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 364 unit tests, 410 Cargo tests and 40 fresh mount checks. Rust 1.89 passed the same suites and all four skill installer checks passed.

## 2026-12-14 · Jato 0.22.130

An unfinished trim made six waiting publishers take six commits even below the limit. Complete one bounded group before continuing the trim. Stop adding entries as soon as the budget changes, usage exceeds the limit or files are due for retirement. The regression now verifies one commit for all six and checks the split and rollback cases.

On x86_64 Linux 7.3.4, Btrfs, EPYC 9354 with 64 logical CPUs, load 97–140, compared Rust 1.100.1 debug builds with debug symbols and incremental compilation off. Eight workers each submitted 32 files of 16 KiB into a private index seeded with 8,192 small entries. Three alternating pairs per storage mode (auto and packed) verified every result. With the writer held for 50 ms at the start of each round, retries fell from 160 to 5 and commits from 420 to 298. Total time fell from 62.9 to 30.9 s, including a 28.6 s drop in sync time. With a 4 ms hold retries fell from 94 to 15 and time rose from 38.0 to 38.4 s. Without the hold retries fell from 73 to 2 and time rose from 43.9 to 47.2 s.

Ran six alternating pairs of identical program and library edits with optimized Jato 0.22.127, rustc 1.100.1 dev and Go 1.27.5 on the same machine at load 112–139. Each Git project used 12 local libraries and two jobs. Median unchanged runs took 24 and 389 ms respectively. After a program edit runs took 823 and 336 ms. After a library edit builds took 2,864 and 548 ms. Verified program answers, expected errors and test results. Go standard library preparation took 25.9 s separately.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 361 unit tests, 407 Cargo tests and 40 fresh mount checks. Rust 1.89 passed the same suites and all four skill installer checks passed.

## 2026-12-14 · Jato 0.22.129

Changing dependency lint settings under direct Clippy caused ten false passes and two false errors in a two-package fixture on 0.22.126. Apply the current settings before looking up either metadata or diagnostics. Keep separate primary and dependency plans for a library with the same artifact name, using only the selected one for its consumers. The candidate matched clean Cargo in all 17 comparable cases. One extra case already failed before the edit. The full Cargo-backed checks agreed with Cargo on the original version too. In a separate case, exporting `CARGO_PRIMARY_PACKAGE` between two `--no-deps` calls silently skipped a denied lint. Recheck the dependency when that marker appears or disappears, even when only Clippy reads it.

Direct checks lost dependency warnings on the second and third calls, even with verdict caching disabled. Record whether the compiler emitted diagnostics before filtering. Only a quiet dependency can supply metadata without its verified diagnostic output. Both rustc and Clippy kept their warnings on all three calls with each cache setting.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 361 unit tests, 407 Cargo tests and 40 fresh mount checks. Rust 1.89 passed the same suites and all four skill installer checks passed.

## 2026-12-14 · Jato 0.22.128

A backdated type error in an excluded dependency passed a Cargo diagnostic twice with whole builds disabled. A clean check failed with E0308. Verify fresh units on Cargo diagnostics, including when early rechecks are disabled. In an isolated Git workspace, dropping only the three chrono-tz 0.10.4 plan records left three consecutive Clippy fallbacks on a verified build. Asking about the library Cargo actually selected recovered it in one pass. After editing a caller, the candidate rechecked one fingerprint and the next two diagnostics ran directly. The regression covers two patched libraries and a renamed dependency.

Bound snapshot attempts by charging at least one page per file and every potential byte read. Lock the existing inner Cargo profiles before keeping a nested script’s verified outputs. A header probe now gave the same results as plain Cargo on a repeat, after editing the outer program, after changing the header and with an empty target.

Measured two alternating pairs of private Git workspaces on Linux x86_64 Btrfs, EPYC 9354, 64 logical CPUs, sampled load 67–104. Compared optimized Jato built with Rust 1.100.1, LTO off, 16 codegen units. Each release build used nightly-2026-11-14 and Zig 0.16.0 for 184 C files per musl target, x86_64 and AArch64 in parallel. All 368 prewarmed index files stayed unchanged. Verified all markers in the native program’s output and the Arm binary. First builds took 13.95 and 24.42 s before the change, 17.75 and 23.52 s after. Unchanged repeats took 18.03 and 14.27 s before and 0.13 and 0.35 s after. Both versions still run Cargo. A native header edit that reads and replaces an object can still prevent recording.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 360 unit tests, 404 Cargo tests and 40 fresh mount checks. Rust 1.89 passed the same suites and all four skill installer checks passed.

## 2026-12-14 · Jato 0.22.127

An inconsistent metadata record passed the live artifact lookup with a different dependency stem. Reproduced this with a synthetic record and fixed both binary and JSON decoding. During a Clippy check, skip unrelated ordinary compiler plans before looking up their files. Rank every matching variant as before. Reuse the stamp from a source file's attribute check within a single lookup when a digest is available. A linked file, a different path spelling and an unsaved editor buffer each have a separate check.

Measured four optimized builds on Linux x86_64 Btrfs, EPYC 9354, 64 logical CPUs, Rust 1.100.1 and load 76–92. The Git fixture had 96 libraries with 16 modules each, a leaf package and a non-member path dependency. Used both inherited and package-local dependencies, dev checks with four jobs and alternating version order over six rounds per layout. All 228 direct checks gave the expected result, including failure and repair. From the previous code to the combined changes, median Clippy selection on an edit fell from 36 to 13 ms and total time from 139.5 to 119.8 ms. Repeat Clippy checks fell from 96.7 to 67.3 ms. Ordinary check repeats fell from 51.4 to 44.3 ms. Compiler time varied between runs.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 359 unit tests, 400 Cargo tests and 40 fresh mount checks. Rust 1.89 passed the same suites and all four skill installer checks passed.

## 2026-12-14 · Jato 0.22.126

An index report waited behind compiler or linker admission. Publishing three entries during that wait left the report with zero total commits and three commits by operation. Read the counters together and try each admission lock independently. A busy queue keeps its tickets and reports an unknown count. Concurrent counters can still advance while they are being read.

Let small publications join a writer in the same build until it gets the lock. Bound the group by count and encoded size. Leave staging files with their owners and publish the plans and script indexes in the same transaction as the entries. Stop after any retirement and retry individually on failure. Tests cover shared objects, a replacement that retires another worker's file, an invalid secondary key and more workers than a group holds.

Private runs used Rust 1.100.1 on Btrfs with 64 logical CPUs on an EPYC 9354. In four alternating pairs of optimized builds of the writer benchmark at load 79–115, eight threads published 256 small records with plans. Without an imposed hold the median commit count fell from 256 to 168 with automatic storage and to 162 with packed storage. With 64 occupied compiler places and 256 waiting tickets, skipping repeated scans reduced normal poll CPU from 2,476 to 713 microseconds across six pairs of 25 polls. Scheduling still considers every live ticket when a place is available.

Two simultaneous cold clones built Jato 0.22.125 in the dev profile with two jobs per clone, debug info and incremental compilation off. At load 97–104, two alternating pairs in `bench/concurrent.py` took 76.03 and 69.75 seconds before grouping and 73.72 and 61.78 seconds with grouping. Both binaries ran after every build. Index waits fell, but the sum of both targets' post-Cargo times rose from 2.37 and 4.39 seconds to 8.23 and 6.61 seconds. Disk sync costs varied substantially.

The same comparison on a 47-library fixture ran both versions simultaneously, each with two cold clones and two jobs per clone. Six pairs at load 77–94 with a 512 MiB limit gave median wall times of 9.18 and 9.21 seconds. Without compiler admission, median index commits fell from 109 to 89 and aggregate writer wait from 9.59 to 3.83 seconds, while wall time went from 8.27 to 8.28 seconds. At 256 KiB, both versions evicted 78 entries per run and every binary passed. Earlier alternating runs with three clones and six jobs per clone were mixed. In three pairs at load 83–121 the median rose from 4.84 to 5.32 seconds at 512 MiB and from 3.08 to 3.88 at 12 MiB. Fewer commits alone do not predict faster builds. Measurements used optimized builds before the last changes to reporting.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 357 unit tests, 400 Cargo tests and 40 fresh mount checks. Rust 1.89 passed the same suites and all four skill installer checks passed.

## 2026-12-14 · Jato 0.22.125

In 52 private builds across three Git worktrees, a missing split debug file never triggered a second Cargo pass. Adding a procedural macro that updates a counter after reading it exposed one cause. On the pinned nightly, plain Cargo incremented once. With Jato 0.22.119, 0.22.123 and the 0.22.124 candidate, the first compiler invocation correctly declined storage, lost its proof of replacement, and ran again. The count reached two.

Keep observed writes of a successful uncached compiler only for verification. Check that one compiler made every primary and a replacement companion in the same directory and group. Discard the proof on overlap and recheck files under Cargo’s profile locks. The counter stayed at one with either recording mode in the private fixture. This identifies one cause of a retry. The original report did not include the individual compiler’s recording decision.

Open warm lock files directly and create missing names only on demand. Independent opens still have independent lock ownership. A concurrent first-open test and an existing contention test cover both paths.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 356 unit tests, 399 Cargo tests and 40 fresh mount checks. Rust 1.89 passed the same suites and all four skill installer checks passed.

## 2026-12-14 · Jato 0.22.124

A direct edit redirected a procedural macro to a new input. The next edit changed only that input, and an old verdict and test executable still passed. Observe the direct compiler on each miss, check the recorded inputs on reuse and decline to save incomplete observations and outside effects. Cover the selected crate and a dependency, including new files, directory listings, symlinks, writes and a network operation.

Observe readlink and readlinkat during path resolution. Keep the link name and the referent’s contents and permissions, including directory modes. A compiler resolving its output directory can probe a path in the loader’s search list without looking up a library. Preserve that distinction so a C object still moves between a check and a build. Track generated parent directories even when the build created their children explicitly.

The Linux listener rejected the address of the wakeup flag with EINVAL. Passing the flag by value succeeded. Check the request with a real child and retain the normal wakeup policy where the kernel lacks this option.

Repeated tests exposed two more problems. An unchanged procedural macro could trigger a Cargo fallback when Jato captured its plan a second later than its consumer. Conversely, restoring an older shared library into a target with current sources let a diagnostic pass with an obsolete macro. Record the actual shared library and compare digests for both live and restored dependencies. Rebuild unverified dependencies. A custom Rustup home beside a checkout also turned a path component into a spurious relative input. Keep its absolute check and distinguish directory traversal from searching upward for Cargo settings.

Rust 1.89 enumerated the original dependency directory even when the entire local dependency chain was available in the diagnostic overlay. Search the verified overlay alone in that case. The loader can still probe the directory on its way to rustc’s driver. Keep the failed file lookup and allow the directory to be absent in the new worktree only for that initial probe. A second lookup remains an input.

Switching from a build-only test to a live run repeated the native build of aws-lc-sys 0.47.0. Cargo named its marker after the custom script main.rs. Match the unique marker that Cargo wrote in the same package and profile, including names with hyphens. Exercise a generated header, changes to a script input, and a missing output.

Measured the direct compiler changes on a shared 64-thread EPYC 9354, Fedora Linux 7.3.4, Btrfs and rustc 1.100.1. Alternate the previous release and the new code in separate Git trees, targets and caches, with one patched path dependency among 256 workspace members. Seven rounds in the default dev profile at load 49–52 gave median edit and repeat times of 46 and 19 ms before, 59 and 21 ms after for direct diagnostics. Focused library tests with pass caching off took 139 and 32 ms before, 180 and 31 ms after. The extra observation costs time on edits.

For a 32-module library and an integration test, alternated the two versions with plain Cargo for eight warm edits at load 53–54. With one job, dev debug info and incremental compilation off, the median test build took 177 ms in Cargo, 240 ms under 0.22.123 and 291 ms with the new code. Ran the built test after each edit. In a separate two-package aws-lc-sys test on the pinned nightly with incremental dev builds and line tables, the first live tests after prebuild took 152 and 217 ms across two worktrees at load 48–51. A subsequent Rust edit still repeated the native build in the first worktree at this point.

A script that probes a header before replacing it made two failures visible in the test output. A Rust-only edit repeated the script and changed the initial answer. Changing the script’s own input on consecutive runs then alternated that answer as partial restores removed the header. Reuse only the latest verified live script on a compiler-only test edit. Keep the original absence requirements for future restores. Both in-place edits and partial restores now leave inputs the script replaces for the script itself to examine. An extra iteration of the run test caught an empty directory being pruned after its data was removed. Preserve observed directories until the script runs too. With script caching on and off, the first ten live tests in each private sequence agreed with plain Cargo. Deleting the header by hand forced Jato to regenerate it. Changing the declared input at deletion also tests the script’s answer after the file disappears.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 354 unit tests, 398 Cargo tests and 40 fresh mount checks. Rust 1.89 passed the same suites and all four skill installer checks passed.

## 2026-12-14 · Jato 0.22.123

Direct compiler plans omitted absolute inputs outside the checkout. After adding a compile error to an included file, a focused test ran the old executable and direct diagnostics accepted a dependency. A fresh Cargo build failed. Verify the external observations with the plan, including contents, permissions, link counts, directory listings and missing files. Retire earlier direct plans and verdicts while keeping compiler results.

The upgrade test found a second false pass. When Cargo already had a fresh target, learning a missing diagnostic plan requested new compilations only for the named packages. With an older timestamp on a changed dependency, Cargo kept the old metadata. Require proof for every fingerprint the learning pass uses and save the verified build for later selections. Eight backdated edits now agree with fresh Cargo checks and tests on both new targets and targets upgraded from 0.22.122.

Zig can open its header index read-write on every compile. Compare the entire file’s digest, identity and metadata before and after use. Limit this to single-link regular files outside the target up to 128 KiB, charging all reads against the build’s 4 MiB snapshot budget. Require read and write access when reusing the record. Keep the same condition for direct diagnostics.

One Git fixture invoked Zig 0.16 for aarch64 Linux musl from a build script. Each version ran 12 library test builds across two targets with three header changes, once with an empty tool cache and once with a warm one. The previous code saved 1 of 24 builds. The candidate saved 17. Six declines were actual updates and one involved replacement of an existing object. Every object contained the expected marker.

In a separate 32-module Git fixture, eight alternating test edits per configuration rebuilt two units each. Median times for `test --no-run -j1` were 220.5 ms with plain Cargo, 324.5 ms with the previous observer and 319.5 ms with the candidate. Each configuration used a private target and cache, and every resulting test passed. Rust 1.100.1, Fedora Linux 7.3.4, Btrfs, 64 logical AMD EPYC 9354 processors, one-minute load 47 to 52.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 351 unit tests, 392 Cargo tests and 40 fresh mount checks. Rust 1.89 passed the same suites and all four skill installer checks passed.

## 2026-12-14 · Jato 0.22.122

Renaming a patched library could make its old crate name disappear from the local dependency list. A direct check could then trust the old metadata as if it came from the registry. Cargo rejected the same code. Keep the manifest at each declared path with the consumer, verify external manifests Cargo examined during discovery and repeat the rename in an excluded directory, a sibling and a configuration override.

A focused test can now use a leaf library outside the workspace if a single matching compiler plan verifies its sources, manifest and live artifacts in the same target. Compare the optimized candidate with 0.22.121 in seven alternating pairs per size, testing one client of an unchanged external patch after edits and on immediate repeats. Both used separate Git checkouts, caches and targets, the test profile, two Cargo jobs and no test result replay. Median edit times on 1, 64 and 256 packages fell from 200, 235 and 405 ms to 135, 150 and 184 ms. Repeats took 19, 24 and 41 ms, previously 13, 26 and 46 ms. The host ran Rust 1.100.1 on 64 logical AMD EPYC 9354 processors with Btrfs. One-minute load at the start of each set ranged from 74.0 to 77.1.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 349 unit tests, 388 Cargo tests and 40 fresh mount checks. Rust 1.89 passed the same suites and all four skill installer checks passed.

## 2026-12-14 · Jato 0.22.121

An edited build and a fresh one could disagree on the path in a Rust dependency file. Concurrent compiler threads probed the same directory and removed it while another probe was still using it. Eight simultaneous queries disagreed in 16 of 16 trials. Share the result per cache and create a private probe directory. All 16 trials then agreed. All 427 files in a 41-package workspace matched a fresh build after each source, build script and manifest edit, after accounting for the two mount roots and Cargo's dependency order.

Reusing Cargo’s target list still parsed every member manifest and walked every ancestor twice. Keep the package names and local paths with the verified list, limited to 4 MiB of manifests. Check every path again, using one Linux lookup for absolute paths without links or special components. In a warm workspace changing only the patch destination left both the old package and its files available. The focused test saw the new value and Jato reported the missing function after Cargo checked the changed dependency.

Compared the optimized candidate with 0.22.120 in 23 alternating pairs per size. Each checked one client with an external patch using direct Clippy in the dev profile with two Cargo jobs, separate Git checkouts, targets and caches. Median time on 256 packages fell from 54.7 to 43.9 ms after an edit and from 27.5 to 18.7 ms on the unchanged repeat. On 64 packages the same medians went from 35.6 to 33.1 ms and 9.9 to 7.2 ms. One package took 28.9 ms after an edit with both binaries. The machine ran Rust 1.100.1 on 64 logical AMD EPYC 9354 processors with Btrfs. One-minute load ranged from 36.5 to 38.1 at the start of each set.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 349 unit tests, 385 Cargo tests and 40 fresh mount checks. Rust 1.89 passed the same suites and all four skill installer checks passed.

## 2026-12-14 · Jato 0.22.120

Alternating between two copies of 0.22.119 in one Cargo project changed a program’s output from true to false. Cargo updated its compiler metadata. The index kept the earlier files under the same inputs, so Jato needlessly ran a script again in a directory the script had already created. Replace the files and captured output in one transaction. Transfer shared object references, clear obsolete selection hints and avoid rewriting unchanged references. A burst of duplicate publications for the latest variant shares its recency update within one second.

An old reader that saw its files disappear could evict the replacement as damaged. Check the entry ID and diagnostic digest, then confirm the exact record in the removal transaction. A repair of a missing object gets a new entry ID even when the digest and diagnostics are identical. The test pauses a reader across both kinds of replacement and a repair, then removes the live object to verify that genuine damage is still reported.

A second selection in the same target kept a script's run but dropped its check on an existing file that it removed and recreated. On 0.22.119 both observers then restored a program reporting “file existed” into a clean target. Keep the observation on retained files even if the replacement was byte-identical. Conflicting observations decline recording. Retire earlier whole builds, whole test builds and their starting selections together. Compiler records also change for the file metadata checks below.

A real aws-lc-sys 0.47.0 build failed to record after an assembler or script examined an existing output. Keep its old digest before the first replacement. Limit additional reads to 128 KiB per file and 4 MiB per build. Repeating the build twice and the focused library test twice now hit. Checking the same bytes under a second hard link exposed a stale link count on 0.22.119. Both lookup paths now decline that file.

A restore on 0.22.119 joined two independent 128 KiB script outputs and separated two names for one small file. Writing a single byte through one name changed the other file in the first case and left it unchanged in the second. Preserve independent script outputs on whole and script hits. Decline recording a script that leaves multiple names for a file. Track the links Cargo makes in a nested build and use the observed writer to distinguish compiler metadata in the same directory. A check based on directory names alone cost a nightly compiler hit.

When Cargo kept a generated header, Jato could run the script again and change whether it reported creating the file. Bind a verified live launch to the generated paths Cargo accepted in place. Preserve the original conditions for a fresh target.

In four alternating pairs of cloned Cargo projects, 48 self-modifying assembler probes caused 54 index writes before batching and 8 after. Every tool still ran and the executable verified their results. This used the dev profile, six Cargo jobs, whole-build and script caching off, on Linux 7.3 with Btrfs and 64 logical CPUs on AMD EPYC 9354 at load averages of 99 to 110.

A real script checked whether its file existed and whether it created a directory. On the second test Jato reported an existing file while Cargo retained the first answer. A change to the script’s source input exposed the reverse in a warm run. Verify a complete same-target build under Cargo’s locks before letting Cargo keep the run. Leave the probed names as inputs when the script must run again. Twelve comparisons covered tests, runs, both script cache settings and three ways of probing an output.

On 0.22.119 adding or removing a hard link to an unchanged fixture could replay a passing test or restore an outdated macro or build script result. Record the link count, check it on both lookup paths and keep it in direct plan guards. The quick pin scan and full decode now use the same reader. Old records remain decodable for eviction. Six isolated comparisons with Cargo changed the link count in both directions.

Three compiler reuse tests caught the opposite case. A restored metadata file lost the second name rustc had linked into private state. Observe the link call and confirm the final count. Restore one private name per artifact outside rustc sessions. Drop it after recompilation. Tests cover full and unit restores, replacement, redirected directories and changed files.

A Clippy check on 0.22.119 could pass after removing a method from a patched dependency. A focused test against a sibling patch still passed with test result caching disabled after changing 11 to 22. Reuse an ordinary rustc plan only as upstream input to Clippy. Follow declared path overrides and verify external metadata in its original plan namespace. Unverified tests go to Cargo. The reproducer now reports the failed assertion and missing method for a workspace member, a vendored patch under an excluded directory and a sibling patch.

Moving the patch from the manifest to Cargo configuration still hid a removed function. Resolve local overrides from the directory Cargo uses for each configuration file. On 0.22.119 all four checks passed incorrectly. The fix caught the missing function with overrides from the checkout, a parent and Cargo home. The sibling case also caught the change from 11 to 22 in a focused test.

A character class in a workspace member pattern also hid a sibling dependency. Use Cargo’s package inventory for diagnostics and the manifests it read during verified workspace discovery for focused tests. Retire the separate glob implementation. Count only actual crate directories when checking that a copied target gets its first rustc session on an edit.

The longest writer wait and hold in a build can belong to different transactions. Accumulate per-operation counters in unused space in the stamp header, including time in sync and unlink. Count native tool declines at the decision site so reports do not need detailed logs.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 346 unit tests, 384 Cargo tests and 40 fresh mount checks. Rust 1.89 also passed the unit and Cargo suites. All four skill installer checks passed.

## 2026-12-14 · Jato 0.22.119

On 0.22.107 and 0.22.118 a build script wrote data under OUT_DIR and directly under target. After changing or removing it, the next live launch printed the changed value or reported a missing file. A locked restore returned the right value. Check every recorded output and its parent paths before skipping that lock. The integration test covers both files and the shared library filenames previously covered by a suffix test. An unrelated check can still hold the target during a verified launch.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 338 unit tests, 367 Cargo tests and 40 fresh mount checks. Rust 1.89 passed the same counts.

## 2026-12-14 · Jato 0.22.118

A backdated dependency edit reproduced a stale executable and a cached false pass in a two-package Git workspace after plain Cargo built it. The same happened after changing caches. Verify unproven Cargo fingerprints during selection and return a failed build before running an executable. Keep verified in-place edits, protect redirected script outputs and retire earlier non-test whole builds. Explicit native edit settings still delegate to Cargo.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 339 unit tests, 366 Cargo tests and 40 fresh mount checks. Rust 1.89 passed the same counts.

## 2026-12-14 · Jato 0.22.117

The supervisor reopened the object directory and scratch lock for each worker. Reuse the open handles, table identifiers and cache settings. Every worker starts with its own empty counters and pending updates. Only the last user of the scratch lease can upgrade the file lock to save usage totals.

Paused six real Cargo build scripts together in an isolated six-package workspace under a 128-descriptor limit on x86_64 Linux. With whole builds and observation notes each on or off, the number of open handles to the object directory dropped from 13 to one in all four pairs. The same held for the scratch lock.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 339 unit tests, 364 Cargo tests and 40 fresh mount checks. Rust 1.89 passed the same counts.

## 2026-12-14 · Jato 0.22.116

A script embedded an old program after a child source was restored with an earlier timestamp. Ask the actual nested Cargo process to recheck existing unit fingerprints while it selects the build. A script examining an outer source still reruns when it changes. Cargo probing for that source during target discovery no longer gives the script that dependency. Cargo still reads a text configuration file whose path resembles a binary fingerprint.

Compared 12 edits in each of three private Git checkouts on Btrfs, Linux 7.3.4, EPYC 9354 with 64 threads, one-minute load 64–86, nightly-2026-11-14 and two Cargo jobs. Alternated order and ran the test binary after each dev build. The outer library embedded a release ARM64 musl executable. With script caching on, treating a nested Cargo probe separately reduced the number of compilations left out from five of 22 to one. Median elapsed time was 611 ms before and 392 ms after the change with unoptimized Jato binaries. Plain Cargo took 128 ms.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 338 unit tests, 364 Cargo tests and 40 fresh mount checks. Rust 1.89 passed the same counts.

## 2026-12-14 · Jato 0.22.115

Plain Cargo had already checked a package. A later diagnostic kept asking Cargo to check it, and Cargo considered it fresh each time. During the first fallback, let Cargo observe a missing dep-info marker for requested packages whose plans are absent. Keep earlier observations for other packages and give ordinary checkout verification precedence. No markers are deleted by the request.

Widened a selection from one package to a workspace and verified the other artifacts by inode and modification time. On stable and the pinned nightly, ordinary and Clippy checks learned plans across changes of private temporary directories. All twelve unchanged repeats ran directly. Both controls reading TMPDIR in the source required Cargo after a change. Every deliberate type error failed.

Widened a focused integration test to a 28-target package and a 56-target workspace in a separate Git fixture on the pinned nightly. After plain Cargo populated the target, each wider scope needed one learning pass for both check and Clippy. Each repeat ran directly. Both caught E0308 in the edited test at all three scopes.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 338 unit tests, 361 Cargo tests and 40 fresh mount checks. Rust 1.89 passed the same counts.

## 2026-12-14 · Jato 0.22.114

A 128-file soft limit produced EBADF during observation and broke an external target. The shim accepts a socket number, so it can inherit the original socket when 217 is out of range. The directory shortcut also checks whether 219 is available. Checked cold builds, repeats and edits at limits from 64 to 512 inside and outside a Git checkout, including kernel-only observation.

Compared 12 alternating edit pairs per limit on Btrfs, AMD EPYC 9354 (64 threads), Linux 7.3.4, rustc 1.100.1. The Git fixture had 32 modules and 1,024 functions. Built one integration test at a time in the test profile with incremental off, then ran the binary. With 128 descriptors and load 92–102, median plain Cargo and observed wall times were 307 and 658 ms, CPU 328 and 418 ms. At 512 and load 102–123 they were 519 and 1,089 ms, CPU 314 and 422 ms. Both limits still show a cost on small edits. The load differed between limits.

The first 0.22.112 Rust 1.89 CI run exposed a missing Clippy installation. CI now installs Clippy on both toolchains. Two diagnostic comparisons also passed with an isolated 1.89 Cargo without Clippy. All comparisons that need Clippy check for the matching tools.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 338 unit tests, 359 Cargo tests and 40 fresh mount checks. Rust 1.89 passed the same counts.

## 2026-12-14 · Jato 0.22.113

In a private cache, a stray raw file could mask an indexed compressed object. Truncating an object shared by two Cargo commands also caused repeated misses after recompilation. Follow the committed encoding, verify unindexed diagnostic data, guard repairs by file identity and preserve counts across local and remote replacement. Repeated publication of the same command also repairs a damaged copy.

Compared the repair candidate with 0.22.111 in 24 alternating pairs per storage mode. A Git dev package generated 512 files on Btrfs, with Rust 1.100.1, two Cargo jobs, incremental off, 512 descriptors and 64 logical CPUs on EPYC 9354. Host load went from 129 to 104. Median warm CPU time went from 25.48 to 25.20 ms in auto and 24.86 to 23.90 ms in packed mode. Wall times moved in both directions under load.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 338 unit tests, 358 Cargo tests and 40 fresh mount checks. Rust 1.89 passed the same counts.

## 2026-12-14 · Jato 0.22.112

A tested example hid an error and a harness-free binary could be checked in the wrong mode. Verified 36 combinations of target and manifest switches with Cargo check and Clippy on stable and nightly. Use the observed target inventory and its manifests for roles, benchmark participation and paired example checks. Preserve Cargo’s unused-extern reporting to avoid an extra warning.

The 1.89 CI job for 0.22.111 skipped an idle directory after a preview. Reproduced the failure with a second descriptor sharing the same lock. Explicitly release both lock types at the end of each sweep guard.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 326 unit tests, 357 Cargo tests and 40 fresh mount checks. Rust 1.89 passed the same counts.

## 2026-12-14 · Jato 0.22.111

A direct check dropped Cargo’s `CARGO_BIN_EXE_*` placeholders. On stable and the pinned nightly, `env!` then failed and an assertion that `option_env!` was absent passed incorrectly. A linked test could also supply a real path to a later check. Record Cargo’s check environment, guard caller collisions, and retire older integration plans without expiring unrelated library plans. Tested against Cargo check and Clippy with targets inside and outside a Git workspace.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 324 unit tests, 353 Cargo tests and 40 fresh mount checks. Rust 1.89 passed the same counts.

## 2026-12-14 · Jato 0.22.110

Compiler hits searched the same diagnostic plans twice to recover observations and trim old variants. Reuse one scan, reject unrelated artifact headers before allocating lists and check up to 256 object rows per read. The full index key, compiler mode, Cargo environment and target spelling still have to match. Tested with and without an explicit incremental setting.

Compared the optimized candidate with 0.22.109 in 16 alternating pairs using a Git package with 384 modules and 48 source revisions. Each empty-target dev check restored a compiler result and prepared a plan. Median elapsed time fell from 68.44 to 62.83 ms and CPU from 70.64 to 63.86 ms. All 16 pairs used less check CPU. A direct E0308 edit took 90.88 and 89.81 ms respectively. This measures plan recording on a compiler hit. Direct diagnostic latency was similar. Rust 1.100.1, two jobs, no debug info, incremental compilation, verdict reuse or whole builds. Linux 7.3.4 on Btrfs, EPYC 9354 with 64 logical CPUs, one-minute load 56 at start and 50 at finish.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 323 unit tests, 351 Cargo tests and 40 fresh mount checks.

## 2026-12-14 · Jato 0.22.109

The build scripts for anyhow 1.0.104 and aws-lc-sys 0.47.0 removed a compiler’s temporary dep-info or object. A whole build then refused to record. Keep the order of the enclosing script’s observations across nested compiler calls and hits. An object removed after the reply in a new, private scratch directory can be accounted for without accepting a pre-existing probe.

An earlier script could test or read a name before a nested tool replaced it. Even matching final bytes did not preserve that first answer. A successful C header search showed the reverse ordering too. Preserve the original absence and refuse a record when a script destroys an input the compiler read. Exercise prior removal, direct writes, temporary directories and a compiler reading a generated source.

A sweep preview cannot predict every target that will register before a live sweep. Added positive selection by tracked physical target. A private fixture put two build targets and a cache marker beside one expired incremental directory. The first implementation removed all four. Checking the layout, tracked ancestors and lock identities left just the intended directory in both preview and deletion.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 320 unit tests, 351 Cargo tests and 40 fresh mount checks. Rust 1.89 passed the same counts.

## 2026-12-14 · Jato 0.22.108

An unchanged compiler-only run failed when the target was a link. With a space in the configured path even a whole build could reject its own fingerprint as outside the target. Match Cargo’s spelling for verification and the physical path for locking. In a private Cargo fixture all seven path combinations with whole builds on and off returned the edited value after a backdated change.

A compiler-only check could announce a retry and abort. A compiler-only run in a v18 target could skip verification and print the old value. Reuse the original command for one supervised retry with no starting build and hold back the discarded pass’s JSON. Keep the target lock and check its identity again. A separate build script canonicalized OUT_DIR and passed it to its binary. When the same target link moved to an empty directory, a whole hit still printed the old directory. Bind linked roots to both spellings when looking up a build, a unit, a script, a test pass or another command’s files. Keep the two names distinct in cached text. Resolve the existing prefix even before the final directory exists. Ordinary relative targets such as ../artifacts can still move. Retire earlier records that could have collapsed the names.

The focused test compiler also turned OUT_DIR into a physical or default path after an edit. In an isolated Git-free Cargo project the installed release gave 19 wrong path triples in 42 runs. Cargo passed all 42. After fixing whole builds and compiler units, nine errors remained. Carry Cargo’s spelling through direct compilation, ask Cargo about target-dir in configuration, and guard the link in each plan. The same 42 cases then matched Cargo. An assertion on the wrong literal path could pass a direct diagnostic. The script observer missed first builds when a link or a parent component preceded a missing directory. Pass the resolved prefix to the shim. This raised correct verdicts from 34 to 44 of 54 diagnostic probes. All ten remaining refusals followed a change of link destination.

A cache-wide reason for an unrecorded build waited 76.5 seconds on a loaded host. Keep the local report and only try the shared writer. A test holds that lock until all three kinds of history update finish. It timed out before the change and passed afterwards. When admitted, the reason and build note still commit together under the normal sync policy.

Moving a unit’s fingerprint directory behind a link to another profile let the retry unlink the other profile’s marker. The retry now descends from the configured target through directory descriptors and leaves linked directories and markers intact. The regression checks the original inode on each path. The early check skips an executable marker. A change in mode on a regular file must still allow the retry after Cargo reads it.

The new OUT_DIR fixture caught a missing diagnostic on both toolchains. Rustc put the primary span of a failed constant assertion in core’s panic macro. The filter now follows expansion spans to the selected call and preserves the compiler’s label. Unfiltered messages keep the original span.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 316 unit tests, 343 Cargo tests and 40 fresh mount checks. Rust 1.89 passed the same counts.

## 2026-12-14 · Jato 0.22.107

In a private cache, analyzer expiry removed a target with a locked Cargo profile that had no incremental directory. It also removed a recent check target along with its older sibling. Six tests reproduced problems with expiry, origin markers and directory links. Inspect each generated name independently through the open analyzer root. Take existing profile and compiler locks without creating lock files. Check identity and age again after measuring the target.

In the same fixture, 0.22.69 removed 13 targets and four logs behind a directory link. The corrected cleanup removed only the three abandoned targets. The busy targets, unrelated directory, all 16 external logs and the linked target remained. This was a cleanup test in a disposable cache. A separate case with a recent file below old parent directories showed that timestamps at the top alone could still lose a recent build. Require every entry to be old enough on the byte-count walk and keep the target if inspection fails.

A normal query could truncate a file through an existing backend log link. The old probe code removed a directory named for a process and client even if another program had created it. Give each probe a private directory, use an open parent for analyzer state, refuse links for logs and locks, and update state by rename. Include file identity and change time in the capability key for the daemon, running backends and disk. Keep each shim’s previous destination across installs. A second installation and a later uninstall from a different directory now restore the previous link at each destination.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 311 unit tests, 330 Cargo tests and 40 fresh mount checks.

## 2026-12-14 · Jato 0.22.106

In private cache fixtures, replacing an internal directory with a link redirected both capacity eviction and stray cleanup. A linked binary object also passed a whole-build restore when its bytes matched. A single-object restore left a data file at mode 0600 when the caller requested 0700. Open cache directories without following their links. Keep the configured root usable through a link. Check the permissions and the type of each object we read.

Group retired object names by shard within each verified batch. Hold one shard at a time and keep the existing limit on deferred closes. Keep the staging bucket open until its last temporary file is gone. Use a held directory for the early hard link and the writer’s rename. On rollback, compare the installed file’s device and inode before removing its name. Open the direct-test directory before a full reset and the analyzer log directory before pruning old logs.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 297 unit tests, 328 Cargo tests and 40 fresh mount checks.

## 2026-12-14 · Jato 0.22.105

Format the full BLAKE3 digest on the stack and reserve the final path once. Reuse the same formatter for diagnostics, direct tests and remote objects. In a large restore, keep a slot per distinct digest, fill those slots in parallel and move each path on its last use. Checked both object layouts, a non-UTF-8 cache name and all 513 files of a Cargo build with repeated contents.

On x86_64 Linux 7.3.4, Btrfs, 64 logical EPYC 9354 CPUs and Rust 1.100.1, alternated 16 pairs of optimized loops over 65,536 raw and packed object paths at load 72. The median fell from 60.45 to 4.64 ms. A separate allocation count fell from five to one per path. In a private Git project whose build script wrote 2,048 files of 16 KiB, eight alternating pairs with new targets and cloned caches gave mixed results at load 92–124. Median automatic restore time went from 747 to 391 ms and packed from 827 to 1,245 ms. Each build ran its program and verified a whole hit. Filesystem waits varied considerably.

Repeated that dev build with two Cargo jobs and incremental compilation disabled, keeping each cache and clearing the target between runs. At load 70–73, 16 alternating pairs per layout gave median preparation of 6 ms on 0.22.104 and 4 ms on 0.22.105 in both layouts. Median wall time went from 172 to 144 ms in automatic mode and 144 to 131 ms in packed mode. The new version finished first in nine and ten pairs respectively. User CPU time fell in both layouts and system CPU time rose slightly.

Inspected a private upgrade from 0.22.74 to 0.22.104. The two metadata compilations made different temporary `rmeta` directories under the same output directory. Recording their absence changed the input keys and correctly left the exact eviction repeat count at zero.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 287 unit tests, 327 Cargo tests and 40 fresh mount checks.

## 2026-12-14 · Jato 0.22.104

A test, procedural macro or build script can check a missing file, use the name and remove it. Earlier records dropped the first observation. In private Cargo projects with separate caches and targets, exclusive creation, directory creation, links and no-replace moves produced 12 stale successes in 20 cases. A further 21 of 28 checks of probes and failed opens failed on a prototype that handled exclusive creation alone. After preserving both observations, all 48 matched plain Cargo. The observer skips ignored paths before checking conditional writes and reuses the first metadata lookup.

On 0.22.69, changing whether a Unix socket name was free produced six stale passes. A busy TCP port still passed, and a UDP packet was missing on a repeat. A separate Unix datagram fixture lost the second message in four of five cases. Keep external datagrams and Internet listeners live. Distinguish Jato’s own process from another service with the same name prefix. Check a test’s abstract names in its network namespace before replaying the verified output. The prototype agreed with Cargo in all 13 socket cases.

Both 0.22.69 and 0.22.103 lost a directory observation when a script wrote a child in an existing directory under OUT_DIR. In a fresh target the program printed the previous answer for both a mkdir attempt and an existence probe. Preserve those inputs through script hits and through another Cargo selection. Check an already applied script run in place against its own marker and outputs. A wrapper upgraded during the build can reach its original supervisor through the same executable path and exact listener name.

Alternated plain Cargo and optimized Jato 0.22.103 and 0.22.104 in a private Git project on x86_64 Linux 7.3.4 and Btrfs with 64 logical EPYC 9354 processors, Rust 1.100.1 and load 121–135. Used separate targets and caches, one job, the dev test profile and incremental off. After a cold build, each of eight edits to a library with 32 modules and 1,024 functions rebuilt the library and one integration test. Ran the resulting program after every build. Median build times were 423, 1,174 and 787 ms respectively. Two older runs spent over three seconds in index sync. These samples do not isolate the observer cost. The minimum supported Rust 1.89 also passed all 286 unit tests, 326 Cargo tests and 40 mount checks.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 286 unit tests, 326 Cargo tests and 40 fresh mount checks.

## 2026-12-14 · Jato 0.22.103

A package description, a Cargo environment default and a build script export each changed the value a program read at launch without changing the executable. Run and integration test projects all returned stale values. Bind the captured launch to the verified build key, diagnostics and executable outputs. Store and retire it in the same transaction. Drop prior captures after a replan or script rerun. A command from a subdirectory can keep a verified placed program under matching settings. In six private Git projects, the prototype matched Cargo for 60 launches across repeated changes and returns to earlier values, both keeping and retiring the target.

Cargo and rustup supply different parts of the library search path. Check native paths against script output, distinguish compiler flags from runtime directories and preserve the caller's search list. Test both standalone Cargo and the rustup proxy with duplicate and empty entries, compiler search flags, external directories and multiple script directives.

A second checkout tree appeared at a missing target during restore. An inotify fixture installed a directory symlink before publication and an external file changed. Recheck the occupied tree under profile locks, including its parents, output links, removal conditions and existing target inputs. The same fixture now keeps the external file intact.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 285 unit tests, 318 Cargo tests and 40 fresh mount checks. Rust 1.89 passed the same counts.

## 2026-12-14 · Jato 0.22.102

A script that opened a target file without first probing its path could read and overwrite that file, yet the whole build treated it like Cargo comparing its own metadata. In six build and test cases the original value or appended bytes survived a target replacement. Restrict that exception to Cargo and invalidate both old whole-build recipes and their local history. All 30 target replacement cases across upgrades from 0.22.69 and 0.22.101 and a new cache matched Cargo. So did 18 in-place build, test and run checks.

A retry also deleted a script's external log between its first and second appends. Both `target/../` and a symlink under the target reproduced the loss. Open the target once, descend one directory at a time without following symlinks and unlink only the final name from that directory. Both original files survived each append after the fix.

An unchanged build had a separate way to overwrite an external file. Replace a generated directory with a link to the checkout after a build. Both the installed 0.22.69 and the first cleanup fix wrote the cached contents to the new destination. Plain Cargo kept the external file. Check each distinct parent once before recording or restoring outputs and skip replacement links. A full restore now keeps the external file in the parent-path, pre-existing link and changed link cases. A change to the manifest already left all three files alone.

A cached test passed when removing a fixture had originally failed but now succeeded. A build script made the same mistake in both directions. Keep attempted removals separate from the final state of a path and guard absence even if the old output would match. Check for a new file instead of replaying an earlier deletion. Invalidate the affected records, including previous test passes.

The same failed removal in a procedural macro changed the program it generated. With 0.22.101, six of eight small projects kept a stale pass or program. All eight now agree with clean Cargo, both with an older cache and with a new one. An archive builder checks its original archive when available. An empty target gets a separate record because removing a missing archive fails. The full suite also caught a lost restore of a nested Cargo build. Distinguish Cargo clearing its own diagnostic file by the executable making the call. A script using that same file name still depends on the outcome.

A successful first Cargo pass could leave an expected output missing or a script unrun. Only a debug log named the reason for the second pass. Both why reports and stderr now identify it. Report file removal time, count and worker count separately. Deduplicate paths before using the same bounded file workers as incremental recording.

Before adding the directory checks, forced one retry per edit in a private Git project, dev profile without incremental compilation or debug info. Checked the program after every pass. Four alternating pairs with 1,536 generated files on Btrfs, 64 logical CPUs, EPYC 9354, load 125–138, gave median combined check and cleanup times of 6.65 s before and 5.94 s after deduplication. With 1,024 files and load 94–96, four more pairs gave median cleanup of 140 ms serial and 110 ms with helpers, with individual times from 39 ms to 2.12 s. These are separate runs under varying contention.

Rust 1.89 caught a difference in how Cargo replaces a build script. It reads the old executable, removes it, links the new one and starts the script. The script's first access to the new file made Jato attribute the earlier read to a child. Keep the order of the replacement and the first child access, including observations reported after the link. A child reading the old file still rules out reuse.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 283 unit tests, 315 Cargo tests and 40 fresh mount checks. Rust 1.89 passed the same counts with its full rustup toolchain name. With the short name forced into the environment, plain Cargo itself omitted .rustc_info.json.

## 2026-12-13 · Jato 0.22.101

Changed PWD, OLDPWD, SHLVL, _, MAKEFLAGS, MFLAGS, CARGO_MAKEFLAGS and LD_LIBRARY_PATH separately in three private Git projects. Version 0.22.100 repeated a pass in all 24 cases. The new version and Cargo returned 101 in each case, with two attempts against the same targets and caches for direct, synchronous and parallel tests. Restore the caller’s wrapper before lookup and dispatch. Append the inherited library path literally. Retire earlier pass records.

Skip the Cargo host query when no runner can apply and the version query without bin paths. A process trace found no probes for a focused library test or run and one for an integration test with a binary path, down from two each. Compared optimized builds on a 64-processor x86_64 EPYC 9354 host, Linux 7.3.4, Btrfs and Rust 1.100.1. Used separate Git clones, targets and caches, a dev binary, library and integration test, incremental on, two jobs, three warmups and 20 alternating pairs for each command. With live tests at load 131–139, median milliseconds went from 89 to 66 for focused tests, 84 to 70 for runs and 92 to 79 for integration tests. With test replay at load 166–171 the medians went from 92 to 42, 75 to 41 and 63 to 52. Both versions launched directly 60 times in each comparison, with 40 test hits each in the second one. Integration improved in only 12 pairs per comparison.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 281 unit tests, 309 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.100

A compilation recipe could include a variable even though an edited direct compilation never received it. Separate caller values from Cargo controls in both kinds of plan. Share the watched-variable filter, guard caller overrides, and preserve explicit exports when reconstructing a program’s environment. Leave external settings and ambiguous controls to Cargo. Retire incompatible direct plans, bindings, execution records and results while keeping whole builds and compiler objects.

In four private Git projects with settings from the workspace, build script, Cargo home and parent directory, 0.22.99 returned success for twelve failing runs, tests and diagnostics. With those same targets and caches the fix caught all twelve, then accepted corrected edits. The candidate matched plain Cargo across 108 test and run observations with three sets of 15 names, covering first reads in edited code, script exports, shell overrides and configured defaults.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 281 unit tests, 306 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.99

Sort at least 1,024 distinct object keys in place before queuing for publication. The references in the local index can be visited in key order without changing manifests, accounting tags or cache keys. A link claimed under the writer already proved the object row was absent. Reuse that check. When a concurrent eviction removes 64 or more objects, index the missing keys and scan the staged files and outputs once each. Retain the first matching output and first available slot. Verify bytes and encoding on every retry.

Compared optimized binaries on a 64-processor x86_64 Btrfs host, Linux 7.3.4 and Rust 1.100.1. Alternated two private caches and Git projects. A build script generated 6,000 files and a binary used one of them. Edited the main program, built in the dev profile with two Cargo jobs and incremental off, and checked its output each time. After two warmups at load 107–116, 14 of 16 sample pairs had shorter publication holds. The median fell from 4.12 to 3.18 ms. Overall command time varied, with six faster pairs and medians of 294 and 290 ms.

On the same host at load 155–159, a separate optimized unit benchmark selected retry sources from 12,000 outputs and staged slots. After one warmup and ten alternating pairs per size, medians in microseconds for 1, 8, 128 and 4,096 missing digests went from 18, 114, 1,764 and 55,105 to 18, 120, 724 and 1,260. Both large batches improved in all ten pairs. This measures discovery alone. File reads, verification and writes are outside the benchmark.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 281 unit tests, 302 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.98

An ordinary run replayed a test that passed only under `JATO_CACHE_TESTS=0`. Four changes to visible settings produced false passes on both 0.22.69 and 0.22.97. A forced Cargo environment value could also turn replay back on inside the serial runner. Pass the caller's decision to that runner and skip executable hashing for test lookup, observation and result publication on forced runs. Keep the existing scheduling and output handling. Exclude private dispatch fields from both the child and the test key. Retire only previous test passes.

Kept a 0.22.69 cache and target in three isolated Git projects. Direct, serial and parallel tests each caught all four failures on both repeats, agreed with fresh Cargo and passed the unchanged control. On a separate test that checked 4,096 files, compared optimized binaries with a private cache and Git project each, dev profile, two Cargo jobs, incremental off, Rust 1.100.1, 64 logical CPUs, x86_64 Linux 7.3.4, Btrfs, load 137–141. After two warmups, the median of 16 alternating forced pairs fell from 204 to 78 ms. All 16 were faster. The forced runs stored zero passes, down from 18 including warmups. The first ordinary invocation now runs the test and records a pass, which served the next repeat.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 278 unit tests, 302 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.97

A source edit with five other checkouts in the shared cache opened up to three extra records just to keep them ready for a partial restore. Read the first record for the miss reason. Use the existing location hint to skip later exact lookups. Preserve every candidate for partial restores, which verify each record when they need it. A cleaned target with five newer checkout builds still reused its own library.

Compared optimized builds in two private caches, each with six Git worktrees of the same dev project, two Cargo jobs and incremental off. A build script probed 24,000 absent names, bringing the whole build to 24,553 inputs. After two warm-ups ran 18 alternating pairs of builds with the same deliberate source error. On x86_64 Linux, Btrfs, EPYC 9354 with 64 logical CPUs, Rust 1.100.1, load 141–145, median time to log the miss fell from 51.8 to 43.9 ms and total median from 252 to 231 ms. The prototype finished sooner in 14 pairs. Both binaries reported the error every time and produced the expected program with both checkout paths after the correction.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 278 unit tests, 300 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.96

After recording both crates in a Git workspace, added an include to the selected crate or its dependency. Warmed a direct check twice and then changed only the included bytes. In five locations, 0.22.69 and the eviction prototype passed all ten checks while a clean Cargo check failed each one. Both tools caught the two edits in ordinary source directories.

Collect one list of live inputs for upstream metadata and verdicts. A directory skipped during discovery can contain a compiler input. Accept an external target file only if it belongs to the generated files already protected by the plan. Advance the result epoch independently of plan and build records.

A metadata hit touched the very file whose identity indexed its digest. Keep the file intact and refresh only its sidecar. Expire the pair by the newer timestamp. Check and stage from one open file, checking the staged bytes on the first read and whenever verification is required.

In a private two-package Git project, damaged the shared metadata and verdict after a successful sibling hit. Three fresh worktrees rejected both results and compiled in turn. Publish portable results again when the compiler runs, even when both names still exist. After the fix the first worktree repaired both files and the next two hit.

The corrected prototype agreed with clean Cargo in all 12 cases. Repeating with caches populated by the earlier binary gave the same result.

Compared optimized binaries on Btrfs, x86_64 Linux, EPYC 9354 with 64 logical CPUs, Rust 1.100.1. Used one five-package Git workspace, separate dev targets and private caches, two Cargo jobs, no debug info or incremental state. Ran two warm-up pairs and 24 alternating pairs of direct file diagnostics per workload. Both binaries reused four 8.1 MB metadata files per check. Across edits to the last crate at load 142–146, median time fell from 170 to 127 ms. With no edits at load 144, median time fell from 20 to 10 ms and median logical reads from 32,539,857 to 23,400 bytes per process. An earlier prototype at load 155–163 had a higher edit median than the baseline (436 vs 372 ms), with the same 31 MiB reduction in reads on unchanged checks. Wall time varied widely.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 278 unit tests, 300 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.95

Keep the best 64 eviction candidates in a heap. The index visits entries in last-use and ID order, and protection can only raise the score. Once the next plain key cannot displace the worst retained candidate, stop before consulting more output lists. Tests cover exact ties, large tagged and legacy entries, the fresh cutoff and the 2,048-entry window.

Compared three optimized scans on x86_64 Linux, Btrfs, EPYC 9354 with 64 logical CPUs, load 126–131. Rotated all six orders over 24 rounds of 40 scans on each of seven synthetic indexes with 2,148 entries. All chose identical batches in order. For mixed entries spaced 250 ms apart the median fell from 124 to 13 µs per scan. With large entries spaced 25 ms apart it fell from 509 to 45 µs. With uniform costs and one timestamp it went from 72 to 64 µs. These are selection times only.

In a 198-package Git workspace with a private cache, dev profile, four jobs and incremental off, lowered the budget below the initial build size after the entries aged. Checked the executable after each of 12 edits and a build in an empty target. All matched. The final count was 278 evictions and the cache stayed within budget.

Kept the deferred-close limit at 64. In 144 private trim trials on the same host, increasing it to 1,024 reduced median writer time for 532 files but increased total time in packed storage. Then alternated limits on a Cargo project whose build script wrote 512 files per edit. For six large trims per limit and mode, median elapsed time rose from 621 to 853 ms in automatic storage and fell from 1,684 to 1,316 ms in packed storage. Sync time varied widely. Load ranged from 90 to 173 on copied caches and the median was 77–94 during repeated builds.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 276 unit tests, 298 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.94

A single ready notification on startup left a short reference query waiting. A failed load could produce an empty success. Accept the first ready status for the initial workspace and retain the extra guard for folders added to an existing backend. Reject unsuccessful analysis and retry replies across reloads. Tell the CLI where a queued request waits.

Exercised an immediate idle status, a busy server, a load failure and an in-flight reload with a local LSP fixture. With rust-analyzer 1.100.1, queried three real Git worktrees through one backend. Eight queries returned exactly the caller’s reference. The reported timeout from a larger workspace remains unattributed.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 274 unit tests, 298 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.93

Rank plans during decoding and remember all live metadata matches, even for a variant that loses. Preserve first-seen order when recovering plans by metadata digest. Compare complete encoded plans before copying a repository duplicate. Keep both candidates for a missing lock file.

Compared optimized snapshots on x86_64 Linux, Btrfs, 64 logical EPYC 9354 CPUs. For 64 targets with 16 variants and 400 metadata dependencies per plan, 12 alternating fresh-process pairs at load 131–159 reduced median peak memory from 79,188 to 45,550 KiB with early ranking. A separate 512-target run with one variant per target got slower. Repeated on the same warmed data at load 128–132 in 12 sets rotating all six orders. Median lookup for 64 targets was 81.7 ms originally, 57.7 with early ranking, 56.4 including duplicate filtering. For 512 targets the medians were 35.4, 34.8 and 28.8 ms. All selections agreed.

In a local 65-package Git workspace with separate dev targets and caches, two Cargo jobs and load 107–117, ran 12 alternating pairs of direct file diagnostics per case. Median command time fell from 55 to 48 ms after one revision and from 57 to 50 ms with leaf edits. After four rounds of edits to all libraries both took 19 ms. The lookup phase differed by at most 1 ms at the median. Both builds caught a broken edit.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 274 unit tests, 297 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.92

A checkout or target with spaces let Cargo keep an old binary after a backdated edit. Losing execute permission on a build-script helper also gave six false passes across build, check and test. Both new regression cases failed against the previous sources. Use the locked path for freshness checks only. Skip whole-build lookup and publication for these paths, including on the prepared execution route. Keep the record format and the relocation rules.

Checked three local Cargo projects with plain paths, a spaced external target and a spaced checkout. For each command the prototype accepted two passes, rejected the permission change and accepted the repair. Covered both whole-build settings and a failed target lock.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 272 unit tests, 297 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.91

Size decompression buffers to the one frame Jato writes. Still enforce each record limit and validate the decoded record. Streams with unknown size and multiple frames retain the original bound.

Compared optimized builds on x86_64 Linux, Btrfs, 64 logical EPYC 9354 CPUs. Four rejected worktree candidates with 600 inputs each reserved 256 MiB for 149,112 bytes. Now they reserve 149,112 bytes. Resident memory stayed near 6 MiB. In 12 alternating sets at load 105–106, median thread CPU for 160 decodes with key and pin checks fell from 15.7 to 9.0 ms. A separate trial found no further gain from reusing the decoder.

In a 17-package Git workspace with separate dev targets and caches, 13 test programs and pass replay off, eight paired first selections at load 101–110 took a median 275 and 360 ms. Across 12 alternating pairs per case, unchanged focused tests took 57 and 57 ms, edits to unrelated tests 83 and 77 ms. Both detected a failing leaf edit. No consistent command speedup.

Kept serial file removal after 144 private cache trims at load 112–168. Used 12 sets of one, two and four workers per layout and size, rotating all six orders. Build scripts produced 70 files of 1 MiB or 512 of 96 KiB. For 532 unlinks with automatic storage, four workers cut median unlink time from 836 to 418 ms but raised the writer hold from 1,168 to 1,293 ms. Packed holds rose from 62 to 74 ms. For 72 unlinks, holds rose from 897 to 1,120 ms with automatic storage and fell from 342 to 304 ms packed.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 272 unit tests, 294 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.90

A build script wrote a literal binary and a path list with the same bytes after marking. The cache stored the binary compressed. Both clean restores ran Cargo again because the reader tried to unmark compressed bytes. Decode and verify first, then apply each output’s encoding. Both repeats now hit and the program and files match.

A damaged object declared as 17 bytes was read for 8 MiB. An oversized compressed stream wrote 5,242,881 bytes for an expected 4,194,305. Limit reads of changing outputs and marked objects, use the remote size allowance for packed input, and reject excess expansion before writing it.

Reuse the bytes already inspected for opaque paths to check for an existing object or another copy in the batch. Feed those bytes directly to the packed encoder. Keep extent sharing and verify the cloned snapshot independently. Eight identical compiler outputs formerly staged eight copies. Now they stage one and retain independent modes and recovery after eviction.

Compared optimized prototypes on a 64-thread EPYC 9354, x86_64 Linux, Btrfs, separate Git project targets and caches, dev test builds with 32 modules, one job, incremental off, running every binary. In eight alternating pairs per storage mode at load 110–204, a procedural macro reread changed whitespace and emitted identical code. The library’s median staging time fell from 14 to under 1 ms with cloning (16 temporary copies to zero) and from 3 to 1 ms packed. Median command time fell from 249 to 238 ms with cloning and rose from 307 to 416 ms packed. There was no consistent end-to-end gain. With changed macro output, both versions staged both artifacts. A separate comparison at load 140–220 alternated 12 pairs each of ordinary edits, comment edits and clean restores per mode. Even comment edits changed both files. Every restored test saw the expected value.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 270 unit tests, 294 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.89

Keep just the key, checksum and selection summary for each current-format compiler plan when binding or selecting a test. Verify the whole stored record while reading, decode summaries outside the snapshot and fetch selected bodies by key. Check both checksum and decoded identity. Exercise corruption, legacy records and a writer replacing a plan under the same key with exactly the same summary.

Compared optimized prototypes before the directory fix on x86_64 Linux, Btrfs, 64 logical EPYC 9354 CPUs. With 800 synthetic plans totalling 17,385,798 bytes (40 libraries, 760 harnesses, 400 artifact dependencies each), 12 alternating process pairs at load 113–114 took a median 25.7 and 11.0 ms to identify 40 dependency manifests. Peak resident memory at the median fell from 43.2 to 26.9 MiB. Selecting one harness took 30.6 and 16.8 ms and used 41.9 and 25.3 MiB.

In a 17-package Git workspace, used separate dev targets and caches, 13 integration tests and pass replay disabled at load 108–125. Eight paired first selections had medians of 196 and 203 ms. In 12 alternating pairs per workload, unchanged medians were 51.7 and 46.7 ms, and medians after editing 12 unrelated harnesses were 51.1 and 53.6 ms. Neither build opened an unrelated source. The same leaf edit failed in both the reused and new stores. No consistent end-to-end speedup in the smaller workspace.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 265 unit tests, 293 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.88

In a two-package Git workspace, changed a directory entry without changing its name in six locations. Cargo found a new target with a deliberate compilation error in every case. Two repeats of a whole workspace check falsely passed in five cases on both 0.22.69 and 0.22.87. Two repeats of direct diagnostics on 0.22.87 falsely passed in four cases.

Carry the type from the directory read through nested reports and hash it with each retained name. Use the same representation for discovery, build scripts and cached tests. The new digest rejects older names-only observations. Advance both whole-build epochs, including the starting-build list.

The new target, build-script and cached pass regressions failed against the earlier candidate. With the fix, both a warm diagnostic and a warm workspace check rejected all six broken targets on both repeats. A script and a test using only the directory entry type also picked up the change.

Compared optimized releases on x86_64 Linux, Btrfs, EPYC 9354 with 64 logical CPUs. Used one Git checkout, separate private stores and targets, dev profile, one job, incremental off. Edited a library with 32 modules and a test directory with 1,024 unrelated files. Rotated all six orders of plain Cargo, 0.22.87 and the candidate. Built the test and verified its result after each edit. Across 12 warm edits at load 140–163, respective medians were 500, 851 and 1,038 ms. A 24-edit repeat at load 109–121 gave 289, 429 and 422 ms. Median user and system CPU were 199 and 244 ms before the change, 191 and 234 ms after it in the repeat. No consistent change to elapsed time from recording the type.

Retain the package and target identities from the observed Cargo metadata query in file fallbacks. Use the same verified list in direct checks and when deciding which files a full check covered. Explicit manifest paths still get a fresh query. Exercise a cold file fallback, a direct repeat, a forced check, an explicit manifest and a newly added failing test. After the addition, discovery runs before the fallback reuses the new list.

Compared optimized 0.22.87 and the prototype in two 65-package Git workspaces, Linux x86_64, Btrfs, 64 logical EPYC 9354 CPUs, load 154–174. Used private caches and targets, the dev profile and 12 alternating pairs per workload per workspace. Median times across 24 pairs went from 151 to 96 ms for `diag --check -p app src/lib.rs`, 18 to 15 ms for a direct file check and 18 to 18 ms for a direct package check. Both trials went from 24 to 37 verified list reuses, including the first direct check. Both binaries caught an added failing target.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 264 unit tests, 293 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.87

A file argument silently narrowed `diag --workspace` and `--all` to one package. Both warm direct checks and cold Cargo fallbacks missed a broken sibling. Separately, `--check` and `-p` returned success for a source no selected target compiled, while file-only checks exited 2 and still reported JSON success.

Keep the requested scope, use the same policy for inline tests on both paths and check named files against Cargo’s reported artifacts in package and forced checks. Derive JSON status and exit code together. Exclude unverified files from the count and retain a structured error and fallback reason when metadata fails. Exercised two isolated Git projects with cold and warm checks, mixed coverage, explicit packages, both workspace spellings, a malformed member and an unrelated source. Added integration tests including a module and a test-only error.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 264 unit tests, 290 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.86

On 0.22.84 a warm file diagnostic reported success twice after each of four invalid workspace changes. Cargo rejected the new wildcard member, malformed sibling manifest, missing sole target and duplicate name. Validate the selected plan against the package manifest and target root Cargo reports. Share discovery checks with focused tests and save one checksummed, bounded target list per diagnostic overlay. Reuse it after verifying the observed inputs, without taking the index writer. Exercised both direct refusals and normal fallbacks, corrupt inventories and an unused sibling edit.

Compared optimized 0.22.84 and the prototype on Linux x86_64, Btrfs, 64 logical EPYC 9354 CPUs, load 151–163. Two private 65-package Git workspaces, 12 alternating pairs per workload in each, separate targets and caches. Median package checks fell from 69 to 32 ms. Unchanged file checks rose from 28 to 35 ms and file edits from 177 to 211 ms. Median plan verification took 5–6 ms. The compiler phase varied widely. Neither opened unrelated source files. Both prototype runs reused the list on all 37 eligible calls and recovered from empty, truncated and altered records. A second 24-pair trial at load 127–142 found no consistent gain from serial verification. Kept the overlap with plan loading.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 264 unit tests, 288 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.85

Repeated a focused integration test after adding a broken wildcard member, breaking a sibling manifest, removing a sibling’s only target and adding a duplicate package name. The direct test passed twice in each case while Cargo rejected the workspace. An edit that broke a companion binary also returned compiler status 1 where Cargo returned 101.

Observe Cargo’s offline metadata query without dependencies before saving a focused test selection. Keep its manifest reads, probes, links and directory listings. Verify those observations again before using a binding or sharing discovery with another selection. Decline incomplete observations and outside manifests. Version the test bindings separately so compiler and build entries stay warm. The prototype agreed with Cargo across 11 cases in separate Git projects. Editing the contents of an unused sibling source kept the direct path.

Compared 0.22.84 with the prototype on a 17-package Git workspace on Linux x86_64, Btrfs, 64 logical EPYC 9354 CPUs. Used dev binaries with separate caches and targets, test replay off, alternating order after a workspace test build. Eight first selections had medians of 430 and 473 ms. Over 12 pairs per condition, unchanged repeats took 161 ms each and edits to twelve unrelated 512 KiB tests took 136 and 162 ms. Load rose from 111 to 142 and individual first selections ranged from 285 ms to 4.8 s. Both used the direct path on all 24 repeats and opened none of the unrelated files. Both cache generations caught a transitive library change.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 264 unit tests, 287 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.84

A custom compiler driver rejected a Cargo check. Jato 0.22.82 replaced the driver and passed in eight configurations including the workspace, its parent, Cargo home, an inline override and a separate configuration file. Reproduced the false pass in a focused test and in the Cargo fallback of a diagnostic on 0.22.83.

Resolve the wrapper in Cargo priority order, preserving empty values. Inspect only the preferred configuration file in each directory, share the bounded reader with direct diagnostics and runner selection, and let Cargo handle external overrides and uncertain configurations. Compare the executable with Jato by device and inode so a project’s unrelated program called jato still runs.

Compared the prototype with Cargo in 17 isolated Git projects per binary. Exit codes and driver markers agreed in all cases, including a relative path, a quoted key with an escape, both configuration filenames, environment precedence and a separate workspace wrapper. Exercised a single-use configuration pipe, warm focused tests, diagnostics with and without fallback, and an ordinary check in the regression suite.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 264 unit tests, 286 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.83

Added a checksummed summary to the compressed test compiler plan. Verify its index identity and compare a selected summary with its decoded plan. Keep the original decoder for older records. Follow externs and observed target dependencies from the requested test and all possible companion binaries through every candidate variant before ranking. Retain the names of omitted targets so a missing workspace plan still causes a fallback.

Measured development builds on Linux x86_64 Btrfs, EPYC 9354, 64 logical CPUs. In six alternating pairs of fresh test processes at load 128–139, a fixture with 40 libraries and 160 test targets, each with 240 artifact paths, took a median 798 to 15 ms to gather manifest evidence and 798 to 18 ms to select a test with no library edges. Median peak process RSS during selection fell from 21.4 to 17.3 MiB. For manifest collection it rose from 17.8 to 19.8 MiB. Stored bytes rose from 2,619,183 to 2,724,582.

Compared against 0.22.82 in a Git workspace with 17 packages, 13 integration tests, separate targets and caches, and pass replay off. Primed with the workspace tests, then ran 12 alternating pairs of a focused test per condition. At load 132–216 median elapsed time fell from 253 to 193 ms after rewriting twelve unrelated 512 KiB tests and from 186 to 152 ms with no edits. Neither version opened those files. Both old and new records detected the changed leaf after upgrading and the assertion failed with status 101. Individual times varied widely on this busy host.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 264 unit tests, 284 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.82

After a passing integration test, added a broken file in each automatic location in separate Git checkouts. Cargo rejected a new main, a binary in either layout and a new library. Previously all four repeated tests passed with pass replay disabled. Check names and file types in the selected package and carry the selection identity in the binding. Capture before handing control to the first runner, discard the binding on a second runner, and test a harness that adds its own binary in both runner modes. Cargo and Jato also agreed on the controls involving an unrelated test and a dependency’s binary.

A changed parent Cargo configuration let a direct diagnostic and a focused test report success. A Cargo home override, a missing compiler and a zero job count also escaped focused test validation. Include the ordered configuration locations and bytes, compiler overrides and relevant build variables in the direct checks. Leave explicit custom wrapper execution to Cargo. Repeated the six setting changes twice each in Git checkouts with pass replay disabled. All returned the same failure status as Cargo.

Raised the Rust version in a workspace library after a successful focused integration test and built once with the version check disabled. Ordinary Cargo rejected both repeats. Jato 0.22.81 passed both because the dependency plan changed under the same stem. The new selection records observed local package manifest digests. Check the packages in the selected dependency graph against them, delegating missing evidence to Cargo. Exercised a backdated manifest change as well as the two-package Git case.

A focused repeat opened a different harness’s changed source to rank plans. Keep the workspace names needed to reject unverified dependencies, leave other harnesses out of ranking and compare live files only for competing stems. Move the plans into execution instead of cloning them. The selected graph still checks its own sources and outputs. An inotify test verifies the untouched file and then asks for that test to show its new failure.

Compared development binaries on Linux x86_64 Btrfs, 64 logical CPUs, EPYC 9354. One Git package, 13 test targets, 12 alternating pairs per condition, test replay off. Rewrote twelve unrelated 512 KiB test files before each edited run and drained the writer’s own open events. In both trials Jato’s reads fell from 144 to zero. The ranking change alone reduced median elapsed time from 62.2 to 58.1 ms at load 58–61. With the dependency fix at load 130–134, the edited median moved from 129.6 to 137.1 ms and the unchanged median from 145.7 to 135.7 ms. No consistent wall-time improvement under contention.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 262 unit tests, 284 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.81

A second workspace member’s failing custom test harness disappeared on a quiet test by name. In a two-member workspace, Cargo ran both programs and failed. Jato ran the first one and passed, even with pass replay turned off. Repeated in a virtual workspace, with explicit default members and with a package at the workspace root. Require a single package before direct test dispatch or binding. Parse the nearest manifest as TOML and leave implicit member lists and alternate manifest paths to Cargo.

A passing `--features green` build of `--test dry-run` led to two false passes with default features, including when the initial command used `--no-run`. A subsequent `--test dry_run` also passed despite the missing target. In a Git fixture with test replay disabled, Cargo rejected all six requests. Installed 0.22.69 accepted all six. The new regression also failed on the initial candidate. Require a binding from Cargo before loading compiler plans. Keep test filters and harness arguments out of that key so focused repeats stay fast.

The same directory held dev and test programs with opposite debug-assertion settings. An explicit dev request ran the test program. Removing `--ignore-rust-version` bypassed Cargo’s version check. Invalid job counts, colors and repeated profiles could also run. Changed the binding epoch and kept the original Cargo options. A second fixture with `--test 'spec*'` let Cargo fail fast on the first executable. Fixing it still left the second failing. Jato skipped it on both repeats. Keep patterns out of single-target bindings.

Reproduced one remaining false pass on the revised candidate. After a manifest raised the Rust version, building with `--ignore-rust-version` refreshed a plan with the original executable name. Both default repeats ran despite Cargo refusing the crate. Compare the recorded selection’s workspace and package manifests, lockfile, toolchain and Cargo settings against the matched plan’s verified inputs. This needs no additional file reads when looking up a selection.

New entries have a producer tag and carry the correct eviction weight. A large generated result with at least 64 outputs could still inherit the small metadata weight of legacy whole builds. Restricted the estimate to untagged lists. Compared the same private cache contents before and after this change on x86_64 Linux, Btrfs, 64 logical CPUs on EPYC 9354. A Git dev build with two jobs failed intentionally after generating 70 one-MiB files. After the one-minute protection period, trimmed one entry from each copy. With automatic and packed storage, respectively, the old ranking freed 464,825 and 296,968 bytes by dropping the compiler result. The corrected ranking freed 73,404,003 and 73,406,313 bytes by dropping the generated result. Fixed the compile error and verified the program output in all four runs.

A workspace with five temporary directory defaults supplied by the caller recorded no diagnostic plans, even after a successful Cargo check. Reproduced in a Git workspace with two files. Only accept unforced overrides delivered unchanged to the compiler. Keep the names in a distinct plan version. Require current caller values before replay, leaving observed inputs subject to their original guards.

In a separate two-package Git workspace, alternated one-file and two-file selections in two worktrees. Each had its own target and changed the five caller-supplied temporary directory names together. On 0.22.80 all sixteen edited checks with Cargo fallback disabled exited 2 for missing plans. With the change, the first worktree needed one Cargo check and one Clippy run. The second could use those plans immediately. Both compilers checked all sixteen edits directly, accepting twelve and reporting the four deliberate type errors. Removing one override correctly stopped direct checking in both worktrees and both modes.

In a second Git fixture the first three runs changed the shell value twice. All three could launch the program without a second Cargo invocation. Removing the override delegated startup to Cargo, which supplied the configured default. A focused integration test also checked a new compile-time read after editing the source. Checked forced values at runtime as well.

After a target clean, five other worktrees could displace the local record from the four examined for a partial restore. Use the existing first-pin hint when no current target history applies. The complete manifest still checks every pin and input. Skip known foreign entries when verifying a live run. In six Git worktrees each program reported its own library path. Editing the first binary after setting its target aside changed the number of compilations requested from two of two to one. The Cargo regression also checks the path in all six checkouts.

The same verified build script could wait for the writer twice to forget and then replace a diagnostic lookup with its original bytes. Keep it when the location, recipe, manifest and relocated stdout all agree. Invalidate before a different restore or an actual run. A clean target at the same path, a changed input and an undo all produced the expected application output.

Compared optimized development snapshots before and after the change in two pairs, reversing their order. Each Git workspace had a binary and four libraries with build scripts. Dev profile, four jobs, incremental off, private caches, Linux x86_64, Btrfs, 64 logical CPUs on EPYC 9354, one-minute load 107 to 114. On four repeats per version, each with a new target at the same path and a changed application comment, the previous version took 9 or 10 writer leases and the new one took 2. Script updates went from 31 writes across four builds to zero. Elapsed times overlapped (201–352 ms before, 243–334 ms after). All 20 executions and direct diagnostics passed, including edits and reversions.

A compiler launcher changed from retaining descriptor 219 to closing it. Its inode, length and modification time stayed the same. Jato reused an earlier positive answer and two Cargo runs failed writing dependencies to the closed descriptor. Use the request's directory and PATH to locate programs for the probe key. Include change time and mode, give probes their own new key namespace and check for replacement during a probe. In a Git library and binary fixture the same three runs now printed the expected 0, 1 and 2. Their cumulative probe counts were 1, 2 and 2.

A burst of script bindings could evict every compiler probe. Retain the newest 64 within the same 4,096-row auxiliary table. A regression filled the table twice and checked the exact survivors. Identify the auxiliary write in the timing log.

Left a writer experiment out of the release. Overlapped 72 post-commit unlinks with an already due sync on private copies of the same 70 MiB build-script fixture. Eight alternating pairs per storage mode, development binaries on Linux x86_64 Btrfs, 64 logical CPUs, EPYC 9354, one-minute load 160 at start and 158 at finish. Median writer hold rose from 839 to 1,363 ms in automatic storage and from 1,661 to 1,994 ms in packed storage. Sync times varied widely across runs.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 262 unit tests, 277 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.80

A compiler can finish another session after a busy profile was checked. Match the session lock by device and inode against the files held by the sweep before removing a directory. Tests cover a new session, a replaced lock and an unlocked session without a corresponding lock file. An explicit sweep now counts each locked directory once, even if it exceeds both age and size limits.

For periodic cleanup let the next interval take over after 250 ms of reclamation at a crate boundary. Require progress first. Continue when the target filesystem is low on space or cannot report it. Tests forced the handoff with an immediate budget for both age and byte policies, compared remaining usage to a fresh walk and verified a later full sweep removed the balance. Low and unknown headroom kept a complete pass.

Compared dev binaries on a Git binary crate on x86_64 Linux, EPYC 9354 (64 logical CPUs), Btrfs, four alternating edits per version in private targets. With a one-second interval, zero reserve and 48 synthetic session directories of 96 files each (4 KiB per file, 9 MiB cap), median sweep time was 83 ms before and 93.5 ms after. Both removed 24 each time. At 576 files per directory and a 54 MiB cap (one-minute load 110 to 104), median sweep time fell from 5,872.5 to 2,279 ms and median wall time from 8,187 to 4,704.5 ms. The old pass removed 24 each time. The new one removed 1, 1, 1 and 4 before deferring, then an immediate full pass reached 24 remaining. This shifts work to later passes and a single removal can still take seconds.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 259 unit tests, 268 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.79

A one-unit edit took 101 seconds before Cargo started. The target report now separates input, selection, lock, prerequisite, output, cleanup and plan work. Give in-place workers a shared digest table like restore workers. A cold 1 MiB file under 128 names hashes once. A single wrong digest, changed mode or missing name still fails verification.

A procedural macro checked the session file during a live Cargo build on Linux with both stable Rust and nightly-2026-11-14. Both compilers held a flock and allowed an independent record lock. The sweeper used to check only the latter. Require both without waiting, reject replaced or non-regular files and keep both locks through removal. The regression holds shared and exclusive flocks over a finalized session and an old working session, then checks that release makes each reclaimable.

A byte-cap sweep used to measure every file in a crate again at deletion. Use the size already measured for a full removal. Check activity again under the reacquired profile lock and skip linked or refreshed directories. Log scanning and reclamation separately. In a private Git binary crate with 48 idle session directories containing 96 synthetic 4 KiB files each, five alternating dev edits per version reclaimed 24 sessions apiece. On a shared 64-core x86_64 Btrfs host at load 123–124, median sweep times were 2,236 ms on 0.22.74 and 3,364 ms with the scan changes. The latter spent a median 66 ms scanning and 3,249 ms on reclamation. Deletion dominates and varied widely across runs.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 255 unit tests, 268 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.78

The aggregate for entries republished within an hour of eviction mixed native tools, tests, saved state and Rust compilations. Comparing it with the compilation count gave an ambiguous rate. Record a producer byte after the local index’s list of complete digests, outside the entry key and remote payload. Count actual bytes freed when removing a reference. Publish counters in the reserved stamp header after commit and writer release. Preserve the aggregate keys.

Tests cover aborted evictions, old rows, multiple references to a shared object, duplicate publications, expired and consumed markers and a whole-build hit that leaves totals unchanged. In both automatic and packed storage, 0.22.74 read and pruned new tagged entries, and the new reader counted legacy evictions under unknown. A private Cargo binary rebuilt after eviction produced identical bytes but new keys. Its 14 library probes under rustc’s temporary raw-dylibs directory used different paths, so only the two compiler probes counted as repeats.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 251 unit tests, 268 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.77

The previous stamp writer could take an occupied slot if its owner had yet to publish any metadata or was invisible in another PID namespace. The test paused eight writers at the first instruction after claiming their slots. A ninth published over one of them. Claim only the unchanged even sequence observed during victim selection and order the claim before any payload stores. Ignore previous digest buckets and exercise eight concurrent versions of the same inode.

Check the writer before staging a replacement for an expired compiler session and once more before linking any public objects. A busy host with a competing writer can keep a verified, nonempty record for one more interval, at most ten minutes. A failed probe still permits renewal. No change to the compiler’s local state, the first save, ranked variants or immediate replacement.

Compared optimized 0.22.73 and the working binary, alternating four single-file edits of a Git binary crate in the dev profile with debug info off. The isolated caches had 90 ms writer pulses, an explicit busy threshold and a renewal interval adjusted to the previous save’s age. The 64-thread EPYC 9354 host had one-minute load 137–155. The four edits took eight writer acquisitions and 851 ms of aggregate writer wait on the baseline and four acquisitions and 321 ms on the candidate. Wall times varied from 0.80 to 1.88 s and 0.61 to 8.25 s respectively. This demonstrates less writer work. It does not establish faster edits. Both versions saved again at a zero interval, kept the next fresh session and produced the expected executable on every edit.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 250 unit tests, 268 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.76

Reproduced a second Cargo pass after a test included a nested release build’s dependency fingerprint as data. A manifest change enabled an optional dependency whose edited source looked older than its old library. Calling the previous API cost two passes. Calling a newly added function failed before the second pass could start. With no trustworthy starting markers, ask Cargo to recheck all selected units during the first pass. Keep the final verification and preserve the nested file for readers.

Ran the fixture with a private target and an explicit host triple under the nested target. Both tests now compile in one pass and pass when run directly. Six focused Cargo tests also covered the old and new APIs, a script reading another project’s fingerprint, a previously absent marker and the opt-out.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 247 unit tests, 268 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.75

In five private Git projects, checked a member from the root and asked for direct diagnostics by package and by file. Before the change all package checks passed. File checks selected the wrong root in four cases. Three had a spaced, quoted or dotted workspace declaration. The fourth had a sample workspace header inside a member description. All ten checks passed directly with the TOML fix. The root resolver also builds on non-Linux platforms, so the existing TOML dependency is now common.

The reports from a large workspace had the same fallback reason but conventional manifests. Keep local and sibling row counts, repository scope, rejected and expired rows, missing sibling files and index errors from the original lookup. Tests cover an empty lookup before a successful fallback, a plan under the wrong key and an expired plan. Discard a partial scan on cursor error.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 247 unit tests, 267 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.74

A repeated restore replaced the target history even when its bytes were identical. An existing file at the predictable temporary name disappeared during an update. Both regressions failed before the fix. Compare the bounded history with the new encoding and replace it atomically through a unique temporary file only on change. A return to an older selection still promotes its result.

Compared the optimized 0.22.72 binary and the candidate on one small Rust program in separate Git repositories, targets and caches. Built once from empty and alternated order across 41 warm builds per version. Checked the binary output after each build. All 82 repeats hit. History replacements went from 41 to zero. Median times were 41 and 36 ms, maxima 103 and 678 ms. This measures the write reduction. Wall time varied under load. Cargo dev, debug and incremental off, four jobs, rustc 1.100.1, Linux 7.3.4, Btrfs, EPYC 9354 with 64 logical CPUs, one-minute load 135–137.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 246 unit tests, 266 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.73

One shared-cache writer retired 64 entries and unlinked 1,399 files. After a contested lock acquisition, end optional capacity work at the first entry boundary with at least 64 files to unlink. Always meet the hard limit. Explicit collection runs to completion. Borrow rows during ranking, copy just the selected keys and stop reading once later fresh entries cannot enter the batch. Preserve the eviction order, including the 60-second boundary and ties.

In a private optimized index test on Btrfs (Linux 7.3.4, EPYC 9354, 64 logical CPUs, rustc 1.100.1, one-minute load 105–143), rotated six policies across eight rounds. Each trim started with 2,112 entries and retired 64 with 20 files each. The file threshold of 64 split 1,280 removals into 16 batches of 80. Compared with one original batch, the median longest hold fell from 796 to 92 ms. The median sum of holds and deferred closes rose from 808 to 1,247 ms. The extra cost is why the file threshold applies only when the writer actually encountered contention.

Also ran a Cargo project whose build script writes 128 files on each edit. After 22 builds each private cache held 2,857 objects. Lowered its limit below current usage, made 12 more edits and rebuilt in an empty target. Ran every binary and checked the hard limit after each subsequent build. With a competing writer, two trims reached the lower target across multiple publications. Without competition, each completed in one publication. Explicit GC left zero entries, objects and bytes in both cases.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 245 unit tests, 265 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.72

Keep up to 32,768 existing object rows from the missing-object check under the writer. When a variant or a saved compiler session retires in the same transaction, transfer each shared reference once. Apply remaining increments before capacity eviction. Count transfers and time individual writer phases in the existing shared counter slots, appending new counters after the old ones. Tests cover repeated retirement, a reversed clock, the buffer boundary and the last reference disappearing.

Compared optimized 0.22.70 and the change in separate Git checkouts, caches and targets. Each ran one cold build and 43 edits to a binary with 2,048 build-script outputs, alternating order. Ran the binary every time and checked that each final GC left zero objects, entries and bytes. Cargo dev, debug and incremental off, four jobs, rustc 1.100.1, Btrfs on Linux 7.3.4, EPYC 9354 with 64 logical CPUs, one-minute load 84–102.

Across 23 edits before replacement the median combined check and link time fell from 1,428 to 1,068 µs. Across 20 replacement edits it fell from 1,299 to 554 µs, with 2,069 transfers each. Median time holding the writer per build fell from 2.13 to 1.65 ms and from 3.92 to 2.10 ms respectively. Median wall times were mixed, 267 to 278 ms and 215 to 214 ms.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 243 unit tests, 265 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.71

A repeated test selection started from an earlier build after a manifest edit. Cargo now needed an optional dependency that it had already compiled in a different selection. Its changed source looked old. On 0.22.70 the test build ran Cargo twice when the API still matched. With a call to a newly added function it failed with status 101 before the final freshness check could ask Cargo to try again.

Use the same proof for the earlier selection as for the final check. Protect verified dep-info files actually in place. When Cargo itself opens an unverified marker for a newly selected unit, let it recheck that unit during selection. Keep the post-build verification and the opt-out. Existing records still have the same meaning.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 241 unit tests, 265 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.70

A test ran a shell helper under its target. Removing execute permission left the contents and mtime intact. Cargo failed with status 101. Jato 0.22.55 and 0.22.69 replayed the old pass. A different helper spelled out its workspace in its own text. Recording raw bytes but checking relocated text made every unchanged build miss.

Record permission bits from the initial file observation and carry them through each report. A second reproducer checks permissions directly from Rust metadata and a shell access check. Both now fail on the changed file. Distinguish programs from ordinary reads in the manifest and the verification memo. Check execution with effective credentials and compare raw digests. Keep the execution requirement when Cargo reads the same helper. A build can start from a record whose target helper has changed only if every script and compiler that needs it will run again. Direct plans carry execution guards or decline the check when a helper requires the original target.

The tests cover a cached pass, a chmod-only failure, restored permission, a fresh target, a populated target, direct diagnostics and another checkout with a different path length. A separate experiment with a space in the target path reached Cargo's own freshness check, which can accept the old script result. Use a fresh target for a permission-only change in that case.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 241 unit tests, 264 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.69

A build script wrote its workspace path into a target nested inside another target. The outer project included that text. Replacing the first workspace path with the second left a stale executable on 0.22.55 and the pre-fix test binary. Plain Cargo printed the expected changed value. A physical file stamp had remembered the inner build’s path substitution.

Keep raw stamps through staging and skip unknown expanded bytes after restore. Move physical stamps away from legacy buckets while retaining counters and maintenance hints. Share the same generated-input comparison in recording and validation, keyed by the raw digest, ordered root spellings and Cargo fingerprint eligibility. Separate literal binary data from marked input hashes. Require literal bytes when constructing direct plans. Retire recipes and direct plans that may contain ambiguous digests.

A second input replaced path-bearing text with the corresponding literal binary marker. Both independent Cargo reproducers now print the same changed value as a clean build. The target history follows the whole-build recipe version. Verified marked outputs can skip reading again only for the same file stamp, roots and encoding.

With two warm-up pairs and 30 alternating pairs of optimized Jato builds on an isolated Git workspace, median CPU time for a zero-write restore went from 62.25 to 56.14 ms with the marked-output memo. Median elapsed time rose from 87.39 to 98.92 ms. Tracing one of each showed 1,106 to 50 opens and 2,157 to 45 reads. Both repaired one changed output out of 1,666. The workload was `check --workspace --locked` in the dev profile with four jobs, Rust 1.100.1, 32 libraries, 64 shared inputs and 32 generated path files per library. The host ran Linux 7.3.4 on Btrfs with 64 logical EPYC 9354 CPUs and median one-minute load 101.51.

A structural test miss also wrote a ten-minute hint, so `JATO_TEST_BACKOFF=0` still skipped observation of identical arguments. A loopback test ran all four times with delays configured to 86400, 0, 0 and 86400 seconds. Observed runs went from one to three, and the first run wrote one reason instead of two.

A hardlink could be rewritten from `old` to `new` and backdated. Two failing tests showed adoption and staging still accepted the old digest. Require an exact stamp before adoption and verify a changed ctime on the open descriptor, including when the link count changed. Keep the session directory scan’s metadata, check up to 256 candidate objects per read transaction, and probe linked work products by digest before making private copies.

Before adding batched lookups, compared optimized builds with and without the hardlink fix over 12 alternating edit pairs after a cold build in each of two private Git clones. A 30-module library and its executable used the dev profile, 32 codegen units, three jobs and immediate saved-state renewal with whole builds off. All 26 programs printed the right value. Median library session recording changed from 193.5 to 179 ms and median total build time from 2.90 to 2.47 seconds on the same machine, at median one-minute loads of 118 and 119. Variation under load limits conclusions about elapsed time.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 240 unit tests, 260 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.68

A warm package diagnostic listed Cargo targets after loading plans. Start the query alongside a warm local lookup, joining before selection and preserving the original timeout. Skip it for direct file checks. Use the same typed package and target fields in file fallback and package selection. Test custom roots, missing fields, normalized name collisions, feature requirements and unknown target kinds.

On the 32-library Git workspace described below, compared debug executables on x86_64 Linux 7.3.4, Btrfs, 64 logical CPUs on EPYC 9354, Rust 1.100.1 dev profile, four jobs, median one-minute load 104. Eight alternating pairs after two warm-up pairs took 71.0 and 42.2 ms median for `diag --json --no-fallback -p crate02`, with child CPU 66.3 and 65.9 ms. With the source file alone, medians were 34.8 and 31.9 ms. Each run checked exactly the requested library.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 233 unit tests, 258 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.67

With only a library built, 0.22.55 reported success for a package and for the workspace despite a broken binary and a broken sibling member. Using `--all-targets` still missed both. Check the requested package and target set against Cargo's metadata, including the manifest and source path. Let Cargo decide unresolved feature requirements. Keep file-only diagnostics independent of this query.

Three checked binaries each produced zero bytes of metadata. A digest-only index recovered one of the three. Qualify empty metadata keys by target-relative path, require the path to match on rescue and give distinct targets a shared write batch. Also test identical bytes from another profile.

In two Git worktrees I changed only the other package's version and lockfile. A fresh Cargo fallback passed, but the next direct check still said no recorded CheckPlan. The refresh returned before looking up the metadata digest when the last ordinary variant was absent. Recover an unpinned, unexpired plan on an exact package and artifact match after verifying the compiler, environment, sources and guards. Only the workspace lockfile may differ on this path. A second direct check now succeeds. The field reports did not establish how often this case accounts for repeated fallback.

In one restore, share repeated guard checks and verify existing local plans before skipping their refresh. Compared debug binaries on Btrfs, x86_64 Linux 7.3.4, EPYC 9354, 64 logical CPUs, median one-minute load 116. Each of 32 libraries in a Git workspace had a build script reading the same directory and 256 files. Rust 1.100.1 dev profile, four jobs, `check --workspace --locked`, zero files restored. In 12 pairs alternating order after two warm-up pairs, median wall time went from 295 to 134 ms and child CPU from 196 to 131 ms. A traced pair made 30,038 and 11,768 statx calls. Each binary rejected a changed file and a new directory entry in a subsequent direct diagnostic.

On the same 32-library workspace with debug executables, listing targets for package coverage added time. Eight alternating pairs after two warm-up pairs at median load 79 took 41.4 and 81.4 ms median for `diag --json --no-fallback -p crate02`. With `crate02/src/lib.rs` they took 45.6 and 45.0 ms. All checks used the direct compiler path. Keep the verified coverage and measure how to reduce the extra cost.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 232 unit tests, 258 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.66

A publication test passed four staged objects to a manifest referencing three. The unused object was charged without an entry that could retire it. Filter staging by the manifest before placement. In local and remote publications, insert new objects with their first reference, update the live totals once per entry, and write the unique digest slice directly. Exercise duplicate saved files, raw and packed objects and retirement of shared references. No evidence links the extra staging case to a particular user's disk usage.

Compared debug binaries in four pairs of cold Git builds alternating order on Btrfs, x86_64 Linux 7.3.4, EPYC 9354 with 64 logical CPUs, one-minute load 104–119, Rust 1.100.1 dev profile, four jobs. The script generated 1,024 distinct files and one duplicate. Each build used a private cache and ran the binary in two targets. Across each build's publications, median combined insertion and linking time went from 5.11 to 4.30 ms. One sync alone took 2.72 seconds. These small changes cannot account for the variation in total time.

Repeated the 0.22.65 direct test comparison below with release executables for 0.22.64 and 0.22.65, new private targets and cache, the same machine, profile and repetitions, median load 81. Median wall time was 88.54 and 53.18 ms, CPU 77.45 and 45.34 ms. The traced pair still made 9,836 and 860 statx calls. All 30 used direct compilation, and both input changes still exposed the expected failure.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 232 unit tests, 256 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.65

Planted valid plans under wrong workspace and repository keys. Both diagnostics and direct tests accepted them. Reconstruct the exact index keys on load and on refresh. For direct tests, share repeated structural checks within one load, keep distinct guard kinds separate, and skip an identical repository copy only if the workspace has a lockfile. Avoid copying unrelated variants during updates below the retention limit.

Compared debug binaries with a 16-library Git workspace on Btrfs, x86_64 Linux 7.3.4, 64 logical CPUs on EPYC 9354, median one-minute load 92, Rust 1.100.1 dev profile, four jobs. Each build script read one shared directory and 256 files. After a workspace test build, ran `jato test --locked -p crate02 --lib` with test result reuse off. In 12 pairs alternating order after two warm-up pairs, median wall time fell from 222 to 124 ms and child CPU time from 207 to 115 ms. A traced pair made 9,836 and 860 statx calls. All 30 runs took the direct path. A new directory entry and a change to file contents each triggered the expected failing assertion, and restoring the inputs cleared it.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 231 unit tests, 256 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.64

Reproduced two automatic sweep bugs with real builds. Jato's own profile locks made idle directories look busy. A busy writer prevented recording a completed sweep, so warm hits kept scanning the same target. Release the profile locks after verification and recording, retain the target lock and have the sweep try its own locks. Remember pending usage and its original time in the bounded stamp cache. Ignore expired or future hints. A hint affects accounting only.

Compared debug binaries in eight private Git workspaces on x86_64 Linux 7.3.4, Btrfs, EPYC 9354 with 64 logical CPUs, one-minute load 110–165, Rust 1.100.1 dev profile, four jobs. Each target held 120 idle crate directories and 4,800 empty objects. Held the private index writer for three of five consecutive whole restores. All 40 restored programs returned the expected result. In four traced runs in ABBA order, the two repeated hits under contention each made 7,097 statx, newfstatat and getdents64 calls combined before and 930 after. The next hit published usage in 931 calls instead of 7,099. Both needed 927 thereafter. In four untraced runs in BAAB order the repeated sweeps took 46–751 ms before and under 1 ms after. The first scan still runs.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 230 unit tests, 256 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.63

Reproduced a shared target returning the wrong library after switching Git worktrees and package selections. On nightly 2026-11-14, both Cargo and Jato 0.22.61 treated the newer artifact from the other checkout as fresh. With different APIs the consumer failed with E0425. With matching APIs the build succeeded and printed 1 instead of 2.

Remember the workspace at the target and mark a switch before the next build can write anything. Keep checking after failed and partial builds. Use a separate key for shared non-test builds and let Cargo start from an ordinary record only after checking its recipe and excluding inherited target files. Preserve the plain Cargo contention test and its forced retry. Exercise a failed consumer, older sources, a target requiring escaping and compiler-only caching. Cover both a whole script hit and the nested C compiler hit with script reuse disabled.

Formatting and Clippy passed. Local default, kernel-only and packed runs with the pinned nightly and mold each passed 230 unit tests, 254 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.62

Save each build script's diagnostic lookup in the transaction that publishes the script, including duplicate publications. On hits and invalidations, let the update join a waiting plan refresh. Keep the 16-request and 1 MiB bounds, wait for completion before returning, and retry each request separately on a failed batch. A second invalidation of an empty lookup does no work.

Compared debug binaries of 0.22.61 and the candidate in alternating order reversed for the second pair. On x86_64 Linux 7.3.4, Btrfs, 64 logical CPUs on EPYC 9354, one-minute load 83–93, Rust 1.100.1 dev profile, eight jobs, each Git workspace built an app with eight libraries and eight scripts. Private caches and targets, near restores off. Cold builds used 38 writer leases before and 30 after. Editing all eight script inputs used 33 and 33 leases before, 23 and 25 after. In a second worktree, held the private writer until all eight script hits arrived. Their lookup updates used eight writes before and one after in both pairs. All 12 binaries produced the expected value and all 12 direct library diagnostics passed. Elapsed times varied with host load.

Formatting and Clippy passed. Local default, kernel-only and packed runs with nightly and mold each passed 228 unit tests, 252 Cargo tests and 40 fresh mount checks.

## 2026-12-13 · Jato 0.22.61

A plain direct diagnostic and a library test both passed after edits that failed in clean Cargo. The new code read `CARGO_PRIMARY_PACKAGE`, which the earlier compilation had never used. Make the current package selection part of the direct compiler environment and cache identity. Retain explicit build script values and leave ambiguous script plans to Cargo. In three private projects, both direct file and package checks now report Cargo's E0308. Three failing edited tests agreed with Cargo on status and value, including a conflicting shell setting and a script override.

Checking the same library as a dependency can change its public constants. Require a separate metadata result for that role, then reuse it across edits and worktrees. A configured marker also reached dependencies under Cargo. Reproduced the missed E0308 with both a default and a forced value. Defer these configurations and includes to Cargo.

Share script input observations while loading diagnostic plans for one workspace. Keep separate checks for listings, existence and symlink destinations. Verify directory traversal before sharing relative paths. Cap the tables at 4,096 guard names and 256 verified or rejected prefixes, with 1 MiB for their names together. Check uncached inputs in full.

On x86_64 Linux 7.3.4, Btrfs, 64 logical CPUs on EPYC 9354, one-minute load 90, Rust 1.100.1 dev profile, ran a direct leaf diagnostic in a 32-library Git workspace. Each script read 256 common files. Alternated optimized 0.22.60 and candidate builds against the same warm private cache and target for each path spelling. After two warm-ups, 12 pairs gave median wall times of 32.2 and 11.8 ms for relative paths and 37.1 and 14.1 ms for absolute paths. A separate trace counted 9,259 and 612 `statx` calls on the relative case. Both versions refused direct checks after a file changed or a new directory entry appeared.

After the upgrade, all 12 repeat runs against six retained targets and caches rejected earlier false passes. Checked default and forced Cargo configuration with and without an ambient value. Normal diagnostics matched clean Cargo in all four and in the unconfigured control. Local default, kernel-only and packed runs with nightly and mold each passed 227 unit tests, 252 Cargo tests and 40 fresh mount checks. Formatting and Clippy passed.

## 2026-12-13 · Jato 0.22.60

A direct Clippy check under `--no-deps` dropped Cargo's primary package marker. An edit outside a Serde derive module then triggered unstable fingerprints in `shallow_lint_levels_on`. The retry could silently skip lints. Carry the marker through compiler keys and direct plans, require primary plans for selected targets and use the caller's lint flags. Cargo also skipped a denied lint after switching from a package to its previously unlinted dependency. Recheck unverified Clippy records on Linux for these selections.

In a private dev project with 16 derives, nightly 5f4effd57, eight compiler threads and mold, alternated Clippy and direct diagnostics three times. Both binary and harness crashed on every cycle with 0.22.58. With 0.22.60 neither crashed, and a separate edit with a boolean comparison produced the warning on every cycle. All nine combinations of prior and requested default, allow and deny settings agreed with clean Cargo on Rust 1.100.1.

## 2026-12-13 · Jato 0.22.59

An unrelated target appeared when a metadata key pointed to another plan. Verify the embedded compiler mode and metadata digest on every such lookup. Skip hashing fresh artifacts when the workspace plan already passes. Group independent refreshes, flush before reusing a metadata key and retry each crate separately on transaction failure. Avoid copying unused keys and decoding variants below the trimming threshold.

Tested optimized 0.22.58 and 0.22.59 with Rust 1.100.1 on a 64-CPU x86_64 EPYC 9354 running Linux 7.3.4 and Btrfs at one-minute load 93. Used separate Git workspaces, targets and caches. After each of three edits to workspace metadata, `jato diag --check --workspace --json` refreshed all 24 independent dev libraries. Plan transactions fell from 24 to two on every run. Elapsed times overlapped (100–135 ms and 121–133 ms). All six subsequent leaf checks ran directly.

## 2026-12-13 · Jato 0.22.58

Two slow diagnostics left only a Cargo miss. Keep the decision in the workspace report and carry it to supervised Cargo target reports. Include phase timings and the number of incremental retries. A direct check leaves the last target build intact.

Wait on compiler exit using the same Linux process descriptors as tests and the watcher. Preserve the soft notice, hard deadline, exit status and fallback on hosts without process descriptors. Read the two cache history notes for `why` in one snapshot without sampling compiler permits, probing clones or inspecting other targets.

On a 64-CPU x86_64 EPYC 9354 running Linux 7.3.4 and Btrfs at one-minute load 85, alternated optimized 0.22.57 and 0.22.58 on separate one-library Git projects and private caches. Rust 1.100.1 dev profile, one warm-up pair then 12 edits creating E0308 and 12 fixes each. Median direct diagnostic time went from 52.4 to 46.7 ms on errors and 37.6 to 31.1 ms on fixes. Five runs of `bench/feedback.py` with 0.22.58 gave medians of 81.3 ms to a diagnostic and 18.1 ms to a green workspace.

## 2026-12-13 · Jato 0.22.57

Wait for both incremental probes before reading their headers or releasing their files. Reject a cached mark if its header length disagrees with rustc's. When another writer owns the index, use the verified mark immediately and leave the next command to probe again. A separate regression showed that publication could backdate a new entry by its entire writer wait. Sample the clock after admission.

Compared three pairs of one-library Git projects with isolated caches and targets. Alternated the starting version. On x86_64 Linux 7.3.4, Btrfs, 64 logical CPUs, Rust 1.100.1, dev profile, one-minute load 123 to 156, ran `check --all-targets` and three module edits with `diag --no-fallback`. Held each private writer for up to four seconds on the first edit. All checks ran directly. Published 0.22.56 waited 3.85 to 3.98 seconds for the writer. The new build finished while the lock was held in 1.371, 0.366 and 0.422 seconds. The second edit paid for probing again and saved the answer in all three runs. The third required no index writes. This measures an induced wait on a small project.

## 2026-12-13 · Jato 0.22.56

The counter for a populated target going back to Cargo used shared memory. The counter for the reason took the index writer before Cargo could start. Move the remaining handoff, direct test, slow diagnostic and scratch expiry counts into the reserved header space. Keep the previous slot offsets and include the older index totals. At compiler shutdown, skip a batch of last-use times when the writer is busy. Keep required run markers and counters together.

Tested a one-crate Git project on x86_64 Linux 7.3.4, 64 logical CPUs, Btrfs, Rust 1.100.1, dev profile, one-minute load 118 to 129. Used separate caches and targets, built once, edited with `JATO_RECORD_EDITS=0` and repeated the unchanged build twice per binary. Held each private index writer for up to five seconds per repeat. Published 0.22.55 waited 4.99 and 4.98 seconds on bookkeeping. The development build returned in 115 and 67 milliseconds with the writer still held. Checked the program output every time. This isolates a queue wait. Publishing new results still takes the writer.

In a second Git project, reused the same cache and target across the upgrade. All 493 inputs matched on the first upgraded build. Verified that the program printed 42 before the edit and 43 after it, and that statistics included events from both versions. Ran one library test with a new feature per version. The fallback to Cargo took one bookkeeping transaction on 0.22.55 and none on the development build.

The populated-target probe could put a decoded record in the lookup cache without checking that it belonged to the command. Verify the key first, pass the decoded record through script and output checks, and distinguish a missing entry from an unreadable record or a build with no compiler units.

## 2026-12-12 · Jato 0.22.55

One shared sweep of 48 targets took 461 seconds. Samples showed both filesystem transaction waits and waits on the index writer. Each target waited separately to record its remaining usage while its profile and target locks were still held. Resolve target keys before taking the writer. Release each target before publishing up to 64 measurements together, check the old row before replacing it and run expiry once per batch. A preview makes no usage writes.

An ordinary build waited 167 seconds to report target usage, then held the writer for 44 milliseconds. Include usage in the same transaction as required bookkeeping. When just recency or usage remains, try the writer once. The regression for a pending run marker, counter and measurement first counted two transactions, now one.

In a paired check on the same Linux host and toolchain described below, a wrapper held Cargo at exit while a separate process took the private index writer for up to five seconds. Used a tiny Git project, dev profile, forced cleanup due and disabled whole builds. The first check and its unchanged repeat on 0.22.54 waited 4.91 and 4.84 seconds for the writer. Both development checks returned before unlock with `maintenance_busy=true`. A third check recorded usage after contention cleared. The built program printed 42 every time. One-minute load ranged from 231 to 247.

In one paired run on x86_64 Linux 7.3.4, 64 logical CPUs, Btrfs and Rust 1.100.1, built a dev binary into nine targets per version in a Git project with private caches. Added one old session per target and held the ninth profile lock. While the index writer was occupied, the published 0.22.54 removed one old session and left seven other profiles available. The development build removed all eight eligible sessions and released all eight profiles. After releasing the writer, counted eight usage transactions and one respectively. All programs still printed the expected value. One-minute load was 195 to 201. This checks progress under contention. The shared sweep has not been repeated.

The preview found eligible state under targets whose programs were still running. Protecting those targets with locks also delayed new builds. Accept repeated `--exclude-target DIR` options to leave exact targets out of incremental cleanup for one invocation. Resolve aliases before the walk and report exclusions separately from busy targets.

One orphaned-output test hit its eight-second deadline for the whole suite. Four isolated repeats passed. Delaying just the following binary by nine seconds reproduced the timeout. Check with `waitid` that the pipe holder is still alive when the suite returns, keeping a separate thirty-second watchdog for hangs. The same delayed fixture passed. The original delay was not localized.

## 2026-12-12 · Jato 0.22.54

After an edit, a diagnostic handed back to Cargo still failed on a missing include. Plain Cargo failed on that target too and passed on a clean one. The build script’s output path was still in its stdout. Moving aside just the script run marker made Cargo regenerate the file.

The other reproduction was a check followed by a check of the binaries. Jato accepted 30 of 31 outputs from the first command and Cargo reused the script run despite the missing file. Both cases failed before the change and passed afterward. Also exercised a test build after the checks.

When an earlier command in this target has lost an observed script output, recheck the script under the profile lock. Require an exact match for its recorded run marker, scoped to the same Cargo profile and unit. Leave changed markers, links and unrelated files alone. Cargo owns the rerun.

A library included two generated files and checked the lengths of `OUT_DIR` and a build script’s exported path. After one generated file disappeared, the direct compiler received a temporary directory. Its diagnostic failed with E0080 and its test exited 101. Clean Cargo passed both. Present the verified inputs in a private mount at the original directory. Both commands then passed without writing the missing file into the live target. With mounts disabled the test used Cargo and the diagnostic with fallback disabled exited 2.

An edit that added an include of a third generated file exposed a second problem. The private directory hid that file. The test failed and the diagnostic reported missing metadata, although clean Cargo passed. Check the names once per directory after every compilation that uses it has supplied its inputs. Leave the build to Cargo if any entry would be hidden.

A cold worktree has no directory on which to mount those files. Exercise the same failing test with an edit to an upstream crate in two ways. A checked-in input keeps the direct path. An absolute generated path needs Cargo. Both must run the edited binary and report its actual output.

On the first Git restore in a workspace, Jato queued twice for the index writer to record that it found no legacy plans. Check the repository prefix before taking the migration lock. Leave an empty lookup read-only for both the workspace and the repository. A legacy plan arriving later can still migrate. A restore that actually adopts another checkout’s plans still writes them.

On a 64-thread x86_64 Linux 7.3.4 Btrfs host with Rust 1.100.1, ran a dev package with a binary and library through build, check, Clippy and a library test in two Git worktrees. Used a fresh private cache per command and debug wrapper, one cold build and four repeats. Held the writer for up to seven seconds on the first three repeats. The first same-checkout build, check and Clippy hits on the earlier prototype returned in 10.701, 9.591 and 11.487 seconds at load 183–207. The candidate returned while the lock was held in 0.056, 0.075 and 0.070 seconds at load 171–191. The library test used the direct path in both runs. All four first restores in the second worktree still waited for actual plan or test publication.

In two Git worktrees, 0.22.53 printed the first checkout’s path lengths in the second. A program using the length of `OUT_DIR` printed 132 where clean Cargo printed 137. A caller’s variable gave 86 instead of 91. The regression failed six comparisons across checkout and target changes. Keep each observed compiler environment value tied to any root replaced when storing it. The new results matched Cargo. An assertion introduced by an edit passed twice locally and correctly failed with E0080 in the other checkout for each variable.

A crate including generated code through an absolute `OUT_DIR` and one that also folds the directory’s length can leave identical dep-info. Recompile the consumer when that location changes. Exercise a fresh restore at the same location and keep the cross-checkout cases for relative includes. Bind local direct diagnostics, metadata and compiled tests to the workspace and target when the depfile contains an environment path. Retire earlier unit, whole-build and direct records.

A whole build could disappear from its own checkout even with ample cache space. Raise the allowance for large builds pinned to their checkout from eight to sixteen when their extra bytes fit the existing per-command budget. Record a location hint in the stamp cache under a separate device tag. Skip older incompatible manifests during exact lookup. Keep the first four available for partial restores and verify every candidate for a hit.

On x86_64 Linux 7.3.4 with 64 logical CPUs, Btrfs and Rust 1.100.1, built a dev binary that prints its checkout and a shared 514 MiB sparse file. Rotated twice through twelve Git worktrees with one private 8 GiB cache per debug wrapper. The control at load 156–175 trimmed four records and restored eight complete builds on return. At load 209–235 the candidate trimmed none and restored all twelve. No capacity evictions. Final artifact totals were 598,137,413 and 598,138,695 bytes. All 48 binaries printed the correct checkout. A separate control rotation in paths with spaces left the twelve repeat builds to Cargo. A follow-up rotation at load 192–202 restored all twelve on return. Each program printed its own checkout.

A standalone `jato rustc -vV` missed in a private cache and queued behind another publisher. On a 64-thread x86_64 Linux 7.3.4 host with Btrfs and Rust 1.100.1, I ran the debug wrapper once cold and three times again, holding the writer on the first and last call. With a four-second release deadline the original cold query waited 3.13 seconds for publication and returned after 6.45 seconds. The new cold query returned in 0.83 seconds while the writer was still held, stored on the next call and hit twice. Load averages at the two trials were 227 and 188. Each answer matched rustc. The imposed lock tests progress under contention.

Try the writer after a standalone version miss and again when publishing. If it is busy, give the caller rustc's answer and skip the store. Leave the periodic stray scan for a later build. A second test brings in a writer between the lookup and publication, checks that no partial result or reason was saved and retries after release.

Two hours after a simulated last use, explicit gc in a one-package checkout kept 7,260,424 bytes of direct-test staging files and 2,869 bytes of diagnostic staging files. The next acquisition discards both. Reclaim those paths under the overlay lock after the idle grace period. Automatic pruning takes at most one extra overlay per pass, oldest first. The same exercise then cleared both staging areas, kept the incremental and cached files and passed diagnostics and tests on reuse and after another edit. The counts are file lengths. Links and clones can share storage.

The watch test read a partial log line under load. Wait for the terminating newline before checking the process ID and argument. Exercise a partial second line explicitly.

Formatting, Clippy, installer and benchmark checks passed. The focused cases passed on Rust 1.89. With the pinned nightly and upstream mold, the default, kernel-only and packed suites each passed 209 unit tests, 238 Cargo tests and the mount check in 40 fresh processes.

## 2026-12-12 · Jato 0.22.53

In a pair of Git worktrees a Rust test compared `env!("CARGO_MANIFEST_DIR")` with its working directory. In the executable the name ran straight into the word `called`. Both 0.22.48 and 0.22.52 reported a pass in the second worktree, where the same executable exited 101 when run directly. Match literal root bytes in binary output, keeping directory boundaries for text. The candidate repaired both populated test targets.

A portable executable can also inspect its directory without opening a file. Key passing runs on the actual process paths and strings. In five small Cargo projects checked four times each, the candidate and a direct invocation agreed on all 20 outcomes, including eight expected failures. Retire the earlier result and plan formats.

Folding `env!("CARGO_MANIFEST_DIR").len()` left no literal path in the program. In the second checkout the program printed 94 where Cargo printed 99, and both a whole check and a shared diagnostic verdict missed E0080. Keep compilations that record a local manifest location in their dep-info in that checkout. Read each direct diagnostic depfile once, using it for coverage, metadata and verdicts. The repaired check, both diagnostics including a dependency introduced by an edit, the test and the program agreed with Cargo.

A sibling plan for a worktree with spaces reached the direct compiler launcher with unexpanded path markers. Let Cargo handle a workspace or target that needs escaping.
In a 96-package Git project, ran workspace checks, a build, Clippy and tests with backdated fixture edits in a clone and a linked worktree whose path contained a space. All nine comparisons with direct executions agreed, including the return to the clone.

In a single-target Rust test with pass replay off, added an include in an edit. Redirecting a symlink or changing an external file left the old test executable in use on 0.22.48. Both runs returned 0 instead of 101. A direct diagnostic also missed E0080 after a symlink moved. Keep canonical names for coverage, decline indirect paths for direct caches and require the complete set of workspace inputs before saving a direct test compilation.

A report showed 322 seconds after lookup with 0 of 9,938 files to replace. Separate replay or executable preparation, the incremental sweep and the index update in the target report. Combine target usage and eviction recency on a whole hit and skip that transaction if the index writer is busy. Preserve the counters and records of real runs.

On x86_64 Linux 7.3.4 with 64 logical CPUs, Btrfs, Rust 1.100.1 and load 178–207, used debug builds on a one-package dev project with a private target and cache, forcing a sweep on every hit. Held byte zero of the index writer lock for up to three seconds. Both initial hits waited until release to record target usage. With the change both hits returned while the lock remained held. Each ran the right program. An uncontended follow-up recorded usage again. This reproduces a wait mechanism. The original report lacked the phase timings to assign its delay.

A loaded build spent 9.75 seconds waiting to write a build note that took 105 microseconds. Record it alongside the result or the reason for skipping storage. On x86_64 Linux 7.3.4, 64 logical CPUs, Btrfs, Rust 1.100.1 and load 185–197, alternated debug builds of Jato before and after the change. Ran each twice on a dev target populated by Cargo and on a script rewriting an input it read. The separate note transaction disappeared in all four candidate runs and the explanations survived.

A warm diagnostic on a 96-package workspace made 6,144 probes for alternate module paths. Each local plan had a second copy indexed by repository. Skip the duplicate when the complete encoded records match and the lockfile is readable. Exercise a missing lockfile where only the repository copy qualifies. Defer classification of unresolved dependencies until needed and rank output availability only for competing plans.

On 64 logical CPUs, x86_64 Linux 7.3.4, Btrfs, rustc 1.100.1 and load 218–254, alternated 64 pairs of optimized `diag --no-fallback --json` runs per file after a workspace check in a private Git clone. For a leaf, separate traces counted 10,372 and 6,724 statx calls on 0.22.52 and the diagnostic change alone, before the plan version changed. Median times were 66.6 and 54.9 ms. For a library with 94 dependencies the counts were 13,568 and 9,920, and medians 85.4 and 68.6 ms. The leaf's 95th percentile rose from 82.6 to 89.4 ms. Both builds reported E0425 after an edit and passed after repair.

Each local mode passed 202 unit tests, 234 Cargo integration tests and the mount test in 40 fresh processes. Formatting, Clippy, the installer and the benchmark checks passed.

## 2026-12-12 · Jato 0.22.52

A Clippy report had 34 slow diagnostic plan writes among 38 slow writer operations. Reproduced a burst in which the seventeenth request and every request after it queued separately. Overflow now forms additional batches with the same limit of 16 units and 1 MiB per transaction. Checked both limits and independent retries after a failed combined write.

On a 64-thread x86_64 Linux host with Btrfs, Rust 1.100.1 and load 118–119, ran four dev builds at 36 jobs in a Git workspace with 36 libraries and one executable. Primed each private cache with compiler results and held its writer until all 36 library plans were ready in a fresh target. The two 0.22.51 runs made 22 plan writes each. The two intervening candidate runs made four each. All programs computed the right sum. The imposed wait precludes a speed comparison.

On systems with room for at least 1,024 descriptors, keep up to 64 unlinked files open until after releasing the writer. Checked the 32, 256 and 1,024 descriptor cases and verified that a replacement at the same name survives. Four private cache trims each evicted 40 entries and unlinked 191 objects. The candidate deferred 64 closes per trim. Ran the existing programs, rebuilt in empty targets and verified each program again.

The target report records the longest writer wait and hold separately. Compared both with a private trace. A check with whole builds disabled left the previous build’s report in place. Supervised checks now take the target lock and produce their own report.

Each local mode passed 199 unit tests, 226 Cargo integration tests and the mount test in 40 fresh processes. Formatting, Clippy, the installer and the benchmark checks passed.

## 2026-12-12 · Jato 0.22.51

On Btrfs, even a sequence of read-only hits could repeatedly flush the 20 KiB lock header. A normal last close with pending database pages leaves the lock file intact. After both mutexes have been destroyed under exclusive locks, mark that file with the current boot ID in spare alignment bytes. The next exclusive opener clears the hint before initializing the mutexes. Database recovery and page syncs are unchanged.

Traced full header flushes on creation, after a writer exited before or after commit, after a previous-version close and after changes to the hint, header or file size. The following orderly reopens used asynchronous writeback. Eight rounds of interrupted writers and four mixed-version runs of six writers and four readers with 100 transactions each preserved the committed values.

On x86_64 Linux with 64 logical CPUs, Btrfs, rustc 1.100.1 and load 121–149, alternated 96 pairs of warm dev builds for the binary in the 96-package workspace using two private copies of its cache. All 192 restored and ran correctly. Median elapsed time was 225 ms on the .50 candidate and 167 ms with the lock change. Runs over one second fell from 13 to 3. These runs started with pending database pages and no other cache users.

Each local test mode passed 199 unit tests, 225 Cargo tests and 40 fresh processes exercising mounts after worker threads joined. Also checked formatting, Clippy, the installer, the benchmarks and the focused MDBX tests on Rust 1.89.

## 2026-12-12 · Jato 0.22.50

An edit that added `env!` or `option_env!` failed a direct check for each of three sources. Cargo passed all six cases. Forward ordinary caller variables, hash them for each direct result and record observed workspace settings and build-script exports. Keep an existing read on a dependency guarded when an unforced default changes.

A warm program printed the configuration default after its caller supplied a new value. The corresponding test failed. Both now observe the override and the return to the default. Verified a force setting and a conflicting build-script export. A sibling checkout rebuilt an edited test dependency after just the caller’s environment changed.

Upgrading a plain crate from 0.22.49 kept its direct check available. Two more crates, one with workspace settings and one with a build script, needed one observed compilation each. Their next direct checks passed with the existing target and cache.

Cargo 1.89 wrote the same three leaf input paths in different orders after switching caches. Jato correctly skipped removing the changed fingerprint, then ran Cargo twice. On a populated target without a verified start, ask Cargo to recheck that unit when it opens the file. Preserve the observed read for final verification and let scripts see the real file. Six consecutive backdated edits on 1.89 took one pass each with this change. Ran each resulting executable.

On x86_64 Linux with 64 logical CPUs, Btrfs, rustc 1.100.1 and load 101–106, alternated the original and revised candidates in a 96-package Git workspace. With fresh caches and one populated dev target, the integration test took 2, 1, 1 and 2 Cargo passes. The middle two each rechecked 94 reads. All four immediate repeats restored the complete build. Wall times overlapped.

A server build supplied verified libraries to a first integration test. A backdated edit to a test-only dependency used to require a second Cargo pass. Cargo now selects just the unverified dependency again during the first pass. The shared library kept its timestamp, the executable saw the edit and the repeat hit the cache with both observers.

An executable kept printing `true` after a directory probed by its build script disappeared. Reproduced with script caching on and off. Keep that observation, start new whole-build recipes and target histories, and keep the compiler recipes. In the opposite case, a release restore followed by a test missed on an empty `release/examples` listed by Cargo alone. Both now hit in a fresh target. Ran the binaries and checked a changed script input.

With the whole build already rejected, the standalone script cache still returned `true` for a missing subdirectory of `OUT_DIR`. Keep that probe in the script record and start new script recipes. The executable now prints `false`, `true`, `false` as the directory appears and disappears with both observers.

Rotated twice through four Git worktrees on the same x86_64 host with a private 8 GiB cache. Each dev build embedded its checkout path and generated an identical 1,030 MiB sparse file. At load 127–130, two of four return visits restored the build. Charging extra records by their added bytes and trying the local record first restored all four at load 142–148. Both runs reported 1,103,063,259 artifact bytes after four builds. Ran every executable and checked its path.

Repeated the rotation with nine worktrees of the 96-package workspace at load 138–183. The ninth build trimmed one record. No entry was evicted for capacity. The oldest checkout used Cargo on return and the other eight restored their complete builds. All 18 binaries printed the correct checkout path.

Alternated six pairs of integration test builds in a 32-module package with plain Cargo on the same host at load 163–183, using separate targets, dev settings with incremental compilation off and a new Jato cache per pair. Each edited test build took one pass. Verified every test binary. With a fresh cache, setup and recording outweighed any savings. A subsequent warm hit spent 2.79 seconds flushing the index lock header and 30 ms checking the build.

Formatting, Clippy, skill installation and benchmark checks passed. The default, kernel-only and packed suites with upstream mold and the pinned nightly available each passed 199 unit tests, 225 Cargo tests and the mount check in 40 fresh processes. The full default run on Rust 1.89 passed the same counts.

## 2026-12-12 · Jato 0.22.49

A diagnostic reported an incremental compiler crash alongside E0425. A wrapper around real rustc reproduced this pair by injecting the crash diagnostic. Retry once with fresh state and retain E0425. A persistent crash stays visible in Cargo diagnostics even with a file filter. Exercise Clippy’s extra Cargo process and reject lookalikes from `compile_error!`. An edit introducing `env!("CARGO_INCREMENTAL")` exposed an omitted variable. Save and check it for direct diagnostics and tests.

A test build reported an unavailable previous selection. Reproduced two Cargo passes with two caches sharing one target. An older selection from that target let Cargo recheck the same command in one pass. Ran the resulting test against a backdated edit. In a separate index test, 5,000 state records displaced all 300 selection lists. Protecting 256 recent lists kept those 256 through two trims within the same 4,096-entry cap. Copy only the eight timestamp bytes per value during the scan.

Four successive direct checks imported the same Cargo session and each needed a retry when a wrapper rejected that session by name. Keep the successful compiler's new state in the private overlay. After a retry that reports a source error, keep imports off until a local check succeeds. Leave the original Cargo session intact.

On x86_64 Linux with 64 logical CPUs, Btrfs, rustc 1.100.1 and load 129–187, alternated two private caches on one dev target in a 96-package Git workspace. Returning to the first cache took two Cargo passes on 0.22.48, one on 0.22.49 twice and two again on 0.22.48. Each single pass rechecked 97 fingerprints. Verified the binaries after backdated edits and in a separate 14-step upgrade, build-script edit and eviction sequence.

Stable and nightly with incremental verification took two compiler attempts on the first injected rejection and one on each of three more edits. Direct and Cargo retries shared the original 15-second deadline. Six nightly Clippy runs per version across two checkouts did not trigger the reported native compiler crash.

Formatting, Clippy, skill installation and benchmark checks passed. With the pinned nightly and upstream mold available, the default, kernel-only and packed suites each passed 196 unit tests, 217 Cargo tests and the mount check in 40 new processes.

## 2026-12-12 · Jato 0.22.48

Two libraries built with the same crate identity reproduced a direct diagnostic that survived a fix to `CARGO_ENCODED_RUSTFLAGS`. Cargo passed with the corrected flags. Record a digest of the caller's build environment in version 3 diagnostic plans. Check it before reuse, enrichment or refreshing fresh artifacts. Let Cargo confirm a collision from the direct compiler. The original SQLx report did not identify which metadata conflicted.

Exercised an upgrade from .47. An unchanged Cargo check passed while the old direct plan remained unavailable. Editing and compiling the crate restored the direct check. Plain, encoded, build and target-specific Rust flags each activated a real compile error that a previously clean check could have missed. Removing each override restored the clean direct result.

Formatting and Clippy passed. The default, kernel-only and packed locked runs each passed 194 unit tests, 212 Cargo integration tests and the mount check in 40 fresh processes with mold 3.0.0 and nightly-2026-11-14 available. Repeated the upgrade, two-test rotation and nested cross-build with the optimized .48 binary. All executables and embedded bytes checked out. Each selection in the rotation needed at most one Cargo pass.

Additional .47 qualification used 96 packages and nightly-2026-11-14. A build script ran nested Cargo with rust-lld for x86_64 and AArch64 musl, copied both programs to `OUT_DIR` and exported their paths. Tested a .43 upgrade, backdated edits, a partial restore into an empty target and an edit to the nested program. The copies and embedded bytes matched the nested outputs throughout all eight builds in each of the default, kernel-only and packed runs. The native copy also ran. A separate server and two-test rotation checked 97 fingerprints before Cargo after eviction and needed one pass.

## 2026-12-12 · Jato 0.22.47

A real build script wrote two files and the library included both. Removing one file before a library edit made both direct diagnostics and direct tests report the other file missing. Redirecting `OUT_DIR` had hidden its live sibling. A second case passed the missing filename through `cargo:rustc-env` and still tried to read the original path. Complete the private directory with verified copies of observed siblings and redirect exact recorded paths in compiler launches and probes. Only direct results with a redirected `OUT_DIR` get a new fingerprint.

Report the failing direct target, code and compiler message separately from a verified Cargo verdict. Log diagnostic phase times and compiler permit waits. A real missing crate produced E0463 and exit 2 with `--no-fallback` and no Cargo check.

Formatting and Clippy passed. Each locked run (default, kernel-only and packed) passed 194 unit tests, 211 Cargo integration tests and the mount check in 40 fresh processes with mold 3.0.0 and nightly-2026-11-14 available.

A private Git project built on 0.22.43 kept its release build and integration test hits through 0.22.44, .45, .46 and .47. With an empty target, .47 restored all 26 release files. Cargo ran for the test because the recorded empty `release/examples` directory was absent. The test passed and changing the build script's input changed the program's output.

On the same 96-package workspace and host as .46, 96 alternating pairs per file of optimized warm `diag --no-fallback --json` checks without logging gave medians of 68 and 67 ms on .46 and .47 for the leaf, 67 and 66 ms for the library with 94 dependencies (load 152 to 163). Three .47 checks exceeded one second. Separate traces found delays resizing the lock file on both versions. With .47 alone, alternating 20 groups of eight checks per condition at loads of 144 to 152, 7 idle checks and 6 with another index handle open exceeded 500 ms. Keeping the handle open did not eliminate the delays.

## 2026-12-12 · Jato 0.22.46

Group pending compiler bookkeeping by index when Cargo finishes. Retry failed batches individually. Keep empty compiler search directories and stop on incomplete cleanup. On Linux Btrfs, reopen a clean idle index without a synchronous flush of the transient lock header. Traces confirmed full lock flushes at creation and after a writer died, and unchanged database syncs.

Formatting and Clippy passed. The default, kernel-only and packed locked suites each passed 191 unit tests, 209 Cargo integration tests and the mount check in 40 fresh processes with mold 3.0.0 and nightly-2026-11-14 available. Two rounds of three concurrent dev builds with and without the compiler limit produced 12 programs that each verified 15 dependencies.

Alternated optimized builds in a private 96-package Git workspace on a shared 64-thread x86_64 host with Btrfs, Linux 7.3.4 and Rust 1.100.1. Over 48 pairs per file, warm `diag --no-fallback --json` went from 311 to 115 ms median for a leaf and 233 to 104 ms for a library with 94 dependencies. The 95th percentiles went from 2,479 to 222 ms and 2,729 to 175 ms. Compared 0.22.45 with the lock and directory changes alone at one-minute loads of 214 to 312.

On the same host, alternated the candidate before and after batching for ten pairs of dev-profile `check -j8` runs per condition. Each restored 95 crates from an aged private cache into an empty target with whole builds disabled. Without competitors in that cache, eight bookkeeping transactions became one. Median flush time rose from 501 to 817 ms at loads of 162 to 268. With three synthetic competitors each holding the writer for 25 ms at a time, median aggregate writer wait fell from 316 to 63 ms at loads of 133 to 171. Median sync time rose from 286 to 710 ms and total flush time went from 801 to 826 ms. Check the full flush in shared builds before drawing conclusions about end-to-end latency.

Nightly Clippy with incremental verification, eight compiler threads and mold passed six runs per version on 0.22.43 and the candidate, including three restores each across two checkouts. The reported unstable lint fingerprint did not recur in this fixture.

## 2026-12-12 · Jato 0.22.45

Measure one target with `jato stats --target-dir DIR`, keep disk walks outside the index snapshot and report when extent sharing is unknown. Protect temporary diagnostic and direct-test directories with locks and avoid scanning the shared cache on every invocation.

Formatting and Clippy passed. Each locked run passed 187 unit tests, 209 Cargo integration tests and the mount check in 40 fresh processes. Ran default, kernel-only and packed configurations with mold 3.0.0 and nightly-2026-11-14 available.

In a private 96-package Git workspace, alternated the optimized 0.22.44 and 0.22.45 binaries for 12 pairs of warm `diag --no-fallback --json` calls per file. Median wall time fell from 312 to 201 ms for a leaf library and from 387 to 229 ms for the library with 94 dependencies. Both binaries rejected the unrelated package with a stale lockfile guard. Both had individual calls over four seconds. The shared x86_64 host ran Linux 7.3.4, Btrfs and Rust 1.100.1 on 64 logical CPUs with one-minute load between 191 and 216.

## 2026-12-12 · Shared diagnostic and test directories

Use the same OFD lock for acquisition and cleanup of each temporary directory. Leave unknown names and symbolic links alone. Rate-limit shared cleanup separately for diagnostics and direct tests. Cover overlapping callers, a crash, an early explicit sweep and links to unrelated files.

On a shared 64-thread x86_64 host (Linux 7.3.4, Btrfs, Rust 1.100.1, one-minute load 193 to 187), a private Git library used a warm diagnostic plan and 48 sibling directories. Its shared cache held 1,000 synthetic verdicts and 250 metadata pairs. In 16 alternating pairs of debug Jato invocations, median `diag --no-fallback --json src/lib.rs` time was 1,239 ms before and 76 ms after. Separate strace runs counted 1,750 and zero lines naming the shared diagnostic directory. This measures the repeated scan on this fixture. A request due for cleanup still pays for the scan.

On the same host (load 221 to 193), eight dev-profile test builds with Jato 0.22.44, unpacked debug info and repeated edits to one module left 16 library companion names on 9 inodes. An empty-target hit restored three names, including one from the first session. The test program ran and readelf confirmed the referenced DWARF IDs after every build.

## 2026-12-12 · Target disk accounting

A Btrfs scan returned partial output and failed after one input disappeared. Count exclusive and shared bytes only after a complete scan. On a private Btrfs target, the single-directory report and `btrfs fi du` both measured 10 MiB total, 2 MiB exclusive and 8 MiB shared. Release the index snapshot before inspecting files. The two-target test exposed a missing tracking record for a Cargo directory with a space. Use its locked location and require a Cargo tag for targets that cannot be relocated. Bound checkout labels at UTF-8 character boundaries.

A real Cargo test added an unrelated split DWARF file beside the compiler outputs. Both whole-build and single-unit restores left it out and retained the companions the linked program referenced.

## 2026-12-12 · Jato 0.22.44

Retain test selection hints after eviction, report the evidence behind a second pass and refresh local diagnostic lockfile guards for verified test units. Share incremental session recording, spread temporary files across directories and expose link preparation time.

Formatting and Clippy passed. The locked suite passed with default settings, kernel-only observation and packed storage. Each run included 181 unit tests, 208 Cargo tests and the mount check in 40 fresh processes, with mold 3.0.0 and nightly-2026-11-14 available.

The optimized binary built one integration test in a private 96-package Git workspace with 32 modules per package. Changed only an unrelated package’s version and regenerated the lockfile three times. Before each build, direct diagnostics rejected the changed lockfile. Each test build took one Cargo pass, with none of 97 compilations to redo. Direct diagnostics then passed for three retained libraries each time. The unrelated package still failed its guard. The phase containing plan refresh and cleanup took 392, 62 and 66 ms on the shared 64-CPU x86_64 Btrfs host with a one-minute load of 145–155, Linux 7.3.4, rustc 1.100.1, test profile and four Cargo jobs.

## 2026-12-12 · Share incremental session recording across checkouts

Six concurrent edits could all start saving the same recipe before one session was visible. Claim it without waiting before checking the earlier record. Preserve immediate renewal and independent observed variants. Link and clean up large sessions with at most three helpers per process. Tests exercise different program outputs, rollback with a missing object, retry and cleanup.

Six paired starts on the shared 64-CPU x86_64 Btrfs host, Linux 7.3.4, rustc 1.100.1, one-minute load 132–149. Each side built six copies of a 96-module dev binary with distinct edits, separate targets and one empty cache per side. Used debug Jato, standard variants, no busy threshold and no minimum compile time. All 72 binaries ran their assertions. Relative to d5f9671, saves per batch went from six to one and staged files from 636 to 106. Median of the six within-batch median recorder waits went from 3.67 s to 1.00 s. In a separate six-pair filesystem test with six publishers of 128 files each, one-minute load 103–207, median combined link and unlink time went from 1.35 s to 0.52 s with four workers per publisher. Large workspace gates remain to be measured.

## 2026-12-12 · Refresh the diagnostic lockfile after a verified test build

Updating an unrelated member’s version left the library’s diagnostic plan on the previous lockfile. Cargo replanned and kept the library, so no rustc invocation refreshed it. Reproduced in a seven-package Git workspace and a smaller integration test. After a successful same-selection recording, update only the lockfile guard of matching local plans for retained units. Check the previous and current observations, live metadata digest, sources and other guards. The diagnostic still refuses before the build, for an unrelated package and after the next change.

## 2026-12-12 · Recheck a test selection after its build is evicted

A server build, BDD build, eval build, server edit and repeat in one target used one pass for the warm BDD selection. Evicting the earlier builds from a private cache reproduced two passes. Keep a bounded compressed list of the fingerprint outputs Cargo examined, with the recipe and a checksum keyed by the build. It can only request work. Check the file under the profile lock as before. The regression takes one pass after eviction, executes the test against a backdated change and leaves the server dependency and eval fingerprints alone. A missing hint can still cost a retry.

## 2026-12-12 · Distinguish script data from Cargo freshness decisions

A real build script read a different project’s dep-info in a shared target. After a source edit the same test selection took two Cargo passes. It now takes one. Require the same test recipe, no borrowed units, a regular unlinked input attributed to a script, and no Cargo read or unattributed use. Deleting the file still fails the script. An unverified dependency still forces a retry. The target report explains which evidence was missing. A similar retry in a large workspace remains unconfirmed.

A clean lockfile failed diagnostic verification after a successful test build. Name the package and target of the plan that could not be verified, in text and JSON. The reason for the mismatch remains open.

## 2026-12-12 · Explain the selected partial restore

A target report showed the first rejected candidate and 13 seconds publishing eight files in a build of 13,635 outputs. It left out why the chosen build needed more work. Include the selection summary already available in the private log. Count timestamp updates and time that pass inside publication. Keep the ordering and timestamp rules unchanged. Exercise a repair in a populated target, a partial restore of a test build and a seed from another command.

## 2026-12-12 · Concurrent staging follow-up

Compared optimized 037c068 and e8ffbaa with `bench/concurrent.py` on x86-64 Linux 7.3.4, 64 logical CPUs, Btrfs and Rust 1.100.1. In each of six rounds both versions ran together, each with four cold debug builds of a generated 96-module binary, separate targets, one private cache per version and the default compiler limit. All 48 executables passed. One-minute load ranged from 117 to 134. Median time to the last build was 9.45 s before and 8.24 s after. Across the 24 targets per version median recorder wait rose from 1.31 s to 2.15 s. The longest wait stayed near 12.1 s. This does not establish an improvement in recorder waits.

## 2026-12-12 · Spread concurrent staging across directories

Two builds spent 128 and 188 seconds joining recorders after Cargo. Their last messages came from saving incremental compiler state. Every worker created and removed private files in the same directory. A worker now picks one of 256 staging directories when it first needs a temporary file. Each sweep checks the corresponding staging directory for abandoned files with the existing two-hour grace. Disk samples skip these directories. Opaque compiler files also skip the preliminary text read when they can be cloned or packed.

On x86-64 Linux 7.3.4, Btrfs, 64 logical CPUs and one-minute load 145–187, twelve processes each created 80 private 4 KiB files, wrote them, made them read-only, linked them into 64 destination directories and removed the private names. Six alternating pairs gave medians of 1.98 s sharing a staging directory and 0.22 s with a separate directory per process. This isolates filesystem operations. The slowest runs took 12.54 and 1.49 s respectively.

`JATO_LOG` now separates incremental session lookup, scanning, compressed tables, work products, manifest preparation, publication and cleanup. The Cargo checkout test checks the times and file counts alongside renewal and reuse. A private debug build with 96 modules showed time in both staging and publication, including an index sync. A large recorder wait alone does not establish which step was slow.

## 2026-12-12 · Refresh the locked Serde packages

Cargo warned about yanked 1.0.229 versions during the locked installs. A targeted update moves only serde, serde_core and serde_derive to 1.0.230. Published archives and tags stay unchanged.

## 2026-12-12 · Jato 0.22.43

Formatting, Clippy with warnings denied, the installer check and the benchmark checks passed. Each local suite (default, kernel-only and packed) passed 177 unit tests, 204 Cargo tests and the mount check in 40 fresh processes with upstream mold and the pinned nightly.

## 2026-12-12 · Share structural input checks in one plan lookup

Compared optimized builds before and after sharing file observations, starting at 5304086. A generated git workspace had 96 packages with 32 modules each. After a debug workspace check, a comment changed in the root manifest. We asked for `diag --no-fallback --json` on one library and verified the path on every run. The workspace and cache were private. Linux 7.3.4 on x86-64, Btrfs, 64 logical CPUs, rustc 1.100.1, median one-minute load 137. After two warm-up pairs, 28 pairs alternating order gave median wall times of 20.6 and 18.2 ms and median CPU times of 17.2 and 13.9 ms. In separate traces, file-related calls fell from 2,477 to 951. This measures a refusal, excluding the cost of any subsequent Cargo build.

Each plan still checks its expected digest and relocation rules. Keep up to 256 structural content observations for this one workspace lookup. Links, directory probes and observed script reads stay independent. Use the metadata already obtained by the guard to consult the digest cache.

## 2026-12-12 · Identify the input that prevented a direct diagnostic

An incomplete diagnostic said a structural file had changed even when it was the compiler stamp or a watched environment variable. Keep the first mismatch when ranking each plan, borrow its arguments and dependencies during target selection, and report the recorded path for a file mismatch. Validation and the fallback counter stay the same. The worktree regression previously returned no path after a build script edit. It now identifies the script in JSON and text. A manifest edit names the workspace manifest.

Formatting, Clippy with warnings denied, 16 diagnostic unit tests and 20 Cargo diagnostic tests passed. This change explains a fallback. The cost of the resulting Cargo build on a loaded workspace still needs measurement.

## 2026-12-12 · Jato 0.22.42

Local qualification passed formatting, Clippy with warnings denied, skill installation and the benchmark checks. Default, kernel-only observation and packed storage each passed 176 unit tests, 204 Cargo tests and the mount check in 40 fresh processes with upstream mold and the pinned nightly.

## 2026-12-12 · A failed lookup is not an inherited Cargo fingerprint

Two private nightly Cargo projects reproduced a second Cargo pass after a verified partial restore, one after a build-script input edit and one with an embedded archive. Cargo had probed for a fingerprint that did not exist. The record listed the absent path among its inputs. Jato treated that single probe as an inherited fingerprint and rejected all the verified fingerprint outputs, even in an empty target.

Use the same rule during selection and after Cargo. Ignore only absent, unlinked marker inputs for this decision. Check absence as before and still require every accepted marker to be a placed output. A pre-existing file, a link, an unknown unit or an overlapping Cargo can still require verification.

Confirmed the new regression fails with one retry before the fix and passes without one after it. The two nightly projects each finished the partial restore in one Cargo pass with both empty and populated targets, and the embedded files matched byte for byte in all four cases. Backdated edits and unverified test-only dependencies still triggered the expected checks.

Compared the optimized binary's partial test build of the embedded archive against a clean build with a private cache and a third build with whole-build reuse disabled. All 41 files counted by the comparison script matched byte for byte. The comparison script rewrote path strings in six files on only one side because the target directories had been moved aside. A raw recursive comparison confirmed they were identical. All four compiler units hit in the third build.

## 2026-12-12 · Keep build-script copies with their producer

Reproduced a missing `include_bytes!` input with a real Cargo project. A script copied a snapshot into `OUT_DIR` and supplied its path with `cargo:rustc-env`. The snapshot initially matched a dependency archive byte for byte. Editing the dependency made a partial restore withhold both files while Cargo still considered the script fresh. The compiler failed with ENOENT.

Exclude recorded script outputs from the digest search for Cargo copies in partial restores, in-place continuation, both seeding paths and pruning. A script that must rerun still loses its old outputs. Earlier whole-build records could have lost files during pruning, so change the whole-build epochs and target history together. Single compiler records keep their keys.

The focused regression passed with the default observer, kernel observation and packed storage. On the pinned nightly, the independent test-build fixture kept the original bytes in both empty and populated targets. An unrelated second Cargo pass remains under investigation. The original large nested cross-build has yet to be repeated.

## 2026-12-12 · Jato 0.22.41

Local qualification passed formatting, Clippy with warnings denied, skill installation and both benchmark checks. Default, kernel-only observation and packed storage each passed 175 unit tests, 202 Cargo integration tests and the mount check in 40 fresh processes with upstream mold and the pinned nightly enabled.

Two identical 10 KiB outputs made a 32 KiB cache reject a record that needed only one object. Admission now checks unique digests and counts bytes already published by another writer only if the object is gone at commit. Workers share one private copy when they know the digest before staging. Forced eviction retries still create independent copies.

In a git checkout, a Cargo build script wrote 512 identical 4 KiB files and the program checked the last file's bytes. Four cold builds apiece, alternating order in pairs, compared optimized binaries from 43c83db and the staging change with two Cargo jobs, the dev profile, isolated caches and script caching disabled. Every repeat hit the whole build. Of 532 files read, temporary copies fell from 531 to 17. Median staging fell from 2,396 to 83.5 ms, cleanup from 1,046 to 9.5 ms and whole-build recording from 3,502 to 216 ms. Individual recording times varied from 168 to 8,327 ms on the baseline. Linux 7.3.4, Btrfs, 64 x86_64 CPUs, Rust 1.100.1, one-minute load 106–129. The integration test also restores 64 generated files with alternating permissions after a clean.

Direct diagnostics returned exit 2 for a generated source replaced with an identical copy after its cache object disappeared. Jato now checks live bytes against the plan when the stamp is missing. An archive in its original checkout also needs proof of its contents. Changing a generated file without changing its length still refuses the direct check and reports the target-relative missing path. The unverified workspace guard remains in place.

## 2026-12-12 · let Cargo run configured test and program runners

A two-binary test project ran a custom wrapper twice with Cargo. Jato skipped it twice when it was configured in `.cargo/config`, in a quoted target table or by a dotted key. A regression test warmed two passing tests and a program, configured a runner that rejects execution and saw Jato return success. The dispatcher now checks Cargo's preferred file in each directory and reads TOML before either injecting a runner or executing directly. It defers to Cargo for includes, external configuration files and configured build targets. The same parser replaces the handwritten test concurrency parser, which also mistook a literal dotted key for a nested setting.

After the fix, Cargo and the optimized Jato binary each invoked the runner twice and printed both test results in six cases. These covered the target environment variable, legacy file, quoted table, dotted key, inline command-line setting and external configuration file.

## 2026-12-12 · concurrent cold builds after the index changes

Compared 85d4107 and 163dbbd with `bench/concurrent.py` on the nine-crate debug project. Each binary built two checkouts concurrently with its own private cache. The two versions ran alongside each other. Two repetitions with default compiler scheduling and two with unlimited jobs per budget gave eight checked programs per version per budget. The 64-processor x86_64 Btrfs host ran Linux 7.3.4 and Rust 1.100.1 with one-minute load 150–203.

At the default budget the eight builds made 302 and 142 index writes respectively. At 256 KiB each version evicted 17 entries, with 258 and 131 writes and 4.68 and 0.11 seconds of cumulative writer wait. The earlier version spent 1.51 seconds in sync. The newer version reached no sync deadline in this short eviction run. The small sample cannot predict sustained wait times. With the default budget the newer version spent a median 1.43 seconds after Cargo, including a median 730 ms waiting for recorders.

## 2026-12-12 · share the test index and finish closing before reuse

Tracing eight warm standalone builds with the wide-directory change below showed one synchronous flush of the 20 KiB MDBX lock mapping and one lock-file sync per invocation. The mapping flush took 38–1,421 ms. Eight more builds with a watcher keeping the index open did neither. Same git checkout, release binary, two Cargo jobs, dev profile, 2,620 inputs, 6,024 outputs, 64 x86_64 CPUs, Linux 7.3.4, Btrfs, rustc 1.100.1, one-minute load 206–214. Tracing identifies the calls but adds overhead.

The test supervisor closed the prebuild index before dispatching to the observed test pool. A warm Cargo test selecting two binaries opened the lock file twice. It now opens it once and replays both passing results. Native Cargo paths release the retained handle before dispatch.

In a separate git checkout with two one-test binaries, the release builds before and after the handoff change alternated order for 12 warm pairs at the same executable path. Each `jato test -j2 --test one --test two -- --show-output` used two test workers, hit the whole build, replayed both results and printed both expected messages. Median wall time fell from 876 to 531 ms and median CPU from 80 to 77 ms. The new binary finished sooner in 11 pairs. Individual runs reached 5.74 and 2.42 seconds respectively. Same machine and filesystem, test profile, one-minute load 187–192. This small sample includes storage and scheduling delays.

The last strong reference also expired before the native environment finished closing. A test holding the environment in that state saw scratch cleanup attempt a second native open. The registry now reserves that cache through close and releases failed reservations. Native opens run outside the registry mutex. Ten rounds of the three regression tests exercised an overlapping close, an independent cache and eight concurrent openers retrying after a failure.

## 2026-12-12 · check wide manifests without quadratic output scans

Parallel verification built lists for every output directory and searched each list linearly before inserting each sibling. It now indexes borrowed names only for listed directories and starts at most one worker per 64-input chunk. A worker panic used to look like a successful check with no differences, or remove a slice from a positional result. The affected paths now join every worker and reject incomplete results. Tests cover two simultaneous failures, nested outputs, a target inside a listed directory and a new sibling that both serial and parallel verification must notice.

One Cargo package in a git checkout used a build script to read 2,100 files and generate 6,000 siblings. Release binaries at 01d3f97 and with this change alternated order on the same populated target and private cache. Across eight dev builds each (2,617 inputs, 6,025 outputs), median input verification fell from 181.5 to 67 ms. Median wall time rose from 513 to 622 ms, with one new run taking 5.78 s despite 32 ms verifying inputs. Load was 195–199. Adding a file invalidated the listing and the rebuilt program reported the new total.

A watcher then kept the index open while the same commands alternated for 12 runs each (2,620 inputs, 6,024 outputs, load 178–189). Median verification fell from 205 to 95.5 ms, process CPU from 174 to 95 ms and wall time from 482 to 406 ms. Both series checked program output on every run. Two Cargo jobs, 64 x86_64 CPUs, Linux 7.3.4, Btrfs, rustc 1.100.1, one-minute load. The short series under changing load do not isolate startup cost.

## 2026-12-12 · synchronize the test runner cleanup fixture

A busy local run timed out two seconds after releasing the second test binary, after the observer helper had already exited. The fixture now waits for the second binary to reach its gate and for the direct child to be reaped, then requires the helper to exit while the second binary stays blocked. The separate shutdown deadline matches the eight seconds used for the other cases. The fixture and the cross-checkout settings test both passed in the default, kernel observation and packed modes with a fixed Jato executable.

## 2026-12-12 · exercise a staging lock inherited across fork

The stable CI run at 090f177 found a simulated abandoned stage still present just after the test closed its owner. Another test forking before close can retain the same open file description until exec. A duplicate descriptor reproduced the failure deterministically. The test now checks that the retry and sweep preserve the files until an explicit unlock, then requires immediate reclamation. The test passed 100 repetitions and the full unit suite. Production cleanup is unchanged.

The concurrent follow-up to the publication change ran three worktrees per release-mode binary (cc90e64 and the combined publication), with one private cache per binary. Each worktree built eight libraries and a program from cold, then changed all eight libraries four times. All 30 programs returned the expected sum. Writer requests fell from 310 to 295 over 15 builds per binary. Median wall times were close at 4.27 and 4.19 s. All four traced syncs on the changed binary were time-triggered. The longest spent 1.77 s in MDBX and under 1 µs checking readers. Dev profile, two Cargo jobs per build, six simultaneous builds on 64 x86_64 CPUs, Linux 7.3.4, Btrfs, rustc 1.100.1, one-minute load 127–134.

## 2026-12-12 · publish execution metadata and test selection with the build

One app build followed by one integration-test build shared a target in a four-package workspace. We changed both the app library and a test-only dependency twice and ran both commands after each edit. Before this change the six builds each requested another writer for execution metadata, and all three test builds also requested one for their selection hints. All nine follow-up requests disappeared. All six executables per version returned the expected results. The hint keeps its manifest-keyed digest and remains advisory. The current command keeps its execution metadata even if recording fails.

The comparison used release binaries at cc90e64 and with this change, one sequence per binary with a fresh private cache, dev and test profiles, two Cargo jobs. The 64-CPU x86_64 host ran Linux 7.3.4, Btrfs and rustc 1.100.1 at one-minute load 132–144. The sequences ran separately, so only writer requests are compared.

In a separate run with the new sync trace, one cold dev build and four edits each generated eight new 8 MiB files. All five programs verified the edited byte. The four recorded syncs were time-triggered. Reader checks each took under 1 µs, and MDBX environment sync took 12.8–103.2 ms. This was a private index with two Cargo jobs on the same host at load 128–140, alongside the original release-mode binary running the same workload in another worktree. The shared index still needs a sample during a prolonged stall.

## 2026-12-12 · share a waiting writer for plan refreshes

One Cargo supervisor restoring eight libraries requested eight separate writes for their diagnostic plans. Now a waiting worker accepts up to 15 peers on the same index, capped at 1 MiB including repeated values. It closes admission when it acquires the writer. Callers wait for commit. When a test supplied an invalid key, the transaction rolled back and three valid workers committed their own updates. Tests also cover independent caches and both caps.

One dev build per release binary (63b3b59 and the batching change), eight Cargo jobs, eight libraries and one executable, private caches and fresh targets. A unit-only build primed each cache. The benchmark held that cache’s writer until all eight library plans were ready, then released it. The complete builds made ten and three plan writes respectively. Both programs verified the sum. The host had 64 x86_64 CPUs, Linux 7.3.4, Btrfs, rustc 1.100.1 and one-minute load 138–148. The hold tested grouping, so the run times are unsuitable for a speed comparison.

A separate paired build at 63b3b59 and its parent’s storage implementation generated eight new 8 MiB files at every edit. All ten executables verified their input. The slowest edit spent 9.00 s waiting for unit recorders, including an 8.38 s sync, and 0.57 s recording the whole build. The new timing fields distinguished these two costs. The same host ran one cold dev build and four edits per binary at two Cargo jobs and load 134–145.

## 2026-12-12 · reuse staged outputs and check directory boundaries

A cached 64 KiB binary still caused a staging file creation and deletion. Whole builds now check for either stored representation before staging a raw output. A miss verifies the new copy, and an eviction retry always makes a private copy. The scanner used by raw copies and compression also mistook `/work-old` for `/work` at a read boundary. Both now share the digest scanner, which waits for the following byte or EOF. The tests check exact bytes and path matches.

Paired release binaries (51a6e16 and the staging change before adding the timing fields) each ran one cold dev build and four edits in separate Git worktrees, private caches and targets, two Cargo jobs per build. A build script rewrote 96 files of 64 KiB and four of 2 MiB on each edit. Script caching and busy and edit heuristics were disabled. All 20 executables printed the expected edit number. On 64 x86_64 CPUs, Linux 7.3.4, Btrfs and rustc 1.100.1, inotify counted 421 versus 12 temporary object creations across the default edits and 412 versus 12 under packed storage. Median time after Cargo exited was 4.49 versus 2.34 s at load 147–177 and 3.50 versus 2.03 s at load 224–244, respectively. This fixture isolates repeated outputs. It cannot explain the entire delay in a different workspace.

Target reports and private logs now break recording into phases and count output paths, reads and temporary files. Logs include compiler units. A quiet Cargo build checks the times and counts against the target report.

## 2026-12-12 · release the writer before closing old objects

Three Git worktrees per version shared a cache, with one private cache per version. Paired release binaries built the nine-crate dev workload below at the same time, two Cargo jobs per build and distinct compiler flags per worktree. With one cold build and four edits per worktree, combining state renewal and retirement cut writer requests across the edits from 324 to 216. Aggregate waits barely changed (27.98 to 27.60 s). Deleting 312 files took 7.34 s of the 17.49 s under the writer. One-minute load was 284–342.

Linux can reclaim an unlinked file on its last close. Jato now holds up to 16 O_PATH handles through writer release. Only the old inode is reachable through each handle. Fresh processes exercised immediate name reuse at descriptor limits of 32 and 256.

Two more paired trials on the same machine (load 192–253) compared combined renewal with and without deferred closes. Each trial started cold, followed by four edits in the first and six in the second, with launch order reversed between trials. All 72 executables printed the expected sum. Across 30 edits per version, each removed 780 files. Under the lock, deletion took 16.12 s before and 12.02 s after. Closing handles outside the lock took 3.28 s. Aggregate writer waits fell from 93.87 to 66.54 s, but they overlap and sync time also varied. Median elapsed time per edit was similar (15.35 and 15.13 s).

## 2026-12-12 · rollback and compiler state renewal

Aborting a trim left the cache entry intact but its object file missing. Both variant and capacity trims now defer deletion until the index commits, while the writer still excludes competing publishers. Large trims spill batches of 8,192 names to an anonymous file. A damaged batch is left for the stray sweep. The rollback test now reads the original bytes and checks that successful retirement removes the file.

Replacing saved compiler state used to request the writer again to retire the previous session. One transaction now accounts for both sessions before enforcing capacity. The regression keeps an older unrelated entry in a 32 KiB cache across three renewals.

Paired release binaries (88da2c5 and this change) ran one cold build and three edits of eight libraries linked by a single executable. Each pair ran concurrently in private targets and caches with the dev profile, four Cargo jobs, immediate state renewal and whole builds disabled. Every executable printed the expected sum and each build saved nine sessions. The cold builds each issued 21 writer requests. The edits fell from 27 to 18 requests apiece. Elapsed seconds were 7.60, 12.80, 3.99 before and 7.62, 6.68, 5.06 after. The timings varied too much to establish a speedup. The host had 64 x86_64 CPUs, Linux 7.3.4, Btrfs and rustc 1.100.1. One-minute load ranged from 201 to 228 at completion.

## 2026-12-12 · identify the missing upstream check

Two builders saw `missing upstream workspace CheckPlan` in new worktrees. Direct diagnostics now name the unverified dependency when known. JSON keeps the reason and adds `upstream_crate`. A test builds the dependency outside Jato and edits it. The restricted command exits 2 and names the crate. Allowing Cargo verifies the edit and the next restricted call succeeds directly.

Long scratch paths exceeded Linux’s Unix socket address limit in the hermetic test fixture. The package now uses relative addresses and the harness binds the external socket via its directory descriptor. The previously failing test passed under the same long path with default, packed and kernel-only observation, including rejection of external connections and leaked sockets.

## 2026-12-12 · small capacity trims and concurrent builds

An isolated 32 KiB cache forced nine extra syncs in 24 publications. Small automatic trims now share the usual 128-commit or five-second deadline. The same test evicts old results with zero forced syncs. Large completed trims and explicit GC still force a sync. A whole build now publishes its cross-command seed in its own transaction along with its record, removing one writer request and closing a race with retirement.

The concurrency benchmark drained stderr and measured completion in launch order. A test with a later build writing 2 MiB blocked its sibling. Independent readers now drain all pipes, retaining just the last 4,000 bytes per build. Optional `--post-cargo` and `--jato-max-size` exposed delays under eviction.

On the 64-processor x86_64 Btrfs host below, Linux 7.3.4 and Rust 1.100.1, ran four cold debug builds of a nine-crate project together, twice with default scheduling and twice with unlimited compiler jobs. All 16 binaries per configuration checked their answers. At the default cache budget on 6045b5b (load 113–122), median time after Cargo was 1.26 s. A 16 MiB cache saw no evictions. With 256 KiB (load 125–151), 106 evictions led to 27 forced syncs, 20.11 s in sync and 25.96 s holding the writer across four groups. With this change (load 164–233), 134 evictions, seven regular syncs, none forced, 8.72 s in sync and 14.65 s holding the writer. Median time after Cargo rose from 5.17 to 5.87 s, mostly waiting for compiler requests. These runs show fewer syncs. The different loads prevent a wall-time conclusion.

## 2026-12-12 · measure the work after Cargo exits

A user reported a 129-second gap after Cargo printed `Finished`. Individual writer waits cannot explain how much work overlapped. Each supervised pass now reports consecutive phases from exit collection. Checked cold, restored, edited, failing and repaired builds in a nine-crate project. The original gap remains unattributed.

A run or test now retains the index environment across lookups without keeping a transaction open. On the same host as the paired builds below, load around 170–201, syscall traces of one cold debug run and one single-target test in a nine-crate project showed four synchronous lock-region initializations per command before the change and one each after. Warm repeats had one each in both versions.

Two regression tests reproduced file loss when a filesystem probe or an existing-target restore reused a PID-derived sibling name. Probes now use anonymous files and publishers claim unique names before assuming cleanup responsibility. A rejected remote download leaves no staging file. Running the integration suite with CARGO_BUILD_JOBS=4 exposed an inherited job count in the jobserver test. It now controls all four jobserver variables and exercises the environment override explicitly.

## 2026-12-12 · share capacity trimming and publish unit plans together

On 0.22.40 a shared host saw 31-second waits. In one 151-second sample with no capacity eviction, sync accounted for 50.5 of 122.2 seconds holding the writer. The following sample included 7,613 evictions. A slow publication alone does not identify the cause. Publication logs now time variant trimming, capacity eviction and file removal separately. A failed sync stays due for the next writer. Two ineffective libmdbx settings required an already open environment and were removed.

Automatic eviction meets the budget immediately and shares the remaining work down to 90% across publications. A test one result over a 2,048-entry budget previously removed 206 equal-sized entries in one transaction. It now removes 64, 64, 64 and 14 across four. A reduced budget still reclaimed all 243 entries needed to fit at once. Metadata permit tests now get a signal after ticket locking. Reading the queue outside the admission lock could remove a ticket still being created.

Five paired cold debug builds on a 64-processor x86_64 Linux 7.3.4 Btrfs host with Rust 1.100.1, load 133–235, used 40 path dependencies and one executable, eight jobs, separate caches, whole builds and busy backoff disabled. Publishing both plan families with the unit eliminated all 82 separate plan writes per build. Median cold times were 19.683 s on 0.22.40 and 19.455 s with the change. Three fresh-target repeats per build each had 44 hits and no writer operations, with median times of 5.790 s and 7.154 s respectively. Every program ran and checked its answer. Times varied widely in both directions.

## 2026-12-11 · checks between saves

One warm check spent 1.84 seconds synchronizing the MDBX lock file on open. Automatic watchers now keep the cache open between checks. In `bench/feedback.py` on the same host as below, a three-cycle trace counted two synchronous lock-file flushes instead of 14. In a separate paired run of 20 cycles at load 130–143, the two-crate debug workspace’s median save-to-diagnostic time was 487 ms with the open handle and 566 ms without. Idle proportional memory rose by 732 KiB. The watcher test checks that the idle process holds no install lock.

## 2026-12-11 · shorten shared cache writes

Moved rotating directory scans and ordinary local object placement outside the writer. The writer checks index ownership, inode identity and cleanup eligibility before changing the cache. A compiler stand-in writing its own timing log spoiled a native build-script replay in testing. Keeping that logging in the supervisor restored the cross-checkout hit. The five-second steady sync interval now starts at completion so a slow sync cannot immediately trigger another one.

On a 64-processor x86_64 Linux 7.3.4 host with Btrfs, Rust 1.100.1 and load around 110–126, a traced cold debug build with 1,100 files in each of four shards went from 4,400 unrelated metadata checks under the writer on 0.22.39 to zero (one run each). A separate nine-crate trace still spent 836 ms in 83 locked renames after moving scans. Preparing links first removed all 83 locked renames in the repeat. Four concurrent benchmark rounds per configuration ran three separate cold debug builds per version side by side and verified each program. Median batch times for 0.22.39 and 0.22.40 were 3.57 and 3.26 seconds with the normal compiler limit, 1.98 and 2.01 seconds without it. Repeating those four rounds at load 125–140 on the final candidate yielded 7.72 and 6.67 seconds with the limit, 4.49 and 4.91 without. One unlimited batch spent 5.91 of 6.06 writer seconds in sync. The wide variation leaves the wall-time effect uncertain.

## 2026-12-11 · reclaim idle private cache objects

Olo reported gigabytes left in private caches after builders finished a task. On Linux, Jato registers explicitly located caches under the caller’s private `TMPDIR`. It expires indexed objects in bounded batches on later builds and reports candidate sizes before an explicit sweep. A hard-linked registration identifies the index and object directory. A live trim needs an exclusive lease and an exclusive MDBX open, including when an older tool has the cache open. The Cargo regression covers a held lease, a replaced path, an opted-out cache, a running target program, a dry run and a subsequent automatic sweep.

## 2026-12-11 · opt out of the Cargo diagnostics fallback

Olo reported that a targeted diagnostics fallback ran a workspace build script that packaged two release binaries and held the target lock. `jato diag --no-fallback` returns exit 2 and the reason when direct diagnostics are unavailable. The regression uses a Cargo build script with a visible side effect, then checks a type error from the recorded plan.

## 2026-12-11 · keep the verified parts of a test build that runs compiler probes

Olo ran the same three AppServer test targets twice. Cargo found every unit fresh on the second invocation, but Jato had kept no whole-build record and asked Cargo to recheck 496 units. The build script for `io-lifetimes` passed source to rustc on stdin. On a warm build, rustc inspected the previous `librust_out.rmeta` before replacing it. The linker for the `libudev-sys` probe also read its previous output before replacing it.

Test preparation keeps a partial record when a build script alone inspects and replaces an ordinary file in `OUT_DIR`. Jato keeps the file in place and requires Cargo to run that script again. It can restore other verified units once it has left out the script and any recorded compiler that read the replaced file. There is a new test-build recipe generation. Other build recipes and compiler records keep their existing generation.

The regression starts with a populated Cargo target and runs two test binaries twice. It checks that the repeat uses a partial restore without another verification retry. It then changes two previous outputs and checks that both tests see what the build script learned from one file’s metadata and the other file’s contents.

With the fix, the unchanged repeat of the AppServer selection used one Cargo pass. Cargo requested six compilations and ran all 20 tests.

## 2026-12-11 · a test built after its server in the same target

ShiftUp’s b31 BDD job spent 362.562 seconds in Cargo and another 55.174 seconds after Jato found an unverified walkdir fingerprint. In an isolated Cargo project, building the server and test, editing the server and repeating both commands reproduced the warning when the test selected one additional library. The trace identified a verified server build as the second test’s starting point. The b31 excerpt did not retain that decision.

Mixed build records now have a bounded auxiliary bitmap identifying the Cargo fingerprints observed for their own selection. It is checked against the verified manifest key and used only to ask Cargo to recheck units. A prior selection’s matching fingerprints can be removed under the profile lock even when another command supplies the verified start, leaving its inputs and outputs intact. The target report identifies the borrowed start and retains the path of the fingerprint that triggered a second pass.

The release binary asked for two uncovered fingerprints before Cargo ran and used one pass in the fixture. Starting with a mixed record written by 0.22.36 exercised the fallback and kept the walkdir warning in the target report.

## 2026-12-11 · wait for active builds before replacing Jato

A merge gate measured different Jato identities before and after its prebuild when a source install replaced the executable in between. The managed installer now takes an exclusive POSIX record lock and logs the wait and admission. Builds and diagnostics share that lock across targets and caches. A process handing off to native Cargo keeps its lock through exec. On Linux, a build that loaded the old image while an install was publishing checks its inode after admission and starts the installed image.

The regression holds a real build and a native Cargo test in separate targets and caches, then holds the outer gate through its identity check. It runs the managed installer on a small Cargo package, starts another command during publication, and checks the replacement image and recovery from a failed install. The lock governs command admission and publication, outside the cache record format.

## 2026-12-11 · verify a repeated test selection on the first Cargo pass

ShiftUp’s BDD build spent 5m39s in a second Cargo invocation after a whole-build miss across checkouts. The first pass used a pre-existing `dep-lib-markup5ever` from the persistent target. Cargo had skipped that compilation, so the first pass had no observations establishing its inputs.

A prior record for the exact command in the same target can identify fingerprints Cargo wrote. When Jato has no verified start, it acquires Cargo’s profile locks and removes regular fingerprints that still match that record’s contents and mode. It skips records with borrowed units. Cargo requests the affected units during the first pass, which still has to pass the usual verification. Existing manifests already carry the required paths, ownership and digests.

The regression runs the built test after a backdated edit to a library fixture. It checks one Cargo invocation, preserves another selection’s fingerprint, and exercises the retry when a marker with a changed mode still looks fresh to Cargo. A separate two-checkout fixture ran BDD, then eval, then BDD in the same target and verified the executable in the second checkout.

## 2026-12-10 · keep a test executable available during recompilation

ShiftUp reported that `jato test --no-run` removed its scenario executable for the duration of a rebuild. On 0.22.33 a backdated compile error reproduced the loss. Partial restore now removes the matching Cargo dep-info fingerprint for a live test and checks that the build produced the executable again. Whole restores publish both large executable files and their hardlinked copies by rename. Existing records carry the required paths and ownership.

The Cargo regression reads the old executable during a failing compilation, launches it after failure, and checks the test names after repair and after replay. The hardlink restore test checks directory events for publication of both names. In a bare Cargo 1.100.1 build on this host the native linker unlinked the old path before its final rename.

The diagnostics worktree fixture now gives each checkout its own Cargo target. With a populated outer `CARGO_TARGET_DIR`, the fixture could inherit fresh artifacts that its private cache had never observed, leaving it without the compiler plan it expected.

## 2026-12-10 · a build whose script starts a Cargo inside the target is put back where it was made

A whole build that had just been recorded missed in the target directory that made it: `[cargo] miss: …/target/armadad/aarch64-unknown-linux-musl/.rustc_info.json now exists (of 1 recorded)`. The next command there (a test build after a build, the two halves of a release's test step) then ran Cargo, rechecked its units and compiled. Met in Olo, where two crates' build scripts build another package with a Cargo of their own into `target/armadad/TRIPLE`.

- **Cause (`src/command.rs`, `record_build`; `src/manifest.rs`, `as_recorded` and `check_readonly`):** a file that a build script, or anything it started, looked for and then wrote is recorded twice, as an input that was missing and as an output. That is right: a script may write it only where it is missing. The record then held only where the file was still missing, with one exception, a raw file inside a build script's `OUT_DIR` found with the output's bytes. A nested Cargo asks for what it keeps in its own target directory before it writes it (`.rustc_info.json`, a unit's fingerprint, the program it links into place), none of it in `OUT_DIR`. So the build's own files kept its record from holding in the one place they were.
- **Change (`src/manifest.rs`, `own_output_found_absent`; `src/cas.rs`, `holds_readonly` now `pub(crate)`):** an input recorded as missing anywhere in the target directory holds where the file there is exactly this record's own output: bytes and mode, and text or a Cargo `dep-*` file compared with marks for the roots (`Store::holds` on the serial path, `holds_readonly` on the parallel one, the checks a restore into a used target already makes). Putting the record back then leaves what a build from nothing leaves. A file there with other bytes or another mode misses as before. The `OUT_DIR` rule is this rule's case; it now also takes a marked text file and asks for the mode.
- **`EPOCH` is not changed:** records are written as before. What changed is where one that was already written holds.
- **Test (`tests/cargo.rs`, `a_build_whose_script_starts_a_cargo_inside_the_target_is_put_back_where_it_was_made`):** a build script builds another package of the workspace with `cargo build --release --target-dir TARGET/nested`. The same build again in place is a whole-build hit with no file to put back; with the nested program removed it is a hit that puts the one file back; with a byte added to the nested `.rustc_info.json` it misses. Without the change the second build misses with `…/target/nested/.rustc_info.json now exists (of 1 recorded)`.

## 2026-12-10 · a stop reaches the Cargo that runs now

A `jato test` stopped with Ctrl-C during a rechecked build's second Cargo run left that Cargo and its compilers running.

- **Cause (`src/session.rs`, `supervise` and `supervise_unwatched`):** each run of Cargo set a `ctrlc` handler that closed over that Cargo's process id. `ctrlc` takes one handler a process and refuses the second, so in a build that runs Cargo twice (a rechecked test build, a doubted build) a stop went to the first Cargo, which had ended; its id could by then be another process's.
- **Change (`src/session.rs`, `pass_stops_to`, `wait_for`):** one handler, set once, which reads the Cargo supervised now from a mutex and sends it SIGTERM. A stop that comes between the two runs is passed to the second as it starts. Cargo's end is waited for without reaping it (`waitid` with `WNOWAIT`), the id is cleared, and only then is it reaped, so the handler never signals an id the system has given to another process.
- **Test (`tests/cargo.rs`, `a_stop_during_a_rechecked_builds_second_cargo_run_ends_that_cargo`):** a build script records the Cargo above it (its parent, or further up where Jato runs the script from a process of its own) and stays while that Cargo lives; SIGTERM sent to Jato alone during the second run ends Jato with 143 and that Cargo with it. With `src/session.rs` as it was, Jato still runs 30 s after its stop.

## 2026-12-09 · a rechecked test build says why Cargo runs twice

A warm `jato test -p PACKAGE --no-run` in a long-lived target printed Cargo's `Finished` in about a second and then 780 `Compiling` lines from `libc` up, taking 25 to 50 seconds, with nothing of Jato's between them. It looked like a lost cache or two runs fighting over one target.

- **Cause (`src/command.rs`, `recheck_target_units`; `src/session.rs`, `supervise`):** by design. Every test build verifies its units. The first Cargo run found everything fresh by modification time, from `.fingerprint/*/dep-*` records this build did not see made, so Jato removed the records Cargo read, counted `test_build_rechecked` and ran Cargo again from nothing; the compilers were then mostly answered from the unit cache. The one sentence that says so went through `log`, which writes only where `JATO_LOG` is set.
- **Change (`src/command.rs`):** `tell` writes a line on stderr whatever `JATO_LOG` says (and to the file it names; with `JATO_LOG=debug`, `log` already writes it to stderr, so it is not said twice). `recheck_target_units` uses it: `jato: Cargo used a pre-existing freshness record at PATH without a verified compilation; rechecking the selected units, so Cargo runs once more`. Nothing else changes: the same records are removed and the same second run is made.
- **Test (`tests/cargo.rs`, `test_preparation_rechecks_an_unverified_dependency_and_publishes_only_the_rebuild`):** the rechecked build's stderr holds the line once with no `JATO_LOG` set, and the next build of the same target, which rechecks nothing, does not hold it.
- **Not changed:** how often a build is rechecked, and how much of it. A test build that misses its whole-build record in a populated target, with no restored start covering the records Cargo reads, is rechecked each time and redoes every selected unit (seen on one host at each miss in one target: about 50 seconds and 780 units, nearly all answered from the unit cache). Redoing only the units no cached record vouches for is in TODO.md, not judged yet.

## 2026-12-09 · root justfile for local install and agent skills

Added `justfile` with `install` (running `install-bin` via `cargo install --locked --path . --force` and `install-agent-skills` via `./scripts/install-skill --force`) and documented it in `README.md`.

## 2026-12-09 · two tests under the pinned nightly's Cargo

`cross_command_seed_covers_the_larger_requested_library` and `edited_split_debug_units_keep_the_companions_referenced_by_the_linked_program` failed under `cargo +nightly-2026-11-14 test` and pass under CI's `cargo +stable` and 1.89. The agent's sandbox, its PID namespace and btrfs played no part: both passed there under `cargo +stable`.

- **Cause (Cargo 1.102.0-nightly, ede6cefea 2026-11-11), seen with Cargo alone, no Jato:** it leaves a library in its unit's own directory (`target/debug/build/big/<hash>/out/libbig-<hash>.rlib`) and reports it there, where Cargo 1.100.1 also copies it to `target/debug/libbig.rlib`; the first test linked its check against `target/debug`. With its own rustc (not with 1.100.1's, nor 1.100.1's Cargo with the nightly rustc) the `.rlib` holds only a stub of the library's metadata, which is in the `.rmeta` beside it: rustc given the `.rlib` alone says `only metadata stub found for rlib dependency`. And it empties a unit's directory before it compiles the unit: a file under an earlier build's `.dwo` name and a file no build makes are both gone after the build, with that Cargo whichever rustc it runs, and both kept by Cargo 1.100.1 with either rustc. The second test's colliding file was gone before Jato's handover looked, and Jato placed its companions under names nothing held: it replaced nothing.
- **Change (`tests/cargo.rs`, `tests/split_debug.py`):** the first test gives rustc each library's `.rlib` and `.rmeta` where Cargo's messages say they are, which links under both. The second puts a file no build makes beside its colliding one; where Cargo has removed it, the declined handoff is not run and the test says so, naming Cargo's version, and elsewhere it is checked as before. The rest of the second test, after the collision, now runs under the nightly too.

## 2026-12-09 · one index shared across PID namespaces

On a host where each agent runs in a PID namespace of its own and all share one cache, commands ended now and then with `Fatal glibc error: pthread_mutex_lock.c:426 (__pthread_mutex_lock_full): assertion failed: e != ESRCH || !robust`, or after their work was done with `ipc-unlock() failed … err 1` and `mdbx:0: panic: Assertion 'lck_rdt_unlock() failed: err 1'`, more often the more agents were building. Scripts had been running such commands again.

- **Cause (`third_party/libmdbx/mdbx.c`, `lck_init`):** libmdbx makes the two mutexes in the lock file (the reader table's and the writer's) shared, robust, priority-inheriting and error-checking. The last two go by thread ids, which mean something in their owner's PID namespace only. A reader that has to wait for the reader table asks the kernel to lend its priority to the owner (`FUTEX_LOCK_PI`); the kernel looks the owner up by the id in the lock word, in the waiter's namespace, and finds nobody (`ESRCH`, at which glibc ends the process) or somebody else. An owner that unlocks hands the lock to the waiter under the id its own namespace has for it, which is not the waiter's own, so the waiter's unlock is refused (`EPERM`). An error-checking mutex answers `EDEADLK` to a waiter whose own id equals the owner's. Every read transaction takes the reader table's mutex (`MDBX_NOSTICKYTHREADS`), which is why it showed with reads; writers already queue on `index-writer.lock` before they reach libmdbx's.
- **Change (`build.rs`, `third_party/libmdbx/mdbx.c`, `third_party/libmdbx/jato_mdbx.c`):** `JATO_MDBX_LOCKS_ACROSS_PID_NAMESPACES` leaves priority inheritance and error checking off. The mutexes stay shared and robust: an owner that dies is still found out, since the kernel compares ids inside the dying owner's own namespace. `jato_mdbx.c` says what was changed in the amalgamation, for whoever replaces it.
- **Test (`src/mdbx.rs`, `two_pid_namespaces_read_and_write_one_index`):** runs itself twice, each as a process in a new PID namespace (made between fork and exec; where a process may not make one the test says it was not run), and has both read with three threads and write one index for 1.5 s. Without the define both lines above appear within the first half second and a worker ends by `SIGABRT`; with it each worker made about a million reads and tens of thousands of writes, and ten runs passed of ten.
- **On a host that already has a cache:** the kind of a mutex is kept in the lock file by whoever made it, the first process to open the index while nobody else has it open. A lock file in use keeps its kind, for old and new programs alike, so the change takes when the index is next opened with nobody else holding it.
- **Not looked at yet:** two processes that have the same process id in two namespaces (TODO.md).

## 2026-12-08 · direct-test metadata pipelining, smaller dev artifacts, tighter incremental budgets, and skill guidance

- **Metadata pipelining in `direct_test` (`src/direct_test.rs`, `src/stamps.rs`, `src/main.rs`, `tests/cargo.rs`):** Replaced synchronous topological waves with a `Mutex`/`Condvar` ready-queue DAG scheduler that passes `--error-format=json --json=artifacts` (or `diagnostic-rendered-ansi,artifacts` on a TTY, omitting `--color`) to upstream pure libraries with pure-library dependents. When `rustc` emits its finalized `.rmeta` artifact notification, Jato publishes it immutably into `overlay/meta/<stem>/` and immediately unblocks downstream pure libraries while upstream LLVM codegen continues, while keeping linking targets (tests, binaries, proc-macros, dylibs) gated on every transitive dirty upstream crate's full `.rlib`. Appended `direct_test_pipelined` to `stamps.rs` counters and covered concurrent callback delivery, transitive chains, rendered error diagnostics, and post-run unit-cache persistence with unit and real-Cargo tests.
- **Smaller artifacts and tighter incremental hygiene (`src/sweep.rs`, `src/cas.rs`, `src/dev.rs`, `src/main.rs`, `tests/cargo.rs`):** Lowered default incremental sweeping budgets (`JATO_KEEP_INCREMENTAL=1` past the 1 h grace window, `JATO_INCREMENTAL_MAX_AGE=12h`, `JATO_TARGET_INCREMENTAL_MAX_BYTES=2GiB`, `JATO_RA_TARGET_MAX_AGE=3d`) and added a dedicated `JATO_RA_INCREMENTAL_MAX_BYTES=1GiB` cap for `<cache>-ra-targets/` (both opportunistic and `jato sweep`). Added verified inline cleanup of orphaned pre-v2 `JATOROOT` `<cache>/store/` pack directories (`legacy_cleaned` step 3, ignoring any foreign `store/` directory without the `JATOROOT ` header). Added `profile.jato-dev.split-debuginfo="unpacked"` to `jato dev` so workspace line tables stay in `.dwo` companions instead of inflating every dev executable and test binary.
- **Agent skill & docs (`skills/jato/SKILL.md`, `README.md`, `TODO.md`):** Documented Cargo workspace feature-unification hygiene (avoiding ad-hoc `-p`/feature drift that splits `-C metadata` hashes), checkout-path literal pinning in shared libraries, metadata-only `jato diag` loops to skip monomorphization and LLVM codegen during edits, slim `jato dev`, and the updated pipelining and sweep defaults.

## 2026-12-07 · 0.22.32 prerequisites for replaying a recorded build

A successful Clippy recording in a persistent target appeared beside a cache-wide notice about pre-existing target files. Another process could replace that notice before anyone read it. Jato now records the prerequisite count and one sample path in the invocation’s own report. Any required workspace or target location is reported separately. The regression runs Cargo in a persistent target, records a second checkout into the same cache and reads both reports. In a separate three-checkout trial, Cargo reran a script when its one required target file was missing. A third checkout supplied the matching file, restored the original build whole and ran the expected program.

## 2026-12-07 · 0.22.31 explaining time spent in a build

Host-wide counters made a five-minute Cargo build look like a whole-build restore. A later command in the same workspace had also replaced the workspace’s report. The build’s Cargo fingerprints established which units took time, but the quiet command had discarded the restore timings.

`jato why --target-dir DIR` now retains build decisions for the specified target. A complete restore reports target lock time, candidate lookup, input validation, preparing and writing files, publication and completion. A build that starts Cargo records its elapsed time and the subsequent recording cost. A miss gives the number of candidates checked and identifies the first mismatch. Cargo’s resolved target path identifies the report and its lock even when the path needs escaping in Cargo output.

## 2026-12-07 · 0.22.30 recording directory changes across builds

A script and a procedural macro both enumerated a directory. With an extra file already present in the next worktree, check and Clippy rebuilt the right units, then discarded the whole-build result because recording mixed the script's old listing with its new one.

The recorder now takes inputs from the script execution that supplied the result. Dependencies of retained scripts, compilers and Cargo continue to apply. A private upgrade from 0.22.28 recorded the changed check and Clippy builds, and an identical checkout restored the check after both an addition and a removal. Running the program verified the macro's file set and the script's computed value.

## 2026-12-07 · 0.22.29 executables in shared Cargo targets

A private workspace reproduced two failures on 0.22.28. After editing a dependency shared by two helper binaries and an app, building or testing just the app could remove both helpers. An exact replay could also replace a helper built with different features. Stock Cargo kept the helper selected by the last explicit build.

Jato now keeps Cargo's published copies of borrowed executables in an occupied target while invalidating rustc's intermediate files. If a restore would overwrite a different live copy, Jato lets Cargo resolve the selection. The same ownership evidence is available in existing v19 records.

## 2026-12-06 · 0.22.28 mixed Cargo selections

A Cargo workspace with a program, a library and an unrelated integration test reproduced a stale executable on 0.22.24. After editing the library and building the new program, repeating the unrelated test build put the previous executable back. The same test record also restored the old executable into an empty target.

Whole builds now keep observed reads of intermediate outputs with each compiler. A changed producer invalidates downstream compilers and Cargo's copies of their outputs. A changed build script also invalidates borrowed compilers that could have received its directives. The regression suite executes the resulting program after replays and covers a directive delivered through the compiler environment. Version 0.22.28 separates whole-build records and target markers from v18 and rechecks inherited Cargo freshness in legacy targets.

## 2026-12-04 · 0.22.27 warm worktree merges

- A newer incremental session may be published alongside an exact known local session when it better matches observed files. Both use their original compiler-generated names. Native priority is rechecked after staging, and publication takes the donor’s session lock.
- The pinned nightly compiled a real merge from both different inputs and retained a donor-only object installed before the paused compiler began. The merged program and subsequent edits produced their own expected output. Separate tests verified split DWARF identities and current directory listings, macro-read data and build-script values after warm handoff.

## 2026-12-04 · 0.22.26 interrupted snapshot restores

- Killing 0.22.25 during a private regex-syntax build left 14,578,246 unpublished bytes after an otherwise correct retry. Unpublished sessions now share a staging directory per incremental root. A kernel directory lock protects each live publisher. Each retry reclaims at most one abandoned session and a maintenance pass reclaims up to eight per incremental root. With the fix, killing the same real build at 14,578,246 bytes and retrying reduced the abandoned directory to zero bytes and returned the expected executable output.
- Snapshot ranking reads a bounded number of bytes from an already-open regular file, verifies its identity across the read, and uses available digests for target artifacts.

## 2026-12-04 · 0.22.25 opt-in worktree acceleration

- Added bounded incremental snapshot selection using observed file digests for normal Cargo compilations and eligible direct diagnostic and test plans. Each complete session is staged privately. Large tables can use a verified reflink from a live checkout. Legacy snapshots and their keys remain readable.
- Added cross-command seed ranking by compiler outputs observed in the requested build, and native build-script support for selected compiler names, the assembler, and built-in Protobuf descriptor sets.
- The Unicode branch benchmark checks every executable against stock Cargo and counts every word character. A separate three-worktree migration fixture exercised concurrent tests and builds and matched an independent target on all 48 files. [Benchmark method and measurements](bench/README.md#diverging-worktrees)

## 2026-12-04 · 0.22.24 cache correctness audit

Two worktrees added different SQL filenames to a procedural macro's input directory. With 0.22.22 both test binaries contained the base list, even after a whole-build hit. A later run inherited the incorrect test build. A second fixture changed only an input to a script emitting `rustc-env` and reproduced a stale clean direct-test run. Changing an existing workspace file read by the macro served as a passing control.

Whole-build recording now preserves the strongest directory observation across parent, child and retained records. Directory digests include every retained filename. Direct plans bind Cargo's script stdout to its verified script manifest and validate observed files, missing paths, links, directories and script environment inputs. The cache namespaces and target marker advance together. Tests run concurrent worktrees, check the binaries against the live tree and exercise diagnostics after a script input changes.

A standalone release check also caught direct diagnostics invoking the rustup proxy as `rustup` rather than `rustc`. Compiler resolution now preserves its invocation name and resolves relative PATH entries against the recorded working directory.

The audit also covered local supervisor authentication, integer bounds in stored records, concurrent remote staging paths, remote output path validation and streaming uploads and downloads.

## 2026-12-04 — 0.22.23 rewrite replayed `Executable ... (...)` paths to the restoring run's target directory

- **Rewrote replayed `Executable <label> (<path>)` stderr paths on whole-build restores across `CARGO_TARGET_DIR` layouts (`src/session.rs`, `src/direct_exec.rs`, `tests/cargo.rs`):**
  - Previously, when a whole build recorded under default `target/` (where Cargo prints relative paths such as `  Executable tests/bdd.rs (target/debug/...)`) was restored into a different `CARGO_TARGET_DIR` (e.g. an empty out-of-tree target directory), `Roots::mark` / `Roots::unmark` relocated absolute paths (including `--message-format=json` `executable` and `filenames` on stdout), while relative `target/...` paths in replayed stderr still named the original `target/` prefix rather than the active target directory.
  - Added `replayed_for()`, `rewrite_executable_line()`, `resolve_replayed_target_rel()`, and `format_target_rel()` in `src/session.rs` to match each replayed `Executable <label> (<path>)` line against the restoring run's target root or the restored `Manifest`'s `TARGET` outputs on component boundaries, rewrite `<path>` to match Cargo's exact display rule (relative to `cwd` when inside `cwd`, else absolute under the active target directory) while preserving ANSI styling on `Executable`, strip trailing slashes on `CARGO_TARGET_DIR` in `locate()`, and match `exe_rel` by component suffix when attaching `test_label` in `direct_exec::load()` — working immediately for already-cached whole builds with zero `EPOCH` bump or cache invalidation.
  - Covered with unit test `replayed_rewrites_executable_paths_for_restoring_target_and_cwd` (`src/session.rs`) and real-Cargo integration test `whole_build_restore_rewrites_replayed_executable_and_json_paths_to_active_target_dir` (`tests/cargo.rs`) exercising default -> external `CARGO_TARGET_DIR`, default -> in-tree custom `CARGO_TARGET_DIR`, external -> default `target/`, and `--message-format=json` restore + execution.

## 2026-12-04 — 0.22.22 close `direct_test` / `diag` cross-worktree `.rmeta`, pinned-crate, and vendored-crate soundness bugs

- **Closed cross-worktree `.rmeta`/`.rlib`, pinned-crate, and vendored-crate soundness bugs in `src/direct_test.rs` and `src/diag.rs` (`src/direct_test.rs`, `src/diag.rs`, `src/stamps.rs`, `src/main.rs`, `tests/cargo.rs`):**
  - **Root cause (present since `0.22.15`):** In `direct_test::try_run_direct_test()`, Step 4 tracked only `.rlib` (`primary_artifact_rel`) in `expected_cas_ws_deps` and `stale_down`, ignoring companion `.rmeta` files (`produced_rmeta_rel`), and did not record or check `BuildPlan.pinned` (`!manifest.pins.is_empty()`). When a sibling worktree had a newer relocated `BuildPlan` for a dirty downstream crate referencing a foreign `.rmeta` (e.g. another branch's API/body or another worktree's pinned crate), Step 5 fell through to `dep.digest` and materialized that foreign `.rmeta` directly beside a clean or pinned upstream `.rlib` — causing either compile failures (`E0532`/`E0061`), link failures (`crate ... required to be available in rlib format, but was not found in this form` when `.rmeta` and `.rlib` SVHs diverged, as on pinned vendored `pdf-inspector` + `shiftup-pdf`), or silent execution of another worktree's code when APIs stayed compatible. Additionally, Step 3 skipped missing transitive `target_deps` workspace crates, Step 7 shared pinned crate outputs via `<cache>/direct-test/shared/`, and `classify_rustc_failure()` missed `"required to be available in rlib format"`, `E0462`, `E0523`, and `"found possibly newer version"`.
  - **`BuildPlan` v2 & `UNIT_CACHE_VERSION = 2` (`src/direct_test.rs`):** Split `BINDING_VERSION = 1` (preserving existing `DirectTestBinding`s) from `BUILD_PLAN_VERSION = 2` (discarding pre-`0.22.22` plans cleanly) and bumped `UNIT_CACHE_VERSION = 2`. Added `produced_rmeta_size`, `produced_rmeta_mode`, and `pinned: bool` (`!manifest.pins.is_empty()`) to `BuildPlan`; mixed `produced_rmeta_digest` + `pinned` into `repo_variant_hash()`; rejected relocated pinned plans from live matching and CAS reuse (always compiling pinned crates locally for the current checkout); tracked BOTH `.rlib` AND `.rmeta` in `expected_cas_ws_deps` and `stale_down` (propagating dirtiness before `target_live_ok`/`bins_live_ok` and purging `rebuilt_stems` before Step 5); scanned emitted `.rlib`/`.rmeta` with `scan::digest_file` against workspace/target/overlay roots before publishing to `<cache>/direct-test/shared/`; added `discover_local_repo_crates()` so `[workspace] exclude` vendored path crates (such as `vendor/pdf-inspector`, `vendor/lopdf`, `vendor/chrono-tz`, `vendor/tracing-core`) are guarded identically to workspace members; added ironclad Step 5 invariants refusing to materialize any unverified workspace/local crate from a downstream plan's `dep.digest`, refusing conflicting digests across dirty plans, and refusing to shadow a live differing crate artifact on disk; and extended `classify_rustc_failure()` with `E0462`, `E0523`, `"required to be available in rlib format"`, and `"found possibly newer version"`.
  - **Defense-in-depth in `jato diag` (`src/diag.rs`):** Added `pinned: bool` to `CheckPlan` using backward-compatible bit 3 (`flags & 8`) of JCP2 encoding, rebuilt relocated pinned crates locally in Step 2, explicitly authorized clean non-pinned proc-macro `.so` files in `expected_ws_rmeta`, preferred verified `.rmeta` siblings over `.rlib` in cold worktrees, and added the same ironclad Step 4 refusal guard against materializing any unverified workspace crate from a downstream plan's `dep.digest` or conflicting across `to_run` plans.
  - **Guard telemetry (`src/stamps.rs`, `src/main.rs`):** Appended strictly append-only counter `"unverified_ws_dep_fallback"` at slot `92` of `COUNTER_NAMES` (always emitted in `jato stats --json`, shown under `Guards` in `jato stats` when non-zero) whenever `direct_test` or `diag` refuses an unverified workspace-dep materialization and falls back to Cargo.
  - **Regression coverage (`src/direct_test.rs`, `src/diag.rs`, `src/stamps.rs`, `tests/cargo.rs`):** Added real-Cargo multi-worktree tests `direct_test_never_materializes_foreign_rmeta_or_pinned_crate_across_worktrees` (verified to fail on `0.22.21` with exact `E0532` and silent foreign pinned execution, and covering `stale_down` `.rmeta`-only API-compatible body changes and shared-unit pinned isolation) and `direct_test_handles_pinned_vendored_excluded_crate_without_rlib_rmeta_mismatch` (covering pinned `[workspace] exclude` vendored crates without `.rlib`/`.rmeta` SVH mismatch), plus unit tests in `src/direct_test.rs`, `src/diag.rs`, and `src/stamps.rs`.

## 2026-12-04 — 0.22.21 treat `jato diag`'s 600 s default as a reporting goal instead of a hard kill

- **Changed `jato diag`'s default 600 s wait from a hard kill to a soft reporting goal (`src/diag.rs`, `src/main.rs`, `tests/cargo.rs`):**
  - Previously, `jato diag` imposed a default `DIAG_TIMEOUT_SECS = 600` hard wall-clock `SIGKILL` even when `rustc` / `clippy-driver` / `jato check` was actively making progress under heavy multi-lane host load (~380 load average), discarding 10 minutes of compiler work and forcing callers to restart from scratch.
  - Replaced `DIAG_TIMEOUT_SECS` with `DiagBudget` (`DIAG_SLOW_GOAL_SECS = 600`): when `--timeout` is not passed, crossing 600 s emits a single stderr notice with elapsed seconds and live host load (`jato: diag still checking with rustc after 600 s (host load ... on ... CPUs); letting it finish (pass --timeout SECS for a hard limit)`), transitions to blocking `child.wait()` (zero polling CPU), keeps `--json` stdout valid JSON (adding `"slow_goal_exceeded": true`), increments `diag_slow_goal` in `jato stats` (`<N> past 600 s goal` and `counters.diag_slow_goal` in `--json`), and lets the active compiler finish cleanly.
  - Explicit `--timeout SECS` (`1..=86400`) remains a strict hard deadline that kills the compiler process group on expiry and returns `"timed out after <SECS> s checking with rustc. Compiler verification is incomplete."`.
  - Covered with unit tests `diag_budget_soft_goal_reports_once_and_lets_command_finish` and `diag_budget_explicit_timeout_kills_and_bails` (`src/diag.rs`) and real-Cargo integration test `diag_default_soft_goal_reports_and_finishes_while_explicit_timeout_aborts` (`tests/cargo.rs`) exercising both Cargo fallback (`--check`) and direct `rustc` (`try_direct_diag`) paths.

## 2026-12-04 — 0.22.20 close `left_to_cargo_no_prior`, `dt_fb_no_binding`, and small-tool/whole-build eviction churn

- **Closed `left_to_cargo_no_prior` for multi-command populated targets (`src/session.rs`, `tests/cargo.rs`):**
  - Previously, when a target held another recorded command's build in `.jato-builds-v16` (e.g. `jato build` or `jato test`) and the user ran a different command (e.g. `jato clippy` or `jato check`) that was already cached elsewhere, `mostly_built_cached()` intercepted the build before `make()`, `continue_from_cached()` searched `.jato-builds-v16` only for the exact same recipe, returned `left_to_cargo_no_prior`, and ran Cargo unwatched so `.jato-builds-v16` never learned the new command.
  - Both `session::build()` and `session::ready()` now try `command::rest_on(&job, &mut store, &recipe)` when `continue_from_cached()` returns `left_to_cargo_no_prior` or `left_to_cargo_evicted`, resting on the target's verified recorded build once and recording the new command into both the cache and `.jato-builds-v16`. Verified in `populated_target_rests_on_other_recorded_command_instead_of_no_prior`.
- **Closed `dt_fb_no_binding` across Cargo fallbacks and `Cargo.lock` updates (`src/direct_test.rs`, `src/tests_cache.rs`, `src/direct_exec.rs`, `src/main.rs`, `tests/cargo.rs`):**
  - Previously, `DirectTestBinding` was only recorded when `session::ready()` returned `Ready(Some(exec))`; any single-target test in a `.cargo/config.toml` `[env]` workspace taking the `Ready(None)` fallback (e.g. populated targets or right after `Cargo.lock` changed) ran through `tests_cache::run()` without recording a binding, causing repeated `dt_fb_no_binding` fallbacks.
  - Added `direct_test::record_binding_from_observed()` invoked from both sync and parallel supervisor loops in `tests_cache::run()` whenever exactly one test binary runs, capturing Cargo's live runtime env (`[env]`, `CARGO_MANIFEST_DIR`, `CARGO_BIN_EXE_*`, `CARGO_TARGET_TMPDIR`, `LD_LIBRARY_PATH`) relocated via `Roots` into both workspace and repo-wide keys so a single Cargo fallback populates bindings for all sibling worktrees immediately. Verified in `direct_test_records_binding_from_test_runner_with_cargo_config_env`.
- **Fixed cost-density eviction ordering for tiny C/asm tool objects and whole-build manifests (`src/index.rs`, `src/cas.rs`):**
  - Widened `index::evict_entries()`'s LRU sample window from `256` to `2,048` entries (batch `64`), replaced the `1 MiB` byte floor (which had inflated 20 KiB C `.o` files by 50x) with a true `4 KiB` KiB-accurate cost-density formula capped at `+24 hours`, protected `< 60 s` fresh entries strictly above bonused older entries (`FRESH_FLOOR_US`), and scored whole-build manifests by their compact metadata size instead of the multi-GiB sum of their shared refcounted outputs (both on commit/adoption in `src/cas.rs` and for legacy `>= 64`-output manifests in `evict_entries()`). Extended `cost_density_eviction_variants_and_concurrent_eviction_not_damaged` to verify tiny tool objects and whole-build manifests survive eviction ahead of large one-off blobs.

## 2026-12-04 — 0.22.19 per-reason telemetry for `build_left_to_cargo` and `direct_test_cargo`

- **Added per-reason counters for `build_left_to_cargo` (`src/command.rs`, `src/session.rs`, `src/main.rs`, `tests/cargo.rs`):**
  - Converted `command::continue_from_cached()` and `continue_in_target()` to return `Result<Start, &'static str>` classifying every decline into exact reason counters (`left_to_cargo_edit_window`, `left_to_cargo_busy`, `left_to_cargo_no_prior`, `left_to_cargo_diverged`, `left_to_cargo_non_compiler`, `left_to_cargo_evicted`, `left_to_cargo_pinned`, `left_to_cargo_locked`, `left_to_cargo_disabled`, `left_to_cargo_other`), recorded and settled alongside `build_left_to_cargo` in `session::build()`.
  - Surfaced sorted `left_to_cargo: ...` breakdown lines under `Builds` in `jato stats` and raw counter fields in `jato stats --json`, with real-Cargo regression test `build_left_to_cargo_records_exact_reasons_in_stats` covering `disabled`, `diverged`, and `no_prior`.
- **Added per-reason fallback counters for `direct_test_cargo` (`src/direct_test.rs`, `src/main.rs`, `tests/cargo.rs`):**
  - Updated `fallback_log()` to record exact per-reason fallback counters (`dt_fb_no_binding`, `dt_fb_no_plan`, `dt_fb_upstream_plan`, `dt_fb_guard`, `dt_fb_build_script`, `dt_fb_proc_macro`, `dt_fb_missing_cas`, `dt_fb_rustc_extern`, `dt_fb_rustc_inc`, `dt_fb_rustc_failed`, `dt_fb_other`) alongside `direct_test_cargo`, distinguishing structural guard invalidations (`dt_fb_guard`) from missing/ambiguous plans (`dt_fb_no_plan`) on both bound and plain-default lookups.
  - Surfaced sorted `fallbacks: ...` breakdown lines under `DirectTest` in `jato stats` and raw counter fields in `jato stats --json`, verified in `direct_test_red_green_loop_reuses_unit_cache_and_falls_back_soundly`.

## 2026-12-04 — 0.22.18 lock-free `jato run`, 1h eviction churn counters, overlay/orphan sweeping, `jato sweep`, and per-target exclusive bytes

- **Added lock-free verified-fresh fast path for `jato run` (`src/cas.rs`, `src/command.rs`, `src/direct_exec.rs`, `src/session.rs`, `src/main.rs`, `tests/cargo.rs`):**
  - Previously, `jato run` always entered `session::ready()` and blocked on `locks/targets.lock` (`fcntl_setlk`) even when its binary (e.g. `target/debug/shiftup`) was already built and verified fresh on disk — stalling concurrent `migrate`, `prompts-sent`, or `evals` runs for 10–13 minutes whenever Clippy or a BDD test build compiled in the same checkout.
  - Added read-only `Store::detail()`, `command::verify_live_run()`, `build_only_run_variants()` (pairing exact `build_only()` with its `-q`/`--quiet` counterparts since `-q` cannot change Cargo's build graph or produced binary), and `session::try_run_fresh()` before `session::ready()`: performs wait-free MVCC lookup, verifies all observed whole-build inputs hold via `Manifest::holds()`, checks `code == 0`, resolves the unambiguous target via shared `direct_exec::resolve_binary()`, verifies the live executable on disk plus any `TARGET` shared-library outputs (`.so`/`.so.*`/`.dylib`/`.dll`), non-`TARGET` outputs, and removed paths via `Store::holds()`, increments lock-free `build_hit`/`saved_ms`/`direct_exec` counters, and execs directly via `direct_exec::exec_resolved_binary()` — falling back transparently to the normal locked `session::ready()` path on any edit, cache miss, missing/stale binary, or transient `ETXTBSY`/`ENOENT`/`EACCES`.
  - Covered with unit tests `shared_lib_output_detects_unix_and_versioned_shared_libraries` (`src/command.rs`), `build_only_run_variants_pairs_quiet_and_plain_recipes` (`src/main.rs`), and real-Cargo integration test `verified_fresh_run_skips_target_lock_while_concurrent_build_runs_and_falls_back_on_edit` (`tests/cargo.rs`).
- **Added exact 1-hour capacity-eviction churn telemetry (`src/index.rs`, `src/cas.rs`, `src/stamps.rs`, `src/main.rs`, `src/manifest.rs`):**
  - Recorded exact capacity-evicted manifest keys and timestamps in disjoint 3-byte buckets (`[b'E', key[0], key[1]]`, <= 65,536 rows, zero schema change) inside `tables.reasons` during `index::evict_entries()` (excluding variant-cap trims).
  - On subsequent `Store::commit_with_missing()`, if the exact same `(recipe, inputs)` manifest key is recomputed within 1 hour (`3,600 s`), consumes the tombstone and increments strictly append-only counters `evicted_reasked_1h` (slot 90, units) or `build_evicted_reasked_1h` (slot 91, whole builds), surfaced in `jato stats` (`Churn`) and `jato stats --json`, and verified in `cost_density_eviction_variants_and_concurrent_eviction_not_damaged` and `counter_slots_preserve_append_only_on_disk_indices`.
- **Fixed three production disk-hygiene leaks and added `jato sweep` + per-target exclusive bytes (`src/sweep.rs`, `src/diag.rs`, `src/direct_test.rs`, `src/ra.rs`, `src/cas.rs`, `src/main.rs`):**
  - **Bounded `diag` and `direct-test` overlays:** previously `<cache>/diag/<overlay>/{inc,cache}` and `<cache>/direct-test/<overlay>/{inc,cache}` were never swept (growing to `329 GiB` / `~260 GiB` exclusive on a 30-lane host). Added `sweep_incremental_dir_at` and `sweep_overlay_cache_at` (throttled via `.last-swept` to `sweep_interval()` under each overlay's OFD lock) capping `diag` overlays to `2 GiB inc` / `512 MiB cache` (48 h idle expiry) and `direct-test` overlays to `4 GiB inc` / `512 MiB cache`, called on acquire and during idle pruning.
  - **Reclaimed orphaned unlocked `*-working` incremental sessions:** `lock_finalized_crate_dir()` previously skipped any crate dir containing a `*-working` subdir forever even after `rustc` was killed (`rust-analyzer` cancel / `Ctrl-C`), leaking `15.75 GiB` of 5-day-old dead sessions inside active RA targets. Unlocked `*-working` subdirs idle `>= 6 h` whose `.lock` files all succeed non-blocking `try_posix_wrlck` are now reclaimed cleanly, while recent `< 6 h` or locked `*-working` dirs remain strictly protected.
  - **Stopped double-counting `<cache>-ra-targets` in `targets_incremental`:** `sweep_ra_targets_with_report()` now reports per-RA-target incremental totals for `ra.rs`, and `Store::stats()` excludes the container root `<cache>-ra-targets`.
  - **Added `jato sweep [--dry-run] [--json]` and per-target exclusive bytes in `jato stats --storage`:** `jato sweep` inspects or sweeps idle incremental dirs across all tracked targets on demand, reporting per-target exclusive bytes via unprivileged `btrfs fi du -s --raw` (or allocated blocks elsewhere) while skipping busy `targets.lock`, `.cargo-lock`, or held session locks; `jato stats --storage` now measures per-target exclusive/logical/shared bytes in parallel (`Target disk` / `targets_storage`). Covered with unit tests in `src/sweep.rs`.

## 2026-12-04 — 0.22.17 prevent `start_from_cached` from clobbering fresher builds in populated targets and scale variant caps to cache capacity

- **Stopped `start_from_cached()` from overwriting fresher verified builds in populated target directories (`src/command.rs`, `tests/cargo.rs`):**
  - Previously, `session::make()` always called `start_from_cached()` before `rest_on()`. When two commands differed only by output/selector flags in the same target directory (for example `jato test -p pkg --test bdd --no-run --message-format=json` followed by `jato test -p pkg --test bdd`), the second command missed its own whole-build recipe, picked an older cached build of its recipe, overwrote Cargo's fresh `.fingerprint` files on disk with stale ones, and forced Cargo to recompile every crate the first command had just built. Furthermore, `rest_on()` only returned the first matching entry in `.jato-builds`, so an intermediate command like `jato run -p server` pushed on top of a complete test build could cause `recheck_test_units` to distrust the test binary's `dep-*` markers.
  - Added `compiled_output_key()` (normalizing both legacy `<profile>/deps/` and modern `<profile>/build/<pkg>/<hash>/out/` compiled artifacts while keeping `.rmeta` distinct from linked `.rlib`/binaries and ignoring `.d`/`.dwo`/fingerprint files) and `rest_on_over_stale()` inside `start_from_cached()` before `store.restore()` touches disk: whenever the target directory already holds another command's verified up-to-date build whose intact on-disk outputs cover all compiled artifacts of one or more stale parts in the older cached candidate (with `clobbered_stale * 8 >= c_needs_from_cache`, so metadata-only `check -> build` reuse stays untouched), Jato rests on the highest-coverage verified on-disk build instead of clobbering it. Also upgraded `rest_on()` to inspect up to 8 recent distinct recipes with shared `Here::seen` verification and pick the verified up-to-date build with the most files on disk (skipping tainted `dep-*`-input builds for `test_build()`).
  - Covered with unit test `compiled_output_key_normalizes_layouts_and_separates_check_from_link` and real-Cargo integration test `start_from_cached_keeps_fresher_target_build_over_stale_near_across_flag_variants` (testing `run -> test --no-run --message-format=json -> run -> test` and reverse order with 0 recompiles, 0 `build_near`, 0 `build_doubted`, and 0 `test_build_rechecked`).
- **Scaled per-recipe variant caps to configured cache capacity (`src/cas.rs`):**
  - Updated `variants_for_bytes(stored_bytes, cache_limit)` to preserve the conservative `2 / 3 / 6 / 12 / 24` floors on small caches while scaling large recipes up to ~1% of `cache_limit` (clamped to `VARIANTS = 24`), so large shared build-server caches (e.g. `768 GiB`) retain up to 24 variants of ~200–300 MiB shared workspace crates across many concurrent branches while cost-density eviction (`cost_ms / MiB`) continues to bound total cache disk usage.

## 2026-12-04 — 0.22.16 make `JATO_LOAD_AWARE` purely PSI-driven and opt-in (`JATO_LOAD_AWARE=1`)

- **Recalibrated `JATO_LOAD_AWARE` to be purely PSI-driven and opt-in (`src/jobs.rs`, `src/main.rs`, `README.md`, `skills/jato/SKILL.md`):**
  - On busy multi-lane servers where non-compiler workloads (test suites, headless browsers, databases, and app servers) keep whole-host 1-minute `load1` well above CPU count even at moderate kernel CPU PSI, `0.22.15`'s whole-host `load1` clamp (`64 - 1.5*(load1 - 64)` down to floor `8`) would pin compilers to `8–10` slots continuously.
  - Removed the whole-host `load1` clamp from `effective_slot_limit()` so throttling reacts solely to combined 10-second Linux PSI (`cpu + io + 2*mem` above a `15%` deadband, scaling linearly across `15%..85%` down to a higher guaranteed floor `(limit / 4).clamp(2, 16)` = `16` on 64-core), switched `load_aware_enabled()` to opt-in (`JATO_LOAD_AWARE=1`, default off until measured on real multi-lane builds), and kept `host_load1`, `host_cpu_psi10`, `host_io_psi10`, and `host_mem_psi10` unconditionally reported in `jato stats --json`.
  - Updated `load_aware_slot_cap_scales_smoothly_and_preserves_fast_lane` to verify high `load1` + low PSI remains at full `limit` while severe PSI scales smoothly to the floor without blocking `FastMetadata`.

## 2026-12-04 — 0.22.15 direct Cargo-free single-target `jato test` (`BuildPlan`) and load/PSI-aware compiler & linker scheduling

- **Added direct Cargo-free single-target `jato test` (`src/direct_test.rs`, `src/command.rs`, `src/main.rs`, `src/cas.rs`, `src/diag.rs`, `src/direct_exec.rs`, `src/tests_cache.rs`, `src/manifest.rs`):**
  - Every successful linked (`--emit=...link...`) workspace `rustc` compilation now records a compact `BuildPlan` into `index-v3.mdbx` (`check_plans` disjoint scopes `7..=8`, both workspace- and git-common-dir + `Cargo.lock`-keyed), and every successful Cargo single-target `jato test` records a `DirectTestBinding` (scopes `9..=10`) mapping exact CLI flavor (`-p`, `--test`/`--lib`/`--bin`/`--example`, profile, features, `RUSTFLAGS`, `CARGO_PROFILE_*`) to the target's `produced_stem` and runtime `ExecTarget`.
  - On single-target `jato test` (`JATO_DIRECT_TEST=0` disables), Jato verifies all structural guards (`Cargo.toml`, `Cargo.lock`, `.cargo/config*`, `rust-toolchain*`, `build.rs`, `rerun-if-changed`, `--dynamic-linker`, compiler stamp, watched env) in `<1 ms` via `stamps-v3.cache`.
  - When 0 workspace crates in the target's transitive closure are dirty and the live test/binary artifacts match their recorded digests (e.g. repeat runs or the "restore fix" green half of red-green TDD), the test binary executes immediately via `tests_cache::run_single_direct` in `<5 ms` with zero Cargo, zero `rustc`, and zero file copies (`direct_test_clean`).
  - When 1+ workspace crates are dirty (detected strictly by BLAKE3 content digest, immune to backdated mtimes), only the dirty transitive subgraph (including `CARGO_BIN_EXE_*` workspace binaries and their compile-time `env!()` edge into the test binary) compiles directly in parallel topological waves inside an isolated per-worktree overlay (`<cache>/direct-test/<hash>/`), leaving `target/` untouched. Each wave checks a `.d`-depfile-verified content-addressed unit cache (`<cache>/direct-test/shared/`, counter `direct_test_unit_hit`) before seeding full incremental sessions via Btrfs/XFS reflinks from `target/<profile>/incremental/` or CAS saved state (libraries only, authenticated by `RSIC` header + 8-byte option mark and qualified under pinned nightly `-Zincremental-info -Zincremental-verify-ich`), and falls back cleanly to Cargo (`direct_test_cargo`) on any structural change, proc-macro edit, untracked build script, or linker/extern mismatch.
  - Fixed Cargo/`direct_exec`/`direct_test` runtime environment parity so test records created by Cargo hit seamlessly under direct execution: preserved Cargo/rustup default-if-absent env vars (`SSL_CERT_FILE`, `SSL_CERT_DIR`, `CARGO_HOME`, `RUSTUP_*`, `RUST_RECURSION_COUNT`) in `extract_target_with_rustc_env`, avoided `Path::join("")` trailing slashes on root-package `test_cwd`, applied `TestThreads::ParallelDefault` in `tests_cache::run_single_direct`, ordered `<sysroot>/lib/rustlib/<host>/lib` before inherited `LD_LIBRARY_PATH` in `extract_target`, and deduplicated repeated `LD_LIBRARY_PATH` entries preserving first-pass loader precedence in `Manifest::libraries_found_alike()`.
- **Added load- & PSI-aware compiler and linker slot scheduling (`src/jobs.rs`, `src/stamps.rs`, `src/main.rs`):**
  - Samples Linux 1-minute load average (`/proc/loadavg`) and 10-second CPU/I/O/memory PSI stalls (`/proc/pressure/{cpu,io,memory}`, cached for 250 ms) and smoothly scales normal compiler slots, `Priority::HeavyLink` link gates, and `mold --threads=N` down whenever the host is oversubscribed (e.g. 20+ concurrent lanes running test suites alongside compilers), down to a guaranteed floor of `(limit / 8).clamp(2, 8)` while leaving the `FastMetadata` fast-lane (`fast-0..fast-{k-1}`) untouched for interactive `jato diag`. Enabled by default on Linux when `JATO_JOBS` is unset (`JATO_LOAD_AWARE=0` disables, `1` forces).
  - Appended 6 new counters strictly at slots `84..=89` of `COUNTER_NAMES` (`load_throttled`, `load_throttled_ms`, `direct_test_direct`, `direct_test_clean`, `direct_test_unit_hit`, `direct_test_cargo`), surfaced in `jato stats` (`Permits` effective limit & PSI, `Load`, `DirectTest`) and `jato stats --json`.
- **Added regression tests (`src/jobs.rs`, `src/direct_test.rs`, `src/manifest.rs`, `src/stamps.rs`, `tests/cargo.rs`):**
  - Added unit tests `load_aware_slot_cap_scales_smoothly_and_preserves_fast_lane`, `parses_single_target_direct_test_args_and_rejects_unsupported_flags`, `extracts_dynamic_linker_paths_from_rustc_args`, `classifies_incremental_and_extern_rustc_failures`, and duplicate-dir `LD_LIBRARY_PATH` coverage in `a_library_path_is_known_by_what_the_loader_finds_along_it`.
  - Added real-Cargo integration tests `direct_test_red_green_loop_reuses_unit_cache_and_falls_back_soundly` (10 scenarios covering clean instant path, backdated red edit, green instant restore, toggle-back shared unit cache hit, new module `.d` invalidation, direct compile error, `CARGO_BIN_EXE_*` rebuild & rewire, cold sibling git worktree, `build.rs` `rerun-if-changed` fallback, and `--features` binding isolation), `load_aware_permits_report_pressure_in_stats_json`, and `direct_test_seeds_incremental_state_and_verifies_with_nightly_ich`.

## 2026-12-04 — 0.22.14 hashless binary split-debug companions, fresher cross-command seeding, 6 GiB `keep_state` + 10 min `KEEP_FOR`, hermetic test temp/IPC caching, and `jato diag --clippy -- -D warnings`

- **Fixed hashless binary `.rcgu.dwo` split-debug companions and raised `.dwo` inspection cap (`src/split_debug.rs`, `src/command.rs`, `tests/cargo.rs`):**
  - Under Cargo's `build-dir` layout, plain binary targets emit incremental split-DWARF files without a `-<16-hex>` metadata hash (e.g., `shiftup.<cgu>.<session>.rcgu.dwo`), causing `split_debug::unit_name()` to return `None` so `Parts::replaced_companions()` and `Start::unmade()` failed to match regenerated binary CGUs on `build_near` (triggering `build_doubted` wipes and `was not made again` unrecorded builds).
  - Updated `unit_name()` and added `crate_stem()` to accept hashless incremental binary `.rcgu.dwo` names while keeping non-incremental `-cgu.*` and user `.dwo` files rejected, raised `read_regular()` `LIMIT` from `64 MiB` to `256 MiB` (fixing `shiftup_bdd`'s `>64 MiB` CGU `.rcgu.dwo`), and added unit + real-Cargo regression tests (`unit_name_accepts_hashless_binary_and_hashed_library_dwos`, `whole_build_near_handles_binary_split_debug_dwos`).
- **Preferred fresher cross-command whole-build seeds over stale same-recipe `near` builds on empty targets (`src/command.rs`, `tests/cargo.rs`):**
  - Previously, when an empty worktree ran `jato check --workspace --all-targets`, `start_from_cached()` stopped at a stale same-recipe build (e.g., 27 commits behind) instead of comparing against a fresher same-class whole build from another compatible command (such as a landing check's `jato check --workspace --all-targets --locked --message-format=short` on the exact same commit), and `seed_from()` returned on the first >=50% match sorted only by file count.
  - Now compares empty-target `near` candidates (`far > 0`) against a coverage+recency shortlist of same-class seeds using the shared `Here::seen` cache, choosing the seed whenever it strictly increases kept compilations and lowers `far`, covered by `empty_target_seeds_from_fresher_cross_command_build_over_stale_near`.
- **Raised `keep_state()` cap for large crates and tightened CAS state refresh cadence (`src/command.rs`, `src/session.rs`):**
  - Raised `keep_state()` default session size limit from `2 GiB` to `6 GiB` (`JATO_STATE_MAX_BYTES`, still bounded by half the cache budget) so multi-gigabyte incremental sessions such as `shiftup_bdd` (`3.6 GiB`) share across worktrees, shortened `KEEP_FOR` from `3600 s` to `600 s` so CAS saved state stays within minutes of rapid `main` landings, and gated `Mode::Watched` `keep_state()` calls behind `acquire_recorder()`.
- **Expanded hermetic test caching and live `jato why` visibility (`src/observe.rs`, `src/tests_cache.rs`, `tests/cargo.rs`):**
  - Trapped `mknod`/`mknodat` and `bind(AF_UNIX)` (recording newly created filesystem sockets and pre-verified/post-verified abstract sockets via `/proc/net/unix`) and allowed removing/reading cleaned-up paths inside `created && Kind::Absent` test temp directories while keeping external Unix sockets, leaked sockets, and pre-existing outside-file removals strictly rejected (`abstract_socket_table_and_live_listener`, `test_cache_allows_created_dir_cleanup_and_self_bound_unix_sockets`).
  - Emitted `running unobserved ...` in `run_direct()` before `execute()` so `jato why` reports backoff reasons while long test binaries are still in flight.
- **Supported `--no-deps` and trailing `-- <lint flags>` on `jato diag --clippy` (`src/diag.rs`, `README.md`, `skills/jato/SKILL.md`, `tests/cargo.rs`):**
  - Added `--no-deps` and `-- <args>` support to `jato diag --clippy` (e.g. `jato diag --clippy --no-deps -p pkg --all-targets -- -D warnings`), hashing extra lint flags into `diag_unit_fingerprint`, `diag_inc_identity`, and `diag_inc_opts_hash` without altering empty-args fingerprints and forwarding them on Cargo fallbacks (`extra_args_lint_only_and_dedup_detection`, `diag_clippy_forwards_no_deps_and_deny_warnings`).

## 2026-12-04 — 0.22.13 restore append-only counter slot indices in `stamps-v3.cache` and close missing-upstream-plan soundness gap

- **Fixed `COUNTER_NAMES` slot-index shift on existing `stamps-v3.cache` files (`src/stamps.rs`):**
  - `0.22.12` inserted `"diag_verdict_hit"` before `"diag_inc_seeded"` instead of appending it after `"diag_fb_rustc_inc"`, shifting those 5 telemetry counter labels by one slot when reading an existing `stamps-v3.cache` header.
  - Moved `"diag_verdict_hit"` to the end of `COUNTER_NAMES` (slot 83), documented `COUNTER_NAMES` as strictly append-only, and added `counter_slots_preserve_append_only_on_disk_indices` to lock all historical slot indices.
- **Prevented stale-`.rmeta` `jato diag` runs when an upstream workspace crate lacks a `lib` `CheckPlan` (`src/diag.rs`, `src/cas.rs`, `tests/cargo.rs`):**
  - Previously `workspace_crates` only inspected loaded non-test library plans, so if an upstream workspace crate had no `lib` `CheckPlan` (e.g., its build ran unwatched under `JATO_BUSY` or was uncacheable), `jato diag` mistook it for an external third-party dependency and compiled downstream crates against stale `.rmeta` on disk instead of falling back to Cargo.
  - Now populates `workspace_crates` from all loaded workspace plans plus a lazy `Cargo.toml` workspace-member discovery helper (`discover_workspace_member_crates`, zero overhead on the normal fast path), logs `put_check_plans` errors instead of swallowing them, and covers both with `workspace_member_crates_discovers_members_globs_excludes_and_lib_renames` and `diag_falls_back_when_upstream_workspace_crate_lacks_lib_check_plan`.
- **Fixed `decode_for_reuse` and `workspace_twin` handling for legacy `0.22.11` whole-build `jato` exe inputs (`src/manifest.rs`, `src/roots.rs`, `src/command.rs`):**
  - `Manifest::decode_for_reuse()` leaves `own`/`asked`/`parts`/`scripts` in the unparsed tail during `holds()`, which made `is_build_manifest()` return `false` on legacy `0.22.11` whole builds, and worktrees under `$HOME` also store a `..`-prefixed `WORK` twin for `~/.cargo/bin/jato`.
  - Marked `unparsed_build_tail` in `decode_for_reuse()` and lexically normalized `..` in `roots::is_own_jato_path()`, covering both in `build_manifest_skips_own_jato_exe_and_matches_idempotent_out_dir_output`.
- **Hardened copied-binary integration test spawns against Linux `ETXTBSY` (`tests/cargo.rs`):**
  - Added bounded `ETXTBSY` retry helpers (`spawn_retry_etxtbsy`, `output_retry_etxtbsy`) around spawning copied test binaries under multi-threaded `cargo test`.

## 2026-12-03 — 0.22.12 binary `CheckPlan` + `rmeta` index, verified `diag` verdict cache, safe upgrades, `OUT_DIR` healing, test stem backoff, and bounded `incremental/`

- **Safe in-flight upgrades & zero patch-upgrade whole-build invalidation (`src/roots.rs`, `src/main.rs`, `src/manifest.rs`, `src/session.rs`, `src/command.rs`, `src/tests_cache.rs`):**
  - Previously, Cargo's `RUSTC_WRAPPER` stat/exec recorded `/home/ben/.cargo/bin/jato` with its exact BLAKE3 digest in 78/79 live whole-build manifests, both spoiling in-flight builds (`changed while it ran`) during an install and invalidating every cached whole build on every patch upgrade even without an `EPOCH` bump.
  - Captured `roots::own_jato_paths()` eagerly at startup (handling Linux's `" (deleted)"` `/proc/self/exe` suffix), added it to observer `ignore` lists, stripped it when carrying base manifests, and skipped `ABSOLUTE` matches on legacy whole-build manifests in `Manifest::as_recorded()` / `check_readonly()` so upgrading to `0.22.12` keeps existing `0.22.11` whole builds warm.
- **Eviction recovery during commit (`src/cas.rs`, `src/command.rs`):**
  - Added `CommitOutcome::Missing(Vec<Digest>)`, `Store::commit_with_missing()`, and `Store::restage_many()` so if a concurrent capacity eviction removes an object while a build is recording, `command::record()` re-stages only the evicted digest(s) directly from disk, verifies exact BLAKE3 + encoding matches, and retries commit instead of losing the whole build. Also tightened `variants_for_bytes()` for `>= 1 GiB` entries to `2`.
- **Eliminated persistent-target `OUT_DIR` `only_there` poisoning (`src/manifest.rs`, `src/scripts_cache.rs`, `src/command.rs`):**
  - `cc-rs` (`flag_check.c`) and `aws-lc-sys` (`include/openssl/*.h`) check `!path.exists()` before creating helper files in `OUT_DIR`; clean builds record them as `State::Absent` inputs AND as `Output`s, which previously missed on persistent targets that already held the exact same bytes, forcing re-runs that recorded all 96 files as `TARGET` `State::File` (`only_there`) inputs.
  - Added `Manifest::idempotent_out_dir_output()` (strictly inside Cargo `build/.../out/...`, requiring exact BLAKE3 + raw-encoding match on disk while still missing on any foreign/modified bytes), preferred clean candidates in `scripts_cache::lookup()`, healed poisoned `builds_here` chains onto clean cached candidates in `continue_from_cached()`, and raised the default `continue_from_cached` busy threshold to `2.5x` cores while preserving explicit `JATO_BUSY`.
- **Binary `CheckPlan` encoding, `(is_clippy, lock_hash)` prefixing, O(1) `SCOPE_REPO_BY_RMETA`, seamless JSON migration, verified verdict caching, and stale `overlay/inc/` refresh (`src/diag.rs`, `src/stamps.rs`):**
  - Replaced JSON `CheckPlan` serialization (895 MiB uncompressed across 5,174 repo plans) with compact `JCP2` binary encoding, prefixed `SCOPE_REPO_V2` by `(is_clippy, lock_hash)` (falling back to mode-only prefix when gitignored `Cargo.lock` is absent), added O(1) `SCOPE_REPO_BY_RMETA` point lookups for `adopt_plans_after_whole_build_restore()` / `load_workspace_plans()` / `refresh_fresh_plans()`, raised `REPO_GUARD_VARIANTS` to `48`, and added one-time OFD-locked migration of legacy JSON `SCOPE_WORKSPACE` / `SCOPE_REPO` rows so existing worktrees suffer zero cold start.
  - Added strictly-verified `DiagVerdict` caching (storing raw `rustc --error-format=json` stderr + all `.d` `dep_sources`, validated live against `diag_unit_fingerprint()` + every source/upstream `.rmeta`/guard/compiler stamp/watched env; counter `diag_verdict_hit`, opt-out `JATO_DIAG_VERDICT_CACHE=0`, shared cross-worktree only when portable and pruned alongside `.rmeta`s).
  - Updated `seed_overlay_inc_for_crate()` to refresh stale `overlay/inc/` sessions whenever `existing_secs < plan.recorded_at_secs` and an authenticated metadata-only source is newer (fixing stale pre-merge incremental sessions when checking downstream crates after an upstream change).
- **Test env exclusions & automatic 24 h binary-stem backoff (`src/tests_cache.rs`):**
  - Bumped `TEST_EPOCH` to `v8` and excluded `REX_*`, `CLAUDE_CODE_TMPDIR`, `GPG_TTY`, `TERM_SESSION_ID`, `ITERM_SESSION_ID`, `TMUX_PANE`, `STY`, and `WINDOWID` in `excluded_env()`.
  - Added 24 h per-(repo, binary stem[, positional filter]) automatic unobserved (`run_direct`) backoff (`JATO_TEST_BACKOFF`, default `86400`, `0` disables) for structurally uncacheable binaries (network, external Unix sockets, event limit, `/proc` scan, seccomp listener), reporting unobserved execution and original cause in `jato why` while preserving per-filter caching for pure unit tests inside mixed binaries.
- **Bounded target `incremental/` sweeping (`src/sweep.rs`, `src/main.rs`):**
  - Added idle-crate expiry (`JATO_INCREMENTAL_MAX_AGE`, default `18h`) and per-target byte budget (`JATO_TARGET_INCREMENTAL_MAX_BYTES`, default `8GiB`, supporting `K`/`M`/`G`/`KiB`/`MiB`/`GiB`) to lock-safe incremental sweeping while still honoring the 1-hour `grace` window, `-working` sessions, POSIX `s-*.lock`, and Cargo `.cargo-lock`.
- **Added regression tests (`src/manifest.rs`, `src/cas.rs`, `src/diag.rs`, `src/tests_cache.rs`, `src/sweep.rs`, `tests/cargo.rs`):**
  - Added unit tests `build_manifest_skips_own_jato_exe_and_matches_idempotent_out_dir_output`, `commit_with_missing_reports_evicted_objects_and_recovers_after_restage`, `check_plan_binary_roundtrip_legacy_json_migration_and_rmeta_rescue`, `excluded_env_and_binary_stem_backoff_helpers`, and `incremental_sweep_enforces_idle_max_age_and_per_target_byte_cap`.
  - Added real-Cargo integration tests `jato_upgrade_mid_build_and_across_builds_preserves_whole_builds`, `persistent_target_matching_out_dir_probe_reuses_clean_script_and_whole_build`, `diag_caches_verified_verdicts_and_invalidates_on_any_change`, and `test_binary_stem_backoff_and_rex_env_exclusion`.

## 2026-12-03 — 0.22.11 fix stale `SCOPE_WORKSPACE` plans after `build_near`, multi-variant CAS matching, and `-p`/`--all-targets` parity with target reporting

- **Adopted matching `SCOPE_REPO` `CheckPlan`s on partial whole-build restores & fixed `live_rmeta_matches` / `sources_match` precedence (`src/command.rs`, `src/diag.rs`):**
  - Previously, `adopt_plans_after_whole_build_restore()` only ran on full `build_hit` restores — never on `start_from_cached` (`build_near`), `continue_from_cached` (`build_continued`), or `seed_from` (`build_seeded`) — and `load_workspace_plans()` / `by_stem` / `PrimaryPlanRank` ranked `!relocated` above `live_rmeta_matches` (and did not check `sources_match` on cold stems). Whenever a persistent worktree merged a `.rs`-only upstream change (same `Cargo.lock`, same stems) and got a `build_near`, Cargo skipped compiling the restored upstream crates, leaving `SCOPE_WORKSPACE` stuck on stale pre-merge plans that shadowed the matching `SCOPE_REPO` plans and triggered full upstream rebuilds (invalidating downstream incremental query caches in `jato diag`).
  - Extended `adopt_plans_after_whole_build_restore(job, store, manifest, leave)` to run on full `build_hit`, `start_from_cached`, `continue_from_cached`, and `seed_from` for all kept (`!leave[idx]`) `.rmeta` outputs (skipping redundant writes when `SCOPE_WORKSPACE` already matches).
  - Updated `load_workspace_plans()`, `by_stem`, `PrimaryPlanRank`, and `refresh_fresh_plans()` (with per-call file-digest caches to keep lookups fast) so `live_rmeta_matches` and `sources_match` rank ahead of stale `!relocated` plans, and added clean CAS-backed `(stem, digest)` variant resolution (`by_stem_digest`) so cold upstream stems select the exact clean `SCOPE_REPO` `.rmeta` digest referenced by downstream `target_deps` instead of cascade-rebuilding when multiple valid digests coexist in `SCOPE_REPO`.
- **Aligned `jato diag -p PKG` / `--workspace` with `jato check` + `--all-targets` and added target-level reporting (`src/diag.rs`):**
  - Added `--all-targets` to `jato diag`. Without `--all-targets`, both direct (`try_direct_diag`) and Cargo fallback (`run_cargo_diag`) check default lib + bin targets (`is_default_check_target`), avoiding pulling unrelated `--all-targets` test stems on `-p PKG` while ensuring direct and Cargo fallback paths always check the exact same target set.
  - Kept `"unchecked_packages"` strictly "any target that did not run" (even when overlapping `"packages"` if one target of a package failed before a sibling target ran) and added `"targets_checked"`, `"targets_unchecked"` (on halted runs), and `"targets_skipped"` (on non-`--all-targets` `-p`/`--workspace` runs) to `--json` and text output across both direct and Cargo fallback paths.
- **Added regression tests (`src/diag.rs`, `tests/cargo.rs`):**
  - Added unit test `target_label_formatting_matches_direct_and_cargo_conventions` (`src/diag.rs`).
  - Added `diag_near_build_adopts_workspace_plans_and_live_rmeta_beats_stale_workspace_plan` (verifying zero untouched upstream rebuilds after a `.rs`-only upstream merge + `build_near` in a persistent worktree and in a cold 3rd worktree with multi-variant `SCOPE_REPO`) and `diag_package_scope_matches_cargo_check_and_reports_checked_unchecked_and_skipped_targets` (verifying `-p PKG`, `-p PKG --all-targets`, skipped/checked/unchecked target reporting, and same-package halt overlap across both direct and Cargo fallback paths).

## 2026-12-03 — 0.22.10 surface halted upstream errors, Cargo-fallback `unchecked_packages`, transitive `target_deps` & `captured_inc_mark` preservation, and zero-valued JSON counters

- **Surfaced blocking upstream crate diagnostics on halted `jato diag` runs (`src/diag.rs`):**
  - Previously, passing explicit downstream `FILE` arguments built `filter_set`, which dropped upstream crate compiler errors into `other_files_failed: true` without adding them to `diagnostics` (`errors: 0`, `diagnostics: []`).
  - `parse_rustc_json_diagnostics()` now returns `ParsedRustcDiags` preserving skipped error-severity items in `other_errors`. Whenever an upstream failure halts compilation before selected targets finish (on both direct and Cargo fallback paths), those blocking upstream error diagnostics are included in `--json` (`diagnostics` + `errors`) and text output alongside `"unchecked_packages"`, `"unverified_files"`, and `"note: stopped after an upstream crate failed; not checked: ..."`.
- **Reported `"unchecked_packages"` and `not checked:` on Cargo fallback paths too (`src/diag.rs`):**
  - `run_cargo_once()` now tracks non-`custom-build` Cargo `"compiler-artifact"` and `"compiler-message"` package identities (plus any error-emitting `custom-build` targets). When Cargo halts early on an upstream crate, `run_cargo_diag()` moves unreached requested packages into `"unchecked_packages"`, attributes the failed upstream package in `"packages"`, populates `"unverified_files"`, and prints the same `"note: stopped after an upstream crate failed; not checked: ..."` line as direct mode.
- **Stopped `refresh_from_hit` from truncating transitive `target_deps` or dropping `captured_inc_mark`, and fixed `capture_unit_inc_mark` + incremental seed freshness (`src/diag.rs`):**
  - Because `command::record()` omits non-`--extern` `-L dependency=` files from `Unit` `manifest.inputs`, `refresh_from_hit()` (`report = None`) previously overwrote complete `SCOPE_REPO` plans recorded on cache misses (`report = Some(report)`) with direct-extern-only `target_deps` (triggering `diag_fb_rustc_extern` fallbacks in cold worktrees and relocated `--all-targets` plans) and dropped `captured_inc_mark`. `enrich_plan_from_existing()` now preserves fuller observed `target_deps` and `(captured_inc_mark, captured_target_dir)` across `refresh_from_hit()` and `store_check_plan()`, `load_workspace_plans()` / `by_stem` / `PrimaryPlanRank` / `adopt_plans_after_whole_build_restore()` rank plans with transitive `target_deps` ahead of older truncated plans, and `plan_mat_dirs` also includes `-L` search directories explicitly requested by `plan.args` that Step 4 materialized into `overlay/target/`.
  - Fixed `capture_unit_inc_mark()` to read depth-1 crate dir names from `report.state` instead of `report.paths` (which ignores `incremental/`), restoring Priority 1 (`ExactOrCaptured`) and Priority 2a (`captured_target_dir`) metadata-only incremental seeding, and updated `seed_overlay_inc_for_crate()` to try the fresher of `.jato-inc-v2` sibling diag overlays and CAS `state_recipe` first with automatic fallback to the other.
- **Emitted all known counters at `0` in `jato stats --json` (`src/cas.rs`, `src/main.rs`):**
  - `Store::stats()` now seeds all `stamps::COUNTER_NAMES` at `0` so `jato stats --json` always prints `"diag_fb_rustc_inc": 0` (and every other known counter) rather than omitting zero-valued keys, while human-readable `jato stats` continues skipping zero-valued trailing raw counters.
- **Added regression tests (`src/diag.rs`, `tests/cargo.rs`):**
  - Extended `parses_direct_rustc_json_diagnostics_and_flags_missing_crate_fallback` and added `cargo_package_id_and_search_arg_helpers_handle_modern_and_legacy_layouts` (`src/diag.rs`).
  - Added `diag_halted_upstream_reports_diagnostics_and_unchecked_on_direct_and_cargo_paths` (covering zero-valued `stats --json` counters, direct explicit-file upstream error reporting + `unchecked_packages`, and Cargo-fallback `-p` / file `unchecked_packages` even with a `build.rs` crate) and `diag_unit_hit_preserves_transitive_target_deps_and_captured_inc_mark` (verifying a 2-level external transitive dependency chain + Priority 2a `captured_inc_mark` seeding in a cold 3rd worktree after a 2nd worktree's Unit cache hit with `JATO_STATE_MIN_MS` disabled).

## 2026-12-03 — 0.22.9 fix `jato diag` `--emit=link` incremental poisoning, unchecked-crate reporting, and restored-worktree plan adoption

- **Fixed false `"missing optimized MIR"` errors from `--emit=link` -> `--emit=metadata` incremental seeding (`src/diag.rs`, `src/stamps.rs`, `src/main.rs`):**
  - Previously (`0.22.6`–`0.22.8`), `CheckPlan` stripped `--emit` without recording whether the compilation was metadata-only, and `adopt_dep_graph_mark()` unconditionally overwrote `dep-graph.bin`'s 8-byte `tracked_options_hash` after checking only the `RSIC` compiler-version header. When a workspace crate selected a `cargo build`/`cargo test` (`--emit=dep-info,metadata,link`) plan, `jato diag` seeded its `--emit=link` `dep-graph.bin` (containing cached `optimized_mir` dependency nodes on generic/inline functions in upstream workspace or vendored path crates such as `pdf-inspector`), bypassing `rustc`'s `--emit` guard and failing with `"missing optimized MIR"` whenever `jato diag` rebuilt the upstream crate with `--emit=metadata`.
  - Recorded `is_metadata_only` and `captured_inc_mark` in `CheckPlan` (populating `state_recipe` only for metadata-only plans), gated `adopt_dep_graph_mark()` with `MarkAdoption` (`ExactOrCaptured` for `target/` and `captured_target_dir`; `SameOptionsDifferentRoot` only for metadata-only CAS `state_recipe` and `.jato-inc-v2` sibling overlays authenticated by a 32-byte `.jato-opts` hash via `diag_inc_opts_hash`), stamped `overlay/inc/` with `.jato-inc-v2` so pre-0.22.9 poisoned overlays self-clean automatically, preferred `is_metadata_only` plans in `PrimaryPlanRank`, and added defense-in-depth fallback (`RustcFallback::Incremental`, counter `diag_fb_rustc_inc` / `rustc_inc=` in `jato stats`, wiping that crate's `overlay/inc/<dir_name>`) on any `"missing optimized MIR"` or `"incremental compilation error"`.
- **Reported unchecked downstream crates on upstream wave halt (`src/diag.rs`):**
  - When an upstream wave fails and `jato diag` halts before later waves, `packages` now lists only executed packages, `--json` includes `"unchecked_packages"` (and adds skipped explicit files to `"unverified_files"`), and text output prints `note: stopped after an upstream crate failed; not checked: ...`.
- **Fixed full-workspace rebuilds on first `jato diag` after a whole-build restore & isolated per-stem overlay deps (`src/diag.rs`, `src/command.rs`):**
  - Mixed `produced_rmeta_digest` into `SCOPE_REPO`'s variant hash (`repo_variant_hash`, raising `REPO_GUARD_VARIANTS` to 16) so sibling branches editing `.rs` files under the same `Cargo.lock` never overwrite `main`'s `CheckPlan`, added `live_rmeta_matches` ranking in `load_workspace_plans()`, and added `adopt_plans_after_whole_build_restore()` on `Scope::Build` hits so restored worktrees immediately gain private `SCOPE_WORKSPACE` plans pointing to the original build's `captured_target_dir`/`captured_inc_mark`/`state_recipe`.
  - Isolated rebuilt `.rmeta` outputs into per-stem `overlay/deps/<produced_stem>/` subdirectories with per-plan transitive `-L dependency=` flags so multiple feature-unification stems in one `jato diag` run never share a flat dependency directory.
- **Added regression tests (`src/diag.rs`, `tests/cargo.rs`):**
  - Extended unit tests for `MarkAdoption::ExactOrCaptured` and `RustcFallback::Incremental` (`missing optimized MIR` and incremental ICEs).
  - Added `diag_never_seeds_link_dep_graph_into_metadata_and_reports_unchecked_crates` (reproducing the `pdf-inspector -> shiftup-pdf -> downstream` link-build chain, verifying planted downstream `E0308` reporting, `"unchecked_packages"` / `not checked:` output on upstream errors, `.jato-inc-v2` self-cleaning, and `diag_fb_rustc_inc` recovery) and `diag_whole_build_restore_adopts_workspace_plans_immune_to_sibling_branch_edits`.

## 2026-12-03 — 0.22.8 fix `jato diag` Call-1 `work-products.bin` cache discard and `SCOPE_REPO` feature-stem hijacking

- **Fixed `rustc` discarding seeded `dep-graph.bin` + `query-cache.bin` on Call 1 (`src/diag.rs`):**
  - Previously (`0.22.6`–`0.22.7`), `stage_inc_session_from_dir()` and `stage_inc_session_from_cas()` copied all `*.bin` files — including `work-products.bin` — while intentionally omitting `metadata.rmeta` and `*.o`. When `rustc` loaded `work-products.bin` and found `metadata.rmeta` missing (`incremental: could not find file for work product: metadata.rmeta`), it discarded the entire seeded query cache and re-typechecked every module cold (`type_check_crate` ~22× slower, total ~4.7× slower on stable `rustc`).
  - Added `is_diag_inc_table()` so seeding stages **only** `dep-graph.bin` and `query-cache.bin` (never `work-products.bin`, `.rmeta`, or `.o`). Both stable and pinned nightly (`-Zincremental-info -Zincremental-verify-ich`) immediately reuse unedited modules warm on Call 1 with zero warnings.
- **Fixed relocated `SCOPE_REPO` feature-unification stem hijacking (`src/diag.rs`):**
  - Previously, `primary_by_target` ranked relocated `SCOPE_REPO` plans solely by `recorded_at_secs`. When a sibling worktree recorded a newer plan under a different feature-unification stem (e.g. `--features ...` or `--all-targets` vs `-p <pkg>`), an active worktree jumped mid-session to the sibling's stem set, discarding all cached `.rmeta`s in `overlay/cache/` and risking `diag_fb_rustc_extern` fallbacks on unbacked externs.
  - Updated `primary_by_target` to rank by `(guards_valid, !relocated, produced_rmeta_digest.is_some(), all_externs_backed, self_present, target_present, overlay_cached, recorded_at_secs)`, keeping worktrees pinned to complete plans matching artifacts already in `effective_target` or `overlay/cache/`.
- **Strengthened regression test coverage (`src/diag.rs`, `tests/cargo.rs`):**
  - Extended `adopt_dep_graph_mark_rejects_header_mismatch_and_hardlinks` to assert `stage_inc_session_from_dir` omits `work-products.bin`, `metadata.rmeta`, and `*.o` while creating `<stem>.lock`.
  - Added `!log.contains("could not find file for work product")` assertions on both local-target and CAS `saved state` seeding in `diag_seeds_incremental_state_across_worktrees_and_verifies_with_nightly_ich`.
  - Added `diag_relocated_plan_prefers_matching_stem_affinity_over_newer_sibling_feature_stem` proving a newer sibling `--features extra` `SCOPE_REPO` plan never hijacks a worktree whose `target/` / `overlay/cache/` matches the default-feature stem.

## 2026-12-03 — 0.22.7 fix `SCOPE_REPO` vendored-crate poisoning in `jato diag` and `recipes.lock` false coalescing across divergent worktrees

- **Fixed cross-worktree `SCOPE_REPO` `workspace_crates` poisoning (`src/diag.rs`):**
  - Previously, when one sibling worktree temporarily vendored an otherwise external crates.io dependency (e.g. `vendor/sqlx-core`), its `CheckPlan` was written into shared `SCOPE_REPO` and every other worktree unconditionally inserted `plan.crate_name` into `workspace_crates`, causing every downstream crate with a direct `--extern` to that crates.io dependency to fail `"missing upstream workspace CheckPlan"` in an infinite Cargo fallback loop.
  - `load_workspace_plans()` now ignores relocated `SCOPE_REPO` plans whose `crate_root` or `package_manifest` does not exist on disk in the current `workspace_root`, and `try_direct_diag()` applies the same on-disk existence check before populating `workspace_crates` (also protecting a worktree after it removes a temporary vendored crate).
- **Eliminated `recipes.lock` false coalescing serialization across divergent branches/worktrees (`src/command.rs`):**
  - Previously, `queue()` hashed only `(recipe, digest_of_crate_root_file)` (e.g. `src/lib.rs`). When many sibling worktrees or a merge gate compiled the same multi-file crate (`check`, `clippy`, or `test`) on different branches, their command-line `recipe` and untouched `src/lib.rs` matched identically, serializing all divergent builds single-file behind `fcntl_setlk` on `recipes.lock` for tens of minutes while CPU permits sat idle.
  - Replaced `queue()`'s key with `coalesce_key()` (`"jato recipe coalesce v2"`), fingerprinting `recipe`, crate root, every `--extern <name>=<path>` artifact via `store.digest_placed()` (O(1) mmap `stamps-v3.cache` lookup and session-independent for `.rlib`), and for workspace crates all sibling `.rs` files in `source_dir` / `src/` + `Cargo.toml` (capped at 1024 files) and `OUT_DIR` files (capped at 64 files), gracefully skipping the lock above the cap. Added lock-free atomic counters `coalesce_waits` and `coalesce_wait_ms` surfaced in `jato stats` (`Coalescing` line) and `jato stats --json`. Identical concurrent compilations still coalesce (`stored == 2, hit == 6`); divergent branches compile fully in parallel.
- **Added deterministic regression tests (`tests/cargo.rs`):**
  - `diag_ignores_vendored_crate_plans_from_sibling_worktree` reproduces the exact sibling-worktree vendored crate scenario (and removal in the vendoring worktree), asserting `rustc-direct` with `diag_fb_upstream_plan == 0`.
  - `divergent_worktrees_compile_same_crate_in_parallel_without_false_coalescing` enforces a simultaneous `rustc`-entry barrier across two worktrees for both Case A (identical `src/lib.rs`, different submodule `src/sub.rs`) and Case B (identical `app` sources, different upstream `leaf` `--extern` `.rmeta`), proving parallel execution with zero timing flakiness.

## 2026-12-03 — 0.22.6 fix `jato diag` first-run incremental seeding across checkouts and vendored `upstream_plan` fallbacks

- **Made the first `jato diag` after `jato check` / `merge main` / whole-build restore genuinely warm incrementally (`src/diag.rs`, `src/command.rs`, `src/stamps.rs`, `src/main.rs`):**
  - Removed the unconditional 3rd `--remap-path-prefix=<overlay_target>=/proc/self/cwd/target` flag when `!has_out_dir_materialized`: `rustc` tolerates different `--out-dir`, prepended `-L dependency=`, and `--error-format=json`, but hashes every `--remap-path-prefix=` flag into `dep-graph.bin`'s `tracked_options_hash`, which previously caused `rustc` to ignore seeded `target/<profile>/incremental/` sessions on Call 1.
  - Added `diag_inc_identity()` (cached in `AUX_KIND_MARK`): runs two live 1-line `rustc` probes (`same` vs `other` with one dummy `--remap-path-prefix`, verifying `header == other_header && mark != other_mark`) to learn the exact `<crate>-<base36>` incremental directory name (never picking a newer `--test` dir after `--all-targets` when checking `lib`), exact `RSIC` compiler-version header prefix, and exact 8-byte option mark.
  - Updated `seed_overlay_inc_for_crate()` to stage ONLY `*.bin` query/dep-graph tables (`dep-graph.bin`, `query-cache.bin`, `work-products.bin` — never `.rmeta` or `.o`), create the sibling empty `<stem>.lock` file required by `rustc`, strictly verify `RSIC` header bytes and `nlink == 1` (`adopt_dep_graph_mark`) before adopting ONLY the 8-byte option mark when needed, and seed in priority order: (1) same worktree's `effective_target/<profile>/incremental/<inc_dir_name>` whenever newer than `overlay/inc/` (auto-refreshing after every `merge main` + `jato check`), then when cold (2a) `plan.captured_target_dir`, (2b) Jato's BLAKE3-verified CAS `saved state` via `CheckPlan.state_recipe` (`Manifest::decode_verified` + `materialize_raw_object`), or (2c) sibling diag overlays. Added atomic counter `diag_inc_seeded` surfaced in `jato stats` (`inc seeds`).
- **Fixed spurious `diag_fb_upstream_plan` fallbacks on untouched vendored/patched crates behind crates.io deps (`src/diag.rs`):**
  - Direct workspace `--extern` edges still strictly fall back on any missing `CheckPlan`, while transitive `target_deps`-only crates behind third-party registry dependencies (e.g. `tracing -> vendor/tracing-core`) now only fall back when a plan for that crate has changed sources.
- **Added nightly `-Zincremental-verify-ich` qualification & header/hardlink rejection tests (`src/diag.rs`, `tests/cargo.rs`):**
  - `adopt_dep_graph_mark_rejects_header_mismatch_and_hardlinks` proves mismatched `RSIC` compiler headers and hardlinks (`nlink > 1`) are rejected untouched.
  - `diag_seeds_incremental_state_across_worktrees_and_verifies_with_nightly_ich` qualifies both same-worktree `--all-targets` seeding and cross-worktree CAS `saved state` seeding (after deleting `wt1/target/` and editing an upstream signature in restored `wt2`) under `JATO_TEST_NIGHTLY` with `-Zincremental-info -Zincremental-verify-ich`, asserting zero `ignoring cache` / lock-file warnings and immediate `E0061` detection.

## 2026-12-03 — 0.22.5 fix relocated `jato diag` upstream `.rmeta` shadowing, stale `overlay/target/`, and `Cargo.lock` guard fallback loops

- **Fixed relocated `CheckPlan` stale upstream `.rmeta` shadowing (`src/diag.rs`):**
  - When a downstream crate ran from a relocated `SCOPE_REPO` `CheckPlan` (captured in another worktree with the same Cargo metadata hash) while a clean upstream workspace crate already matched its fresh `produced_rmeta_digest` on disk (`live_ok == true`), Step 4 previously fell back to comparing live disk against the relocated downstream plan's older `target_deps` digest and materialized the other worktree's stale `.rmeta` from CAS into `overlay/target/`, shadowing the checkout's own fresh `target/` metadata (causing false missing-item errors and `E0460` fallbacks in sibling worktrees).
  - Step 2 now walks both `--extern` args and transitive workspace `target_deps` into `closure`/`rev_deps`/waves (restricting `workspace_crates` to `lib`/`proc-macro` targets), records verified clean on-disk workspace artifacts in `verified_live_ws_deps` so Step 4 never overrides them with relocated `target_deps`, marks clean intermediate crates dirty when their recorded `target_deps` digest differs from a newer live upstream `.rmeta` (preventing `E0460` and stale re-exports), forces rebuilds on relocated legacy plans without `produced_rmeta_digest`, and feeds `verified_live_ws_deps` into `diag_unit_fingerprint()`.
  - Cleans `overlay/target/` on every `jato diag` run (alongside `overlay/deps/`, preserving `inc/` and `cache/`) so previously materialized `.rmeta`s can never linger on `-L dependency=<overlay>/target/...`.
- **Eliminated `diag_fb_guard` `Cargo.lock` thrashing & repeat fallback loops (`src/diag.rs`, `src/cas.rs`):**
  - Keyed `SCOPE_REPO` `CheckPlan`s by `(plan_key_hash, guard_hash)` (53-byte key, bounded to `REPO_GUARD_VARIANTS = 6` most recent epochs per `(repo, target_stem)` via `put_check_plans_with_deletes`) so concurrent worktrees on different `Cargo.lock`/manifest commits no longer clobber each other's repo-scoped plans.
  - Added `refresh_fresh_plans()` in `run_cargo_once()`: whenever a Cargo fallback reports `"reason": "compiler-artifact"` with `"fresh": true`, verifies compiler stamp, `watched_env`, `!plan_sources_changed`, and exact live `.rmeta` BLAKE3 match on disk before refreshing that clean upstream crate's `guard_files` digest, ending infinite `diag_fb_guard` fallback loops after `Cargo.lock` merges.
- **Added regression test coverage (`tests/cargo.rs`):**
  - `diag_relocated_plan_respects_live_upstream_divergent_worktrees_and_lockfile_refresh` exercises the exact relocated-downstream + fresh-live-upstream bug (direct and transitive `A -> B -> C`), divergent upstream edits across two worktrees in both orders, single-worktree `A -> B -> A` oscillation, and `Cargo.lock` guard refresh across two concurrent lockfile epochs.

## 2026-12-03 — 0.22.4 widen link-gate concurrency, seed `jato diag` incremental overlays, and cache upstream `diag` `.rmeta`s

- **Widened `link-gate` concurrency & added wait-queue telemetry (`src/jobs.rs`, `src/main.rs`):**
  - Raised `link_slots(limit)` from `(limit / 16).clamp(1, 4)` (`4` on 64-core) to `(limit / 3).clamp(2, 24)` (`21` on 64-core, `10` on 32-core, `5` on 16-core, `2` on 4–8-core). Because `Priority::HeavyLink` holds its link slot across the full `rustc` codegen+link lifetime (up to minutes for large test binaries, not just the 5–12 s `ld.mold` phase), capping at 4 serialized 60-test `jato test --workspace` runs while leaving >60% of CPU slots idle. Dynamic `mold --threads=N` scaling (32 idle -> 4 busy) keeps parallel linking bounded without starving CPUs.
  - Added `link_waiting` to `PermitStats` and `jato stats` (`+21 link-gate, N held, M waiting` when queued) so link-gate queuing is immediately visible alongside CPU slot waits.
- **Seeded cold `jato diag` incremental overlays via copy-on-write reflinks (`src/diag.rs`, `src/cas.rs`):**
  - Added `seed_overlay_inc_for_crate()` to `FICLONE` completed `s-*` session directories (skipping `.lock` and `*-working`, capping ext4 copies at `64 MiB`) from `target/<profile>/incremental/` (or `plan.captured_target_dir` for cold sibling worktrees) into cold `<cache>/diag/<hash>/inc/` directories before compiling, and prepended Jato's canonical `--remap-path-prefix=<WORK>=/proc/self/cwd` and `--remap-path-prefix=<TARGET>=/proc/self/cwd/target` flags before user args so seeded incremental sessions match Cargo's flags and emitted `.rmeta`s stay path-portable.
- **Cached rebuilt upstream `.rmeta`s across consecutive `jato diag` calls and sibling worktrees (`src/diag.rs`, `src/stamps.rs`, `src/main.rs`):**
  - Keyed upstream `.rmeta` reuse by content-addressed `diag_unit_fingerprint()` (`plan_key_hash`, `rustc_stamp`, `args`, `cwd`, `env`, `guard_files`, `watched_env`, live `sources`, exact `--extern` and transitive non-extern `.rmeta`/`target_deps` digests) plus `.d` depfile `extra_sources` (catching edits or deletions to newly added `mod foo;` files and skipping persistence on out-of-workspace `include*!()` paths).
  - Reuses Tier-1 per-worktree `overlay/cache/<stem>.{meta,rmeta}` across consecutive downstream `jato diag` calls and Tier-2 portable `<cache>/diag/shared/<xx>/<fp>.{meta,rmeta}` across sibling worktrees when `scan::digest_file` confirms neither checkout nor target path is embedded (auto-pruned to `<= 256` entries / `<= 2 GiB` / `<= 7 d`). Added lock-free atomic counter `diag_rmeta_hit` surfaced in `jato stats` (`upstream rmeta hits`) and `jato stats --json`.

## 2026-12-03 — 0.22.3 fix `jato diag` upstream metadata soundness, fallback loops, build-script env reuse, and `ar` / pipelined `.rmeta` whole-build recording

- **Fixed `jato diag` upstream metadata soundness (`src/diag.rs`):**
  - Keyed `CheckPlan` storage by `plan_key_hash()` (`target_id_hash + produced_stem`) instead of `target_id_hash()` alone so feature-unified library stems (e.g. plain `cargo check` vs `--all-targets` / `cargo test` dev-dependency unification) never overwrite each other in `check_plans`.
  - Replaced single-hop upstream checks with a full transitive workspace closure (`closure` + `rev_deps`) and forward dirty propagation (`A -> B -> C`), rejecting any unresolved workspace `--extern` stem (`"missing upstream workspace CheckPlan"`) instead of silently reading stale `target/` metadata, verifying upstream `produced_rmeta_digest` against disk/CAS, recording all observed non-`.rs` workspace inputs (`include_str!`, `include_bytes!`, proc-macro files) in `sources`, validating guards across the entire closure, and clearing stale `.rmeta`/`.d` files in `overlay/deps/` before Wave 0 while preserving `overlay/inc/`.
- **Fixed `jato diag` non-test fallback loop & added per-reason telemetry (`src/diag.rs`, `src/stamps.rs`, `src/main.rs`):**
  - Filtered sibling `test_harness` plans out when checking explicit non-test files (`!has_inline_tests`) that already match a non-test target so stale `test=True` plans never trigger infinite plain `jato check -p` fallback loops, and passed `--all-targets` automatically when falling back for `"missing upstream workspace CheckPlan"` or `"missing test-harness CheckPlan"`.
  - Added 12 lock-free atomic `diag_fb_*` counters in spare `stamps-v3.cache` header slots (`MAX_COUNTERS = 96`, rolling-upgrade safe), summarized under `Diag` in `jato stats` (`fallbacks: ...`) and exposed in `jato stats --json`.
- **Fixed build-script & test cache env busting across agent lanes (`src/scripts_cache.rs`, `src/tests_cache.rs`, `src/command.rs`):**
  - Aligned `scripts_cache::script_recipe()` (`SCRIPT_EPOCH` v6) with Cargo + Jato whole-build env semantics (`script_keyed_env()` + `JATO_KEY_ENV`, omitting `PATH` since `manifest.which` already verifies every `PATH` lookup) and recorded all emitted `cargo:rerun-if-env-changed=` vars in `manifest.env` (`command::script_env_deps()`), stopping per-lane agent/session/instance env vars (`CLAUDE_*`, `CODEX_TOOL_CALL_ID`, `REX_*`, `DATABASE_URL`, etc.) from breaking cross-worktree build-script reuse.
  - Excluded ephemeral agent-session/invocation harness IDs (`CLAUDE_PID`, `CLAUDE_CODE_SESSION_ID`, `CLAUDE_CODE_MESSAGING_*`, `CODEX_*`, `ANTIGRAVITY_*`, `INVOCATION_ID`) from `tests_cache::excluded_env()` (`TEST_EPOCH` v7).
- **Fixed whole-build and build-script recording blockers (`src/observe.rs`, `src/command.rs`):**
  - Stopped `Use::Probe | Use::Read | Use::Execute` on an already-removed path (`access.removed && symlink_metadata().is_err()`) and `Access::absorb` (`saw_own_removal`) from setting `access.probed = true`, fixing false `"it examined .../out/libpsm_s.a before writing it"` / `libaws_lc_*_crypto.a` rejections whenever `cc-rs` calls `fs::remove_file(dst)` before `ar cqD` calls `stat(dst)` in a reused target.
  - Allowed pipelined `TARGET` `.rmeta`/`.rlib`/`.so` hardlink-uplift + unlink (`first.same_contents(&stamp) && stamp.ctime >= first.ctime`) in `command::record()` without false `"changed while it ran"` errors.

## 2026-12-03 — 0.22.2 fix `jato diag` build-script fallbacks, cache eviction storm, and parallel linker oversubscription

- **Eliminated `jato diag` 86% Cargo fallback rate on multi-worktree workspaces (`src/diag.rs`, `src/command.rs`):**
  - Parsed Cargo's build-script output (`<target>/<out_dir>/../run/stdout` in modern Cargo build-dir layout and `output` in legacy layout) during `CheckPlan` capture and legacy plan guard verification so `cargo:rustc-env=` variables injected by `build.rs` are no longer checked against the caller's shell environment (`watched_env`), while still guarding `build.rs`, `OUT_DIR` deps read by `rustc`, and `rerun-if-changed` files when `build.rs` emits `rustc-cfg`/`rustc-flags` or `OUT_DIR` files.
  - Merged `SCOPE_WORKSPACE` and `SCOPE_REPO` plans per target in `load_workspace_plans()`, ranking valid workspace > valid repo > newest stale so sibling worktrees immediately inherit fresh matching plans after `Cargo.lock`/`Cargo.toml` merges or vendored path-dependency edits, and added read-only-on-fresh `refresh_from_hit()` on `Scope::Unit` cache hits so cache-hit Cargo fallbacks update stale workspace plans.
  - Filtered Cargo target directories (`target/` or any directory containing `CACHEDIR.TAG`) out of `git_modified_rs_files()` and `collect_rs_files()`, normalized `--remap-path-prefix=<WORK>=/proc/self/cwd` back to `workspace_root` in JSON diagnostics and `.d` depfiles, and exposed `"fallback_reason"` in `jato diag --json`.
- **Stopped 768 GiB cache eviction storm & false `damaged` counts (`src/index.rs`, `src/cas.rs`):**
  - Lowered LRU `used` refresh interval on cache hits from 60 minutes to 5 minutes (`LRU_TOUCH_INTERVAL_US`) so hot shared dependencies never age out before their first refresh under high multi-worktree turnover while keeping >99% of hits read-only.
  - Upgraded `entries_by_lru` (backward-compatible 80-byte value alongside legacy 72-byte rows) to store each entry's exact stored byte footprint (`entry_stored_bytes`) and switched eviction protection to cost-density (`cost_ms / MiB`, capped at +60 min) so compact shared crates outrank multi-hundred-MiB single-lane WIP linked binaries.
  - Replaced flat 24-variant history with size-aware `variants_for_bytes()` (`24` for `<32 MiB`, `12` for `32–128 MiB`, `6` for `128–512 MiB`, `3` for `>=512 MiB`) so giant binaries/rlibs stop consuming 78% of the cache budget.
  - Verified `entry_still_present()` in `Store::restore()` before marking missing objects as `damaged`, stopping concurrent-eviction races from inflating `damaged` or triggering redundant `retire()` writes.
- **Auto-tuned heavy parallel linker concurrency and `mold` thread count (`src/facts.rs`, `src/jobs.rs`, `src/session.rs`, `src/command.rs`, `src/main.rs`):**
  - Detected heavy parallel links (`bin`/`test`/`dylib`/`cdylib` including `[[test]] harness = false` default-`bin` targets using `mold` or `lld`, excluding `.rlib` and metadata-only checks) and assigned them `Priority::HeavyLink` (`slot_kind = 3`, wire-compatible with `0.22.1` supervisors).
  - Added a fair-shared bounded link gate (`locks/jobs/link-0..link-{K-1}`, `K = (limit / 16).clamp(1, 4)` = 4 on 64-core hosts, kernel POSIX lock handed across `exec` with strict `link_slot -> normal_slot` lock order and `SIGKILL` release) reported in `jato stats`.
  - Dynamically appended `-C link-arg=-Wl,--threads=N` (or `--threads=N` for direct `-C linker=mold`) at `Command` spawn time without mutating cache recipes or explicit user thread flags (and skipped when `MOLD_DEBUG` is set): full 32 threads when idle (`held <= limit / 4`), scaling smoothly down to `4..16` threads under load (`JATO_LINKER_THREADS=0` disables).

## 2026-12-02 — 0.22.1 serialize `Env::sync()` under `write_mu` and `index-writer.lock`

- Fixed an intra-process `libmdbx` crash (`dxb_sync_locked: Assertion 'legal4overwrite' failed`, exit 134) observed under heavy multi-threaded builds (`jato test --workspace`) on 0.22.0: because `index-v3.mdbx` is opened with `MDBX_NOSTICKYTHREADS`, `libmdbx`'s `env_owned_wrtxn()` treats any active write transaction in the same process (`basal_txn->owner != 0`) as owned by the caller of `mdbx_env_sync_ex()`, skipping `lck_txn_lock` and racing with a sibling thread's commit inside `dxb_sync_locked()`.
- `Env::sync()` (`src/mdbx.rs`) now always acquires `self.inner.write_mu`, and `WriteGuard::commit_synced()` / `WriteGuard::commit_and_sync_now()` (`src/index.rs`, `src/cas.rs`) keep `index-writer.lock` held across `env.reader_check()` + `env.sync()` so every caller follows one strict global lock order (`index-writer.lock` -> `write_mu` -> `libmdbx lck_txn_lock`). Added a 12-thread concurrent writer+syncer stress regression test (`concurrent_write_transactions_and_sync_never_abort_under_nostickythreads`).

## 2026-12-02 — 0.22.0 zero-bloat storage, direct incremental `rustc` `jato diag`, single-Cargo `run`/`test`, fast-lane scheduling, and shim state fast-path

- **Storage reliability & zero bloat (`index-v3.mdbx` + `stamps-v3.cache`):**
  - Added cross-process `libmdbx` steady sync (`note_commit_needs_sync(128, 5)`) and `Env::reader_check()` outside the writer lock (`WriteGuard::commit_synced`) so MVCC freelist pages recycle continuously across short-lived processes instead of growing `index-v3.mdbx` into gigabytes between syncs.
  - Upgraded the shared lock-free mmap cache to `stamps-v3.cache` (auto-sized 128–512 MiB from host RAM via `sysconf`, ~4.19M slots on a 256 GiB host; legacy `stamps-v2.cache` auto-cleans after idle grace without `SIGBUS` during rolling upgrades), moved all monotonic telemetry counters to lock-free atomics in its header so cache hits are 100% read-only against `index-v3.mdbx`, switched manifest compression to zstd level 1, and added `rlib_by_raw_key` (disjoint stamp bit `1 << 61`) for ~30 ns cross-worktree `.rlib` session-independent digest reuse.
  - Refreshed reused object `mtime` (`touch_path_now`) at every `stage_file()` object-reuse site and bounded `sweep_strays()` grace (`<= 60 s`) to eliminate concurrent staging vs sweeping races.
  - Made `keep_state()` skip external `CARGO_HOME` registry/git crates and fast crates below `JATO_STATE_MIN_MS` (default `500` ms) while always zstd-compressing `dep-graph.bin` / `query-cache.bin` incremental tables.
  - Fixed `src/split_debug.rs` to ignore empty `.rcgu.dwo` stubs (no `.debug_info.dwo` section or 0 bytes) cleanly without aborting whole-build recording.
- **Direct incremental `rustc` (`CheckPlan`) `jato diag` & calm auto-sharded `rust-analyzer`:**
  - Added `check_plans` sub-DB in `index-v3.mdbx` (backward-compatible lazy creation on existing `0.21.0` caches — zero cold cache reset) and `src/diag.rs`: every successful workspace `rustc`/`clippy-driver` compilation records a compact zstd `CheckPlan` keyed by workspace and git common dir.
  - Rebuilt `jato diag` (and `jato diag --clippy`) directly on `CheckPlan` + `rustc`/`clippy-driver` in isolated per-worktree overlays (`<cache>/diag/<hash>/`), validating toolchain + `Cargo.toml`/`Cargo.lock`/`.cargo`/build-script guards in <1 ms via `stamps-v3.cache`, reflinking missing upstream `.rmeta`/`.rlib`/`.so`/`OUT_DIR` deps from CAS in cold worktrees, running dirty workspace waves in parallel unobserved, honoring unsaved editor buffers via private bind-mount without spawning RA, and falling back cleanly to targeted `jato check`/`jato clippy` whenever manifests or build scripts change. Deleted `src/ra_cli_check.rs` and stripped old RA diagnostic pull/retry/verifier hacks from `src/ra_cli.rs`.
  - Auto-tuned `src/ra.rs` defaults for dedicated Rust dev servers (threads, memory cap, max backends), added worktree sharding (`JATO_RA_MAX_WORKTREES`, default `6`) with isolated `-s<N>` target dirs, unified CLI navigation queries onto compatible backends regardless of `checkOnSave`, added immediate unloading of deleted worktree folders, fair-share eviction preferring surplus shards over sole repo backends, and `.jato-ra-origin` tracking so `src/sweep.rs` prunes deleted-repo `<cache>-ra-targets/` after 1 h grace.
- **Dev-loop speedups:**
  - Added `src/direct_exec.rs` to capture verified primary executable metadata and Cargo runtime env during `session::ready()`, eliminating the second Cargo invocation on unambiguous `jato run` and single-target `jato test` (`--test <name>`, `--lib`, `--bin <name>`, `--example <name>`) while preserving `tests_cache` replay and `CARGO_BIN_EXE_*` relocation across worktrees (`direct_exec` counter).
  - Added `Priority::FastMetadata` and a bounded fast-lane overflow pool (`fast-0..fast-{k-1}`, `(limit / 8).clamp(2, 8)` on hosts with `limit >= 4`) to `src/jobs.rs` for `jato diag` and `--emit=metadata` checks, keeping global fair sharing across concurrent builds, 200 ms anti-starvation for normal builds, and kernel POSIX lock `SIGKILL` release.
  - Added `STATE_STUB` (`STUB + 16`) in `src/fast/abi.rs`, `src/fast/shim.rs`, and `src/observe.rs` to fast-path `rustc`'s ignored depth>=2 `incremental/<crate>/<child>` syscalls (`openat`, `stat*`, `access*`, `unlinkat`, `mkdirat`, `renameat*`) with zero kernel traps while keeping depth-1 `<crate>` observed identically to `JATO_NOTES=0`, and closed `..` path-traversal bypass in `Tracker::ignored()`.

## 2026-12-02 — 0.21.0 maintenance-free NVMe-native storage (`libmdbx`, lock-free mmap stamps, OFD locks)

- Replaced SQLite (`rusqlite` / `libsqlite3-sys`) entirely so Jato requires zero `VACUUM`, zero scheduled maintenance passes, and zero manual `jato gc` under continuous heavy multi-agent load on NVMe servers.
- Vendored official amalgamated `libmdbx` v0.13.12 (`third_party/libmdbx/`, Apache-2.0) behind an ABI-stable C shim (`jato_mdbx.c`) compiled with `cc = "1"` (no `bindgen`/`libclang`, passes Rust 1.89 MSRV and Linux `x86_64`/`aarch64`). `index-v3.mdbx` uses `MDBX_NOSUBDIR | MDBX_ACCEDE | MDBX_NOSTICKYTHREADS | MDBX_NORDAHEAD | MDBX_SAFE_NOSYNC` (default low-page allocation so retired pages recycle and shrink tail space automatically without `VACUUM`), process-wide `Env` deduplication (`src/mdbx.rs`), inline O(1) object refcounting and live byte/count aggregates (`_stored_bytes`, `_logical_bytes`, `_raw_bytes`, `_object_count`, `_entry_count`), inline expiry of `ran` (>14 d), `storage_minutes` (>60 min), `targets` (>7 d), and `aux` (4096 cap), and automatic dead-reader recovery.
- Replaced `stamps-v1.sqlite3` with `stamps-v2.cache` (`src/stamps.rs`): a fixed-size sparse 128 MiB (`JATO_STAMPS_MB`) lock-free 8-way set-associative mmap atomic seqlock cache (~1M slots, 128-byte aligned, ~30 ns cross-process reads, inline per-bucket LRU eviction, dead-PID recovery, zero GC). `Manifest::holds_parallel`, `Manifest::differences_parallel`, and `command::record` now run a single parallel pass directly against `StampCache` with zero stamp prefetching.
- Replaced all per-key lock and stamp files under `locks/` with single-file Linux Open File Description (`F_OFD_SETLK`/`F_OFD_SETLKW`) byte-range locks (`src/ofd_lock.rs`) across 5 fixed pool files (`index-writer.lock`, `targets.lock`, `recipes.lock`, `probes.lock`, `env-init.lock`), moved `mark-*`/`held-*` probe caches to `index-v3.mdbx` `aux` and sweep throttling to `targets`, and moved probe scratch dirs to `tempfile::tempdir()`. Inline rotating shard sweeps during normal commits reclaim crashed temps, orphan shards, and legacy v1/v2 SQLite and per-key lock files automatically after idle grace (`JATO_STRAY_GRACE_SECS`, default 600 s). Clients start fresh on `index-v3.mdbx` cleanly.
- Fixed a parallel unit-test flock-inheritance race in `sweep::tests::busy_profile_reclaims_only_finalized_sessions_and_keeps_shell` (explicit `File::unlock()` before `drop`) and replaced `README.md` with a fresh rewrite.

## 2026-12-02 — automatic disk bounds, separate stamp store and faster diagnostics

- On the shared 64-core Btrfs build host (`/home` 3.5 TB), 27 busy checkouts accumulated ~400 GB of orphaned `incremental/<crate>-<hash>` folders inside project targets (up to 44 hashes per crate; 114 GB in one checkout) and 110 GB under `~/.cache/jato-ra-targets/`. At the same time, `index-v2.sqlite3` had grown to 4.27 GB (44.3M `stamps` rows, 1,617/1,671 dead `builds` rows, `auto_vacuum=0`), causing `preload_stamps()` to allocate ~6 GiB RSS and burn 20–30 s per `jato` invocation. Unswept `objects/tmp-*` (3.24 GB), orphan object shards, and ~156k stale lock files also accumulated.
- Version 0.20.15 moves file-digest stamps into a separate auto-vacuuming `stamps-v1.sqlite3` database capped at 1M rows / 7 days (`JATO_MAX_STAMPS`) and replaces full-table preload with targeted per-inode `prefetch_stamps()`. `Store::maybe_maintain()` runs throttled automatic housekeeping every 10 minutes (`JATO_MAINTAIN_SECS`), `evict()` preserves filesystem headroom (`JATO_MIN_FREE`), `CommitGuard` unlinks rolled-back objects, `remove_entry()` deletes matching `builds` rows, and `jato gc` compacts legacy freelists into `auto_vacuum=INCREMENTAL` while sweeping `<cache>-ra-targets/`.
- Added lock-safe incremental sweeping (`src/sweep.rs`) keeping the 2 newest `<crate>-<hash>` directories per crate (`JATO_KEEP_INCREMENTAL`) while protecting anything modified in the last hour (`JATO_INCREMENTAL_GRACE`), `-working` sessions, and active POSIX `.lock` / `.cargo-lock` holders. It runs opportunistically on project targets and periodically on `<cache>-ra-targets/` (also expiring abandoned RA targets after 7 days via `JATO_RA_TARGET_MAX_AGE` and trimming old backend logs). `jato stats` now shows tracked incremental usage across targets (`Targets`) and reclaimed totals (`Swept`).
- For `jato diag` on explicit files, Jato now scopes `git status` synchronization and post-check stale-view checks to owning packages and transitive local workspace dependencies (preventing unrelated edits from flooding `rust-analyzer` with `didOpen` turns or aborting the run), checks targeted Cargo targets before escalating to `--all-targets` when needed, makes the analyzer fallback wait configurable (`JATO_DIAG_ANALYZER_WAIT`), raises default `JATO_RA_IDLE_SECS` to 1800 s, and starts the shared `rust-analyzer` daemon in its own transient systemd user scope (`systemd-run --user --scope`, opt-out `JATO_RA_SYSTEMD_SCOPE=0`) so it does not live inside a caller's service cgroup.

## 2026-12-02 — background checks on shared worktrees

- Observed seven workspace checks using one analyzer target, six waiting for its lock. In an isolated two-worktree project, attaching the second editor started checks in both worktrees without a save. With `check.workspace=false`, saving a file ran Cargo with `-p` for its package. With `JATO_RA_CHECK_ON_SAVE=0`, the editor still returned the type error and neither automatic check ran.

## 2026-12-02 — Ruff measurements with Jato 0.20.14

- Built Ruff’s CLI in three new checkouts with warm caches. Median build times were 1.90 s for Jato, 38.35 s for Kache and 69.72 s for sccache. With empty caches and targets, the same tools took 138.11 s, 120.03 s and 96.31 s. The harness checked the CLI’s output after every build, edit and undo.
- Checked all 55 Ruff packages in linked Git worktrees. In a fresh worktree the median was 9.91 s, 40.73 s, 81.92 s for Jato, Kache and sccache respectively. Each tool also ran the 33 source-file tests after the check.
- Recorded the source of each CLI diagnostic. Rustc identified the cold type error in all three trials, rust-analyzer reported all 15 warm type mismatches, and rustc verified all 15 repairs. The standalone editor used the same Rust 1.100.0 analyzer. [Measurements and reproduction](bench/README.md#ruff)

## 2026-12-02 — cancelled diagnostics in a shared analyzer

- ShiftUp’s `steps.rs` diagnostic returned a server cancellation in one worktree and took 392 seconds in another. The toolchain requests a retry when changes cancel a diagnostic. Jato already retried up to twelve times, then passed the final cancellation through. The CLI now gives the analyzer five seconds across the batch, cancels only its own request when that time expires, and verifies the remaining files with rustc. It keeps the original deadline, editor buffers and per-file coverage checks.
- Packed-storage CI read the target-lock fixture’s ready file between its creation and its first write. The wrapper now renames the complete dependency path into place before the reader can proceed.

## 2026-12-02 — Ruff measurements with Jato 0.20.13

- Built Ruff 0.17.6 with Jato, Kache and sccache, using private caches and eight Cargo jobs per tool. In three fresh checkouts the CLI build took a median 1.90 s, 33.39 s and 63.19 s respectively. The harness ran the executable after each build and checked edited and restored output.
- Extended the diagnostic benchmark to require compiler coverage for a repaired file and to check the precise source line of a moving E0282. All 15 inference probes returned the compiler error on the edited line. [CLI build samples](bench/ruff-0.20.13/cli-build.json) · [Diagnostic samples](bench/ruff-0.20.13/feedback.json)

## 2026-12-02 — empty diagnostics in a shared worktree

- A complete LSP report with an empty item list can also be rust-analyzer’s fallback when it skips a file. The shared backend’s ready notification applies to the group. Jato now uses the package compiler verification for selected files that returned no findings, checks coverage of each file, and reports an incomplete result if coverage is missing. A regression holds the backend ready and returns an empty report for a broken sibling worktree, then for a repaired module and an uncompiled file. Compiler failures and incomplete checks both exit nonzero.

## 2026-12-02 — false inference error on a route

- Standalone rust-analyzer and Jato both reported E0282 on a route that rustc accepted. A standard-library example reproduced it by asking for a generic handler with deeply nested state. An isolated experiment traced it to the analyzer's trait-solver depth limit. In 0.20.12, ordinary CLI diagnostics ask the stock compiler to verify inference findings. The compiler accepted the unchanged route, reported a real missing annotation added to the same file, and accepted the repair. [Reproduction](bench/ra-inference/README.md)

## 2026-12-02 — native dependencies and cold diagnostics

- Ruff's parallel allocator build left the old target directory in the debug strings of 53 of 62 archive members. Jato now supplies the C compiler's debug-path mapping on the pass-through path, with the original stdin attached. The enclosing build script still verifies its inputs. A second miss in native crates came from expecting a relative path ending in `..` to be a symlink. Jato now checks the absolute symlink and the relative directory separately.
- A Ruff diagnostic stalled in `rustup which rustc` with a concrete compiler already supplied. The shared daemon now selects the client's compiler for the backend and its seed. For an immediate compiler check on saved files, `jato diag -p PACKAGE [FILE]` checks that package and its dependencies without starting the analyzer.
- A two-crate test built under 0.20.10 gave two compiler hits and a test hit in a new 0.20.11 checkout. The whole build was recorded on the first run and replayed on the next. [Ruff timings](bench/history.md#native-dependencies-in-a-new-checkout)

## 2026-12-02 — diagnostic freshness and coverage

- At ShiftUp commit `ceb313236`, Jato 0.20.9 reported zero errors for `staff_runs.rs` after a 167-second cold load and again in 41 ms warm. Rustc reported E0599 at line 107. Enabling rust-analyzer’s experimental diagnostics reproduced E0599 on that line and E0425 for removed names in a small crate.
- Independently held a clean pull across an atomic disk edit and sent a query to an already-warm backend during a reload. Both returned zero on 0.20.9. CLI pulls now wait for ready analysis, reject incomplete responses, synchronize edited source text and check for rewrites before printing. Compiler-check deadlines cancel the check’s process group.

## 2026-12-02 — Ruff development benchmarks

- Compared Jato 0.20.9, Kache 2.4.0 and sccache 0.20.1 on Ruff 0.17.6. Three synchronized trials built the 314-compilation CLI and checked its edited output, then six matched trials checked the parser in linked Git worktrees and ran all 811 parser tests. The fresh-worktree parser check took a median 78.5 ms, 3.60 s and 5.93 s respectively. sccache had the fastest cold CLI build.
- Measured saved diagnostics, navigation, watch feedback and two live editors against the same rust-analyzer directly. A terminal definition took 5.6 ms warm. Two editors in different Ruff worktrees held 0.96 GiB proportional resident memory through Jato and 2.43 GiB with standalone analyzers. A separate fixture check confirmed that changing only a Python input invalidates a stored pass. [Samples and reproduction](bench/history.md#ruff)

## 2026-12-02 — test verification during a Jato installation

- ShiftUp’s test began at 22:57 UTC and stopped at 23:05. The 0.20.7 installation landed at 22:59:49. Lint and test passed when sharing one target. Replacing the Jato executable during a compiler feature probe reproduced the exact verification error on 0.20.8, including with no lint running. The original log did not name the caller.
- Version 0.20.9 checks the compiler wrapper’s executable against the supervisor before asking it to mount the target. A wrapper started from a replacement installation can compile through the existing unmounted path. Cargo’s test runner and the helper that drains observer requests use the running Jato executable through procfs.
- The Cargo regression queues a test behind a check, replaces the binary while both are live, and verifies that the test runs and its pass is stored. A separate build script calls `unshare` and verification stops before any test runs, naming the executable and the call.

## 2026-12-01 — Linux binary releases

- For each new package version on main, GitHub Actions builds the Linux x86_64 and aarch64 executables on native Ubuntu 22.04 runners. Each archived binary runs a Cargo project with a build script, restores it into an empty target, and reuses a passing test. Publication waits for both architectures and the full Rust CI matrix.
- The first native ARM64 release test caught an `EINVAL` compiling its build script. The preload library used the x86_64 directory-open bit, which asks for direct I/O on ARM64. Version 0.20.8 uses each architecture’s directory and temporary-file flags, checks both against libc at compile time, and gives ARM64 fresh cache keys.
- The README includes binary installation and checksum verification, and compares cold builds, restores and edits using the recorded three-way ripgrep benchmark.

## 2026-12-01 — executable loaders, configured targets and directory inputs

- Fedora's GNU linker placed the interpreter at `0x41000` in a Rust 1.89 hello-world executable. Jato 0.20.6 replayed a test pass after only its private loader changed. With the same cache, 0.20.7 ran the build script and test again and reused the next pass. Replacing a loader between exec and test exit also prevents publication. Sparse ELF fixtures exercise distant headers, truncated data, both word sizes and both byte orders.
- Two Cargo checkouts restored the same build into their separately configured relative target directories. Hosted CI exposed a second spelling without a bind mount. Kernel-reported directory descriptors and Cargo’s paths containing `..` now identify the same temporary files throughout observation. Removing a binary target also removed its Cargo depfile. The replanned target and its subsequent restore matched the files in an independent build.
- Opening a directory for fsync alone produced two test misses after an unrelated entry was added. Observing actual enumeration produced a hit and still reran a listing test when a newly added name made it fail.
- A real rust-analyzer trace showed the idle timer unloading a sibling worktree during a definition request. A delayed two-worktree response lost the sibling’s open buffer before the change. Idle maintenance now waits for shared requests, including retries and workspace-ready queues.
- Reproduced Olo’s missing `rust_out` on nightly-2026-11-14 with both workers occupied until rustdoc exited. The runner now hands control directly to rustdoc’s test process. The seven-ignored case prints its summary, and a deliberately failing doctest returns its own output and status.

## 2026-12-01 — CI on stable and Rust 1.89

- Reproduced the split-debug test failure with `CI=true`. The fixture now explicitly enables Cargo incremental compilation and Jato saved state, and still checks the debugger IDs and the actual handoff.
- Reproduced the lock-test failure with Cargo 1.89 after plain Cargo used the shared target. The retry phase now keeps the original lock files and moves the disposable artifacts aside, so the verified retry is exercised on every run.
- The first remote verification also caught a passing orphan test that was correctly rejected with an incomplete trace. The fixture now identifies its sleeper by process-group adoption and runs the same single binary twice with replay enabled. Both runs must leave a live sleeper, with two cache misses and zero stored passes. Both toolchain jobs now finish even when one fails.

## 2026-12-01 — test output held open after exit

- A real Cargo test spawning `sleep 600`, printing to both pipes and exiting 1 reproduced the hang in 0.20.4. Reaping the direct process now starts a 100 ms output grace. A final snapshot drains already queued bytes, including when another process is writing continuously. Writer identification is bounded, and the test keeps responsibility for its descendants.
- On this host the failing run returned in about 0.2 s after the fixture signaled its exit in sequential, parallel and observation-disabled modes. The next binary ran and the service survived. Additional cases exercise payloads larger than the pipe capacity, a write after the test was reaped, a continuous writer and reaping the observer helper while the suite is still active. Older cached test passes lack the exit-time survivor check and warm again under a new test key.

## 2026-12-01 — editor buffers and externally edited Rust files

- Reproduced Olo’s report with a real editor and rust-analyzer. The 0.20.4 CLI returned the old line-one type error after the saved file moved the error to line three and reversed its types.
- Track whether each editor’s text matched disk at open/change, and acknowledge saves. CLI queries temporarily use the saved file for clean holders and preserve dirty editor text, including through deferred requests and retries. Diagnostics, navigation columns and previews use the queried text. Status JSON lists the authenticated peer PID and each client’s held documents.

## 2026-12-01 — split DWARF after edits

- The ShiftUp builder 5 debug trace showed a verified retry after a single old-session .rcgu.dwo went missing. Reproduced with two crates, two checkouts and unpacked split DWARF. After two edits on 0.20.2, nine of ten companion names in the executable were missing. The retry compiled the graph twice and did not restore them.
- Version 0.20.4 reads the compilation unit’s DWARF name and ID from the observed ELF. A compiler record includes the original sibling filename when rustc copies a reused codegen unit. A saved incremental session travels only with matching verified external outputs. An older filename can be superseded only when one successful observed compiler owns the same primary outputs and the same crate’s split debug group.
- The fixture validates IDs from the linked program in the cold build, a checkout edit, a local edit, a whole restore and a restore from individual compiler entries. A conflicting pre-existing companion declines a saved-state handoff. An isolated copy of ShiftUp at 89dbcb021 built shiftup-evalstats with its development profile. A leaf edit in another checkout started from a 46-unit build and the added test passed.

## 2026-12-01 — shared targets and concurrent index writers

- Paused a plain Cargo consumer with its dependency metadata ready. A concurrent 0.20.2 whole-build restore changed that metadata underneath Cargo. On 0.20.3 the bytes remained identical and Cargo completed. A forced retry preserved the inodes of all three native Cargo lock files.
- An independent SQLite writer held a private index for 11.5 seconds after the compiler misses. Four concurrent 0.20.2 builds lost their publications. Fourteen builds with queued transactions all recorded on the same fixture. Passive checkpoints allow active readers to keep their WAL snapshots.
- A script replay used to prune every file it had not written in OUT_DIR, including a probe source it had read. Replays now keep these inputs. A pre-existing target input with no recorded producer still pins the whole build.

## 2026-12-01 — measuring cache growth on a shared build host

- At 07:42 UTC the live CAS held 415.58 GiB of distinct payload and 0.27 GiB of charged records. The surviving records referenced 633.97 GiB before cross-record deduplication. Of 271.92 GiB of surviving objects born in the preceding hour, about 105 GiB was saved rustc state, 75 GiB executable output and 67 GiB Rust archives. Only 28.36 GiB was born after the rapid-edit default went live. Older portable records did not retain their writer.
- A separate 07:47 UTC Btrfs scan measured 252.36 GiB of compressed data extents for 431.81 GiB referenced in the object tree. At 08:06 UTC the 500 GiB limit triggered a trim. Samples twenty seconds apart went from 498.92 to 448.00 GiB charged and 1,732 entries were evicted.
- Version 0.20.2 accounts for new objects and records in the inserting transaction, including remote adoption. Recent counts survive eviction. Fast stats distinguish the logical budget, filesystem headroom and the last explicit physical scan. Disk scans run outside index transactions and a failed scan preserves the previous result.

## 2026-12-01 — repeated edits and concurrent builds

- In two private Olo checkouts of `cbaef90c`, check followed by Clippy ran zero third-party compilers for `olo-app --all-targets`. A subsequent `test --lib` required linked libraries. After editing the second checkout only `olo_app` compiled. Starting with both `olo-app` and `olo-sync` selected, narrowing to `olo-app` after another source edit compiled only `olo_app`, with zero freshness retries. A clean-target comparison of 270 files had byte-identical libraries and executables. The 28 differing dep-info files matched after normalizing the bind-mount and real-target spellings. With the bind mount disabled, all 270 files matched byte for byte. A repeat ran zero compilers. The Olo test binary itself read the live process table and ran on each invocation.
- Olo’s unit recipes showed that Jato’s configured libtest thread count leaked into the compiler environment during test dispatch. Passing the count to the runner restored all 35 compiler and probe hits in the individual-unit audit of `olo-app`, with zero compiler runs.
- Added offline registry regressions for check to Clippy, Clippy to check, and test to test across a checkout and leaf edit. A separate test switches selected packages after a backdated dependency edit and executes both consumers. Validated a passing test cache hit when toggling Jato’s compiler stand-ins on PATH.
- Consecutive edits are recorded by default. Workspaces have a last-command report for `jato why`. The compiler scheduler counts current holders by build and admits the least-served waiting build first. A saturated four-slot test gives the next two released slots to the second build.

## 2026-12-01 — recover compiler capacity on process death

- A reader killed after taking bytes from a continuously open shared FIFO lost those credits indefinitely. The global capacity now consists of numbered compiler slots. A wrapper reserves a slot until the actual compiler takes a process-owned record lock. Cargo and test bodies own no global permit. Private Cargo jobservers isolate GNU scheduling credits within one build.
- Exercised SIGKILL against a reserving wrapper, the supervising Jato, Cargo, a compiler wrapper, rustc, a build-script C compiler, and a test process. An independent build stayed active through the integration scenarios. All three slots could be used together after the kills, with a drained private FIFO and 40 injected legacy bytes.

## 2026-11-30 — stale test binaries in populated targets

- The six Olo runs at 20:37–20:50 UTC logged whole-build misses and executed the failing agent-screen binary. Plain Cargo’s earlier phase-1 run already produced the same panic at line 2638 and the same keys. The second checkout’s reflog begins at 21:03 and it contains the same committed source blob. The available artifacts establish that the earlier target was stale, but do not identify who first put the binary there.
- Reproduced a false green with two source trees using one populated target. Jato detected the changed source, then deferred to Cargo because the host was busy. Cargo accepted the newer timestamp of the previous test build. A second fixture compiled a new test against an unverified, stale library. The regressions check the executable itself, both verdicts, build failure propagation, and a single accepted Cargo JSON result.
- Test preparation now verifies the build on a whole-build miss. If Cargo uses previously built units with no verified basis, Jato invalidates the per-unit freshness records observed under the target and retries before publishing the result. Whole builds, cross-command seeds, and target history use a new epoch. Individual compiler results keep their existing keys. Exact lookup and near restore share the timestamp taken before their first source observation.
- Validated in an isolated clone of Olo at `840341313` with the pinned nightly and a private cache and target. After planting a failing binary and restoring the committed source with an older mtime, bare Cargo still ran the failing executable. Jato recompiled the crate at the reported artifact path and passed the exact test. In reverse, the stale passing binary returned 0 under bare Cargo after introducing a failing assertion. The release Jato returned 101 for that source and 0 after restoring the committed file.

## 2026-11-30 — share test threads across parallel binaries

- With no explicit test thread setting, each binary in Jato’s parallel runner receives the available logical CPU count divided by its configured number of binary slots, rounded down to at least one. The runner fills the missing environment value after Cargo dispatches the binary and before computing its test recipe. This preserves Cargo-supplied settings and keys replay on the effective thread count.
- On the Olo build server (64 logical CPUs), ran an isolated Cargo project with 32 test binaries and six sleeping tests per binary, using forced parallel execution with the observer disabled. The same 192 tests reached 192 simultaneous test bodies with the previous release and 64 with the new default. Each binary received two libtest threads.

## 2026-11-30 — Olo DEVLOOP-1 test observation and queue measurements

- Jato examines up to 32,768 observer events per test miss, including reports from descendants and preload notes. A live process-table scan or exhausted budget discards the record. The current test finishes, and an identical miss runs directly for ten minutes. Jato also remembers network, external socket, and surviving filesystem side effects. Raising `JATO_TEST_EVENT_LIMIT` permits larger records. Setting it to zero with `JATO_CACHE_TESTS=0` measures a forced parallel suite with no test observer.
- Olo's third forced phase-1 run logged 224 binaries. Jato stored 152, and five failed. The 67 remaining runs comprised 24 network connections, 19 external sockets, 15 filesystem side effects, five filesystem-view changes, three incomplete observations, and one changing input. New counters include failures and intentional executions. Debug logs give the first changed input when a previous test manifest fails validation.
- Olo's saved stats showed 23,063 compiler waits totaling 6,755.3 seconds across the shared cache, or 293 ms per counted wait. The displayed mean and total cover waits of at least 20 ms. The third forced run spent 15.1 seconds checking a prior build before it ran any tests.
- Alternated direct execution, the release binary from `1a4c03d`, the new release binary, and the new binary with a zero event limit on the Olo build server (EPYC 9354, 64 logical CPUs, Btrfs, one-minute load 24.7–31.4). A small Cargo harness used `exec` to invoke copies of Olo's already-built debug test binaries with exact filters. Each Jato variant had its own cache. After one initial run, the median of five forced runs of Rex's `put_back_checks_remaining_execstart_and_reconciles_absent_file` was 0.588 s direct, 1.077 s before, 0.647 s after and 0.657 s with a zero limit. Preferences' `ui_lint_themes_customize` measured 0.715, 0.889, 0.893 and 0.817 s respectively. In a separate ordinary run Preferences stored 2,192 inputs and hit twice (43–47 ms to the hit). These timings cover individual filters. Olo's full-suite wall time was not remeasured.
- Formatting, Clippy, and all 172 tests passed in default, kernel-only, and packed runs with pinned nightly rustc and upstream mold 3.0.0. Test projects used Btrfs for default and packed runs and tmpfs for the kernel-only run.

## 2026-11-28 — cache-backed `jato rust-analyzer` and instant CLI semantic queries (`diag`, `def`, `refs`, `hover`, `symbols`)

- Bridged `jato rust-analyzer` with Jato's build cache (`src/ra.rs`, `src/command.rs`, `src/cas.rs`) and exposed sub-5 ms CLI semantic queries over the warm shared daemon (`src/ra_cli.rs`, `src/main.rs`):
  - **Cache-backed `rust-analyzer` (`JATO_RA_CACHE`, `JATO_RA_SEED`, `JATO_RA_CHECK_JATO`)**:
    - Wires `RUSTC_WRAPPER=<jato>` and `JATO_CACHE_DIR` into spawned backends (both process env and `cargo.extraEnv`, honoring client overrides and `JATO_RA_CACHE=0`, and stripping `" (deleted)"` in `own_jato_exe()` after binary upgrades) so `rust-analyzer`'s proc-macro/build-script compilations hit Jato's cache and share `JATO_JOBS` compile slots without holding idle jobserver tokens.
    - Asynchronously pre-seeds empty shared `cargo.targetDir`s before spawning `rust-analyzer` (`command::seed_target_for_workspace` + `Store::open_at`): constructs `Roots` directly from the exact resolved `target_dir` (never climbing to an ancestor `CACHEDIR.TAG`), rejects any output path containing `..` or absolute components, acquires `locks/target-<hash>` non-blockingly (`try_lock`), requires `replanned.is_empty()` and matching toolchain/extra env, honors cancellation, and never blocks the daemon event loop.
    - Routes default `checkOnSave` through `jato check --workspace --all-targets --message-format=json` into an isolated sibling `<ra-target>-check` target directory (eliminating lockless races between `jato check` restores and `rust-analyzer`'s own direct `cargo` runs, while backing off automatically whenever a client customizes `check.*`, `cargo.features`/`target`/`allTargets`/`extraArgs`/`cfgs`, or disables `checkOnSave`).
    - Hardened daemon sharing & lifecycle after dual code reviews (Codex Astra 6.2 max and Neon 4 xhigh): added `settings_hash` to `BackendKey` so CLI-warmed backends never override incompatible editor configs; wrapped spawned children in `ManagedChild` and drained `rx` after joining setup threads before acknowledging `stop` so no child process group can ever orphan on shutdown; added `SetupExitGuard` against panics during seeding; verified client-side `SO_PEERCRED` (`wire::same_user`) in `connect_existing()`; avoided advertising `textDocument.diagnostic` on backends so push-only editors keep native `publishDiagnostics` while `jato diag` still uses `textDocument/diagnostic`; protected live editors' unsaved buffers from CLI `didOpen` clobbering; retried LSP 3.17 `-32802` (`retriggerRequest: true`); and returned an explicit error instead of a false clean exit-0 if CLI workspace loading times out.
  - **Instant CLI semantic queries (`src/ra_cli.rs`)**:
    - Added `jato diag [OPTIONS] [FILE...]` (warm `rust-analyzer` pull diagnostics exiting `0` clean / `1` on errors, auto-checking git-modified `.rs` files or `--workspace`, with `--check`/`--rustc` for full Jato-cached `jato check --message-format=json` borrow-checker/macro diagnostics), `jato def <FILE:LINE:COL> [--type|--impl]`, `jato refs <FILE:LINE:COL> [--no-decl] [--limit N]`, `jato hover <FILE:LINE:COL>`, and `jato symbols [FILE | --query Q]`, all supporting `--json`, 1-based UTF-16-safe `FILE:LINE:COL`, single checked `--timeout` deadlines, and keeping CLI-warmed backends alive for `JATO_RA_IDLE_SECS`.
  - **Live measurements (`~/src/shiftup-v2`, 64-core server, ext4, load ~24, isolated `JATO_CACHE_DIR`)**:
    - Cold first `jato diag`: **53.82 s** unseeded → **22.76 s** cache-backed + pre-seeded (`6,700` files restored from `jato check --workspace --all-targets`, **2.36× faster**, saving 31 s).
    - Warm end-to-end CLI latencies (median of 5): `jato def` **2.2 ms**, `jato hover` **2.3 ms**, `jato symbols <file>` **2.3 ms** (syntax cache), `jato diag <file>` **2.9 ms**, `jato refs` **26.7 ms**, `jato symbols --query` **30.2 ms**.
  - Added unit tests (`cache_backed_settings_wire_wrapper_and_check_override_respecting_client_opts`, `parses_location_specs_and_separate_args`, `converts_utf16_columns_accurately_across_surrogate_pairs`, `extracts_hover_from_all_lsp_shapes`, `git_porcelain_z_handles_deleted_renames_without_desync`) and end-to-end integration test `rust_analyzer_cache_seeding_check_override_and_cli_semantic_queries` (including live LSP `didSave` flycheck via `<ra-target>-check`).

## 2026-11-28 — fix recursive `CARGO=jato` self-exec seccomp spin loop and serialize same-target whole builds

- Diagnosed a live 100% CPU hang reported by ShiftUp V2 (`scripts/dev.sh` spawning `cargo watch` → `scripts/swap.sh serve` & `worker` running `jato build -q -p shiftup-server`):
  - **Root cause (`CARGO` self-exec loop)**: `cargo watch` exports `CARGO=/.../bin/cargo`, and `swap.sh` assigned `CARGO=$(command -v jato 2>/dev/null || echo cargo)` — which in POSIX shell re-exports `CARGO=/home/ben/.cargo/bin/jato` into `jato`'s environment. `cargo_command()` (`src/main.rs`) blindly ran `Command::new(env::var_os("CARGO")...)`, spawning `jato` itself under its own `seccomp_unotify` filter; inside the nested child, `observe::available()` returned `false`, so `session::build()` fell through to `command::passthrough(cmd)` (`CommandExt::exec()`), replacing the child PID with `jato` in an infinite same-PID self-`execve()` loop (~10,000 seccomp traps/sec, pinning CPU forever).
  - **Fix (`src/main.rs`, `src/tests_cache.rs`)**: added `resolve_cargo()` / `cargo_program()`, which detects when `CARGO` (or a `cargo` shim on `PATH`) resolves to `jato` (by filename, canonical target, or inode), skips any `jato` shim to find the real `cargo` on `PATH` (preserving the bare `"cargo"` name when the first `cargo` on `PATH` is real so whole-build recipes stay identical), removes the poisoned `CARGO` env var from the child command, and bails cleanly if no real `cargo` exists. Used it in both `cargo_command()` and `tests_cache::cargo_host_triple()`.
  - **Per-target whole-build lock (`src/session.rs`)**: added an `flock`-backed `locks/target-<blake3(canonical_target)>` lock around `session::build()` and `session::ready()` (skipped when nested inside `JATO_SESSION` and dropped before `passthrough`) so simultaneous `jato build` calls sharing one `target/` serialize cleanly instead of racing on restore/unlink, and the second immediately hits the freshly recorded whole build.
  - Added unit test `resolve_cargo_guards_against_recursive_jato_invocation` and integration test `concurrent_builds_in_same_target_and_poisoned_cargo_env_do_not_spin`.

## 2026-11-27 — fix `unshare(CLONE_NEWUSER)` thread-join race, mounted `reported_artifacts`, and `shim --help`

- Diagnosed and fixed two production bugs in target bind-mounting (`src/mount.rs`, `src/command.rs`, `src/session.rs`, `src/roots.rs`) plus a CLI help nit in `jato rust-analyzer`:
  - **Intermittent `Run::Continued` exit-1 race (`unshare(CLONE_NEWUSER)` returning `EINVAL` after `std::thread::scope`)**: on Linux, `pthread_join()` (used by `give_saved_state()` and `Store::place_saved()`) wakes as soon as `CLONE_CHILD_CLEARTID` clears, microseconds before the exiting thread finishes kernel `do_exit()` and makes `current_is_single_threaded()` true. Under concurrent load (`busy() == true`), `Run::Continued` immediately ran `passthrough(cmd)` (`CommandExt::exec()` without `fork()`) with `mount::attach` (`pre_exec` calling `unshare(CLONE_NEWUSER | CLONE_NEWNS)`), hitting `EINVAL` (os error 22) ~7% of the time (reproduced 14/200 times on this 64-core server; scripts filtering Cargo stderr with `grep -E '^(error|warning)'` stripped the `jato:` error line, making it look like a silent exit-1). Fixed by adding `mount::enter_for_exec()` (retrying `unshare` briefly on `EINVAL` until exited threads complete teardown, with clean fallback to Cargo's original unmounted command line if mounting fails), calling it directly before `exec()` in both `command::alone` (`Run::Continued`) and `session::ask` (`CONTINUE`), adding unmounted fallback on `Run::Seeding`/`SEED` launch failure, and checking the `locks/mark-<key>` cache synchronously in `give_saved_state()` so warm hits avoid spawning a thread at all.
  - **Mounted compiler runs rejected by `reported_artifacts` and cross-mount `EXDEV` copies**: `command::reported_artifacts()` translated `HELD_ALIAS` and `WORK_ALIAS` but not `job.mounted()` (`<cache>/mnt/target` → real `TARGET`), causing mounted `rustc` invocations with `--json=artifacts` to fail storage (`it reported writing .../mnt/target/.../*.d, which was not seen`, blocking ~100k compiler runs and whole builds on hosts where user namespaces are enabled). Fixed `reported_artifacts()` to translate `mountpoint` → `real_target` (matching `observe.rs`) and normalized `mountpoint` → `real_target` before `roots.mark()` on captured stdout/stderr so cached outputs relocate cleanly across cache directories. Also qualified with `JATO_TEST_NIGHTLY`, which exposed that `mount::rewrite_arg()` rewrote `--out-dir` to `mountpoint` without rewriting `-C incremental=`, causing `rustc`'s `hard_link()` between `--out-dir` and `-C incremental` to fail with `EXDEV` across the bind mount and copy every reused CGU `.o` file and `metadata.rmeta`; rewriting `-C incremental=` onto the same mountpoint restores zero-copy hardlinking and `keep_state` hardlink adoption.
  - **`jato rust-analyzer shim --help` (`src/ra.rs`)**: accepted `-h`, `--help`, and `help` (including on shim subcommands) to print shim usage and exit 0.
  - Added unit tests (`mount::tests::enter_for_exec_succeeds_immediately_after_joining_worker_threads`, `command::tests::reported_artifacts_translates_mounted_target_paths`, `ra::tests::shim_help_flags_succeed_without_touching_filesystem`) and an end-to-end Cargo integration test (`mounted_builds_record_and_survive_continued_path_after_saved_state`), and pinned the two `HELD_FD` descriptor-fallback tests in `tests/cargo.rs` to `JATO_MOUNT=0`.

## 2026-11-26 — adversarial hardening, performance acceleration, and fuzzing for `jato rust-analyzer`

- Audited, fuzz-tested, and chaos-tested `src/ra.rs` end-to-end (both with an adversarial mock chaos LSP server and live on `~/src/shiftup-v2`, 11 sibling worktrees under `~/worktrees/shiftup-v2/*`, and `~/src/olo` on the 64-core server at load 43–79), fixing every race condition found and accelerating latency:
  - **Race & resilience fixes**: added handshake ACK + 10× proxy retry across daemon shutdown/restart; replaced the single bounded client channel with a non-blocking two-lane `ClientWriter` (priority unbounded-up-to-8192 RPC response lane + capped-256 newest-wins notification lane) after the chaos flood test exposed notification bursts dropping `shutdown`/RPC replies on slow clients; eliminated incremental `didChange` double-application when waking a hibernated client (`replay_client_docs` already syncs post-edit text); restored remaining holders' buffers when a second client closes a diverged shared document; tracked `-32801` retries in `b.retrying` so `$/cancelRequest`, eviction, hibernation, and backend exit handle them cleanly; intercepted client `workspace/didChangeWorkspaceFolders` removals so one client cannot unload a sibling's workspace (while supporting multi-root `workspaceFolders`); hardened `read_lsp_message` with bounded header lines/counts and strict JSON-object checks, `uri_in_root` against percent-encoding/localhost variants, `run_proxy` to exit promptly on `jato rust-analyzer stop` even with open stdin, and `on_backend_exited` to `kill(-pgrp, SIGKILL)` before `wait()` so crashed backends leave zero orphan `proc-macro-srv`/`cargo` children or stale `.cargo-lock` holds.
  - **Performance accelerations**: added stat-validated toolchain resolution caching (cutting warm lazy `initialize` from 72.6 ms → **1.5 ms**, 48× faster, 0 B RAM), coalesced concurrent cold capability probes, 60 ms batched `workspace/didChangeWorkspaceFolders` reloads (plus a 120 s busy-load ready timeout once `rust-analyzer` signals `saw_busy`), singleflight coalescing of concurrent identical read-only LSP queries (`CoalesceKey` with live `FileFingerprint`, preserving per-client workspace filtering and partial cancellation), a 100%-sound single-file syntax cache (`documentSymbol`/`foldingRange`/`selectionRange`, keyed by open-buffer BLAKE3 or disk `stat`, never caching `null`/`[]`), and raised default `lru.capacity` to `128`.
  - **Testing & live measurements (64-core Linux 7.3.4 server, load 43–79, isolated `JATO_CACHE_DIR`)**: added 3 deterministic property/fuzz tests in `src/ra.rs` (`fuzz_lsp_framing_parser`, `fuzz_lsp_utf16_content_changes_against_oracle`, `fuzz_uri_round_trip_and_workspace_filtering`) plus an 11-scenario chaos integration test (`rust_analyzer_adversarial_chaos_coalescing_cache_and_recovery`). Live on `~/src/shiftup-v2` (39 KB `openai.rs`): lazy init `1.5 ms` (`0 B`), cold 1st query `47.7 s` (`1.75 GiB` RSS), warm 2nd client attach+hover **`3.20 ms`** (~15,000× faster), cached `documentSymbol` **`0.56 ms` min / `0.75 ms` median** (vs `7.76 ms` uncached), 8 concurrent `workspace/symbol` calls coalesced into 1 in **`36.3 ms`**, **21 active clients across 12 `shiftup-v2` worktrees + `~/src/olo`** ran in **2 backends** (`9.23 GiB` total RSS even after full `workspace/symbol` indexing vs ~118 GiB unshared, 11/11 sibling worktrees strictly isolated, `olo` 2nd-client hover **`1.35 ms`**), and live `SIGKILL` crash recovery on `~/src/shiftup-v2` reaped `-pgrp` with 0 orphans and recovered in **`9.97 s`** (vs `44.5 s` cold, 4.5× faster via shared `cargo.targetDir`).

## 2026-11-26 — shared `jato rust-analyzer` LSP multiplexer and transparent shim

- Added `jato rust-analyzer` and an optional transparent `rust-analyzer` PATH shim (`src/ra.rs`, `src/main.rs`) to eliminate multi-agent `rust-analyzer` memory blowups (>100 GiB across 20+ worktrees):
  - **Multi-client & multi-worktree sharing**: an on-demand per-cache Unix-socket daemon (`SO_PEERCRED`-authenticated, detached with `setsid()`, auto-exiting when idle) groups clients by `(git_common_dir, ra_bin, rustc_bin)` so concurrent sessions and sibling git worktrees share one `rust-analyzer` backend via `workspace/didChangeWorkspaceFolders`, with LSP request ID remapping, document open/change/close refcounting (including UTF-16 incremental shadow buffers), automatic `-32801` reload retry, and worktree-scoped URI filtering on `publishDiagnostics`, `workspace/symbol`, `references`, `definition`, `implementation`, call/type hierarchy, and `rename`.
  - **Lazy startup, idle hibernation, and RSS budget**: caches exact `InitializeResult` capabilities via a ~24 ms empty-dir probe so idle sessions that have only sent `initialize` consume `0 B` RAM; transparently hibernates idle worktrees/backends while keeping client sockets and unsaved document buffers alive (auto-waking and replaying open buffers seamlessly on the next query without detaching clients with in-flight work); and enforces `JATO_RA_MEMORY` / `JATO_RA_MAX_BACKENDS` via LRU eviction and synchronous process-group teardown (`kill(-pgrp)`).
  - **Tuned defaults & transparent shim**: sets `MALLOC_ARENA_MAX=2`, `numThreads` (4–8), `cachePriming.enable=false`, `procMacro.processes=1`, `lru.capacity=64`, and a shared per-repo `cargo.targetDir` outside `JATO_CACHE_DIR` (preserving explicit client settings), falls back cleanly when a workspace's pinned toolchain (e.g. Olo's `nightly-2026-11-14`) omits the `rust-analyzer` component, passes non-LSP CLI invocations straight through, and supports atomic `jato rust-analyzer shim install|uninstall|status` (restoring `rustup` symlinks on uninstall).
  - Measured on the 64-core server against `~/src/shiftup-v2` + `~/worktrees/shiftup-v2/*` and `~/src/olo`: 1 default unshared `rust-analyzer` on `shiftup-v2` used 5.71 GiB RSS (16.8 s startup); 9 idle sessions across `shiftup-v2` worktrees + `olo` used **0 B**; 7 active clients across 6 `shiftup-v2` worktrees shared **1 backend** at **1.77 GiB RSS** (~22× reduction); **15 active clients across 12 `shiftup-v2` worktrees** initialized lazily in 0.86 s (`0 B`) and shared **1 backend** at **2.44 GiB RSS** (~35× reduction vs ~86 GiB unshared) with 15/15 resolving `hover` and `definition` strictly within their own worktree; and 2 clients on nightly `~/src/olo` shared 1 backend cleanly.

## 2026-11-25 — per-project and per-run test concurrency caps

- Added per-project and per-run concurrency overrides for `jato test` (`src/tests_cache.rs`, `src/main.rs`) while keeping full parallel workspace test execution by default:
  - Projects can set `parallel-tests` (max concurrent test binaries; `0`/`1`/`false` runs serially; bounded by `JATO_JOBS`/CPUs) and `test-threads` (default `RUST_TEST_THREADS` per binary) under `[workspace.metadata.jato]` or `[package.metadata.jato]` in `Cargo.toml` (honoring member overrides, `-C`, and `--manifest-path`, and accepting both `kebab-case` and `snake_case`, inline tables, and dotted keys).
  - Per-run overrides via `JATO_PARALLEL_TESTS=<N>` (`0`/`1` serial, `N >= 2` up to `N` concurrent binaries) and `JATO_TEST_THREADS=<N>` (`0` unsets project `test-threads`), preserving standard `RUST_TEST_THREADS` and CLI `-- --test-threads` / `--nocapture` precedence.
  - Added unit tests for manifest parsing, discovery, and precedence plus a real Cargo workspace integration test (`test_concurrency_can_be_configured_per_project_and_per_run`) measuring actual peak simultaneous test binaries and inherited `RUST_TEST_THREADS`.

## 2026-11-24 — build-script caching, in-place whole builds, mount namespace, shared jobserver, aarch64 shim, and remote cache (0.20)

- Completed a public-readiness audit of the repository and full git history (verified zero secrets/credentials, permissive MIT-compatible dependency licenses, clean `Cargo.toml` metadata, and MIT `LICENSE`), and hardened multi-user security by checking `SO_PEERCRED` peer UID equality (`wire::same_user`) on every abstract Unix domain socket accepted by `session.rs` and `tests_cache.rs`. Also fixed `supervise` fallback command cloning, nested-seccomp test fallback, and `tools::after()` wrapper loop prevention so Jato cleanly builds, checks, and tests itself.
- **Optional unprivileged Linux mount namespace (`src/mount.rs`, `JATO_MOUNT=0`)**: probes `unshare(CLONE_NEWUSER | CLONE_NEWNS)` + `MS_BIND` once per host and, where permitted, bind-mounts each compilation's `TARGET` to a canonical path inside a private mount namespace (translating paths back in `observe.rs` before recording and rewriting `--out-dir`/`--extern`/`-L` arguments) so `rustc` sees identical `.rlib` and target paths across checkouts and out-of-tree target directories while keeping `WORK` and `CARGO_MANIFEST_DIR` real. Automatically falls back when user namespaces are restricted (e.g. AppArmor/containers).
- **Whole-build recording after edits in already-built targets (`command::continue_from_cached`, `Store::holds_all_parallel`, `JATO_RECORD_EDITS=0`)**: when sources change in a built target outside an active edit spell (`JATO_EDIT_WINDOW`) and below `JATO_BUSY`, verifies unchanged outputs in parallel, unlinks only stale outputs and emptied parent directories (keeping `incremental/` intact for fast incremental compilation), runs Cargo under watch, and records the edited build whole (`build_continued`) while also catching hidden inputs Cargo would miss (such as proc-macro-read files or edits with older mtimes).
- **Observed Cargo build-script execution caching (`src/fast/script_shim.rs`, `src/scripts_cache.rs`, `jato __script`, `JATO_CACHE_SCRIPTS=0`)**: separate minimal `#![no_std]` preload (`libjato_script.so`, zero exported C symbols, zero `NEEDED` libraries, works even with `JATO_NOTES=0`) intercepts Cargo build scripts across both legacy (`build-script-*`) and modern build-dir (`build_script_*`) layouts and routes them through the session supervisor. Caches passing, network-free, survivor-free scripts whose surviving writes stay inside `OUT_DIR` keyed by binary digest, args, cwd, and normalized environment; nests individual C-tool caching via `ScopeKind::Script` vs `ScopeKind::Compiler`; replays non-deterministic generators deterministically across checkouts/clean builds while relocating `OUT_DIR`/`WORK` paths in stdout directives and text outputs; and attributes all inputs/outputs into the enclosing whole build (`parts.scripted`).
- **Unified machine-wide shared jobserver FIFO (`src/jobs.rs`) & `jato watch` routing (`src/watch/mod.rs`)**: concurrent builds sharing a cache coordinate a single crash-safe named FIFO (`tokens-shared`) via `shared-coord.lock` + `shared-active.lock` (`flock` `LOCK_SH`/`LOCK_EX`), keeping total tokens bounded across Cargo, `rustc -Zthreads`, LLVM threads, and GNU `make >= 4.4`, and unlinking the FIFO cleanly when the last build exits. Routed `jato watch` through `jato [dev] cargo` so saves gain whole-build undo hits, in-place whole-build recording, cross-command seeding, build-script caching, and test caching.
- **`aarch64` Linux read-note shim & optional remote/shared cache (`src/fast/abi.rs`, `src/fast/shim.rs`, `src/observe.rs`, `src/remote.rs`)**: added full `aarch64` support to `libjato_fast.so` (64 KiB page-aligned stub for 4K/16K/64K kernels, `STUB_RETURN = STUB + 4`, generic Linux syscalls, `aarch64` `struct stat` layout, `svc #0`/`blr` inline asm, `dc cvau`/`ic ivau`/`isb` icache flush, and BPF quiet-stub rules). Added a zero-dependency shared/remote CAS (`jato remote [URL|--unset]`, `JATO_REMOTE`, `JATO_REMOTE_READONLY`, `JATO_REMOTE_TOKEN`) supporting `file://` directories and HTTP/1.1 PUT/GET/HEAD servers with cryptographic verification of manifests, details, local inputs (checked before fetching objects), and streaming BLAKE3 verification of every downloaded blob.
- Qualified with 47 unit tests and 96 Cargo-project integration tests across default (notes + upstream mold 2.40.4 + `nightly-2026-11-14`), `JATO_NOTES=0`, `JATO_STORAGE=packed`, `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`, and `python3 tests/install_skill.py`.

## 2026-11-24 — deep hot-path optimization: 2–15× faster restores, fresh checks, undo, and edits (0.19)

- Profiled `jato 0.18.0` end-to-end on Olo's full 121-package workspace (`check --workspace` and `build --workspace`, 72.5k inputs, 13.9k outputs, 20.9 GiB, 32-core AMD EPYC 9655, 125 GiB RAM, ext4) and eliminated hot-path bottlenecks across four waves without changing the cache recipe/manifest format (`EPOCH` unchanged) or sacrificing soundness:
  - **Restore & undo (`src/cas.rs`)**: added hardlink deduplication for identical large (`>= 64 KiB`) raw `TARGET` outputs (Cargo's `deps/<bin>-<hash>` + `<bin>` pairs), cutting Olo `build` restore I/O and disk footprint in half (20.9 GiB → ~10.5 GiB written); atomic sibling target-directory rename for fresh targets (`staging_target`, replacing 14k per-file renames + `stat`s with one `rename(2)` and in-place `fstat`); ext4 `auto_da_alloc` bypass (unlink before rename on `>= 1 MiB` overwrites inside `TARGET`, measured 47.5× faster on ext4: 935 ms → 19.7 ms for 3.2 GiB) + parallel hardlink placement on `undo`; bulk zstd decompression (`<= 4 MiB`) + streaming `raw::Decoder` (`> 4 MiB`) + zstd `-5` packed compression; smart `.zst` lookup skipping compressed probes for `< 16 KiB` and marked objects + digest deduplication; `RLIMIT_NOFILE`-aware thread capping (`fd_thread_cap()`); and empirically tuned ext4 concurrency (single-threaded sorted `mkdir` 3× faster and single-threaded `retouch` 2.5× faster than 16 threads due to ext4 inode/journal lock contention; up to 32 threads for `>= 64 MiB` tree writes).
  - **Lookup & manifest verification (`src/manifest.rs`, `src/roots.rs`, `src/command.rs`)**: added two-stage lazy manifest decoding (`Manifest::decode_for_reuse` + `decode_tail`) with a zero-allocation `pins` pre-check so pinned-out candidates skip allocating 86k `PathBuf`s and 660k `parts`/`scripts` varints, and `reuse` hits never decode `parts`/`scripts`; added `LookupCache` shared across `reuse` → `mostly_built` → `start_from`; added zero-allocation `Roots::join_into` in `holds_parallel`/`differences_parallel` (up to 24 threads, pre-indexed `dir_own`, pre-reserved SQLite `preload_stamps`, skipping wasted 72k `here.seen` insertions on hits).
  - **Edits, saved state, and observation (`src/session.rs`, `src/command.rs`, `src/observe.rs`, `src/scan.rs`)**: unified `mostly_built` onto a pooled unwatched supervisor (`supervise_unwatched`) sharing pooled SQLite stores, an in-memory `SharedStamps` cache with per-inode singleflight deduplication, named-pipe jobserver, and bounded async recording with `boost_recorders()` expanding to all cores the moment Cargo exits; fixed a subtle `has_saved_work` bug where a library target hid a same-named binary target's missing incremental state (restoring incremental codegen on `olo_calendar`, `olo_diskbackup`, `olo_todo`, `olo_phone` and cutting `edit_first` by ~5 s); added cryptographic `verify_unchanged` fallback and hardlink adoption in `keep_state` fixing a Cargo artifact-uplift `ctime`/`nlink` race that had dropped 32 crates' saved state on `check`; disk-cached `options_mark` overlapped with `place_saved`; capped `place_saved` and `keep_state` internal threads to 4; eliminated per-file `mmap`/`munmap` TLB shootdowns with a thread-local `DIGEST_BUF`; batched read-notes with `libc::recvmmsg` (64/syscall) and single-lookup `Tracker::touch_ref`; removed remaining O(N²) loops, duplicate `stat`s, and redundant SQLite `SELECT EXISTS` queries in `command::record()` and `Store::commit()`.
- Measured on the 32-core EPYC 9655 server (ext4, Olo `d01bd55a`, `nightly-2026-11-14`, mold 2.40.4, 1 run each, 0 uncacheable units/builds; `0.18.0` quiet baseline vs `0.19.0` default packed and `JATO_MEMORY=64GiB`):
  - `check --workspace`: `fresh` 0.125 s → **0.057 s** (-54%), `restore` 0.468 s → **0.371 s** (-21%), `copy` 0.687 s → **0.382 s** (-44%), `copy_manifest` 3.210 s → **3.010 s** (2.67 s quiet, -17%), `undo` 0.240 s → **0.183 s** (-24%).
  - `build --workspace` (20.9 GiB, 56 binaries): `fresh` 0.146 s → **0.071 s** (-51%), `restore` 2.623 s → **1.530 s** packed (1.10 s quiet, -42% to -58%) / **1.271 s** `mem64` (-52%), `new_target` 3.175 s → **1.254 s** packed (0.97 s quiet, -61% to -69%) / **0.730 s** `mem64` (**-77%, 28.7 GB/s effective**), `copy` 8.497 s → **6.414 s** packed (-25%) / **5.592 s** `mem64` (-34%), `copy_manifest` 12.992 s → **7.552 s** (-42%), `edit_first` 14.748 s → **10.622 s** (9.55 s quiet, -28% to -35%), `edit` 10.691 s → **9.181 s** (7.90 s quiet, -14% to -26%), `undo` 8.937 s → **0.693 s** (0.59 s quiet, **-92% to -94%, 13–15× faster**). Across the 8 cache-served steps (`fresh`..`undo` excluding `copy_edit`/`copy_new`), total time fell **40%** (61.8 s → 37.3 s packed / 36.9 s `mem64`).
  - Investigated why `copy_edit` (~32 s) and `copy_new` (~36 s) on `build --workspace` stay CPU-bound across checkouts: verified with `rustc -Zquery-dep-graph -Zdump-dep-graph -Zincremental-verify-ich` that with `-C debuginfo=2`, `CompileCodegenUnit` queries `used_crate_source` (for `debugger_visualizers`), which hashes the canonical `PathBuf` of every dependency `.rlib`; even a single changed path turns all CGUs red, whereas identical canonical paths achieve 9/9 CGU reuse (`old_o=9, new_o=0`). Kept Jato sound and hack-free rather than forging paths or requiring user namespaces.
- Qualified with 41 unit and 92 Cargo-project integration tests across default (notes + upstream mold + pinned nightly), `JATO_NOTES=0`, `JATO_STORAGE=packed`, Btrfs, Rust 1.89 MSRV, `fmt`, `clippy --all-targets -- -D warnings`, and `tests/install_skill.py`.

## 2026-11-24 — beyond cache: worktrees, rlibs, seeding, test caching, RAM tier, and async recording (0.18)

- Studied why four of six major open-source Rust workspaces (`ripgrep`, `rust-analyzer`, `cargo`, `nushell`) missed starting from earlier builds in git worktrees, and why `ruff` never recorded a whole build. Two bugs accounted for all five: when both Cargo and a build script read `.git`/`.git/HEAD`, Cargo's own read had landed in `manifest.read` (and `Surroundings` duplicate inputs had dropped ownership); and `ruff`'s `tikv-jemalloc-sys` `./configure` rewrote `conftest.c` between C invocations while reading generated headers through `internal/../jemalloc.h` and writing `libjemalloc.a` embedding `OUT_DIR`. Fixed `.git` attribution, `Surroundings` twin ownership, build-script-written `differing` files, `TARGET`-internal `..` canonicalization, and build-script pinned outputs (attributed to the compiler part that builds the script). Re-tested all six in fresh and edited worktrees: `ripgrep` 0.1 s, `rust-analyzer` 0.4 s (was 9.0 s, 22.5× faster), `cargo` 0.7 s (was 8.5 s, 12× faster), `tokio` 0.4 s, `nushell` 2.5 s (was 20.9 s, 8.4× faster), and `ruff` now records whole with zero `only_there` warnings and starts from earlier builds (5 of 529 compilations).
- Fixed Cargo binary `dep-*` fingerprint relocation (`Encoding::CargoDep`, supporting both Rust 1.89 and 1.100 checksum layouts) so build scripts printing absolute `rerun-if-changed` paths relocate cleanly across worktrees: Cargo reports 0 stale units on Olo after restore (eliminating the 20 s spurious build-script rerun on first `cargo test`).
- Fixed the 600 CPU-second `.rlib` relink cascade (`src/scan.rs`): verified empirically on `nightly-2026-11-14` and `olo-kit-base` that incremental `.rlib` rebuilds produce bit-for-bit identical `/`, `lib.rmeta`, and all `.rcgu.o` ELF payloads, differing only in the random base36 CGU session suffix on member names and their exact references inside `.rmeta-link` of `lib.rmeta-link`. Added a streaming session-independent `.rlib` digest cached under a separate stamp namespace (`RLIB_STAMP_BIT = 1 << 62`). Olo `build --workspace` `copy_manifest` fell from 55.0 s / 710 processor-seconds to 10.1 s / 83 processor-seconds (1.95× faster than kache 2.3.0 even at 4× higher load).
- Added `cc`-crate hashed `-o <16-hex>-<stem>.(o|obj|s)` remapping, rebuilt build-script cleanup & recording, zstd level 1 for packed storage, and newly-staged-bytes-only budget accounting with a stderr hint when exceeded.
- Added cross-command workspace target seeding (`builds` table, SQLite schema v2): an empty target directory for a command never run before (e.g. `jato test -p olo-system --no-run`, `jato clippy -p olo-system`, or `build` after `check`) seeds from a compatible recorded whole build of the same toolchain/profile, leaving out stale parts/scripts and pruning unused parts after Cargo completes. On Olo, fresh-worktree `jato test -p olo-system --no-run` took 14.4 s (seeding 13,909 files and pruning 11,486 unused files) and `jato clippy -p olo-system` took 11.4 s. Also pre-warmed libraries ahead of `jato test --doc`.
- Added observed hermetic test caching and parallel workspace test execution (`src/tests_cache.rs`): intercepts test binaries via `CARGO_TARGET_<TRIPLE>_RUNNER` (`jato __test`), caches passing, network-free, external-socket-free, survivor-free, side-effect-free test runs keyed by binary digest, args, cwd, and filtered environment with observed file/fixture/subprocess inputs, and executes workspace test binaries concurrently across cores in deterministic Cargo output order. On `ripgrep`, fresh-worktree `jato test --workspace` took 1.68 s against 2.97 s for bare `cargo test --workspace` in an already-built target.
- Parallelized `Manifest::holds` and `Manifest::differences` across up to 8 lock-free threads with one bulk SQLite stamp preload (Olo's 72,742-input check dropped to 62 ms; `fresh` to 0.13–0.15 s).
- Added configurable RAM acceleration (`jato memory [SIZE|--unset]` / `JATO_MEMORY=<SIZE>`): scales SQLite `cache_size`/`mmap_size`, keeps hot objects uncompressed in a single staging pass on non-cloning filesystems, and restores via single-pass SIMD BLAKE3 verification without rewinding. With `jato memory 64GiB` on ext4, Olo `build --workspace` restored 20.6 GiB (13,912 files, verified) in 1.78 s (14.2 GB/s) and ran cold in 239.8 s (faster than bare Cargo's 248.1 s).
- Decoupled successful linked `rustc` unit recording from Cargo's critical path asynchronously behind a bounded recorder pool (verifying absent inputs at compiler exit before waking Cargo, and keeping build-script probes and metadata-only checks synchronous after Olo exposed both races). Added age-tiered value-aware eviction (`cost_ms` protection beyond 60 s) and `jato why`.
- Side-by-side Olo comparisons against kache 2.3.0 on the 32-core EPYC server (ext4, 0 uncacheable units in both):
  - `check --workspace`: cold 153.9 s vs 160.6 s, fresh 0.13 s vs 0.59 s (4.7×), restore 1.52 s vs 11.85 s (7.8×), new target 0.99 s vs 11.41 s (11.5×), copy 0.52 s vs 10.37 s (20.0×), copy+edit 3.34 s vs 9.41 s (2.8×), new worktree+edit 6.14 s vs 20.99 s (3.4×), manifest change 3.80 s vs 10.72 s (2.8×), undo 0.26 s vs 2.96 s (11.3×); store 1,351 MiB vs 1,794 MiB.
  - `build --workspace` (56 binaries, 21 GiB): cold 480.4 s vs 482.3 s, fresh 0.15 s vs 1.84 s (12.3×), restore 3.06 s vs 30.13 s (9.9×), new target 5.19 s vs 138.71 s (26.7×), copy 18.21 s vs 22.22 s, copy+edit 54.6 s vs 78.7 s, new worktree+edit 72.7 s vs 89.2 s, manifest change 10.06 s vs 19.59 s (2.0×), first edit 18.2 s vs 36.0 s (2.0×); store 6,155 MiB vs 12,319 MiB.
- Qualified with 35 unit and 92 Cargo-project tests across notes, kernel (`JATO_NOTES=0`), packed (`JATO_STORAGE=packed`), Btrfs, Rust 1.100, Rust 1.89 MSRV, upstream mold, pinned nightly, and skill installer tests.

## 2026-11-24 — builds whose manifests differ, and kache on the server (0.17)

- Put kache 2.3.0 on the server and ran `bench/compare.py` there, Jato 0.16.0 and kache side by side, with a step that was missing: a copy of the sources with a manifest changed and nothing built yet. For `check` of all of Olo Jato was ahead everywhere but there (14.3 s against 11.8) and in further edits (5.2 against 3.2), both taken while kache still had the machine busy. For `build` kache took 15 s for the changed manifest and Jato 72: Cargo carried the build out, ran every build script again, and what two of them write differently each time had 1,220 crates named and dozens compiled.
- A build now starts from a recorded one across manifests and lock files that differ. They are Cargo's to read, it reads them every time it runs, and what follows from them for a compilation is in what Cargo remembers of it. The record says which of its inputs only Cargo examined. Where such a manifest or lock file holds something else, or a directory Cargo finds packages or programs in has other entries, the earlier build's files are put in place and Cargo plans the build again.
- Three things had to be right for that. A compilation Cargo no longer asks about is none of the build's: Cargo asks about what every compilation of a build wrote before it decides anything, so what a compilation wrote that was never asked about is taken out of the target directory and the record, and is not owed. What the earlier build wrote outside the target directory, a lock file for one, is neither put back nor removed: the files there are the ones this build is of. And of two earlier builds the one whose manifests are the same is the nearer.
- What Cargo itself keeps of a compilation that has gone stays behind, as it does wherever Cargo is used alone, so the line of such builds is cut after eight.
- Compared file for file with a build of the same sources from nothing, in the suite and on Olo: for a manifest that says more and changes nothing the two target directories hold the same 13,089 files, differing only where two builds from nothing differ. That check of all of Olo took 2.1 s where it had taken 11.
- It did not apply to the change Olo makes most: one of its build scripts reads the lock file, and what a build script read had to be as it was. Cargo would not run the script again either, since the lock file in a new worktree looks older than what was put back.
- So the observer now tells build scripts apart: a program Cargo starts from the target directory gets a number, and every path used by it or by anything it starts is noted with that number, the compilers it starts through Jato included. The record says for each build script which inputs it examined and which files it wrote. Where one of those inputs differs the script has to run again, and Cargo runs a build script whose program was made again: the compiler that made the program is left out with what the script wrote, and afterwards the program has to have been run or the build is made from nothing. A changed header of C, a file a script reads without telling Cargo, a manifest a script reads: all of them had left nothing to start from.
- The first try lost track of a build script after 200,000 reported calls, a guard against process numbers being given out twice, and a check of all of Olo reports 2.6 million: 13,605 of a build's inputs were then nobody's, and what long build scripts wrote was not theirs. A process is now known for the one a script was started in by the program it runs.
- Anything that only Cargo examined may differ now, its settings excepted: a package directory that is gone, a file it asked about.
- What is no part of a build that started from another is taken away: what a compilation wrote that Cargo no longer asked about, what a build script wrote that went that way or ran again and did not write this time, and what Cargo kept for itself in a directory it no longer looked at. Forty commits back in Olo's history, with 181 inputs differing, that was 2,035 files.
- Tried on Olo's history in new worktrees against a check of the newest commit: one commit back 3.1 s (10 s before), five back 9.4 s, forty back 20 s. Each was checked two ways: every compilation asked for one at a time was answered by a record that matches, all but the eight crates that are never answered because a build script writes their source differently every time; and the target directory held file for file what a build from nothing leaves, but for 41 object files that the `cc` crate names after the path of its output directory.
- The comparison again with 0.17.0, side by side. The check: 170 s against 173 from nothing; 0.7 to 1.0 s against 12 to 14 put back; 3.9 s against 12 for the manifest step, which had been 14 against 12. The build: 513 s against 508; 5 to 7 s against 28 to 135 put back; and the manifest step still kache's, 16 s against 55. The note the step adds is in the manifest of `olo-system`, a procedural macro reads that file, Jato compiles the crate again for it, the library comes out as other bytes, and 40 programs are linked again. For the check the crate's metadata comes out the same and one compilation is all. kache's store for the build was 12.3 GiB and Jato's 5.7: on ext4 Jato compresses.
- Looked at why the library came out as other bytes. Compiled four times from the same source by Cargo alone, with rustc's saved state and without, `libolo_system.rlib` was four different files of the same size: the 257 object files in it are named with a string rustc makes up for each compilation. Nothing to do with Jato, and nothing Jato hands rustc changes it.
- Further edits in a built target directory looked slower than kache's in that comparison, 3.9 s against 3.1. Alone on the quiet machine they took 2.9 to 3.2 s, of which Cargo reported 2.8 to 3.0: the difference was the other contender's load.

## 2026-11-23 — a build server, and what only showed there (0.16)

- Moved building, testing and measuring to a server: 32 processors, 125 GB of memory, ext4, nothing else running. Jato's suite passed there as it was. Olo's did not go as it had on the laptop, in four ways, all in the first hour.
- Nothing was put back. Every file of a build was opened before any was copied, and a process may have 1,024 files open: "Too many open files" in the log, and Cargo carried the build out. Files are now opened as they are copied, by the eight threads that copy them.
- No worktree got the clone's build: "`../.gitconfig` is gone". The clone was directly in the home directory, so git's settings were one step above the workspace and were recorded by the way there as well as by where they are. What a program keeps in the home directory under a name beginning with a dot is found by the home directory's name, and is now recorded only where it is.
- With every compilation answered, a check of all of Olo after a change to a manifest took 15 s, 30 of them in the kernel. Nearly all of that was Cargo: it starts each compiler as a copy of itself, so that the compiler inherits the pipe its tokens come through, and it had 290 MB to copy page tables for, 2,772 times, one at a time. Given a pipe with a name it starts compilers without the copy. Jato now makes one in the cache directory, with as many tokens as Cargo would have had, unless something says how many compilers to run or a make older than 4.4 is about. 11 s, 13 in the kernel, and at the start 1,300 answers a second where there had been 220.
- A compiler that takes a token from such a pipe reads and writes a file, and was not recorded for it. A pipe of tokens named in the environment is no longer among what a command examined.
- The first `build` in a worktree, after only `check` had been recorded, ran 1,228 compilers. 1,113 of them were what build scripts start, C and assembly mostly, the same commands as in the check but for one thing: Cargo puts `target/debug` in the loader's list of directories in a build. The list is no longer part of which command it is. It is kept with the result and compared by what the loader would find: 1,098 compilers now, none of them a build script's.
- The observer read each thread's whole status to learn its process, in pieces of a few hundred bytes: 131,000 reads for one build of 253 compilers. One read of the top of it now.
- `JATO_RECIPES` writes what each command is known by into a directory. Comparing two runs' directories found the loader's list in a minute, after an hour of reasoning had not.
- Measured there, Olo's check of the whole workspace: 82 s from nothing, 0.19 s again, 0.73 s in a new worktree, 5.1 s with a function added to `olo-system`, 11 s with a manifest changed. Cargo alone from nothing: 76 s, and the same with its target directory in memory.
- One of Olo's 56 programs names its checkout, so a `build` of the workspace was never put back in another worktree: 47 s, every compiler answered one at a time and 51 run. A whole build's record now says which compilers wrote output that names where it was made. A build somewhere else starts from it with those left out, as it starts from a build whose sources differ. 12 s: 5.6 s for 21,600 files, and `olo-fuzz` compiled. Output that names the place and is no compiler's of Cargo's, a file written beside the workspace for one, leaves nothing to start from as before.
- Recording that build took 20 s after Cargo was done. A profile showed nothing but compression: each program has two names, the one Cargo links for people and the compiler's, linking changes the time the file's record was last changed, and so neither was known any more by what the compiler had stored. Both were compressed, to find the cache had them. A file is now read first, which is ten times quicker than compressing it, and one with two names is read once. 2.5 s.
- Measured there for the dev build of all of Olo: 194 s from nothing after a check, 5.3 s to put back, 12 s in a new worktree, 41 s in a new worktree with a function added to `olo-system` (57 compilers).
- Putting that build back, 21,600 files and 21 GB: 4.3 to 5.1 s with eight threads, and no quicker with the target directory in memory (3.9 s) on a disk that takes 7.8 GB a second. With more threads, each taking the next largest file, and the files moved into place and given their time by several threads where one had done it: 2.7 to 4 s. What is left is writing 21 GB through memory. With the page cache full, as it is on a machine that has been building, the kernel has to take the memory back from something first: 8, 16 and 32 threads took 4.5, 3.4 to 4.4 and 3.8 s for it and 9, 13 to 20 and 35 s of the kernel's time, so sixteen is the most that are started. The log now says how long each step took.
- A build's files are read into the cache on several threads when it is recorded: 1.1 s for the dev build on ext4 where it had been 2.5, and the first build of the workspace in a new worktree 8.5 to 10 s in all.
- Asked whether memory set aside for Jato could make builds quicker on a machine with a great deal of it, and measured three ways of spending it. Cargo's target directory in memory: 75.7 s against 76.3 for the check from nothing. The dev build put back into memory: 3.9 s against 4.3 to 5.1. The cache and the checkouts on a Btrfs kept in memory: 1.3 s against 1.2 for a check in a new worktree, 10.6 s against 7.9 for the build after it. Nothing gained: the kernel keeps all of it in free memory already, and this disk writes 7.8 GB a second. No setting was added. What the many processors were good for was putting builds back and recording them.
- That last measurement first showed builds made from nothing in four minutes, every time. The filesystem was 90 GB, so the cache's budget was the least there is, 10 GiB, and Olo's dev build is 21: it was turned away as larger than half the cache, and the cache threw out what the build's compilers had stored as they went. `jato stats` said so, and now says what the sizes are and that `jato limit` sets the budget.
- A build after a check in a new worktree was "left to Cargo, the target is already built", and not recorded. The record of a build that rests on a check has the check's files in it, 13,000 of Olo's 21,600, and a sample of the record's files was mostly there once the check had been put back. Only what the command's own compilers wrote is sampled now.
- The same on Btrfs, in a file on the same disk: putting the dev build back takes 1.3 s and no room, the first build in a new worktree 6.9 s, and three target directories of 22 GB with a cache of 30 GB take 33 GB between them. From nothing it is no quicker: 79 s and 200 s.
- The time the files are given was taken after they were written. A source saved between Jato's look at it and that moment looked older than the build, and Cargo alone would not have compiled it. The time is now taken first, from the filesystem where a target directory exists and from the kernel's clock tick where there is none yet, so that nothing is written beside a workspace to ask.
- Qualified with 33 unit and 83 Cargo-project tests, with notes, with the kernel alone and with compressed storage, on ext4 and on Btrfs, on Rust 1.100 and 1.89.

## 2026-11-22 — one target directory, several commands (0.15)

- Tried the commands an agent uses, one after another in one target directory of Olo and then in worktrees: check, build, clippy, test. Three things showed that a single command in an empty target never had.
- Clippy's build was not put back in a worktree: "`.git` changed". For clippy Cargo turns into a program of clippy's that starts Cargo again, so the Cargo that builds was not the program the command began with, and nothing it read of the repository or listed was taken for Cargo's. The command's own program is now any that its first process has been.
- A build made after a check had read what the check left in the target directory, which names the checkout, and was only ever found again there. Two changes. Text in the target directory that names a root is now known by what it says without the name, to a compiler that reads it as to the script that wrote it, which also lets a crate that includes generated source with full paths in it be compiled once for all checkouts. And a build made where another command's recorded build is, with that build's inputs as they were, is recorded as resting on it: with its files and conditions, its compilers kept apart from this command's own.
- Clippy first in a new worktree, for one package of Olo: 55 s before, 0.5 s now. Then the tests, the build and the check there: put back, 0.05 s each for the last two.
- A build that starts from a record resting on another command's build leaves out what that command made of the changed crates too, and need not make it again: Cargo makes it when that command is next run.

## 2026-11-22 — what Cargo lists, terminals, and comparing side by side (0.15)

- The comparison with kache on the whole of Olo, now in a clone of the repository, showed a check into a second target directory taking 77 s where 0.13 had taken one. In a repository Cargo lists the top directory on its way to a package's files, and the first target directory was still standing there. Cargo goes by the names in a directory only where it looks for a package's targets and where it finds packages by a pattern, which shows in its reading the manifest of every directory there. Its other listings are no longer inputs. It took two attempts: a build script that asks where its package really is had made the top directory one that another program used, so who listed a directory is now kept apart from who asked about it.
- A whole build was keyed by whether it was shown on a terminal and how wide. A person at a terminal was never given what an agent had built. Cargo has compilers colour their diagnostics always and shows a fresh crate's warnings as they were laid out; Jato now does the same, printing a build it puts back for where it is shown.
- Builds from nothing, Jato against kache, one after the other on this machine: 508 against 547 s, 1,490 against 642, 670 against 428, 1,890 against 548. The desktop here keeps compilers in a control group with a hundredth of the weight of everything else, and other people's builds come and go, so the clock measured what else was running. Started at the same moment, each in its own copy: 914 against 938 s, 2,319 against 2,297 processor-seconds. Every other step went to Jato: a copy with a change in it before its first build 14.8 against 32.8 s, edits undone 0.9 against 41.8.
- One real compilation, `olo-system`'s, unwatched and watched in alternation as a batch job at a load of 38 to 46: 8.5 to 12.1 s unwatched, 8.0 to 17.3 s watched with the program telling of its own reads, 10.5 to 13.6 s watched by the kernel alone, all for 7.2 processor-seconds. What the machine is doing moves a compilation more than watching does.

## 2026-11-22 — builds that start from an earlier one (0.15)

- In worktrees of a clone of Olo: a first build with nothing changed was put back in 2 s, and a first build with one line changed in one program took 22.6 s and 75 processor-seconds. Nothing recorded stood for those sources, so Cargo carried the build out and 2,617 compilers were answered from the cache one at a time, with 113 build scripts run. That is what an agent's first build usually is: a worktree, an edit, then a build.
- A whole build's record now says who examined each input: Cargo itself, a file Cargo only asked about, or each compiler Cargo started. When everything that differs from a recorded build was examined by such compilers alone, that build's files are put in place without what those compilers wrote, and Cargo is run. It finds their output missing, runs them and what depends on them, and finds the rest up to date. The result is recorded as the build of these sources, from what the earlier build's record says and what this run added.
- File times play no part: the test edits a file and gives it a time long before the first build, and reads a file through a procedural macro that Cargo knows nothing of. After Cargo is done every file that was left out has to be there again; if not, everything is taken out and the build made from nothing, which a test pretends.
- What leaves nothing to start from: a change to anything Cargo read or listed, to what a build script or anything it started examined, and so to C that a build script compiles, whose object files Cargo would not miss. A build in which a build script was built again and ran is right and is not recorded: it ran where the earlier one had written.
- The same line changed in a new worktree: 7.2 s. A comment in a crate at the bottom of the workspace: 5.9 s. A function added to `olo-system`, which 54 crates use, and committed: 11.6 s and 40 processor-seconds, against 37 s and 107 without. The next worktree with any of those sources: 2 s.
- One of four checks of all of Olo from nothing was not recorded: "a program's memory could not be read". A program that exits takes its threads with it, and a thread whose call was waiting to be looked at is gone when Jato reads what the call named. The call was never made. That is now told from a program Jato cannot see into, which is named.

## 2026-11-22 — git worktrees (0.14.1)

- Every whole build measured so far was made in a copy without a repository, or in a copy of one that was the same byte for byte. In a git checkout Cargo asks git which files a package has, for any package of the workspace whose build script has not said what it reads, and on a first build that is every package with a build script. It reads `HEAD`, the index, the configuration, the packed references and the list of packs. All of that differs in a worktree and in a clone, and the index changes with every commit. So a build was put back after `cargo clean` and never anywhere else: not in a worktree, which is where agents build.
- What Cargo itself reads in a repository's own directory is now left out of a build's inputs. All it takes from there is the list of files whose times it compares, and the files it then asks about are inputs as before. Cargo is told from what it starts by the program a process runs: the observer notes for each path whether any program other than the command's own used it. A build script that reads `.git/HEAD` still gets a build for each branch.
- The directories on the way to a repository, and those a workspace is inside, were inputs too: Cargo asks about each to find where a path really leads. A build made in a checkout that was deleted afterwards with the directory it was in could not be found again.
- The check of all of Olo, 121 packages, in a clone of the real repository: 574 s from nothing at a load of 32 to 77. In a worktree of that clone the build was put back in 1.9 s, and in the clone itself on another branch after a commit in 0.9 s.
- 0.14.0 had a fault of its own, found by the first experiment: a workspace with a crate in a directory called `lib` took every program's look at `/lib` for a search through the directories above, which nothing later matched. A search goes through every directory on its way, and only names seen in places that follow one another from the workspace count as one now.

## 2026-11-22 — programs that tell of their own reads (0.14)

- A watched program used to wait for Jato at every call that names a file. Counted for one check of `olo-system`: 2,600 reported calls, and 18,000 more times that the command gave up the processor than unwatched. On a machine with every processor in use that is where the time went.
- Wrote a library of 14 KB that every watched program loads ahead of its C library. It stands in for `open`, `stat`, `access`, `opendir` and their relatives: for a call that only reads it sends a note of the path down a socket and makes the call from one fixed address, and the filter lets calls of those kinds through from that address alone, an open only if its flags neither create nor write. Calls that change anything are reported as before, since Jato has to look first, and so is everything from a program without the library. Notes are taken in ahead of each report, which keeps the order things happened in.
- The library needs nothing but `errno` and `fdopendir` from whatever C library the program has, names no library it depends on, and defines only the functions it stands in for. A first build of it left `rust_eh_personality` undefined, which would have kept it out of every program that is not Rust; defining it for all to see would have replaced rustc's own.
- rustc with Cargo's new layout lists a directory for every dependency: over 200 of them for `olo-system`, three reported calls each. A directory opened for reading now counts as listed and the calls that read entries are no longer reported, unless the command starts with a directory already open. The descriptor Jato gives a library's compiler for its target directory now only names the place.
- The same check: 160 reported calls, 3,000 more times giving up the processor than unwatched. Two cold checks of `olo-system` run side by side at a load of 50, one each way, both took 397.9 s: a build from nothing has slack that hides the waits. Compilations that someone is waiting for do not.
- A record is now turned down when a path the command found missing is there by the end. Between a program's note and its call the answer can change, and so it could between a report and the call.
- Qualified with 27 unit and 58 Cargo-project tests, with notes and with the kernel alone, on Rust 1.100 and 1.89 and with compressed storage.

## 2026-11-22 — the whole workspace, C in build scripts, and what is around a checkout (0.13)

- Ran `check --workspace` on all of Olo, 121 packages, where until now one package had been measured. In a copy of a checkout that had been built, every Rust compilation was restored and the build still took 630 processor-seconds: the whole build was kept with the first checkout by two C object files that a build script compiled with debugging information, and Cargo then ran 113 build scripts, which compiled 545 processor-seconds of C, C++ and assembly again. kache caches those; Jato had taken kache's stand-ins off PATH and put nothing in their place.
- Put names for the C compilers and assemblers at the head of PATH for the Cargo commands Jato runs. A build script's compiler now asks the build's supervisor for its result as rustc does, or watches itself where nothing supervises. gcc and clang get `-ffile-prefix-map` for the workspace and target directory. The copy with one crate edited: 65 processor-seconds and 66 s, at a load of 37 to 50.
- A compiler that fails as an answer to a build script, and one whose result cannot be kept, used to leave a hole in the build's record. Their records are now taken into the build's own, in the order things happened, which the observer counts.
- Found three things wrong with whole builds while testing that, all older than this work. A checkout whose neighbouring crate differed was given the first checkout's build: what Cargo reads from `../shared` was recorded where it was and nowhere else. A lock file written by the recorded build was given a new time on every restore, after which Cargo ran build scripts without declared inputs again. And restored files were given the time by the program's clock, which the kernel's file times lag by up to a tick: a file edited within a millisecond of a restore looked older than the build, and Cargo did not compile it. That one showed as a test failing two times in three once the machine was less busy.
- What a command reaches from its workspace by going up is now recorded a second time by the way there, and a search through the directories above by what it finds. Restored files take their time from the filesystem, a nanosecond before the present.
- A part's PATH lookups were checked against the build's PATH. rustc puts its own tools first for the linker it starts, so a build with a compiler started by a build script could never be found again. The build now records what its own PATH finds.
- Looked again at what rustc does with state handed to another checkout, with the compiler's own log of what it generates. It reuses its analysis everywhere and the generated code of libraries everywhere, and generates a program's code again wherever the libraries it links are at other real paths: `--extern` through a symbolic link to the same file is enough to do it. The test that claimed otherwise passed by how long compilations took on a busy machine. It now pauses the compiler and asserts what is true.
- Only a C compiler's compilations are answered from the cache. One Olo build asked its compilers 365 other things, most about a file with a number made up for the occasion in its name, and each was recorded for nobody. rustc's own link, when a build script has rustc build a program, is left to rustc: it names a directory that is new every time.
- Compared with kache on a check of all of Olo, each handling C its own way. Putting the build back took Jato 2.1 to 2.6 s and under 2 processor-seconds where kache took 12 to 21 s and 53 to 119; the cold check 508 s against 547 s. The first edit after a restore took Jato 18 s against kache's 7 s with the same processor time: 98 compilations were watched on a machine with every processor in use, each waiting its turn again after every file it asked about. Giving the watched compiler shorter turns helped a little and not reliably.
- Compilations in a target that is already built are now left unwatched while the load average is at or above the number of processors. Watching inside the compiler's own process, with the filter as the guarantee that nothing is missed, is written up in the checklist as the way to make watching cost nothing on a busy machine.
- A baseline taken with `JATO_DISABLE=1` in a target Jato had built made Cargo build everything again, since build scripts then saw kache's compilers. The interrupted target was put back whole in 3.0 s.
- Qualified with 27 unit and 55 Cargo-project tests on Rust 1.100 and 1.89 and with compressed storage, including upstream mold and the pinned nightly.

## 2026-11-21 — observed command results (0.12)

- Studied the Codex and Antigravity sessions. Olo restored 188 of 276 units in 189 s against kache's 3 s. Results were admitted by rule: a crate that used a procedural macro, held assembly nobody had reviewed, or depended on an uncertified producer went back to the compiler, and each new rule cost time without closing the set. Watching links with strace tripled a cold build.
- Replaced the engine. A result is what a command wrote and printed, reusable when everything the command examined is unchanged. What it examined is reported by the kernel through seccomp user notification, which added about 1% to the processor time of a cold ripgrep build. Admission rules, native link tracing, reviewed sources, sealed and packed archives, worktree projection and `--keep-build` are gone: 14,100 lines of source and tests became 11,500 with everything below.
- Results are relative to the workspace and target directory. rustc is told to write `/proc/self/cwd` for the workspace, which keeps compiled bytes the same in every checkout and still leads a debugger to the sources. Output that names a real location anyway is only reused there.
- Recorded whole Cargo commands. On a hit the target directory is filled in by cloning and Cargo is not started. Found along the way that Cargo starts compiler wrappers nearly one at a time when they return in milliseconds, which is why restoring 279 units one by one could not go below about two seconds.
- Found that rustc's incremental state does not follow a build to another checkout as it is: the working directory and every `--remap-path-prefix` value are checked before any of it is reused. The first edit of a crate in a restored target therefore compiled that crate from scratch.
- Measured what observation costs an incremental compilation by alternating watched and unwatched runs. At a load of 22 on 15 processors there was no difference; at 35 to 50 a 1.3 s compilation took 2.1 to 2.4 s, each report waiting for the observer to be scheduled. A crate compiled again within ten minutes is now left to rustc unwatched and unrecorded, and the observer thread asks for a short time slice.
- Added a limit on running compilers shared by all builds using a cache, kept as file locks so a killed build gives its places back.
- Fixed while measuring: the umask was read by setting it, from several threads; a restored target lacked Cargo's CACHEDIR.TAG, so compilers started there later were not recognized as writing to it; making a directory that already existed counted as changing it, which kept builds of packages with a plain build script from being recorded; a listing included the target directory when it happened to exist.
- `jato test`, `bench` and `run` make the build they need on its own when it is not recorded, so it is recorded whole, and stop for good when interrupted during it.
- Rewrote the comparison harness: private stores, daemons, project copies and targets, the built program run after every step. On Olo's `olo-system`, one run at a load of 21 to 29: target removed 0.20 s against kache 2.3's 2.63 s; new target 0.21 s against 3.07 s; copied checkout 0.33 s against 6.77 s; fresh 0.09 s against 0.60 s; undo 0.12 s against 6.34 s. Cold builds used 769, 758 and 763 processor-seconds for Jato, kache and Cargo, and their wall-clock times followed the machine's load.
- On ripgrep, medians of three: restores 0.07 to 0.34 s against kache's 0.38 to 0.70 s and sccache's 5 to 8 s; a cold build at 25.8 to 27.7 processor-seconds against Cargo's 24.4 to 25.6.
- Eight ripgrep builds started together ran 119 compilers and held 12.7 GiB without the limit, 15 compilers and 4.1 GiB with it, and used 8 to 14% less processor time. kache's daemon already limited compilers this way.
- The machine has kache's stand-ins for `cc` and `cargo` first on PATH and `HOST_CC = "kache cc"` in Cargo's configuration. Every link went through kache's daemon, where it could not be watched. Jato now leaves such directories out of PATH and names the C compiler alone for the builds it runs, and `jato stats` says why the last build was not recorded.
- Found that rustc takes saved state from another checkout once two things are the same there. The eight bytes after the state's header stand for its options, which include the workspace path through `--remap-path-prefix`: Jato replaces them with this checkout's, learned from a probe compilation and confirmed by a second with one more option. And the output directory must read the same, or rustc keeps its analysis but generates all code again: Jato names it through `/proc/self/cwd`, a relative path being made absolute by rustc first. With `-Zincremental-verify-ich` the compiler found nothing wrong in state moved this way.
- Kept that state in the cache, once for each command and output directory, from every watched compilation of a workspace crate, and handed it to compilations with none. First edit of Olo's top crate in a copied checkout: 53 processor-seconds and 13.3 s, against 108 to 127 before and kache's 125 and 24.7 s. Tried leaving incremental state out of first compilations instead, as kache does for cold builds: on this crate that cost 116 to 127 processor-seconds, no less than compiling incrementally from nothing, and left nothing for the next edit, so Cargo's setting stays.
- Kept state is dated and replaced by newer state after an hour, so that what new checkouts are handed follows the sources.
- Checked the whole Olo workspace, 121 packages and 1,502 compilations, in the person's own environment. Every compilation was stored, and the build as a whole was not: one dependency's build script asks rustdoc for its version, and Cargo's configuration named kache's stand-in as rustdoc. rustdoc and rustc named that way are now passed to Cargo by their own names, and a build that is turned down says which program touched what.
- A library compiled into a target directory outside the workspace is given that directory on a descriptor and its output directory through `/proc/self/fd/219`, so that the state rustc saves for it suits every scratch target directory, as it already suited every checkout. Verified by the pinned nightly.
- Checked the paths the tests do not take: builds, tests and programs on a real terminal, where Cargo's colours and progress bar pass through and a restored build replays its warnings; the whole suite with compressed objects, as on a filesystem that cannot clone; `jato watch`, where a repaired file reaches a clean check in 153 to 173 ms against 259 to 338 ms without the cache.
- Qualified with 20 unit and 42 Cargo-project tests on Rust 1.100 and 1.89, including upstream mold, the pinned nightly's split metadata, and rustc verifying state handed on from another checkout.

## 2026-11-21 — macro-generated assembly and producer provenance

- Reproduced Olo's 188 hits on 0.10. Four frequently compiled libraries use private macro-generated register instructions or Rust modules named `asm`. Compared their full active source sets with the crate archives authenticated by Olo’s lockfile.
- Bound a narrow assembly exception to the complete source set, compiler options and extern bindings. Libraries with macro providers also require complete, checksummed producer provenance down to the reviewed leaves. A clean Cargo build of libc, cmov, num-bigint and rustix restored all four.
- Validated the negative cases with real Cargo builds. An edited macro definition, an added cfg and a changed external supplier prevented the corresponding assembly-eligible library from being served. A private fs-verity copy of upstream mold reduced verifier reads from 42,246,008 bytes per link hit to zero in two traces per version; an unsealed or differently measured file still undergoes full hashing.
- Added the edited-source and provider qualification to CI. On the pinned toolchain, all fixtures ran successfully with both offline and prefetched dependency setups. A restored ripgrep executable matched its cold SHA-256 across an upgrade and passed all 299 upstream integration tests.

## 2026-11-21 — Olo's linked units and Cargo intermediates

- Authenticated the upstream x86-64 mold 3.0.0 binary against Olo’s installation. Traced its fresh executable and proc-macro output paths. Both restored after deleting the target. After changing an untracked input to the restored macro, its consumer produced the new value.
- Distinguished a new publication from a repeat of an entry still waiting for dependency evidence. The repeat skips artifact capture. A regression removes the output before the second save and verifies that the quarantined entry stays unavailable.
- Admitted closed register-only assembly templates and tracked documentation with a compiler-confirmed lexical error. Tests cover changed documentation, real Rust source named `.md`, opaque assembly and an edit after a restore.
- Kept Cargo intermediates while changing Olo’s public target directories. All five executables and four sampled Rust libraries or metadata files matched. Deliveries took 0.51–0.67 s with Jato 0.9.0 and 0.56–0.81 s with kache 2.3.0.
- Added `--keep-build` to coordinate ordinary Cargo output paths. Found that Cargo hardlinked Olo’s public executable across deliveries on the same filesystem. Managed Btrfs intermediates now use a subvolume, with a regression that overwrites one public program and validates an existing and a new delivery.
- Reused the native fingerprint’s full read to authenticate each mold executable. A cold trial had 27 build-script links to a 42,246,008-byte linker. Skipping one duplicate read per script avoids 1.06 GiB of logical input reads on those links alone. Added early size rejection for large post-compile dependency sets and caching of Cargo’s empty target queries with Olo’s linker flags.
- Rebuilt both Olo packages with the release binary. Full restore produced 188 hits, 62 misses and 26 opaque macro consumers, taking 188.92 s. The kache wrapper took 2.97 s and its Cargo shim took 5.55 s into an emptied target with a primed store. Retaining Cargo state gave Jato 0.67–0.83 s delivery with independently writable Btrfs copies.
- Counted bytes read by a real consumer wrapper after evicting its producer. Version 0.9 read 16,255,732 bytes of old metadata. Version 0.10 read zero and rustc produced the expected downstream type. A migrated ripgrep build restored 39 units, reproduced the executable and passed 299 upstream tests.
- Checked Cargo's nightly scheduling on two simultaneous builds with 800 ms build scripts. Default locking serialized the scripts. Fine-grained locking overlapped them by 765 and 769 ms. A separate experimental resolver run produced the same Olo unit graph while changing lockfile semantics, so the normal CLI keeps Cargo’s selected resolver.
- In three rotating stable ripgrep runs, full clean-target restores took a median 200 ms with Jato, 569 ms with the kache wrapper, 909 ms with its Cargo shim and 4.10 s with sccache. With fresh Cargo intermediates all five entry points, including bare Cargo, delivered the executable in 28–40 ms.
- Qualified 0.10.0 on Rust 1.89 and 1.100, including the pinned-nightly fixtures, native and Btrfs coverage, plus the large packed-storage stress test. The Olo protocol suite passed 75 tests with one ignored. An independent build of the packaged source matched the installed executable, which ran a program in two normal target directories. Updated and verified all three installed agent skills.

## 2026-11-21 — Olo nightly Cargo builds

- Reproduced Olo’s zero-hit report on its pinned nightly. Cargo passed both the rlib stub and rmeta paths to downstream rustc. Jato now recognizes both spellings of the two reported unstable options, verifies both outputs and checks nightly crate-root feature gates. An unrecognized unstable option has a dedicated bypass counter.
- A clean nightly library restore reproduced both files byte-for-byte. A downstream program returned its new value after an edit. Added CI coverage for the pinned compiler, active cfg-gated features, unknown options and ordinary Rust modules named `asm`.
- Added a persistent per-cache budget. Publishers read the shared policy inside the write transaction and explicit GC targets leave it in place. A smaller project setting and a second project's GC both honored the configured budget.
- Confirmed two separate issues from the report. A fresh Cargo check replayed two previous hit lines with zero new hits. Nightly Cargo exported the same runnable binary to a conventional release directory after switching both physical build directories and restoring both units.
- Installed 0.9.0 and measured a two-package Olo clean rebuild at 366.72 s with 123 hits. A private kache 2.3.0 store restored the same build in 2.97 s. The two Olo rlibs recompiled by Jato varied. The protocol library passed 75 tests. The Olo developer independently measured 97–127 s against 2.0 s and kept kache for this workload.

## 2026-11-21 — compiler discovery and cache publication

- Traced a one-crate Cargo check on 0.8. When Cargo passed `rustc` by name, four extra compiler processes queried the sysroot. The rustup-launched Cargo control passed an absolute compiler and needed zero extra queries. Added both layouts and an explicit rustup proxy to the comparison harness.
- Added confirmed sysroot reuse for physical Rust distributions. Jato asks the real compiler on first use, binds its answer to the toolchain and launcher identities, and asks rustup which compiler an override selects. A Cargo regression checks an unexecutable PATH entry and a custom driver whose answers change.
- Measured 327,700 SQLite VM instructions to scan 32,768 unrelated pending inputs on 0.8. Added a reverse index and a transaction-local SQLite queue for newly verified outputs. Tested delayed publications, fan-in, cycles, self-dependencies, and independent metadata and code-generation evidence.
- The installed 0.9 build published the head of a 64-entry chain amid 16,384 unrelated requirements in a median 3.46 ms, down from 283.64 ms. On ripgrep, an ordinary PATH-compiler clean-target rebuild fell from 252 to 146 ms. kache took 319 ms and sccache took 1.62 s. The migrated binary matched its cold digest and passed 299 upstream tests.

## 2026-11-21 — coding agent skill

- Wrote a shared Cargo workflow for Claude Code, Codex and agy. Checked its skill manifest and ran the examples in a two-crate workspace, including a filtered test, Clippy, toolchain forwarding, fast profiles, worktree execution and both watch modes after an edit.
- Added one per-user installer. Four tests cover independent copies, repeat installs, customized files, linked directories and an alternate Claude configuration root. Plain Cargo also stored both workspace units with the documented project wrapper.
- Claude Code 2.1.330 and Codex 0.170.0 listed the skill from an unrelated project. Antigravity CLI 1.5.13 read its full manifest during offline discovery and required sign-in to start a session. Installed all three user copies and verified a second run preserved them.

## 2026-11-21 — dependency changes and large packed frames

- A real two-crate Cargo check changed a producer constant and kept the consumer source fixed. The 0.7 consumer wrapper read a 130,015,982-byte rmeta twice, for 260,031,964 bytes before and after rustc. A previous cold packed capture wrote more than 70 MiB to SQLite for a 32 MiB embedded asset.
- Added compiled dependencies to the existing rejection-only input sample for large artifacts. The same successful consumer edit read 130,022,126 bytes, including two 3 KiB samples and one full certification. A changed producer also triggered its consumer’s expected compile error and reverting it restored the known result.
- Moved large encoded frames into individually reclaimable files and kept their ordering, ownership and budget accounting transactional in SQLite. Packed restores can seek over zero pages and reuse a decompressed frame. Tested missing and corrupt shared payloads, interrupted publication, sparse EOFs and eviction during a reader’s WAL snapshot.
- Eight 16 MiB asset revisions retained about 385 MiB with automatic storage in 0.7. A bounded byte comparison reused an authenticated base for 14 edited artifacts, retaining about 49 MiB. Verified inserts, deletions and overwrites with downstream consumers and full archive digests.
- The first patch reader reread entire cloned results. For small in-place edits, the new reader validates the base’s standard BLAKE3 root and rehashes each changed stripe to validate the result’s root. Mostly shifted files can stream directly from authenticated ranges. Tests cover corrupt witnesses, incorrect result digests and a changed byte outside a literal in the same stripe.
- A failed publication now reclaims external files after transaction rollback while preserving concurrently committed objects. The release passed 63 tests on Rust 1.89 and 1.100 with native, sealed and worktree reuse required, plus the separate 272 MiB packed stress test.
- Verified each packed shard once per writer, and prevented collection or publication through a redirected cache directory. The regression puts an unrelated pending file and a digest-shaped filename behind that redirect and checks that both survive.
- The installed release restored the final in-place edited library after reading 2 MiB of staged data. A 32 MiB sparse fixture restored 100,670,966 logical bytes with 400,886 bytes written to target files. Both archive checksums matched their cold builds.
- Verified both patch styles after an ordinary file copy removed the base’s verity attribute. A private ext4 image also exercised automatic packed storage, a cross-filesystem target restore and zero charged bytes after GC. The final 64 tests passed on Rust 1.89 and 1.100.
- Seven four-consumer edit cycles produced a median error in 307 ms with 0.8, 427 ms with 0.7, 494 ms with kache and 736 ms with sccache. One failing consumer read 3,072 dependency bytes. The normal Cargo launcher restored and ran the installed build’s six-unit regex fixture.
- A migrated cache and a newly populated cache each restored all 39 ripgrep compiler units in an independent checkout. The restored release and the patched development executable each passed 299 upstream tests. Recorded cold, warm, live, worktree, watch and concurrent comparisons, including faster cold builds with kache.
- Built and verified the 149-file Cargo source package offline. Checked its Git revision, fixtures, project documents, benchmark sources and measurements. A separate locked installation produced the same SHA-256 as the installed, benchmarked executable.

## 2026-11-21 — cold capture and editor saves

- Added per-unit compile, validation and publication timings. On an isolated fresh incremental regex link, six runs put the bare compiler at 198 ms and its native observer at 479 ms. Switching from hexadecimal to printable trace strings took 541 ms.
- A warm undo in the 0.6 live benchmark launched one additional rustc dependency probe on each atomic save. Packed capture also spooled new incompressible frames before writing the same bytes to SQLite.
- Recorded a bounded directory layout for eligible incremental native units. The atomic-save undo and subsequent clean restore both hit, and adding a competing module still produced rustc error E0761. The undo used no discovery probe.
- Reduced a new 256 KiB incompressible frame to a 40-byte staging descriptor. Publication rechecks the entire frame. Sealed capture can reuse a fully matched existing object even near the storage budget. Exercised changes outside the sample and eviction of the last reference before publication.
- Compared four Cargo profile configurations in three rotating cold ripgrep builds each. Selected 16 codegen units, workspace line tables and dependency debug level zero for the explicit `jato dev` command. It inherits the project’s dev settings, and Cargo keeps a separate target profile. Verified explicit release selection, argument boundaries, test execution and watch feedback.
- Traced the installed release on a cold 32 MiB packed asset. Anonymous staging writes fell from 34,072,742 bytes to zero. Seven byte-identical executable captures reused 238,069,160 bytes of authenticated objects. Downstream executables checked all embedded bytes, and both tools restored their originals.
- Passed 55 tests on Rust 1.89 and 1.100 with native, sealed and worktree reuse required, plus the separate 272 MiB spill test. A migrated 0.6 release and a newly populated jato-dev cache each restored 39 ripgrep units in another checkout and passed all 299 upstream integration tests. Historical storage schemas reclaimed all charged bytes after GC.
- Tested two distinct sealed artifacts with equal lengths and equal sampled bytes. A capture now looks up the exact object by full digest across size collisions. Confirmed that projected development builds accept ordinary build flags when the action is omitted.
- The installed fast profile rebuilt ripgrep in 190 ms from a clean target, versus 583 ms with kache and 3.16 s with sccache using the same profile. Seven live undos took a median 83 ms, 183 ms and 485 ms respectively. All seven Jato undos used zero discovery probes.
- kache led fast-profile cold builds at 7.12 s, followed by Jato at 8.52 s. Additional alternating ordinary-profile trials measured 24.44 CPU-seconds with 0.7 and 24.70 with 0.6. The report includes cold variability, the ordinary release control, all observed regressions, resource measurements and reproduction commands.
- Built the locked 126-file Cargo package offline. Verified the source archive’s Git revision, benchmark inputs, measurements and project documents, and matched the SHA-256 of the installed program to the benchmarked executable.

## 2026-11-21 — live incremental replay and shifted artifacts

- A dev-profile edit and undo both bypassed the installed 0.5 cache because rustc’s incremental session was active. The original executable had already been recorded from a clean session.
- Inserted one byte per revision near the front of a 16 MiB embedded asset. Four releases grew from 32.0 to 128.0 MiB of packed payload, with no prior frames reused across those revisions.

- Moved the live incremental bypass behind verified native lookup. An atomic-save undo restored the clean-session executable and a subsequent new edit still used rustc’s live state. Fresh-session observation remains required for publication.
- Applied FastCDC 2020 inside long packed archive regions while keeping a single 256 KiB input window. Across eight insertions the payload fell from 256.0 MiB to 21.4 MiB. The original archives matched by SHA-256, and the 272 MiB spill/restore test still passed.

- Traced a failed Cargo check after a source edit beside a 64 MiB asset. The 0.5 wrapper read all 67,108,864 asset bytes before invoking rustc. A bounded rejection check read 3,072. An edit outside those reads still produced a new executable, and a byte-for-byte undo restored the original. Tested mixed legacy entries, sample accounting and eviction.

- A warm projected ripgrep build made 189 host ownership connections. Returning up to 32 already authenticated system inode identities on a wrapper’s first successful query reduced that to 33. Both traces recorded 39 verified compiler hits.
- Installed 0.6.0 and ran 50 tests each on Rust 1.89 and 1.100 with native, sealed and worktree hits required. The separate 272 MiB packed stress test passed. Upgraded nine populated historical schemas, restored a 0.5 packed ripgrep cache, wrote a new variant and reclaimed all charged bytes. A restored executable in another checkout passed all 299 upstream tests.
- Timed seven atomic edits and undos per tool with Cargo’s dev profile. Ripgrep undos took a median 161 ms with 0.6, 591 ms with 0.5, 270 ms with kache 2.2 and 604 ms with sccache 0.19. Every measured executable printed its expected revision.
- Linked and ran a downstream consumer against every shifted-asset revision from all four caches. Packed Jato retained 23.0 MiB of store files, kache 384.2 MiB and sccache 384.1 MiB. All four restored their own original archive exactly. sccache completed the eight first builds fastest.
- Measured five ripgrep worktree revisits, seven ordinary clean-target pairs, three simultaneous cold regex pairs and eleven watcher edits. A newly populated automatic-mode store also restored all 39 ripgrep units in another checkout and its executable passed the 299 upstream tests. The normal machine Cargo launcher restored and ran the six-unit regex application.
- Verified the locked Cargo source package offline, including the fixtures, benchmark harnesses, raw measurements and project documents. Checked the archive’s Git revision and the installed executable’s SHA-256 against the benchmarked binary.

## 2026-11-21 — concurrent builds and repeated validation

- Started two clean regex worktrees against the same empty 0.4 cache. All six compiler units ran twice and produced six stored entries. The pair finished in 11.18 s.

- Coalesced concurrent misses through process-lifetime local sockets. Two cold regex checkouts compiled six units once and restored the six counterparts. Tested divergent inputs, an error in one checkout, and owner termination without cleanup.
- Preserved up to three additional checked directory layouts per published entry. Six switches between two ripgrep checkouts required two module-resolution probes, down from twelve. Tested the metadata budget, bounded replacement and GC.
- Replaced duplicate full extern reads on native misses with an indexed size prefilter and a single post-compile content certification against the original file identities. A same-length unknown artifact and a replaced path both fail certification. All 47 standard tests passed on Rust 1.89 and 1.100.

- Moved the election off the warm-hit path. A miss compares SQLite’s connection-local data version after acquiring ownership to catch publication in the intervening interval. Added a concurrent benchmark that includes the CPU and sampled proportional memory of private cache daemons and their compilers.
- Found 0.4 rebuilding all watches after a subtree arrived. In a two-package workspace with 4,096 watched leaf directories, five directory arrivals took a median 458 ms to reach workspace success.

- Registered and polled Linux inotify watches directly. The watcher retains matchers only where ignore rules exist, shares directory paths, and attaches new subtrees in place after Cargo confirms workspace ownership. Tests move a populated subtree with ignore exceptions and add a workspace member with a previously unwatched external dependency.
- Across three launches and fifteen edits with 4,096 extra leaf directories, median time to start watching fell from 302 ms to 56.6 ms. Subtree arrival to workspace success fell from 346 ms to 70.9 ms, and idle process-tree PSS fell from 5,986 to 3,039 KiB.

- Verified the installed release with the system’s normal Cargo launcher. The stable and minimum toolchain each passed all 47 standard tests with worktree, sealed and native hits required. The 272 MiB packed stress test also passed.
- Migrated populated schema versions 1, 2, 3, 6, 8, 9, 10 and 11 and reclaimed all charged bytes. The 0.4 cache restored six real regex units after upgrading. A separate ripgrep checkout restored all 39 units, including the final executable, which passed all 299 upstream integration tests.

- Verified that a second checkout with a different included source could finish compiling while the first checkout’s actual rustc process was suspended. Both binaries printed their intended values.
- Three paired cold ripgrep trials finished in a median 25.92 s with the 0.5 engine, 59.96 s with 0.4, 31.63 s with upstream kache and 32.02 s with sccache. Jato used 77.05 CPU-seconds and 815 MiB sampled peak PSS. kache used less sampled memory.

- Measured the installed release with four concurrent cold regex checkouts. It used 24.65 CPU-seconds and 417 MiB sampled peak PSS. Jato 0.4 used 108.70 CPU-seconds and 1271 MiB. Seven alternating warm ripgrep trials put the installed release at 234 ms and kache at 379 ms.

- Built and verified the locked source package offline, including the Linux and portable watch backends, benchmark harnesses, raw samples, fixtures and project documents.

## 2026-11-21 — worktrees and packed writes

- Rebuilt the locked regex application in two target directories. All five registry libraries and their five metadata files were byte-identical, while their dep-info referred to different output paths. Jato 0.3 missed all five in the second target.
- A private mount-view prototype restored those five libraries in another checkout without copying sources or sharing writable targets. Identified source-directory identity and root ownership in user namespaces as remaining native-link checks.

- Added Linux worktree views for independent Cargo output locations. A second regex checkout restored all five libraries and the executable after rustc rechecked module resolution. The host validates root-owned linker inputs across the user namespace.
- Caught Cargo reusing a physical-path executable when switching modes. Separated each checkout’s writable Cargo state and verified builds, edits, competing modules, split output paths, process cancellation and simultaneous views.

- Packed writes now spool frame descriptors, skip compression for matching stored chunks, and spill the exact deduplication index after 1,024 distinct digests. Verified recovery when GC removes a chunk between staging and publication, including rejection of a changed compiler output.

- Added a concurrent Cargo build with two different generated sources sharing one global target, a projected watch/interrupt regression, and a host ownership reply test. All 40 tests passed with native hits, sealed storage and worktree support required on Rust 1.89 and 1.100.

- Avoided validating the native link closure twice when a checkout’s module directories change. Across seven alternating ripgrep pairs, the median fell from 319 ms to 289 ms. All 299 upstream integration tests passed against the restored executable.
- Profiling 192 shared 256 KiB chunks exposed SQLite rewriting payload pages just to increment a reference count. Switched reclamation to the existing indexed single-file and ordered-frame references. Tested both deletion orders and a live schema upgrade without rewriting payloads.

- Tested Ctrl-C through a real foreground terminal. Kept the mount supervisor alive until the command finishes handling its signal and restored the caller’s signal mask in the payload. Also confirmed target-only views share a dependency while preserving both applications’ physical source paths.
- Migrated populated schema versions 1, 2, 3, 6, 8, 9 and 10, then reclaimed all charged bytes. An installed-binary test restored six real 0.3 compiler entries. Checked the standard Cargo shim and ran all 299 ripgrep integration tests against a confirmed cross-checkout release hit.

- Across eight 16 MiB asset revisions, Jato skipped 218.75 MiB of recompression and used 22.1% fewer filesystem output blocks than 0.3. The previous and current releases restored the same original archive. A 272 MiB packed spill/restore test peaked at 7,776 KiB RSS.
- Across eleven edits, the installed ordinary watcher reported the first compiler error in 53.5 ms and workspace success after a fix in 54.9 ms. The projected watcher took 53.6 ms and 56.5 ms.

- Measured the installed release against upstream kache 2.2.0 and sccache 0.19.0 with explicit base directories. On a warm store and a separate checkout, ripgrep took 273 ms, 380 ms and 15.50 s respectively. The regex application took 109 ms, 180 ms and 4.98 s. Cold builds favored the peers.

- Passed all 43 standard tests on Rust 1.89 and 1.100 with native hits, sealed files and worktree support required. Ran the larger packed I/O test separately. Verified Cargo’s locked offline source package, its benchmarks, fixtures and all four project documents.

## 2026-11-21 — profiling the 0.2 release

- Profiled a clean-target ripgrep release restore. Its final wrapper spent 15.7 ms on direct externs, 65.4 ms on namespace and native inputs, and 1.0 ms restoring outputs. The recorded native reads included 104 MiB of Cargo target files.
- Borrowed up to three immediately available Cargo job slots for independent content reads. Five alternating restores gave medians of 234 ms for the prototype and 286 ms for 0.2. Each read retains content and file-replacement checks.
- Added observed native archive inputs for Rust libraries with native-only search paths and ordinary static or dynamic link flags. Verified byte changes, search priority, removal and bundled link attributes using a real C archive.
- Shared checked, compressed input manifests across source variants. Stored single-chunk artifacts directly by digest and joined artifact descriptors in one SQLite read. Tested shared-record corruption, eviction and recovery.
- Added bounded parallel BLAKE3 subtrees for large single inputs and streaming admission for large embedded assets. Validated empty, partial and power-of-two boundaries against standard BLAKE3 and changed an embedded byte through a real Cargo release build.
- Found exact sidecar metadata embedded at unaligned offsets in real rlibs. Packed storage now follows archive member and metadata boundaries and compresses repeated frames once per entry. Verified exact restores after shifting members and changing archive headers.
- Allowed an idle watcher to act on a completed Rust-file save. Close-only events require a pending edit, and a busy watcher or explicit debounce keeps batching. Published verified compiler diagnostics before waiting to record hit statistics.
- Investigated a slower ripgrep check in the first interleaved comparison. Alternating warm targets narrowed the gap. Checked small dependency sets through retained file descriptors, reserved spare threads for larger metadata batches, and limited read-ahead to actual pending inputs. Added a regression for replacing a path while its previous inode is open.
- Across 21 matched ripgrep checks on the installed release, 0.3 won 10 pairs and 0.2 won 11. The median within-pair difference was 0.17 ms. Verified all 32 project tests on both supported Rust toolchains.
- Verified the November 18 upstream kache 2.2.0 archive against its published SHA-256. Added independent contender selection and support for its changed statistics format alongside the locally installed 2.1.1.
- The final interleaved ripgrep release medians were 198 ms for Jato 0.3, 289 ms for 0.2, 251 ms for installed kache 2.1.1, and 5.52 s for sccache. Packed store size fell from 48.8 MiB to 37.3 MiB. Migrated schema versions 1, 2, 3, and 8 and verified byte accounting and pruning.
- Eight library revisions representing 280.0 MiB of compiler output occupied 90.9 MiB of packed payload, down from 187.3 MiB. Both versions restored the same first archive by SHA-256. Over 22 saves, median save-to-error latency improved from 65.3 ms to 48.3 ms.
- Compared directly with the upstream kache 2.2.0 executable over three additional ripgrep trials. Jato's warm check and release medians were 148 ms and 173 ms. Kache's were 353 ms and 305 ms.
- Warm zlib-backed release builds took 149 ms with Jato 0.3, 896 ms with 0.2, and 205 ms with upstream kache. The 12 MiB embedded-data release took 38 ms, 467 ms, and 131 ms respectively. Each executable's output was checked.
- The locked regex application restored in 69 ms for release and 64 ms for check. A new edit took 51 ms and undo took 28 ms. Verified `jato --system-linker build --release -j1` through the machine's ordinary Cargo launcher.
- Restored six legacy compiler entries after upgrading a live 0.2 cache. All 299 ripgrep integration tests passed on Rust 1.89 and against a confirmed restored Rust 1.100 executable. Verified the distributable 0.3.0 source package, documentation links, fixtures and benchmark samples.

## 2026-11-21

- Started from an empty repository. Found a locally customized kache installation and checked its scheduler notes and regression scenarios.
- Chose a local, daemon-free cache with content-addressed chunks and a separate edit watcher. Cargo keeps its normal target directory, scheduling, and incremental state.
- Selected cold, restored, unchanged, and edited builds as distinct measurement cases.
- Built and tested transactional storage, 256 KiB compressed chunks, duplicate elimination, staged restores, corruption recovery, and LRU pruning. Two storage regression tests pass.
- Integrated Cargo and rustc. Clean builds now restore libraries and check metadata, including empty metadata. Compiler errors, Cargo JSON diagnostics, test arguments, and ordinary incremental builds survive the wrapper.
- Exercised source edits, generated input paths containing spaces, environment changes, A→B→A reuse, new ambiguous modules, and an unusable cache in isolated Cargo projects.
- Added a native filesystem watcher with bounded event coalescing, cancellation of obsolete process groups, targeted package checks, and a workspace follow-up. A real workspace test covers saves, target-directory noise, and Ctrl-C.
- Added persistent compiler input manifests. A familiar input set now restores without starting rustc. Directory changes trigger fresh module discovery and ordinary source edits go straight to compilation.
- Added successful-compile admission checks for opaque macro chains, native inputs, and custom compilers. Verified generated files, an assembly include, proc-macro re-exports, two concurrent Cargo targets, and cache pruning.
- Reproduced an overly conservative native-link classification on aho-corasick and corrected it. Verified a clean restore with the older Cargo 1.85 target layout.
- Verified rustc's direct and transitive search-path behavior, then removed an unnecessary restriction on inactive extern declarations. Metadata-only evidence now stays separate from codegen evidence.
- Added artifact-notification checks, byte-for-byte restore tests, staged-file recovery after interrupted jobs, and coverage for nested wrappers, custom watch commands, and process-group cancellation.
- Built and ran the suite with Rust 1.89.0 in an isolated toolchain installation. Verified the wrapper against both newer and older Cargo output layouts.
- Added repeatable save-to-diagnostic and fix-to-workspace measurements, plus Linux CI for stable Rust and the minimum supported toolchain. Verified the installed binary with this machine's existing Cargo shim and test runner.
- A repeated watch test exposed a second run caused by Cargo's temporary sibling directory during target initialization. Filtered that short-lived directory and passed the cancellation test twelve times consecutively.
- Added end-to-end checks for damaged-cache recovery and independent invalidation by features, absent or empty environment variables, and escaped environment values. All sixteen tests pass on Rust 1.89.0 and 1.100.0.
- Measured the installed release over three runs per build scenario. Ripgrep clean checks went from 6.28 s to 0.65 s and release rebuilds from 61.61 s to 25.62 s. Its 116.1 MiB of artifacts occupied 36.0 MiB of SQLite files.
- Measured five edits end to end. Median save-to-diagnostic latency was 186 ms with a 100 ms debounce. Recorded raw samples, fresh and cold builds, edit overhead, RSS, and reproduction commands in bench/.
- Verified the distributable Cargo package and made the locked benchmark fixture available inside its source archive.

## 2026-11-21 — optimization pass

- Downloaded the upstream sccache 0.19.0 Linux release and verified its SHA-256. Ran kache 2.1.1 and sccache with private local stores and separate server sockets.
- A first regex fixture run placed warm release at 852 ms for Jato 0.1, 141 ms for kache, and 846 ms for sccache. Warm check took 112, 134, and 437 ms respectively. Identified the final executable as the main release gap.
- Replaced periodic child-status polling on Linux with pidfd notifications. Small saves now get a 16 ms default debounce, and larger or configuration changes retain a 100 ms window. Explicit debounce values still take precedence.
- Added Linux ELF recording for nonincremental GNU-target binaries. Successful and failed search paths, transitive link inputs, and tool identities are validated before replay. Regression tests change an archive, introduce a higher-priority library, and remove both libraries.
- Kept Cargo pipelining intact by withholding cache evidence for a consumer until the producer's exact artifact digest is certified. Folded source admission into hashing and memoized stable compiler identification.
- Added kernel-authenticated copy-on-write storage on compressed Btrfs. Large files can share extents with writable targets, with packed chunks on other filesystems. Verified clone independence, tamper recovery, reference-counted eviction, and cleanup after interrupted publication.
- Added verified Cargo version and target probes, a source-only rejection before large extern reads, bounded scratch buffers, anonymous output publication and less frequent SQLite checkpoints.
- Reused eligible proc-macro libraries and tested a macro reading an external file. Its consumer reruns and observes the change. Added per-command selection of the system linker for machines with compiler launchers on PATH.
- Rust 1.89 exposed a different temp directory and shared dependency output layout. Recorded the names, types and order returned by rustc's shared-directory reads and validated them before reuse. Exercised adding, changing, removing and reverting a native library.
- Tested PATH-based linker discovery as well as an explicit driver. Recognized the standard library's private close-on-exec acknowledgment, including split tracer records. The observer declines data from unknown sockets. All 23 tests passed on Rust 1.89 and 1.100 with native and sealed hits required.
- Traced the remaining compiler on a clean ripgrep check to its workspace build script. Added native reuse for a newly created incremental session, validating compiler-created work products and declining prior incremental inputs. A dev-profile regression runs an edit against live rustc state and restores the original executable after a clean.
- Qualified all 24 tests on stable Rust 1.100 and the 1.89 minimum with native hits and sealed storage required. Migrated a populated 0.1 cache and verified that garbage collection reclaimed its 11 entries and all charged bytes.
- Measured three ripgrep trials against isolated local peer caches. Warm checks took 221 ms with Jato, 314 ms with kache and 1.60 s with sccache. Warm release builds took 281 ms, 341 ms and 4.78 s. Packed Jato restored the release in 408 ms from 48.8 MiB of files.
- On the locked regex application, warm release fell from 968 ms in Jato 0.1 to 110 ms. A new edit checked in 55 ms and its undo in 31 ms. Nine watch edits reached the first error in a median 72.1 ms and the subsequent workspace success in 80.8 ms.
- Ran ripgrep's 299 upstream integration tests on both a cold and a clean-target warm Rust 1.89 build. The warm build logged 36 compiler hits. Verified the installed binary through the machine's normal Cargo setup with the system-linker option.
- Confirmed a native cache hit on the Rust 1.100 release build of ripgrep and ran all 299 upstream integration tests against that restored executable. Built and verified the locked Jato source package, including the fixtures, raw samples and all four project documents.
