# Upgrading Jato

## Large files are stored compressed in 0.22.331

Keep your cache and target directories. Existing records still work, and results stored by 0.22.331 can be used by earlier versions.

Files of 4 MB and more that shrink to half are now stored compressed, on every filesystem. Before, Jato did that only where files can’t share their contents (ext4), and cloned them on Btrfs and XFS. Two things change on those:

- The cache’s limit holds about three times as many results from debug builds. Compressed files take the room they count. If the limit was set high because clones cost little, look at `jato stats` after a day and lower it with `jato limit` if your disk is small.
- A large file that is put back is a copy of its own. Several target directories with the same large library no longer share its room on the disk.

On Btrfs, archives and programs of 64 MB and more in your target directories are written without the filesystem’s compression, unless less than a fifth of the filesystem is free. `compsize` shows them as `none`.

Set `JATO_PACK_LARGE=0` or `JATO_FEW_PIECES=0` to have either as it was.

## Records in the target directory in 0.22.330

Keep your cache and target directories. Existing records still work, and the first command of each kind in a target directory leaves its record there.

You will see files named `.jato-kept-…` in your target directories, 1 to 4 MB each for a large workspace and one for each command you use there. `cargo clean` removes them with the rest. They are worthless without the cache directory they were written for. A copied target directory can bring them along, and nothing is believed that does not match the files beside it.

A build that goes on where it was made and names its checkout is now given to the cache once an hour instead of every time. If something of yours reads `jato stats` to count recorded builds, add `build_kept_here` to `build_stored`’s share: a build that stays in its target directory counts in both. Set `JATO_PUBLISH_EDITS=0` to have every build stored in the cache, and `JATO_KEPT_BUILDS=0` to have nothing kept in target directories.

## Target directories in a Btrfs subvolume in 0.22.329

Keep your cache. Existing records still work.

This is for builds on Btrfs. A target directory that is missing when you build is made as a subvolume, so that the build no longer waits for everything else that makes and removes files in the same subvolume, usually all of `/home`. To get one for a checkout you already work in, remove its target directory once (`cargo clean`) and build again. Jato puts back what the cache holds. Rust’s incremental state starts over.

Your cache directory stays as it is. If you make a new one, it gets a subvolume as well.

Look out for these if you have scripts of your own:

- A hard link or a rename between the workspace and the target directory fails with “Invalid cross-device link”, as it does when they are on different disks. `cp -al` of a whole checkout is one such case.
- `du -x`, `find -xdev` and `rsync -x` pass over the target directory.
- Snapshots of the subvolume around it do not contain it.

Set `JATO_SUBVOLUME=0` to have an ordinary directory. With Btrfs quotas turned on you get one anyway, because every subvolume would leave a quota group behind.

## Places for compilers and syncs of built files in 0.22.328

Keep your cache and target directories. Existing records still work.

Upgrade if several builds share a cache. Earlier versions could leave most places for compilers empty while hundreds of compilers waited, and the more that waited the worse it got. You can tell by `jato stats`: many waiting, few held, and processors with nothing to do.

Builds that an earlier version started keep their own places in `locks/jobs`. Until the last of them ends, both sets are in use and more compilers than `JATO_JOBS` can run. Nothing has to be stopped for the upgrade.

`jato stats --json` has the same fields. `waiting` and `link_waiting` count builds with a compiler that waits, where they used to count the compilers.

Programs that Jato watches no longer wait for the disk when they sync a file in the target directory. Set `JATO_SKIP_SYNC=0` to have them wait.

## Returning to a package after Clippy and other tests in 0.22.260

Keep your cache and target directories. Existing records still work.

Another command can replace a library in your target with a different build of the same crate. On returning to a command you ran earlier, Jato can now leave just that library and its readers for Cargo to rebuild alongside your edit. It checks the other inputs and outputs, requires a single known compiler for each replacement, and checks that Cargo made the missing files. A change that also requires running a build script or planning the build again still takes the usual path.

In `jato why`, `replaced_outputs` counts files and `replaced_producers` counts additional compilations. If a dependency was rebuilt with identical bytes but a later timestamp, you may also see `aligned verified dependency times`. Jato advances the times of older, verified libraries and build-script products that depend on it. Cargo’s source freshness markers stay untouched. A backdated edit makes Jato skip this step if advancing a timestamp could hide it.

We saw this after testing one package, editing a dependency, running Clippy and testing two other packages in a 158-package workspace. After adding one test, `jato test -p` with that test’s name used to ask Cargo for 374 compilations. The candidate asked for two in 12.6 s and none on a repeat in 2.8 s. These are single runs in the test profile with eight jobs on a shared EPYC 9354 with 32 cores, 64 threads, 251 GiB of RAM and Btrfs, at load 76 to 93. See the [work journal](../JOURNAL.md) for the file comparisons.

## One command after another in one target in 0.22.259

Keep your cache and targets. Records of earlier builds are still used: nothing is recorded again after this upgrade.

This release is for anyone who runs `jato check`, `jato clippy`, `jato build` and `jato test` one after another in one target directory, in a workspace with build scripts. A command’s build there rests on what the earlier commands made. When a build script had to run again, because a file it reads had changed or because what it had written was no longer what the record held, earlier versions left out every compilation the command had taken over from another, and everything of its own made from those. On a workspace of 158 packages a one-file edit followed by `jato test -p` with a test’s name took 387 s that way: `jato why` said `starting from an earlier build … 508 of its 680 compilations to make again … with 103 build scripts to run again`, with `borrowed=196 consumers=310` in the line below.

Nothing is left out for a build script now beyond its program and whatever read the files it wrote. Cargo finds the program missing and makes again what the script has a say in, of this command and of the other alike. What Cargo did not ask about of the other command’s goes out of the new record, and `jato why` says how many compilations that was:

```text
8 compilations of another command are no part of this build: a build script had to run again, and Cargo did not ask about them
```

The command that made them finds them in the cache on its next run. The line `compilations left out …` no longer has a `borrowed=` count.

The record written after such an edit holds now. Before, it could name a file as a build script of the other command had read it before the edit, and the same command again started from the earlier build every time until the other command had run.

Measured on a workspace of seven crates made to that pattern (`jato check --workspace`, `jato test -p` of one package, an edit to a file that a build script of a third crate reads, the test again; 64 cores, Btrfs, load about 100 from other projects’ builds, one run each):

| `jato test -p` after the edit | 0.22.258 | 0.22.259 |
| --- | --- | --- |
| compilations to make again | 12 of 16, with 4 build scripts | 4 of 16, with 1 build script |
| the same command again | starts from the earlier build again, 203 ms | a hit, 37 ms |

And on a clone of the 158-package workspace the report came from, with the commands in the order they were run there: a package’s tests, an edit to a crate below it, Clippy for that crate and the tests of two other packages, each more than once in one target directory, then a test added to one file and `jato test -p` with its name (680 compilations and 124 build scripts; 64 cores, 251 GiB, Btrfs, 8 jobs, load 76 to 110 from other projects’ builds, both versions from one saved copy of the target and cache):

| `jato test -p` with the new test’s name | 0.22.258 | 0.22.259 |
| --- | --- | --- |
| compilations to make again | 508 of 680, with 103 build scripts | 4 of 680, with 1 build script |
| units Cargo asked for | 451, each answered from the cache | 3 |
| time | 34.5 s and 26.8 s | 18.5 s and 17.9 s; 42.0 s at load 110 |

What is left is the test crate’s own compilation and its link. Where the compilations that were left out are not all in the cache, the difference is theirs as well: the report was 387 s. Every step before that one took the same time in both versions.

The build script that runs again there assembles an archive that is not the same twice, and each command’s record holds the archive it saw. That is why a build cannot always go on in place after another command’s (`in-place validation failed … output_kind=rlib output_change=contents`); it still costs that one script and the test crate, and is on the list.

## A script’s Cargo keeps what it compiled in 0.22.258

Keep your cache and targets. Whole builds are recorded again once: a build recorded by an earlier version is not put back by this one. Compilations, build scripts and test runs recorded earlier are still found.

This release is again for workspaces in which a build script starts a Cargo of its own with a target directory inside the outer one.

When a crate that such a Cargo compiles has changed, the script runs again and its Cargo finds what it compiled before: it compiles the changed crate and what is made from it, and nothing else. In 0.22.257 the script started in directories from which everything it had written was taken away, and its Cargo asked for every compilation and linked every program again. That holds for `check`, `build` and `clippy` in the target directory the last build was made in. A test build, a build in an empty target and one in another checkout still have that Cargo ask for everything, answered from the cache.

The same holds straight after the first build in a new target directory, and where several scripts each start a Cargo in a directory of their own: one that does not run again keeps its directory and everything in it. On the workspace below the first build in a new target took 179 s with almost every compilation answered from the cache, and an edit straight after it 116 s, then 8.6 s, then 1.1 s. Where a build is left to Cargo all the same, `jato why` names the path that kept the recorded build from going on in that target.

Three kinds of build are recorded now that were not. One in which a script’s Cargo took the old archive or program of a changed crate away before its compiler wrote the next, in a target directory that no record of this version describes: `jato why` said `not stored: … removed …` followed by `owner=nested_cargo … read=0 … proof=changed_bytes`, on every release build before a push in one workspace here. The first build after a change to the build script of a crate that a script’s Cargo builds (`was built again and ran where the one before it had`). And a build put back whole, or started from its record in another checkout, now has the `CACHEDIR.TAG` that the script’s Cargo put into the directories it made. Compilers started by that Cargo go by the nearest such file for the directory their files are named from. Without it they were looked up as other commands after a build had been put back, and compiled what the cache already held.

After the upgrade the first build in each built target has Cargo look at every unit once, as after 0.22.256. Where scripts start Cargos of their own, that Cargo is asked for everything once, the build after it has those scripts run once more, and a third of a few seconds follows where a script used zig: 186 s, 218 s, 18 s and then 1.2 s on the workspace below, under a load of 100 to 119.

Measured on a clone of the same workspace of 158 packages as for 0.22.257, four of whose build scripts build daemons for other machines (3,639 compilations in `jato check --workspace`; 64 cores, 251 GiB, Btrfs, 16 jobs, a cache of its own, Cargo alone at the same time in a target of its own, load 67 to 119 from other projects’ builds, one run a line):

| `check --workspace` after an edit | 0.22.257 | 0.22.258 | Cargo alone |
| --- | --- | --- | --- |
| to a crate the nested builds compile and their script watches | 265 s, then 13.6 s, then 0.7 to 1.1 s | 129.5 s, then 7.8 s, then 1.0 s | 126.7 s, then 1.2 s |
| the same again | | 138.1 s, then 4.7 s, then 0.47 s | 134.8 s, then 1.1 s |
| and a third time | | 87.0 s, then 5.4 s, then 0.43 s | 84.1 s, then 1.4 s |
| to a crate the nested builds compile, which their script does not watch | 159 s, then 6.9 s, then 0.37 s | 106 s, then 8.1 s, then 1.0 s | 3.1 s, then 1.7 s |

Fifteen of the 3,639 compilations are made again for the first edit where 0.22.257 made 225 again, four units are compiled where it compiled eight, and recording the build takes 2 to 3.5 s where it took 32 s.

The last line is as before. Cargo alone leaves the nested builds as they were, because the script that starts them does not name that crate in `cargo:rerun-if-changed`, and its daemons are then older than their sources. Jato has the script run again because a compiler it started read the file. If you see that difference, add the crate to what the script watches: both tools then build the same.

## Build scripts with a Cargo of their own in 0.22.257

Keep your cache and targets. Records of earlier builds are still used.

This release is for workspaces in which a build script starts a Cargo of its own with a target directory inside the outer one, and most of all for those where that Cargo links large programs or compiles C. There, 0.22.256 often recorded no build at all in a built target (`not stored: … removed …` in `jato why`), and every command had Cargo look at all of it again.

In a target built by an earlier version the first build has Cargo look at every unit once. A nested Cargo writes its saved compiler answers anew whenever the Jato in front of the compiler is another file, so the build after that has those scripts run once more. A third of a few seconds follows where a script used zig, and from then on a build with nothing changed is a hit: 144 s, 122 s, 8.8 s and then 0.37 s on the workspace below. After an edit the build is recorded, a second build of a few seconds follows where a script used zig, and then hits.

Measured on a clone of a workspace of 158 packages, four of whose build scripts build daemons for other machines that way (3,639 compilations in `jato check --workspace`; 64 cores, Btrfs, 16 jobs, load 37 to 97, a cache of its own, Cargo alone at the same time in a target of its own):

| `check --workspace` | 0.22.256 | 0.22.257 | Cargo alone |
| --- | --- | --- | --- |
| nothing changed | 100 to 133 s | 0.36 to 0.38 s | 0.84 to 0.91 s |
| edit to a crate no nested build compiles, 59 units | not recorded | 5.6 s, then 3.7 s, then 0.36 s | 5.0 s, then 0.89 s |
| edit to a crate the nested builds compile, which their script does not watch | not recorded | 159 s, then 6.9 s, then 0.37 s | 3.0 s, then 0.9 s |
| edit to one their script watches | not measured | 265 s, then 13.6 s, then 0.7 to 1.1 s | 113 s, then 1.4 s |

In the third line Cargo alone leaves the nested builds as they were, because the script that starts them does not name that crate in `cargo:rerun-if-changed`. Jato has a build script run again whenever something it or its compilers read has changed, whatever the script says it watches. If a crate your nested build compiles is missing from that list, `cargo` and `jato` differ in exactly this way, and Cargo’s result is the stale one. An edit to a crate that the script does watch has both build the daemons again. At the same time, under a load of 110: Cargo alone 113 s and four units, Jato 265 s and eight, 32 s of it recording, then 13.6 s, then hits in 0.7 to 1.1 s against Cargo’s 1.4 to 1.9 s.

What is not better yet: a script that runs again starts in directories from which everything it wrote before was taken away, so its Cargo asks for every compilation again and links again. They are answered from the cache, and it still takes most of the time of such a build: 265 s against Cargo’s 113 s in the last line.

## Freshness records and their compilations in 0.22.256

Keep your cache and targets. Whole builds are recorded again once: a build recorded by an earlier version is not put back by this one. Compilations, build scripts and test runs recorded earlier are still found, so the first build after the upgrade runs Cargo and gets its compilers answered from the cache.

This release fixes a wrong answer. In 0.22.255 and earlier `jato clippy` could print nothing for a crate with a new warning in it. It took a particular history in one target directory: `jato check` had rested on a build `jato clippy` made, a source changed, `jato check` ran again, and later Jato put that check back in part while Clippy’s own build of the edit was not recorded. The check’s record had dropped Clippy’s compilations and kept Cargo’s freshness records of them. Put back with a new time, they told Cargo that Clippy had compiled sources it had never seen. It showed in a workspace whose build script runs a Cargo of its own in the target directory, with `check`, `clippy` and `test` used in turn. The same could happen between any two commands that share a target, such as a test build and a check.

After the upgrade nothing is needed. In a target that holds such a state, the first `jato clippy` finds no record it trusts, has Cargo look at every unit again and prints the warning. On the look-alike that showed the fault, 0.22.255 answered a stale `jato clippy` from its cache with no warnings; this release, on the same target and cache, checked eight crates and printed both.

Commands that follow one another in a target whose build script made a directory there for a Cargo of its own now rest on each other. Before, Clippy after a check asked that Cargo for all of its compilations again, and where two such Cargos ran at once the build was often not recorded at all (`not stored: inconsistent observations`). On a workspace of 150 crates with such a script (64 cores, Btrfs, load 50 to 70), a repeated `jato clippy` with nothing changed took 0.07 s where it took 0.45 s to 0.9 s before, and check, build, Clippy and test run one after another through three edits took 89 s where 0.22.255 took 95 s and Cargo alone 36 s.

## Watching costs less in 0.22.255

Keep your cache and targets. Nothing is recorded differently: a result stored by 0.22.254 is found by 0.22.255 and the other way round.

Jato learns what a program examines in two ways. The kernel reports a file call and the program waits until Jato has looked, or the program tells Jato itself and goes on. The waiting is what watching costs, and on a busy machine it costs more. Three kinds of call that were reported are now told:

- rustc asks for the real name of every library it is given, and the C library answers by asking about each directory on the way from the root. A crate with 150 libraries asked 2,700 such questions.
- Cargo and rustc read a file by opening it and asking how long it is. The second question names no file, and Jato never did anything with it.
- Cargo opens the freshness record of a crate once for every crate that uses it. Jato has to see the first of those opens before it is made, because it may tell Cargo to make the record again. It now sees the first by each thread and is told of the rest.

On a workspace of 159 crates in a chain, with nothing else changed (64 cores, Btrfs, load 20 to 35): a check from nothing took 9.6 to 10.3 s where 0.22.254 took 13.2 to 14.1 s and Cargo alone 4.4 to 4.9 s. A check after an edit to the last crate took 0.43 s where 0.22.254 took 0.71 s and Cargo alone 0.20 s. Check, build, Clippy and test run one after another through four edits took 95 s where 0.22.254 took 153 s and Cargo alone 36 s. What is left of the difference is in `TODO.md`.

`JATO_NOTES=0` still has the kernel report everything, and gives the same records.

## Build scripts that run again in a built target in 0.22.254

Keep your cache and targets. When a build script has to run again in the target that holds its earlier run, `jato test` now goes on from the build in that target the way `jato build` does: `continuing in-place from recorded build`. Before, a test build was started from the record by putting its files back (`starting from an earlier build`). Where the script had written something in the target that the record took to be missing, that could not be done: the build had `nothing to start from`, and Cargo was asked for every compilation again, each answered from the cache where it was held.

The same now holds, for `jato build` and `jato test`, where the script made a directory in the target for a Cargo of its own and a crate that Cargo builds has changed. Such a build was not stored (`removed …`, the inner Cargo’s previous program), and the command after it asked for everything once more.

The script finds the directories it made and what it had looked at in its own output directory, as with Cargo alone. What else it wrote last time is taken away before it runs, as `jato build` has always done, so its Cargo is asked for the inner crates again and gets the unchanged ones back from the cache. A file no record wrote stays. A directory or file there that the script once looked for and did not find leaves the build to Cargo, as before.

## Directories a build script makes in the target in 0.22.253

Keep your cache and targets. Where a build script makes a directory in the target and starts a Cargo of its own there, for example with `--target-dir target/tools/<triple>`, a build in an empty target now starts from a recorded one when sources have changed, as in a new worktree. The script runs again and its Cargo gets unchanged crates back from the cache. Before, such a build reported `nothing to start from: … a restored output would change a script input` and was made from nothing.

A build that is put back now gets the empty `.cargo-lock` that Cargo keeps in each profile of such an inner target. Without it the next command in that target could not be checked where it stood: `jato build` left the target to Cargo, and `jato test` had Cargo run the build script again and did not store the first build after it.

In a target that already holds the directory nothing changes: the script Cargo runs again finds what is there, as it does with Cargo alone. After a change to a crate the inner Cargo builds, a build there still has `nothing to start from`. Cargo is asked for every compilation again, each answered from the cache where it is held, and the first such build is not stored (`removed …`, the inner Cargo’s previous program).

## Build scripts that change what they examined in 0.22.252

Keep your cache and targets. A build is now stored when one build script, or a program it started, changed a file that only it had examined: an object or archive in its output directory, what a Cargo it started remembers of a crate, or a tool’s own cache outside the workspace and target, such as Zig’s manifests under `~/.cache/zig/h`. Such a record is one to start from. The next build there runs that script once more and is then put back whole as usual. `jato why` reports `a build script runs again wherever a build starts from this one` with the file and the reason.

Builds whose scripts read a workspace file by absolute path, or start a Cargo that builds a workspace crate, now start from the recorded build after an edit to that file or crate. Before, such an edit left nothing to start from. The script’s earlier output is removed before it runs again, so a Cargo it starts gets unchanged crates back from the cache instead of finding them in its target directory.

The allowance for reading files that tools replace in build script output directories is 1 GiB per build, up from 128 MiB. The limits of 16 MiB per file and 8,192 opens stay.

## Installs and nested Cargo in 0.22.251

Keep your cache and targets. `./scripts/install-bin` and `just install` now publish without the network. Before, each install refreshed the registry index, and every build running at that moment was left unrecorded.

A new Jato or a new compiler makes each Cargo write `.rustc_info.json` again. Where a build script starts a Cargo with a target directory inside yours, the first build after an upgrade used to go unrecorded for that reason. It is now stored. Where that file was not left by a recorded build, the next build there runs that build script once more.

## Links out of the target in 0.22.250

Keep your cache. Jato skips older results that read a relative symbolic link below the target directory and makes them again once. If a previous Linux build searched through such a link, for example `-Lnative=/work/target/native-link` where the link names `../native`, or linked a library that a build script linked into `OUT_DIR` from outside the target, and Cargo still considers the binary fresh, run `cargo clean -p <package>` for the affected package and rebuild it.

## Cached script replacements in 0.22.249

Keep your cache and targets. Jato can now record a whole build when a cached script replaces an archive in `OUT_DIR` and rustc later reads the verified replacement. Jato still checks the original file before replay.

## Relative compiler output directories in 0.22.248

Keep your cache and targets. If a standalone Linux compilation with a relative output directory such as `--out-dir target/../dest` left the executable in the wrong place, rerun it after upgrading. Jato now keeps the compiler’s original output and incremental paths together.

## Editor workspace folders in 0.22.247

Keep your cache and targets. When the shared rust-analyzer daemon next starts, removing an extra folder will release the workspace it originally registered, even if the folder was a symlink that moved. Your primary workspace stays attached.

## Editor diagnostics in 0.22.246

Keep your cache and targets. When the shared rust-analyzer daemon next starts, it will discard late diagnostics and clears from another editor’s version of an open file. Workspace subscribers without an open copy receive updates for an open file only when its text matches the file on disk.

## Native library searches in 0.22.245

Keep your cache. Jato skips older results with `..` in target-relative inputs. If a previous Linux build used a search such as `-Lnative=/work/target/../native` and Cargo still considers the binary fresh, run `cargo clean -p <package>` for the affected package and rebuild it.

## Queued editor queries in 0.22.244

Keep your cache and targets. When the shared rust-analyzer daemon next starts, it will check queued reads against the editor’s current text. If the document changed or closed while the query waited, the editor receives `ContentModified` (`-32801`).

## Shared rust-analyzer in 0.22.243

Keep your cache and targets. The fix for editors with different unsaved copies takes effect when the shared daemon next starts. To switch sooner, wait until everyone has disconnected, run `jato rust-analyzer stop`, then reconnect. This command stops all backends on that daemon.

## Target history in 0.22.242

Keep your cache and targets. When you switch commands, an eviction can leave a gap in the target’s build history. Jato now checks earlier entries for that command until it finds a record. If verification fails, Jato stops looking for older results of that command.

## Focused test observation in 0.22.241

Keep your cache and targets. On a miss, a leading test filter can now get its own observation even if Jato recently skipped recording the whole binary. `jato why` and `JATO_LOG` show `backoff=whole`, `backoff=filter` or `backoff=exact` when a previous refusal led Jato to run a test unobserved. Incomplete observations include a `class` label.

## Native tool snapshots in 0.22.240

Keep your cache and targets. Native tools can use an extra 16 MiB per build for settled files up to 2 MiB each when the shared 128 MiB snapshot budget runs short. The combined limit stays at 8,192 open attempts. In `jato why`, `charged_bytes` still measures the shared budget and `reserve_bytes` shows the extra usage.

## Target file changes in 0.22.239

Keep your cache and targets. When a program replaces a target file it read, `jato why` now shows who used the file, the kind of path and which check prevented recording. The reuse rules are unchanged.

## Populated targets in 0.22.238

Keep your cache and targets. When an edit cannot continue in place, `jato why` and `JATO_LOG` now identify the failed stage and Jato’s next action. The `left_to_cargo` counters still count only delegated build commands. Verification and pre-launch decisions leave those totals unchanged.

## External index checks in 0.22.237

Keep your cache and targets. Whole builds can use an extra 16 MiB for final comparisons of external files larger than 4 KiB opened for update. Initial reads and script checks still share the original 32 MiB allowance. `jato why` shows the extra usage as `overflow_bytes`.

## Cache trimming in 0.22.236

Keep your cache, targets and current size limit. Jato can now skip a run of small entries during repeated trims at the same limit. Older versions ignore the optional seek position. Filesystem headroom and explicit `jato gc` requests still take priority.

## Normal runs in 0.22.235

Keep your cache and targets. Clean binary edits can now run directly with `jato run` or `jato run -p app`. If the previous build was quiet or the terminal layout changed, Cargo may run once to supply the current progress and colour settings. No flag changes are needed.

## Focused test fallbacks in 0.22.234

Keep your cache and targets. `jato stats` now breaks down the DirectTest totals for `upstream_plan` and `guard`. In `jato stats --json`, look under `counters` for `dt_upstream_*` and `dt_guard_*`. Older versions contributed only to the totals. Compare changes between two readings after upgrading to see how often each reason occurs.

## Nested compiler inputs in 0.22.233

Keep your cache and targets. New refusals for a replaced nested compiler input include the reader, writer and observed order. `access=cached` means the original access kind was unavailable on a cache hit. For a tool that wrote the file, `differing=1` means conflicting observations prevented reuse even if the file was missing at first or the output carried a condition. The recording rules are unchanged.

## Binary modules and included files in 0.22.232

Keep your cache and targets. `jato run -q` can now recompile a binary after edits to its existing modules and included data. If the last direct edit used an older Jato, Cargo may rebuild the binary once before direct edits resume. Unchanged libraries can stay fresh.

## Repeated binary edits in 0.22.231

Keep your cache and targets. Quiet direct runs now check the entire library search directory before reusing its links. On Linux, Jato uses atomic file exchanges where available. If an unexpected directory or link appears in the temporary stage, Jato leaves it in place and reports the stage path in `JATO_LOG`.

## External files opened for update in 0.22.230

Keep your cache and targets. When `jato why` reports that a program opened a file for update, check `proof`. With `proof=no_predecessor`, Jato lacked the original digest. With `proof=final_budget`, it ran out of room for the final read. Only `proof=changed_bytes` confirms a difference by comparing digests. The read limits and reuse rules are unchanged.

## Generated output snapshots in 0.22.229

Keep your cache and targets. Native builds can now snapshot up to 128 MiB of existing files in build script output directories. The 16 MiB file limit and 8,192 open attempts per build still apply. In `jato why`, `capture=budget` indicates a byte limit and `capture=output_attempt_limit` indicates the open limit. A tool that changes bytes it read still prevents reuse.

## Selecting a binary in 0.22.228

Keep your cache and targets. Quiet runs can now recompile an edited binary at its recorded path inside the package. Jato checks `default-run` and defers to Cargo if a fresh or feature-gated sibling leaves the selection unclear. You can name the binary with `--bin`. For a successful direct edit, the `[direct-run]` line in `JATO_LOG` shows both lookups separately. The `direct_run_ms` total covers the subsequent checks, compilation and publication.

## Quiet runs after an edit in 0.22.227

Keep your cache and targets. Older launch records still work for unchanged binaries. Cargo supplies the additional compiler information for direct edits as you build. After a direct edit, Jato replaces the executable and removes only that binary’s `dep-bin-…` fingerprint file. Cargo will rebuild the binary on its next build and can keep unchanged libraries fresh. Jato never caches the unobserved compilation.

## Shared index writes in 0.22.226

Keep your cache and targets. On Linux, a small publication can join a plan or script update already waiting for the same index. `jato stats` counts this combined write under `publish`. The cache format and sync schedule are unchanged.

## File replacement reports in 0.22.225

Keep your targets and cache. After a build reports that a program examined a file before writing it, check `jato why` or the last unrecorded build in `jato stats`. For example, `capture=output_file_limit proof=no_predecessor` means the original file exceeded the snapshot limit and Jato had no verified digest for it. The limits and reuse rules are unchanged.

## Missing diagnostic targets in 0.22.224

Keep your targets and cache. If `jato diag --manifest-path Cargo.toml --no-fallback` keeps reporting a missing plan, run the same selection once from the workspace root without `--no-fallback`. Jato can now learn plans when Cargo receives the equivalent root manifest explicitly. Use `--json` or `jato why` to see which targets lacked plans before the check.

## Dependency checks in 0.22.223

Keep your targets and cache. If `jato diag --clippy --no-deps --no-fallback` previously reported a missing upstream plan, retry the same command. Jato can now follow a chain of libraries compiled by rustc and recover a plan from the metadata a compiler read. If a required compilation still cannot be verified, run the command once without `--no-fallback` to let Cargo check it.

## Test failures and large files in 0.22.222

If parallel tests previously reported the wrong failure first, rerun the selection. A worker now finishes a test it has claimed even if a later test fails first. A directly launched Rust harness that exits abnormally can also show Cargo’s suggestion for seeing captured output.

Large files with a short final hash subtree use all available readers for the longer part. The file digest stays the same. Keep your targets and cache.

## Compiler messages after test edits in 0.22.221

An edited test could lose a dependency warning when compilation failed, print an extra warning count or replay a warning in the colours of an earlier terminal. Jato now keeps the warning with the successful compilation and applies the current colour setting when it prints the message. The failure summary identifies the package and target.

Keep your cache and targets. Jato refreshes individual compilations saved for direct test edits as needed. Existing whole builds and ordinary compiler results remain usable.

## Shared-account upgrades in 0.22.220

On Linux, `./scripts/install-bin` and `just install` build the release in `CARGO_TARGET_DIR` or a private temporary directory before taking the install lock. Cargo publishes the executable and updates `cargo install --list`. A gate that needs one version across multiple commands can hold a shared POSIX record lock on `~/.local/state/jato/install.lock` until the last command finishes.

Each running command keeps its executable under `~/.local/state/jato/images/` through a hard link or a verified copy across filesystems. A later installation removes unused images after a day’s grace. The first upgrade can still wait for older commands. A command that cannot pin its executable keeps the shared install lock when available.

A build could miss the cache when compilers tried the same temporary directory above the workspace. Jato now checks the directory under both its absolute name and the path from the workspace. Existing cache entries remain usable.

## Temporary directory collisions in 0.22.219

The first command for each selection rebuilds its whole-build record. Individual compiler entries remain available. When two compilers try to create the same temporary directory, Jato can now keep the build if both attempts and the removal establish which compiler supplied the directory. A listing, a different inode or an ambiguous order still prevents this optimization. Keep your targets and cache in place.

## Dependency warnings after editing a test in 0.22.218

An edited binary or integration test could print an unused dependency warning that Cargo had suppressed. Jato now retains the compiler option Cargo supplied. Affected direct test plans need one fresh recording. Ordinary compiler results stay available.

## Failed test reports in 0.22.217

A direct or parallel test failure now gives a rerun hint for a single explicit library, binary, example or integration test. If the process exits abnormally, the report includes the executable, arguments and status. The test runs once.

## Invalid run and test options in 0.22.216

A `run` request with `--future-incompat-report` could launch the binary because `build` accepts that option. Repeating `--no-fail-fast` on a focused test could start its harness. Jato now lets Cargo check the original command first. A single `--no-fail-fast` can still share a build with a regular test.

## Failed test exits in 0.22.215

Scripts that inspect test status now see 101 when a test program terminates on a signal or a `--no-fail-fast` run fails. Previously Jato could return 128 plus the signal number, or the first program’s exit code. A program that explicitly exits 143 in fail-fast mode still returns 143.

## Quiet tests and terminal settings in 0.22.214

A direct `jato test -q` could print progress on the same line as output captured with `--nocapture`. The test harness now receives the same final quiet argument as it does through Cargo. A script reading a standalone line no longer has to account for that extra progress text. If both terminal defaults request conflicting modes, a previous successful `-q` command cannot authorize an unqualified launch.

## Quiet and verbose options in 0.22.213

Previously, `jato run -q -q` could start a program after `jato run -q` had succeeded. Cargo now handles that invalid command directly. Global and subcommand options remain separate, so `jato cargo -q run -q` still works.

## Rejected compiler queries in 0.22.212

Earlier versions could return the status from `cargo build` when a workspace compiler wrapper rejected a query for `cargo run`. Jato checks the initial Cargo error before any compiler selects a crate. It also handles a query failure Cargo remembers in a populated target. No failed query is stored by Jato.

## Adding a runner or repairing a workspace wrapper in 0.22.211

On a populated target, adding a runner or recovering from a failed compiler probe could cause a script to see its own old output on an extra run. Jato now checks the script, generated files and Cargo run records in place before leaving its fingerprints to Cargo. Cargo decides how to run the command. Jato saves no whole build from this transition. Existing targets and cache entries remain usable.

## Checking linked tests and diagnostic results in 0.22.210

Jato reads source metadata in batches when constructing a fingerprint. The order of the names and digests in the fingerprint is unchanged. A later lookup checks the files again. Existing test and diagnostic records remain usable.

## Checking crates with many source files in 0.22.209

Diagnostics and focused tests can use up to six readers to check file metadata. They still report the first mismatched input in the original order. Existing plans and cache entries remain usable.

## Large binary path checks in 0.22.208

Jato can scan large outputs in parallel while verifying their contents. File digests, location requirements and cache records keep their previous meaning.

## Large compiler inputs in 0.22.207

Jato can hash ordinary inputs of 32 MiB or more in parallel. It keeps the same BLAKE3 digest and file identity checks. No cache migration is needed.

## Conflicting input reports in 0.22.206

The `changed while the build ran` message now includes two command names and the observed states. Jato continues to decline the whole build. Existing records and compiler results remain usable.

## Direct test links and workspace wrappers in 0.22.205

A direct test could invoke the linker again on every repeat after Cargo had replaced its executable. Jato now distinguishes the previous executable from a library dependency. The first direct edit can rebuild the affected units once. Existing Cargo builds and compiler results remain usable.

An edited test could pass a search flag to a workspace wrapper where Cargo passes the compiler. Jato now lets Cargo invoke the wrapper for tests and diagnostics selected with `RUSTC_WORKSPACE_WRAPPER`, `CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER` or `build.rustc-workspace-wrapper`. A request for direct diagnostics alone can report that they are unavailable.

## Generated headers in 0.22.204

Jato avoids repeated directory and build-script marker checks when it verifies a complete build in place. An edit to a header, a missing file, a permission change, a link or a new file the script looked for still rules out that confirmation. You can keep your current cache and target directories.

## Testing after a Jato replacement in 0.22.203

On a warm target the Cargo invocation that launched a test could rewrite `.rustc_info.json` after Jato moved or changed. On the next invocation Jato could rerun a script that Cargo would have kept, changing the answer if the script checked for an earlier generated file. Jato now asks Cargo to confirm those results once after the switch. Existing compiler entries and build records remain usable.

## Profile selection for deep outputs in 0.22.202

Jato spends less time collecting the profile directories that Cargo locks. Cross builds still lock each separate target and profile. No cache changes are needed.

## Repeated native index opens in 0.22.201

Build scripts opening a common index for update can share its first digest within one build. Each open still costs at least 4 KiB against the 32 MiB allowance. The index must retain the same device, inode, length and settled modification and change times. Any required completion check still hashes the actual bytes. Earlier records stay usable.

## Edits between Clippy and regular builds in 0.22.200

Jato can continue in place when only compiler inputs changed and another recorded Cargo command left its compiler cache in the target. An unrelated change to that file still blocks this path. No cache or target reset is needed.

## Parallel file checks in 0.22.199

Jato keeps the current digest for a file Cargo probed when comparing a large build. Existing records keep their original checks. Affected targets can pass through Cargo once to update the record.

## Repeated file checks after linking tests in 0.22.198

Direct diagnostic results are checked afresh once. Existing compiler plans, build records and test binaries stay usable. Jato keeps ordinary files separate from upstream crates even when both share a filename stem.

## Compact sources in test plans in 0.22.197

Jato reads previous linked compiler plans and writes source paths with binary digests in new plans. Older versions can ask Cargo to learn an unfamiliar plan again. No target or cache reset is needed.

## File names reported by the kernel in 0.22.196

Jato now reads file names into a reusable buffer, including names that span memory pages. Paths through hidden directories and parent components still keep their original meaning. Existing records and targets stay usable.

## Switching diagnostic verbosity in 0.22.195

Repeating a quiet build without `-q` could omit build script warnings, warning counts and executable lists. Switching to `-q` could print extra messages. Jato now lets Cargo supply the transcript when a saved one cannot represent the new selection. No cache reset is needed.

## Warnings from direct launches in 0.22.194

A successful `run` or single-target `test` could omit compiler warnings when launching the program directly. Jato now shows the verified diagnostics once. An edited test also accounts for warnings from a skipped crate or a build script. Direct test plans and launch settings are learned again. The compiler cache, Cargo targets and whole builds stay usable.

## Failed prebuild output in 0.22.193

When a build before `run`, `test` or `bench` failed, a stream longer than 4 MiB could disappear, and progress could appear twice on smaller failures. Jato now reports a failed build once with the complete output. A compiler, build script or Cargo build can use its full combined 8 MiB recording allowance on either stream. Larger results still run without being stored. Existing cache entries remain usable.

## Compiler lookups after edits in 0.22.192

After finding changed contents, Jato can skip decoding older rustc results that require different bytes at the same path. It keeps up to four changed files in mind per lookup. A retry after waiting for a metadata file starts with a fresh check. Existing records remain usable.

## Checking saved build-script output in 0.22.191

Some `output_change=marked_unverified` events now report `marked_contents`, `marked_format`, `marked_unreadable` or `marked_too_large`. `marked_unverified` still covers incomplete reads and files that changed during a read. The labels in this event contain no filenames, script text or environment values. Existing records remain usable.

## Shared native compiler indexes in 0.22.190

Several nested builds can read the same compiler indexes. Jato now sets aside space for the final comparison of a larger index only when that check starts. The 32 MiB limit still covers the entire build. A changed file or an incomplete check still prevents reuse. Existing records remain usable.

## Matching profile settings in 0.22.189

A linked unit test can provide a diagnostic plan when the only test override is `CARGO_PROFILE_TEST_DEBUG` and its value exactly matches `CARGO_PROFILE_DEV_DEBUG`. Other profile checks still apply. Existing cache entries remain usable. If the original build skipped the plan, a regular `jato diag` can learn it from Cargo.

## Native compiler flag checks in 0.22.188

A build script can reuse a compiler flag check on a populated target after an earlier failed tool asked whether its output was a link. The first successful writer must have checked the original regular file. Both the script and the whole build retain that file’s digest, permissions and link count. Existing records remain eligible.

## Alternating source edits in 0.22.187

`jato run` can rule out earlier builds faster after alternating edits to a program and its libraries. The `[run] live lookup` line in `JATO_LOG` counts records checked and skipped when an edit prevented a direct launch. Existing builds and compiler results remain eligible.

## Script-created directories in 0.22.186

A nested build can now keep directories its tools created in a separate cache, including directories that several scripts tried to create. Jato first asks Cargo to confirm that the script is current. A changed directory or a separate missing file probe can still force a rerun. Previous whole builds retire on demand. The compiler cache stays eligible.

## Native output directories in 0.22.185

A script that rebuilds a directory of headers or objects under `OUT_DIR` can now record its work on a populated target. The original directory and files are still inputs. Jato runs the script again when the names or bytes change. A script that reads a file and changes its contents still runs without a reusable record. The existing cache format is unchanged.

## Explaining script validation in 0.22.184

`jato why` distinguishes a failed check of generated inputs in the current target from the first mismatch in the ordinary lookup. The new fields summarize input types without paths. The optional `JATO_LOG` can include paths. Snapshot counts are local to one build. Published results and cache settings stay compatible.

## Undoing an edit in 0.22.183

A failed diagnostic check can no longer replace the last successful local result. Both use the existing checks on compiler inputs and workspace location. The additional entry counts toward the same local storage limit. Existing compiler plans and results remain usable. A wide workspace can be checked in two parts. Plan order, memory limits and the conditions for using a plan stay the same.

## Repeating builds after edits in 0.22.182

Editing a Rust file used to cost a second Cargo pass on the next unchanged build if a script had checked for a file before writing it. Jato can now retain Cargo’s earlier confirmation of the script’s result when it recompiles the edited Rust code. The first confirmation still goes through Cargo. The cache format and settings are unchanged. Where the kernel supports it, Jato also checks generated files with one non-following path lookup. The canonical path check remains available elsewhere.

## Recording large input sets in 0.22.181

The cache format and recorded path order are unchanged. Existing builds and compiler records remain usable. Temporary sort keys are bounded and used only during recording. After an edit Jato sizes the input tables from the earlier build and checks short name searches only at possible depths.

## Integration test executables and linked programs in 0.22.180

A focused integration test could run a different binary after changing dependency features or an environment variable. The name in `CARGO_BIN_EXE_*` can stay the same across those builds. Repeat affected tests after upgrading. Cargo supplies the selection again on the first focused test. Jato then checks the recorded executable digest, package and features before starting a direct test. If the match is missing or ambiguous, Cargo chooses again.

Existing targets, compiler records and build plans remain usable. There is no new setting. The recorder can request earlier writeback of a linked program on a filesystem that supports cloning. If the request fails, the usual checks and file copy still apply.

On filesystems where two writes can have the same timestamp, a build script that repeatedly replaced an object could prevent the build from being cached. Jato now checks the object just before replacement. The existing 16 MiB file and 32 MiB build limits still apply. A tool that read and changed the old bytes still runs again.

## Native tools and focused tests in 0.22.179

A compiler or assembler that checked its destination before overwriting it could get the answer from its first run again, even after the file appeared. A build script could then use the wrong answer. Repeat affected builds with this release. Jato relearns native tool results, script results, whole builds and direct plans. Keep the target and Rust compiler cache in place. Ordinary Rust compilations remain eligible for reuse.

New direct test plans store arguments, environment entries, guards and dependency digests in compact binary form under the existing checksum.

## Procedural macros and package selection in 0.22.178

Earlier versions could reuse a procedural macro expansion from another checkout or target when the macro derived a value from the compiler's location or Cargo's paths. A build that switched between a selected package and its dependencies could also reuse the wrong value of `CARGO_PRIMARY_PACKAGE` in a macro or an `option_env!` expansion. Repeat affected builds, tests and diagnostics with whole builds enabled. If you keep `JATO_WHOLE_BUILDS=0`, use a fresh target for the repeat. Cargo can consider previously generated files fresh and skip the compiler.

Jato relearns whole builds, direct plans and results from compilers that read a shared library from the build. Other compiler results can still match. A compiler that loads such a library may run again in a new checkout or target even if that particular macro ignores paths.

## Checking linked dependencies in 0.22.177

A direct diagnostic using an old library archive beside current metadata could accept a removed API or reject the current one. Jato now checks a linked archive against the output of the compilation that supplied the metadata. An older plan can still supply metadata. When the archive lacks proof, Jato checks the dependency again.

The first direct diagnostic after upgrading can take longer as Jato replaces older verdicts and diagnostic metadata. Compiler and whole-build results remain available. If a partial target restore may have replaced individual archives, repeat any affected direct diagnostics. No target cleanup is needed.

## Rust archives in 0.22.176

Earlier versions could pair the raw checksum of a Rust archive with the session-independent checksum of a file that replaced it during recording. Jato learns fresh direct test plans and compiled test units. The first focused test can go through Cargo. Keep your existing compiler cache and target directory.

## Shared compiler inputs in 0.22.175

Compilers often read the same files. Jato now copies those observations once when it records a build after an edit. The previous build records and the files in your target directory remain usable.

## Repeated edits in 0.22.174

Jato remembers which version of an edited file a rejected build needed. The next edit can rule out that build before reading its entire record. These hints share the bounded file stamp cache. Missing hints cost a normal lookup. No settings or cache reset are needed.

## Nested builds and native tools in 0.22.173

A larger build can verify more small files opened for update. This helps when several native compilers share an index directory. The limit for these checks is 32 MiB of reads per build, including verification. Jato still declines to store a result if a file changed or it could not verify the initial file. Existing entries remain usable.

A native linker can read an old object and replace it with identical bytes. The inner Cargo may also replace a build script before running it. Jato verifies each replacement and retains the old file as an input. A change to the file, its permissions or the number of hard links still prevents reuse.

When a script creates a directory before starting another Cargo there, the first repeat can now verify the existing files and let Cargo decide whether to keep that run. Later requests can reuse the confirmed result while both targets remain intact. A new target still has to satisfy the script’s original checks. No settings or target cleanup are needed.

## Build script locations in 0.22.172

Earlier versions could reuse a script’s result after a move when it emitted a value derived from a directory name. If a script branches on its location, repeat affected checks with this version. Jato learns new script results, whole builds and direct plans automatically. Keep your existing targets and compiler cache. The first build in another worktree or target can take longer as Cargo runs scripts there.

For focused tests, the existing `dt_fb_guard` fallback for a saved plan now distinguishes a location, compiler, input, linker, environment or selection change. The extra fields summarize the original check. No second scan is needed. For example, after cleaning a target on a system without private target mounts, `root=target kind=rlib check=ObservedFile` can identify a missing library the compiler accessed by its original path.

## Observing file calls in 0.22.171

The observer spends less time checking for file notes when none are waiting. If a note is damaged or too long, Jato declines to record all affected commands, including a compiler that a build script started. Supported observation libraries send complete notes. The setting `JATO_NOTES=0` still asks the kernel to report every call.

## Diagnostic plans after edits in 0.22.170

When a build keeps a library after an edit, Jato can skip copying its diagnostic plan if the workspace already has the identical record. Direct checks still verify their inputs. Existing caches and targets carry over.

## Steady index sync in 0.22.169

A compiler can finish once its result is committed while a supervisor worker completes a scheduled index sync. The worker retains the writer lock. Other writers can still wait for that sync. Use `jato stats` to see how many syncs ran on a worker. Set `JATO_ASYNC_RECORD=0` to keep this work inline alongside compiler recording. Existing caches and targets need no changes.

## Nested commands and generated files in 0.22.168

If a build script invokes Cargo, earlier versions could use the inner command’s profile or features for a later direct diagnostic, test or launch. This could hide an error. Repeat affected checks with Cargo or the updated Jato. The first direct check may need Cargo to learn the intended selection.

Earlier diagnostics could also check an edited library with its build script’s compilation settings, for instance after a dev build override. Repeat affected library checks. If Jato cannot rule out a host build, it keeps the artifact for its consumers and asks Cargo to check the library itself.

A script that checks for an old file in `OUT_DIR` can change its answer if that file is restored before Cargo runs the script. Earlier versions could do this even after `cargo clean` when starting from another command’s build. Jato now leaves the affected work to Cargo. Verify any result that depended on the previous contents of such a file in a fresh target.

Keep the existing compiler cache and targets. Each command needs a new whole-build record. Once Cargo has confirmed generated files, Jato can reuse more work across check, Clippy, build and test in the same target. It can also keep verified rustc dependencies when switching from check to Clippy with `--no-deps`.

For path dependencies with build scripts, `jato diag` can learn the compiler and script together. If another edit still needs Cargo, look for `skipped diagnostic plans` in `jato why`. An empty default feature still participates in Cargo’s feature selection.

## Repeated nested builds in 0.22.167

Whole builds get new records. Keep your compiler cache and existing target directories. When a build script starts another Cargo, Jato can now verify files that the inner build replaces with identical copies. The file contents, permissions and link counts remain conditions of reuse.

Jato budgets up to 128 MiB for extra reads before replacements and another 128 MiB to verify them after a build. It can use verified file digests within those checks. Unverified replacements and changes after a read still prevent recording.

## Native object names in 0.22.166

Earlier releases could give an assembler or compiler wrapper the wrong result if two `-o` filenames differed only in the 16 lowercase hexadecimal digits before a dash. This affected `.o`, `.obj` and `.s` files in the target directory. If a tool depends on that prefix, rebuild any affected result before relying on it.

Commands with different object names now run separately. The same command can still hit across checkouts. Jato refreshes native tools, build scripts, whole builds and direct plans on demand. Rust compiler entries with matching inputs remain usable.

Before this release, with `JATO_CACHE_SCRIPTS=0`, Cargo started by a script could read one of its own generated files as configuration and overwrite it. An edit could then return a stale build. Keep configuration separate from generated files. Jato now checks these reads with script caching on and off. Keep the cache and target in place.

## Native build scripts in 0.22.165

Jato can record more builds that replace existing objects and archives, including when a compiler runs inside `OUT_DIR`. To verify the old files, it reads at most 16 MiB per file and budgets 32 MiB per build. A command that changed a file it read still runs again. No cache or target reset is needed.

## Concurrent compilers in 0.22.164

If two builds request the same compilation, a waiting compiler can verify and use the committed result while the publisher finishes syncing or removing old files. Its hit can appear in `JATO_LOG` before the publisher prints its final timing.

## Failed file searches and workspace libraries in 0.22.163

Previous versions could reuse an answer to a permission failure after a directory became searchable but the file was missing. A program can distinguish those failures. Jato now checks which error a search returned, including when it followed a link. The first builds, tests and diagnostics after upgrading use new records. Leave existing target directories and the cache in place.

For a build script that searches for native libraries, Jato checks the visible metadata of an unreadable file and detects when the file becomes readable. Direct checks track the script's Cargo-supplied `TARGET` and `HOST` through the compiler, Cargo configuration and target selection. A Rust source that uses `env!("TARGET")` still depends on the value it received.

When an initial diagnostic needs Cargo and a workspace library lacks a plan for its build script, Jato can ask for that observation at the same time. This can save another Cargo fallback on the next edit. The request cannot add packages or change features.

## Cleanup slot waits in 0.22.162

The index summary in `jato why` adds `retire_slot_wait_us`, a part of `retire_wait_us`. The corresponding `[index-writer]` line for `operation=retire` includes `slot_wait_us`. For totals across processes use `index_retire_slot_waits` and `index_retire_slot_wait_us` in the counters from `jato stats --json`.

A Linux cleanup batch that found all three slots busy checks them again at the front of the queue. The limit on simultaneous batches is unchanged. No cache migration is needed.

## Git selection in 0.22.161

If you relied on a passing `jato diag` after deleting or moving a Rust file while editing another package, run it again. Earlier versions could check only the package with a surviving edit. With automatic Git selection, Jato now asks Cargo which packages own all the changes and includes their test, example and benchmark targets when a source disappears. If it cannot assign every change, it checks the workspace. The file count covers surviving files only.

Repeat that check as well if you changed a source symlink. Resolving the link could select the destination alone, or skip a dangling link. Jato now checks the package where Git saw the link change. Edits in a directory named `target` or containing an unrelated file named `CACHEDIR.TAG` also count. The cache directory signature still excludes generated files.

If an explicit path crossed a symlink to a different package, repeat that diagnostic too. Supply the path where the module is included. Jato now uses that path to find the package for both file and directory arguments.

An explicit directory with no Rust files now reports an incomplete check. Omit the directory argument to select files from Git.

## Command misses after eviction in 0.22.160

`jato stats --json` adds `recipe_misses_1h` for each entry kind in `churn`. A miss counts if the lookup finds no local candidate and the last reason recorded for the same recipe was a capacity eviction within the past hour. The counter records requests, including those that later fail or get a remote hit. Temporary names and edits can make a new result differ even when the recipe matches. `reasked_1h` still counts only republications of an exact result. Eviction hints are bounded and can be overwritten.

## Shared cache cleanup during builds in 0.22.159

`jato why` adds retirement counts and timings at the end of the index line. `retire_wait_us` and `retire_held_us` are included in the writer totals. `deferred_unlink_us` and `close_us` cover work after the lock is released. A parser that expects the line to end after `total_held_us` should allow the extra fields.

On Linux, a cleanup batch takes its own slot first. Two new publications can still reserve unrelated objects and release the index while removing files. No cache or configuration changes are needed.

On Linux a batch of 1,024 reserved files can use up to four workers. The existing limits on concurrent reservations and open files still apply.

Busy caches can give every other writer a turn between optional batches once enough space has been freed. The size limit and free-space check still apply to every publication. `jato stats` counts how often writers deferred an optional batch.

## Watch replacements and partial restore retries in 0.22.158

When a directory named by `jato watch --watch` moves away, Jato now listens for a replacement under the old name. This requires permission to watch its parent. If that watch fails, Jato reports the limitation and continues monitoring the readable directory. Explicit file and directory watches also follow a replacement of the final symbolic link.

If the closest build fails validation before Jato starts staging files, Jato can try another build of the same command once. `jato why` reports the second search. An I/O error or a failure after staging still returns control to Cargo.

## Quicker diagnostic checks and test preparation in 0.22.157

A direct `jato diag` can save the compiler identities it verifies for several groups of crates in one index transaction. The active check uses each identity immediately. If the index is busy, a later check can learn it again. Compiler admission limits and the checks on saved incremental state stay the same.

Unchanged `jato diag` checks still verify upstream Rust metadata. They can now finish without copying that metadata into compiler search paths. When a compiler needs it, Jato checks the bytes again as it stages the private copies. Existing records remain usable.

Jato still verifies every direct hit on diagnostics, metadata and test compilations. Hits within ten seconds normally share a last-use timestamp for cleanup. The interval shrinks for short cleanup settings. An old, missing or future timestamp gets a new one.

When staging a compiler file up to 64 KiB for a direct check or test, Jato now copies its bytes. This avoids waiting for a filesystem clone of a recently written small file. Verification stays the same.

## Explaining fingerprint rechecks in 0.22.156

`jato why` and `JATO_LOG` now explain when Jato asks Cargo to recheck existing fingerprints. The selection event retains its earlier prefix and read count. It reports `policy`, `verified_markers` and `build_script_reads` without paths. `policy=unverified` with `verified_markers=0` is typical after switching to an empty cache while keeping a target. Cargo can report its fingerprint as missing and then rewrite the file. Jato leaves the file in place when it requests this check.

Keep one cache across stages to reuse verified builds. For a test of Cargo’s own Fresh and Dirty decisions, run Cargo directly for every stage on a separate target.

## Learning local overrides during a diagnostic in 0.22.155

The first Cargo fallback can now collect a missing plan for a local patch together with the packages being checked. Cargo picks the units. A changed dependency or build-script input still requires verification.

## Index sync timing in 0.22.154

Jato keeps the fraction of the second when the last index sync finished. Existing caches keep their counters. The new counts by trigger start with upgraded writers, so the sum may be smaller than the lifetime number of attempts.

## Keeping publishers moving during cache cleanup in 0.22.153

On Linux, if both removal slots are busy, a publisher can pass a large group of retired files to a separate queue. Each batch reserves a slot before taking the index writer. This works with existing caches and requires no configuration.

## Saving larger incremental sessions in 0.22.152

When several compilers finish together, Jato can record their incremental state in a single index transaction. A session can now join with up to 256 files if every object is ready. Larger groups still respect the one MiB transaction budget for queued metadata. A conflicting file or an oversized session goes through the individual writer. Existing compiler state and cache entries remain usable.

## Directory changes after a build script hit in 0.22.151

Adding or removing a migration could leave Jato unable to save the next build. The build succeeded, but an unrelated edit could trigger the same work again. This happened when Cargo checked a directory on the way to an included file and a cached build script listed its entries.

When the script runs again, Jato uses the new listing and keeps Cargo's directory check. If another retained part of the build listed the directory, that listing must still match. Existing records and targets remain usable.

## Build scripts that check for a file before generating it in 0.22.150

A compiler can read a source file that a cached build script just supplied. Jato used to reject the whole build if that script had first checked that the file was absent. On a repeat in the same target the script could run again, see its own output and generate different code.

Jato keeps the initial absence check and the compiler dependency when the compiler starts after the script restore and reads the exact file. A matching file in an otherwise empty target still counts as pre-existing. If your generated code depends on this distinction and you suspect a previous result, verify with a fresh private target. There is no change to the record format or lookup rules.

## Removing large groups of cached files in 0.22.149

On Linux, once a publication commits and reserves the names of at least 1,024 files for removal, Jato can divide the work among up to four threads. Others can publish unrelated objects in the meantime. A writer reusing one of the same names still waits until all workers finish. Small groups, unreserved names and explicit garbage collection keep the existing serial path. No cache migration or settings change is needed.

## Missing compiler files in 0.22.148

A build script may look for a header and then create it. If a library later went missing, Jato could discard the entire starting build and ask Cargo to check every unit again. The extra script run could then see the header it made during the first build and generate different code.

Jato can now keep a verified build in its original target when up to 16 retained files are missing. It checks the remaining inputs and outputs under Cargo’s profile locks. Only observed compiler outputs and Cargo’s own dependency markers qualify. A library from another command needs a recorded chain of readers into this selection. Jato leaves out the affected compiler outputs, asks Cargo to rebuild and checks that the missing files came back. Other changes, including edits to generated files, can still require a full recheck.

Use `jato why --target-dir PATH` to see the number of missing files and the kind and producer of the first one. A declined partial restore now reports which check stopped it. The new fields contain categories only. Existing records remain compatible.

## Diagnostic deadlines and native tool indexes in 0.22.147

An explicit `jato diag --timeout N` now covers Git file discovery, directory walks, waiting for a compiler slot and probing the compiler for compatible incremental state. A timeout reports incomplete verification and exits unsuccessfully. It can still take time to stop a child or finish a filesystem operation. Without an explicit timeout the slow-check notice remains advisory.

Jato checks missing compiler identities in groups of up to 16. Each child acquires a compiler slot and releases it before another request. Only successful pairs supply identities. Jato can save the verified answers together and still applies them in the original order.

A native tool can read a small index and reopen the same file for update. Jato checks the initial file identity, contents and permissions against the file at completion. A file that changed remains a reason to decline storage. The existing size and read limits still apply.

No cache reset or configuration change is needed.

## Shared index writes and capacity scans in 0.22.146

On Linux, diagnostic plans refreshed by compiler hits and file checks for build scripts can share a waiting publication. Jato only combines requests for the same index. A group can hold up to 16 requests and 1 MiB of queued data. If the publication cannot commit, Jato retries the updates separately. The `Plans` line in `jato stats` shows how many updates joined and how many needed a retry. In JSON these counts are `counters.index_plan_joined` and `counters.index_plan_retry`.

An eviction pass that scores 8,192 entries and still selects many small entries can leave a position for the next pass. Jato always considers the oldest entries first. On an extended scan it can revisit the oldest 4,096 and resume further along for up to 4,096 more. The `Eviction` line shows how many scans resumed, also available as `counters.index_evict_resumed`. A change in the active budget cancels the saved position.

This update keeps existing results. No cache cleanup or target reset is needed.

## Named file checks, focused diagnostics and cache replacements in 0.22.145

Earlier releases could miss a file check when a program passed a nonempty name to Linux `fstatat` or `statx` with `AT_EMPTY_PATH`. A test could keep passing after a file appeared. A build script or procedural macro could keep its previous answer.

Jato now observes the name and retires older results and compiler plans that may lack that input. Expect extra work on the first build and diagnostic check. Keep your existing target and cache. Rerun any affected checks that were accepted by the previous version.

A file or package check can skip validation of unrelated diagnostic plans. Jato follows all recorded dependency variants and verifies every plan it uses. Large selections may still scan the full workspace.

The `Replaced` lines in `jato stats` break down removals by entry kind. In `jato stats --json`, each `churn` row has `superseded` and `superseded_bytes` for older entries displaced during publication, plus `retired` and `retired_bytes` for entries explicitly removed. The existing `evicted` and `evicted_bytes` fields count capacity evictions. An object shared by several entries counts only when the last reference goes away. These totals describe the cache charge. Filesystem space can change by a different amount.

## Package selections and compiler probes in 0.22.144

After you check the workspace and then an individual package, Jato can retain both diagnostic plans even when the compiler produced identical files. Jato checks which packages Cargo selected before using a plan. The first check of a new combination can still need Cargo. Outside Git, Jato keeps up to eight selections per local target and compiler output stem.

`jato stats` lists feature selection fallbacks under `selection`. The `upstream plans` line breaks down Cargo fallbacks for missing dependency plans by the same reason reported in `jato diag --json`. A fallback can involve several crates. Only the first reason counts, once per fallback. The JSON counters use `diag_fb_selection` and the `diag_upstream_` prefix.

A build script can reuse a filename for several compiler probes. When Jato can verify that the earlier compiler in that script supplied the intermediate file, the build can start in an empty target. A file the script checked before the compiler ran still has to match.

Compilers that share an update to diagnostic plans or script bindings can resume when the transaction commits, while the writer completes the sync. Small incremental sessions can also share a compiler cache transaction. If two cleanup batches are running, a publisher can reclaim its object as soon as the batch removing that object finishes. The other batch keeps its own reservations.

## Compiler reuse and cache publication in 0.22.143

### Large cache removals

Compilers sharing a publication can resume as soon as the publisher commits their results. The publisher still performs any required sync and cleanup. A failed transaction sends no success replies.

When a publication retires more than 1,024 files in a group and cannot reserve their names, Jato releases the index and checks each batch of up to 1,024 names under a new writer lock. Any file claimed in the meantime stays in place. An uncertain lookup leaves the file for a later sweep.

In `jato stats --json`, `index_writers.retire.writes` counts those extra cleanup batches. Their wait and hold times contribute to the writer totals. They add no transactions to `index_writes`. Explicit garbage collection still finishes under its original lock.

### Short-lived compiler metadata links

While assembling an archive, rustc can give a dependency's metadata file a third name just as the next compiler starts. If all the compiler records miss, Jato may wait up to 31 ms for that link count to return to two. It then discards the old observations and checks the entire candidate again. A third link that remains prevents the hit.

The counters `metadata_link_checks`, `metadata_link_wait_us`, `metadata_link_rechecks` and `metadata_link_hits` distinguish how often this happens, the total time spent waiting, the number of full rechecks and the number that restored a result.

Queued publications that cannot share the current transaction can now retry individually while the other compatible writers continue to share it.

### Fewer waits during publication

Jato still records and verifies scripts from Cargo's registry and Git sources. For a package outside the workspace, it can now skip writing a second association that a local diagnostic plan would never read. Any older association is retired first.

On Linux a publisher replacing an entry and trimming the cache can reserve the file names for both groups together. Once the database commit and any required sync are complete, another writer can publish unrelated results while the old files are removed. The same limit of two concurrent removers and 8,192 names per remover applies. If a group cannot be reserved, Jato checks and removes its files under the writer lock in batches of up to 1,024.

### Shared source files

A binary can include a shared module with `#[path = "../shared.rs"]`. Repeating `jato diag src/shared.rs` can now reuse the checked result for each binary that used that file. Focused tests can reuse the same kind of compiler observation.

The directory before `..` matters. Jato checks each directory on the way to the source and the file itself. It declines to save the result if the route uses a symlink, a missing directory, a step outside the workspace or too many names to check. The compiler still decides what an edit means.

In `jato stats`, `rustc_failed` previously counted every unrecognized reason for a diagnostic to fall back to Cargo. New fallbacks for target selection, build scripts and graph conflicts appear under `targets`, `build_script` and `plan_graph`. Unclassified reasons appear under `other`. Older cumulative counts retain their previous meaning.

## Absolute file names across checkouts in 0.22.142

An absolute path in a copied source file or a build script can still name the original checkout. Earlier versions could reuse a result after checking only the copy. That could hide a compile error, miss a newly created file or change what a program prints for `file!()`.

Jato keeps track of the names it observes before resolving them. This includes reads through a directory handle, a new working directory, and checks for symbolic links. For an ordinary file read by a build script it checks both the original name and the corresponding file here. It can run just the affected script and its dependents again. A Rust compiler reading a file under a root by its literal absolute path can depend on the compiler’s mapping of that name. Jato keeps that result at that location, even if both files have the same bytes. This can cost a compilation when generated source includes another file by absolute name.

A build can use a script that fails to find a link, or a procedural macro that checks a source file’s type. A new link at the original path invalidates that result. An ordinary edit to that source can still use direct diagnostics in the same checkout. Build scripts retain their full content checks.

On hosts without private target mounts, rustc sometimes opens a dependency by its original absolute name. The same file can also be read by `include_bytes!`. If you remove the old target, Jato may need to rebuild the consumer. It can still restore the dependency itself. For a direct check in a second worktree, Jato runs the compiler again if it cannot verify the metadata at its original path. After the first target has been removed, rustc can still check and reuse saved queries for ordinary Rust libraries.

Jato also keeps the compiler’s target directory and its communication sockets on separate file descriptors. This fixes a rare `Bad file descriptor` error when many files are already open.

Repeat affected checks after upgrading, with whole builds enabled. If you use `JATO_WHOLE_BUILDS=0`, use a fresh target for the repeat or enable whole builds for that selection. Otherwise Cargo may consider the old files fresh. The first build can do extra work while Jato replaces earlier records with workspace or target inputs.
