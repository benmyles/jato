mod admission;
mod attic;
mod cas;
mod command;
mod dev;
#[cfg(target_os = "linux")]
mod diag;
mod direct_exec;
#[cfg(target_os = "linux")]
mod direct_test;
#[cfg(target_os = "linux")]
mod discovery;
#[cfg(not(target_os = "linux"))]
mod direct_test {
    use crate::direct_exec::ReadyExec;
    use anyhow::Result;
    use std::ffi::OsString;
    use std::path::Path;
    pub fn try_run_direct_test(
        _: &[OsString],
        _: usize,
        _: bool,
        _: &mut crate::cas::CommandIndex,
        _: &mut bool,
    ) -> Result<Option<i32>> {
        Ok(None)
    }
    pub fn record_binding_from_ready(_: &[OsString], _: usize, _: bool, _: &ReadyExec) {}
    #[allow(clippy::too_many_arguments)]
    pub fn prepare_binding_from_observed(
        _: &[OsString],
        _: usize,
        _: bool,
        _: &Path,
        _: &Path,
        _: &crate::manifest::Env,
        _: &crate::manifest::Env,
        _: bool,
    ) -> Option<crate::cas::PlanWrite> {
        None
    }
}
#[cfg(not(target_os = "linux"))]
mod diag {
    use anyhow::{Result, bail};
    use std::ffi::OsString;
    pub fn cli_diag(args: &[OsString]) -> Result<i32> {
        if args.iter().any(|a| a == "-h" || a == "--help") {
            println!("jato diag requires Linux.");
            return Ok(0);
        }
        bail!("jato diag requires Linux")
    }
}
mod elsewhere;
mod facts;
mod install_lock;
mod jobs;
mod kept;
mod managed;
mod manifest;
mod marker;
mod mount;
mod observe;
mod parallel;
mod plans;
#[cfg(target_os = "linux")]
mod ra;
mod why;
#[cfg(not(target_os = "linux"))]
mod ra {
    use anyhow::{Result, bail};
    use std::ffi::OsString;
    pub fn shim_main(args: &[OsString]) -> Result<i32> {
        let mut cmd = std::process::Command::new("rust-analyzer");
        cmd.args(args);
        crate::command::passthrough(cmd)
    }
    pub fn main(args: &[OsString]) -> Result<i32> {
        shim_main(args)
    }
    fn stub(name: &str, args: &[OsString]) -> Result<i32> {
        if args.iter().any(|a| a == "-h" || a == "--help") {
            println!("jato {name} requires Linux (shared jato rust-analyzer daemon).");
            return Ok(0);
        }
        bail!("jato {name} requires Linux")
    }
    pub fn cli_def(args: &[OsString]) -> Result<i32> {
        stub("def", args)
    }
    pub fn cli_refs(args: &[OsString]) -> Result<i32> {
        stub("refs", args)
    }
    pub fn cli_hover(args: &[OsString]) -> Result<i32> {
        stub("hover", args)
    }
    pub fn cli_symbols(args: &[OsString]) -> Result<i32> {
        stub("symbols", args)
    }
}
mod remote;
mod retain;
mod roots;
mod scan;
#[cfg(target_os = "linux")]
mod scratch;
#[cfg(target_os = "linux")]
mod scripts_cache;
mod settings;
mod sweep;
#[cfg(not(target_os = "linux"))]
mod scripts_cache {
    use anyhow::Result;
    use std::ffi::OsString;
    pub fn runner(args: &[OsString]) -> Result<i32> {
        let Some((binary, rest)) = args.split_first() else {
            anyhow::bail!("missing build-script binary");
        };
        let mut cmd = std::process::Command::new(binary);
        cmd.args(rest).env("JATO_SCRIPT_DIRECT", "1");
        crate::command::passthrough(cmd)
    }
}
#[cfg(target_os = "linux")]
mod session;
#[cfg(not(target_os = "linux"))]
mod session {
    //! Whole builds are only recorded where commands can be observed.
    use anyhow::Result;
    use std::ffi::{OsStr, OsString};
    pub fn ask(_: &OsStr, _: &OsStr, _: &[OsString], _: bool) -> Result<Option<i32>> {
        Ok(None)
    }
    pub fn build(cmd: std::process::Command, _: &str) -> Result<i32> {
        crate::command::passthrough(cmd)
    }
    pub fn ready(_: std::process::Command, _: &str) -> Result<Option<i32>> {
        Ok(None)
    }
}
#[cfg(target_os = "linux")]
mod test_output;
#[cfg(target_os = "linux")]
mod tests_cache;
#[cfg(not(target_os = "linux"))]
mod tests_cache {
    use anyhow::Result;
    use std::ffi::OsString;
    pub fn run(
        cmd: std::process::Command,
        _: &[OsString],
        _: usize,
        _: bool,
        index: &mut crate::cas::CommandIndex,
    ) -> Result<i32> {
        index.release();
        crate::command::passthrough(cmd)
    }
    pub fn runner(args: &[OsString]) -> Result<i32> {
        let Some((binary, rest)) = args.split_first() else {
            anyhow::bail!("missing test binary");
        };
        let mut cmd = std::process::Command::new(binary);
        cmd.args(rest);
        crate::command::passthrough(cmd)
    }
}
mod incremental;
mod index;
mod leftovers;
mod mdbx;
mod ofd_lock;
#[cfg(target_os = "linux")]
mod overlay;
mod own_tree;
mod split_debug;
mod stamps;
mod storage;
mod target_cleanup;
mod target_lock;
mod toolchain;
mod tools;
mod watch;
mod wire;

use anyhow::{Context, Result, bail};
use cas::{Store, cache_dir, parse_size};
use std::env;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::Command;

/// Opt-in compiler, build-seed and native-tool acceleration.
pub(crate) fn accelerated() -> bool {
    env::var_os("JATO_ACCELERATE").is_some_and(|v| v == "1")
}

const HELP: &str = "\
Jato builds Rust projects with Cargo and reuses verified results.

Development
  jato dev                     Build quickly in this checkout
  jato dev -p NAME             Build one package
  jato dev check               Check types without linking
  jato dev run -- ARGS...      Run a program
  jato dev test [FILTER]       Run tests
  jato dev watch               Check files on save
  jato dev path                Find this checkout's private target

Use the same commands in every worktree. The dev profile favors compile
speed. Use jato dev --cargo-profile for Cargo's usual settings.

Project commands
  jato build --release         Build with the release profile
  jato check|test|clippy       Use the project's usual profiles and flags
  jato cargo ARGS...           Pass a command through to Cargo

Diagnostics and help
  jato why                     Explain recent decisions here
  jato stats                   Show cache usage and hits
  jato help dev                See profile options and examples
  jato help commands           See all commands, including cache and editor tools
  jato help env                See environment settings
";

const COMMANDS: &str = "\
Usage
  jato check|build|test|bench|run|clippy [CARGO_ARGUMENTS...]
  jato cargo [ARGUMENTS...]        Run any Cargo command, including +toolchain
  jato managed COMMAND [ARGS...]    Use an isolated target. See jato managed --help
  jato dev [ACTION] [ARGS...]       Use the fast development profile (default build)
  jato watch [OPTIONS]             Check on save, with changed packages first
  jato rust-analyzer [CMD]         Share cache-backed rust-analyzer across sessions & worktrees (Linux)
  jato diag [OPTIONS] [FILE...]    Direct incremental rustc/clippy diagnostics (--clippy, Linux)
  jato def <FILE:LINE:COL>         Go to definition / type / impl via warm rust-analyzer (Linux)
  jato refs <FILE:LINE:COL>        Find references via warm rust-analyzer (Linux)
  jato hover <FILE:LINE:COL>       Show type signature and docs via warm rust-analyzer (Linux)
  jato symbols [FILE|--query Q]    List file or workspace symbols via warm rust-analyzer (Linux)
  jato stats [--json] [--storage]  Show cache counters, recent admissions and tracked target sizes
  jato stats --holdings            Show storage by command kind
  jato stats --retention           Show eviction history
  jato stats --victims[=all]       Show candidates for eviction
  jato stats --target-dir DIR      Measure just DIR and show cache-wide counters and admissions
  jato stats --disk [-- COMMAND]   Update the object disk sample (Btrfs uses compsize)
  jato why                         Explain compiler, diagnostic and test decisions here
  jato why --ago N                 Show the report from N commands ago in this workspace (0 to 7)
  jato why --target-dir DIR        Read the last supervised build decisions and timings for DIR
  jato limit [SIZE|--unset]         Read or set this cache directory's budget
  jato memory [SIZE|--unset]       Set RAM budget for hot uncompressed tier & index cache
  jato remote [URL|--unset]        Read or set shared/remote cache (file:// or http://)
  jato attic [DIR [SIZE]|--unset]  Read or set where results go that the cache gives up
  jato attic --fill                Copy what the cache has now to that directory
  jato gc [SIZE]                   Evict to a budget. Explicit 0 clears cache and attic
  jato sweep [--dry-run] [--json] [--only-target DIR | --exclude-target DIR]...
                          Sweep idle incremental dirs and registered scratch cache objects
                          --only-target limits cleanup to named targets' incremental dirs
                          --exclude-target skips named targets during incremental cleanup
  jato --version

Examples
  jato dev check --all-targets
  jato dev test -p parser -- --nocapture
  jato cargo +stable build --release
  jato gc 20GiB

For tools that start Cargo themselves, name Jato as the compiler wrapper in
~/.cargo/config.toml. Single compilations are then reused; whole builds are
recorded and restored only by the commands above.
  [build]
  rustc-wrapper = \"jato\"

";

const ENV_HELP: &str = "\
Environment
  JATO_CACHE_DIR      Private local cache, default $XDG_CACHE_HOME/jato
  JATO_SCRATCH_MAX_AGE  Idle lifetime in seconds at first use of a private Linux TMPDIR cache
                      (default 7 days, 0 keeps it out of scratch expiry)
  JATO_MAX_SIZE       Cache budget when none is stored with `jato limit`
  JATO_TRIM_AHEAD=0   Skip background cache trimming while Cargo runs
  JATO_MIN_FREE       Filesystem headroom to preserve before trimming large caches
                      (default 5% of filesystem up to 50GiB; 0 disables)
  JATO_PLANS_MAX      Room for diagnostic and test plans in the index
                      (default 1% of the cache budget, 256MiB to 8GiB)
  JATO_PLANS_TEND     0 keeps a build's supervisor from reading and removing old plans
  JATO_INDEX_FLUSH    0 keeps writers from writing index pages out ahead of a sync
  JATO_STAMPS_MB      Fixed size in MiB of the shared mmap stamp cache
                      stamps-v3.cache (auto-sized 128–512 MiB from host RAM)
  JATO_STRAY_GRACE_SECS
                      Grace period in seconds before inline sweeping deletes
                      orphaned objects or legacy v1/v2 files (default 600)
  JATO_STATE_MIN_MS   Minimum crate compile duration in ms to save incremental
                      state (default 500; external CARGO_HOME crates always skip)
  JATO_RA_MAX_WORKTREES
                      Max worktrees attached to one shared rust-analyzer backend
                      before sharding onto a fresh backend (default 6; 0 unlimited)
  JATO_KEEP_INCREMENTAL
                      Newest `<crate>-<hash>` incremental dirs kept per crate
                      in each target profile (default 1; 0 disables sweeping)
  JATO_INCREMENTAL_GRACE
                      Minimum age in seconds before an excess incremental dir
                      may be reclaimed (default 3600)
  JATO_INCREMENTAL_MAX_AGE
                      Max idle seconds before even a crate's newest incremental
                      dir is reclaimed (default 43200 = 12h; 0 disables)
  JATO_TARGET_INCREMENTAL_MAX_BYTES
                      Per-target byte budget for `incremental/` across profiles
                      (default 2GiB; supports K/M/G/KiB/MiB/GiB; 0 disables)
  JATO_RA_INCREMENTAL_MAX_BYTES
                      Per-target byte budget for `incremental/` inside shared
                      `<cache>-ra-targets` dirs (default 1GiB; 0 disables)
  JATO_RA_TARGET_MAX_AGE
                      Max idle seconds before unowned `<cache>-ra-targets` dirs
                      are removed (default 259200 = 3d; 0 disables)
  JATO_MEMORY         RAM budget for hot uncompressed objects on non-cloning
                      filesystems (e.g. 64GiB on a 128GiB server); also `jato memory`
  JATO_JOBS           Compilers running at once across all builds using this
                      cache; default is the number of processors, 0 any number
  JATO_SKIP_SYNC=0    Have a watched program wait for the disk where it asks for
                      a file of the target directory to be safe there
  JATO_SUBVOLUME=0    Make a missing target directory a plain directory on Btrfs
                      too, not a subvolume with a tree of its own
  JATO_LOAD_AWARE=1   Opt-in PSI-driven compiler & linker slot scaling under
                      Linux CPU/I/O/memory stall pressure (default off; floor
                      (limit/4).clamp(2, 16), keeping diag fast-lane open)
  JATO_DIRECT_TEST=0  Disable direct Cargo-free single-target `jato test` (`BuildPlan`)
  JATO_LOG=debug      Explain each decision on stderr; an absolute path
                      appends to that file
  JATO_RECIPES        Directory where each command's recipe inputs are written
                      for comparing cache misses between two runs
  JATO_KEY_ENV        Comma-separated variables a proc macro reads from the
                      environment
  JATO_EDIT_WINDOW    Seconds within which a crate compiled again counts as
                      being edited and is not recorded; default 0 records every edit
  JATO_BUSY           When JATO_EDIT_WINDOW is positive, the load at which
                      edited compilations run unwatched (default CPU count)
  JATO_WHOLE_BUILDS=0 Reuse single compilations only
  JATO_NEAR=0         Never start a build from an earlier one whose sources
                      differ; have Cargo carry out the whole of it
  JATO_RECORD_EDITS=0 Skip whole-build recording for edits in built targets
  JATO_SEED=0         Never seed an empty target from another command's build
  JATO_ASYNC_RECORD=0 Stage compiler outputs and refresh plans before waking Cargo
  JATO_JOBSERVER=0    Leave Cargo to make its own jobserver pipe (1 forces
                      a named FIFO without checking make's version)
  JATO_TOOLS=0        Leave the C compilers and assemblers that build scripts
                      start to themselves
  JATO_SAVED_STATE=0  Leave rustc's incremental state out of the cache
  JATO_STATE_FROM_CHECKOUTS=0
                      Start no compiler from the incremental state in another
                      checkout's target directory. Keep saving state
                      in the cache instead
  JATO_NOTES=0        Have the kernel report every file call of a watched
                      program; none are told of by the program itself
  JATO_COALESCE=0     Let identical concurrent compilations run independently
  JATO_REMAP=0        Leave real workspace and target paths in compiled output
  JATO_MOUNT=0        Disable unprivileged mount-namespace target canonicalization
  JATO_HIDE=target    Tell every compiler where its workspace is, as before
                      0.22.291 (0: where its target directory is as well)
  JATO_HIDE_LIBRARIES=0
                      Tell libraries with code where their workspace is
  JATO_SAY_TARGET=0   Keep results apart by how CARGO_TARGET_DIR named the target
                      directory, as before 0.22.296
  JATO_LOOK_TWICE=0   Do not measure a compiler by its own second run where it
                      made something else than another checkout's, as before
                      0.22.299
  JATO_SHARE_UMASK=0  Keep compiler results apart by process umask, as before
                      0.22.302
  JATO_SHARE_PRIMARY=0
                      Keep results apart by CARGO_PRIMARY_PACKAGE whoever may
                      have asked for it, like JATO_KEY_ENV with that name
  JATO_STORAGE=packed Keep compressed copies even where files can be cloned
  JATO_PACK_LARGE=0   Where files can be cloned, clone the large ones too instead
                      of storing them compressed
  JATO_FEW_PIECES=0   Leave Btrfs to compress large archives and programs in
                      the target directory
  JATO_KEPT_BUILDS=0  Leave a build's record in the cache alone, not in the
                      target directory as well
  JATO_SUBVOLUME=0    Never make a Btrfs subvolume for a target directory
  JATO_VERIFY=1       Check restored bytes on filesystems that checksum them
  JATO_ATTIC          Directory for results the cache gives up (0 for none)
  JATO_ATTIC_MAX      How much it may hold (default 200 GiB)
  JATO_REMOTE         Shared/remote cache URL (file:///path or http://host[:port][/prefix])
  JATO_REMOTE_READONLY=1
                      Pull from remote cache without pushing local results
  JATO_REMOTE_TOKEN   Bearer token for HTTP remote cache Authorization header
  JATO_MANAGED=1      Use a private target and exact matching for Cargo commands
  JATO_CACHE_TESTS=1  Opt deterministic tests into replay outside managed builds
  JATO_TEST_EVENT_LIMIT  Observer events per test miss (default 32768, 0 runs misses directly)
  JATO_TEST_BACKOFF   Seconds to run structurally uncacheable test binaries
                      unobserved after a miss (default 86400 = 24h; 0 disables)
  JATO_DIAG_VERDICT_CACHE=0
                      Re-run direct rustc/clippy on selected crates even when
                      every input matches a cached diag verdict
  JATO_CACHE_SCRIPTS=0
                      Run build scripts without caching their executions
  JATO_PARALLEL_TESTS Max test binaries run at once (0 or 1 runs serially;
                      overrides [workspace.metadata.jato] parallel-tests)
  JATO_TEST_THREADS   Set RUST_TEST_THREADS per test binary (0 leaves it unset).
                      By default parallel binaries share available CPUs.
  JATO_DISABLE=1      Run Cargo and the compiler directly
";

/// Programs that stand in for a compiler in order to cache or distribute
/// its work.
pub(crate) const LAUNCHERS: &[&str] = &[
    "kache",
    "ccache",
    "sccache",
    "buildcache",
    "distcc",
    "icecc",
];

/// Whether `entry` is a link to such a program under another name.
fn stands_in(entry: &Path) -> bool {
    entry.is_symlink()
        && std::fs::canonicalize(entry).is_ok_and(|real| {
            real.file_name()
                .and_then(OsStr::to_str)
                .is_some_and(|name| LAUNCHERS.contains(&name))
        })
}

/// The tool that a variable names for Cargo, which hands it on to build
/// scripts: the compiler or rustdoc.
fn rust_tool(variable: &str) -> Option<(&'static str, &'static str)> {
    match variable {
        "RUSTC" | "CARGO_BUILD_RUSTC" => Some(("RUSTC", "rustc")),
        "RUSTDOC" | "CARGO_BUILD_RUSTDOC" => Some(("RUSTDOC", "rustdoc")),
        _ => None,
    }
}

/// PATH without the directories that hold nothing but links to such a
/// program under compilers' names. None if there are none.
///
/// A compiler started through one of them does its work behind another
/// cache, where it cannot be watched, so nothing that links could be
/// recorded. The compilers themselves are further along PATH.
fn without_launchers(path: &OsStr) -> Option<OsString> {
    let stand_ins = |dir: &Path| {
        // Looked at closely only if one of the usual names is such a link.
        ["cc", "gcc", "c++", "clang", "rustc", "cargo"]
            .iter()
            .any(|name| stands_in(&dir.join(name)))
            && std::fs::read_dir(dir).is_ok_and(|entries| {
                entries.flatten().all(|entry| {
                    entry.file_name().as_encoded_bytes().starts_with(b".")
                        || stands_in(&entry.path())
                })
            })
    };
    let dirs: Vec<_> = env::split_paths(path).collect();
    let kept: Vec<_> = dirs.iter().filter(|dir| !stand_ins(dir)).collect();
    (kept.len() < dirs.len())
        .then(|| env::join_paths(kept).ok())
        .flatten()
}

/// Whether `name` is one of the variables build scripts take a C or C++
/// compiler from: CC, CXX, and those with HOST_ or TARGET_ before or a
/// target after.
fn names_c_compiler(name: &str) -> bool {
    let name = name
        .strip_prefix("HOST_")
        .or_else(|| name.strip_prefix("TARGET_"))
        .unwrap_or(name);
    ["CC", "CXX"].iter().any(|base| {
        name.strip_prefix(base)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('_'))
    })
}

/// The compiler in a setting like `kache cc`: what follows the launcher.
fn behind_launcher(value: &str) -> Option<&str> {
    let (first, rest) = value.trim().split_once(char::is_whitespace)?;
    let program = Path::new(first).file_name()?.to_str()?;
    (LAUNCHERS.contains(&program) && !rest.trim().is_empty()).then(|| rest.trim())
}

/// Settings that would start a C compiler, the Rust compiler or rustdoc
/// through a launcher, each with the value to use instead: the tool alone.
///
/// A C compiler is named behind its launcher, as in `kache cc`, in the
/// environment or in an `[env]` table of Cargo's configuration, which Cargo
/// applies to build scripts where the environment says nothing. rustc and
/// rustdoc are named by a path that is a link to the launcher, in the
/// environment or under `[build]`, and Cargo tells build scripts where they
/// are. Only the plainest form of a configuration entry is recognized:
/// `name = "value"`.
fn past_launchers(cwd: &Path) -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = Vec::new();
    // What something nearer has already settled, whatever it said.
    let mut settled: Vec<String> = Vec::new();
    for (name, value) in env::vars_os() {
        let (Some(name), Some(value)) = (name.to_str(), value.to_str()) else {
            continue;
        };
        if names_c_compiler(name) {
            settled.push(name.to_owned());
            if let Some(compiler) = behind_launcher(value) {
                found.push((name.to_owned(), compiler.to_owned()));
            }
        }
    }
    // The short name wins over Cargo's own name for the same setting.
    for names in [
        ["RUSTC", "CARGO_BUILD_RUSTC"],
        ["RUSTDOC", "CARGO_BUILD_RUSTDOC"],
    ] {
        let Some(value) = names.iter().find_map(env::var_os) else {
            continue;
        };
        let (variable, tool) = rust_tool(names[0]).expect("named above");
        settled.push(variable.to_owned());
        if stands_in(Path::new(&value)) {
            found.push((variable.to_owned(), tool.to_owned()));
        }
    }
    // Nearest first, as Cargo ranks them; its own home directory last.
    for dir in cargo_config_dirs(cwd) {
        let Ok(Some((_, text))) = read_cargo_config(&dir) else {
            continue;
        };
        // Cargo interprets paths relative to the parent of .cargo.
        let base = dir.parent().unwrap_or(cwd);
        let mut table = "";
        for line in text.lines().map(str::trim) {
            if let Some(header) = line.strip_prefix('[') {
                table = header.split(']').next().unwrap_or_default().trim();
                continue;
            }
            let Some((name, value)) = line.split_once('=') else {
                continue;
            };
            let (name, value) = (name.trim(), value.trim());
            let value = value.split_once(" #").map_or(value, |(v, _)| v.trim());
            let Some(value) = value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .filter(|v| !v.contains(['"', '\\']))
            else {
                continue;
            };
            let (variable, instead) = match table {
                "env" if names_c_compiler(name) => (name, behind_launcher(value)),
                "build" if matches!(name, "rustc" | "rustdoc") => {
                    let (variable, tool) = rust_tool(&name.to_uppercase()).expect("one of the two");
                    // A bare name is looked up along PATH, where the
                    // launchers' directories have been left out.
                    let direct = value.contains('/') && stands_in(&base.join(value));
                    (variable, direct.then_some(tool))
                }
                _ => continue,
            };
            if settled.iter().any(|known| known == variable) {
                continue;
            }
            settled.push(variable.to_owned());
            if let Some(instead) = instead {
                found.push((variable.to_owned(), instead.to_owned()));
            }
        }
    }
    found
}

fn main() {
    // Capture this executable's path(s) eagerly before any concurrent install
    // can unlink/replace it on disk (which appends " (deleted)" to /proc/self/exe).
    let _ = roots::startup_jato_paths();
    // The directory in which compilers' names lead to this program is for
    // build scripts. Whatever this process looks up or starts finds the
    // programs themselves.
    let stand_ins = env::var_os(tools::DIRECTORY);
    let raw_path = env::var_os("PATH");
    let is_script = env::args_os().nth(1).is_some_and(|a| a == "__script");
    if !is_script && let (Some(stand_ins), Some(path)) = (&stand_ins, &raw_path) {
        // Nothing else is running yet in this process.
        unsafe { env::set_var("PATH", tools::without(path, stand_ins)) };
    }
    let invoked = env::args_os().next();
    if let Some(name) = invoked.as_deref().and_then(tools::invoked_as) {
        let args: Vec<_> = env::args_os().skip(1).collect();
        let path = env::var_os("PATH").unwrap_or_default();
        let program = stand_ins
            .as_deref()
            .zip(raw_path.as_deref())
            .and_then(|(dir, raw)| tools::after(raw, dir))
            .and_then(|tail| tools::find(name, &tail))
            .or_else(|| tools::find(name, &path));
        let code = match program {
            Some(program) => command::stand_in(&program, &args).unwrap_or_else(|e| {
                eprintln!("jato: {name}: {e:#}");
                1
            }),
            None => {
                eprintln!("jato: {name}: not found on PATH");
                127
            }
        };
        std::process::exit(code);
    }
    if env::args_os()
        .next()
        .is_some_and(|own| Path::new(&own).file_name() == Some(OsStr::new("rust-analyzer")))
    {
        let args: Vec<_> = env::args_os().skip(1).collect();
        let code = ra::shim_main(&args).unwrap_or_else(|e| {
            eprintln!("jato rust-analyzer: {e:#}");
            1
        });
        std::process::exit(code);
    }
    // Once per build: what this process starts inherits the result.
    if env::var_os("JATO_PATH").is_none() && env::var_os("JATO_DISABLE").is_none_or(|v| v != "1") {
        if let Some(path) = env::var_os("PATH")
            && let Some(cleaned) = without_launchers(&path)
        {
            // Nothing else is running yet in this process.
            unsafe { env::set_var("PATH", cleaned) };
        }
        unsafe { env::set_var("JATO_PATH", "1") };
    }
    // Set the policy once, while this process is still single-threaded.
    // A compiler reached through Cargo inherits the same policy.
    if env::args_os()
        .skip(1)
        .find(|a| a != "dev")
        .is_some_and(|a| a == "managed")
        || managed::active()
    {
        configure_managed();
    }
    match run() {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("jato: {e:#}");
            std::process::exit(1);
        }
    }
}

// Called by the CLI dispatcher before any worker threads start.
fn configure_managed() {
    unsafe {
        env::set_var("JATO_MANAGED", "1");
        env::set_var("JATO_NOTES", "0");
        env::set_var("JATO_JOBSERVER", "0");
        env::set_var("JATO_CACHE_SCRIPTS", "0");
        env::set_var("JATO_MOUNT", "0");
        env::set_var("JATO_SAVED_STATE", "0");
        env::set_var("JATO_ASYNC_RECORD", "0");
    }
}

#[derive(Clone, Copy, Default)]
struct CargoOptions {
    dev: bool,
}

fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// Whether `candidate` refers to `jato` itself (by filename, canonical target,
/// or inode), which must never be executed recursively as `cargo`.
fn is_jato_binary(candidate: &OsStr, path_env: Option<&OsStr>, own_exe: Option<&Path>) -> bool {
    use std::os::unix::fs::MetadataExt;
    let p = Path::new(candidate);
    if p.file_name() == Some(OsStr::new("jato")) {
        return true;
    }
    let own_canon = own_exe.and_then(|e| std::fs::canonicalize(e).ok());
    let own_id = own_exe
        .and_then(|e| std::fs::metadata(e).ok())
        .map(|m| (m.dev(), m.ino()));
    let matches_self = |target: &Path| -> bool {
        if target.file_name() == Some(OsStr::new("jato")) {
            return true;
        }
        if let Ok(canon) = std::fs::canonicalize(target) {
            if canon.file_name() == Some(OsStr::new("jato")) {
                return true;
            }
            if own_canon.as_deref() == Some(canon.as_path()) {
                return true;
            }
        }
        if own_id.is_some()
            && let Ok(meta) = std::fs::metadata(target)
            && Some((meta.dev(), meta.ino())) == own_id
        {
            return true;
        }
        false
    };
    if p.components().count() > 1 {
        return matches_self(p);
    }
    if let Some(path_env) = path_env {
        for dir in env::split_paths(path_env) {
            let full = dir.join(p);
            if is_executable_file(&full) {
                return matches_self(&full);
            }
        }
    }
    false
}

/// Resolve the real `cargo` binary to invoke, guarding against `CARGO` (or a
/// `cargo` shim on `PATH`) pointing back to `jato`. For example, a shell script
/// running under `cargo watch` (which exports `CARGO`) that does
/// `CARGO=$(command -v jato)` re-exports `CARGO=/.../jato` to `jato`; without
/// this guard `jato` would exec itself under seccomp in an infinite loop.
///
/// Returns `(program, should_unset_cargo_env)`. Keeps the bare name `"cargo"`
/// whenever the first `cargo` on `PATH` is not `jato` so whole-build recipes
/// stay identical whether `CARGO` was unset or poisoned.
fn resolve_cargo(
    cargo_env: Option<&OsStr>,
    path_env: Option<&OsStr>,
    own_exe: Option<&Path>,
) -> Result<(OsString, bool)> {
    let mut poisoned = false;
    if let Some(cargo) = cargo_env
        && !cargo.is_empty()
    {
        if !is_jato_binary(cargo, path_env, own_exe) {
            return Ok((cargo.to_owned(), false));
        }
        poisoned = true;
    }
    if let Some(path_env) = path_env {
        let mut saw_first = false;
        for dir in env::split_paths(path_env) {
            let candidate = dir.join("cargo");
            if !is_executable_file(&candidate) {
                continue;
            }
            if !is_jato_binary(candidate.as_os_str(), None, own_exe) {
                // First `cargo` on PATH is real: use `"cargo"` to match normal recipes.
                let program = if !saw_first {
                    OsString::from("cargo")
                } else {
                    candidate.into_os_string()
                };
                return Ok((program, poisoned));
            }
            saw_first = true;
        }
        if saw_first || poisoned {
            bail!("CARGO resolves to jato and no real `cargo` executable was found on PATH");
        }
    } else if poisoned {
        bail!("CARGO points to jato and PATH is unset");
    }
    Ok((OsString::from("cargo"), false))
}

pub(crate) fn cargo_program() -> Result<(OsString, bool)> {
    let cargo_env = env::var_os("CARGO");
    let path_env = env::var_os("PATH");
    let own = install_lock::executable().ok();
    resolve_cargo(cargo_env.as_deref(), path_env.as_deref(), own.as_deref())
}

fn read_cargo_config(dir: &Path) -> Result<Option<(&'static str, String)>> {
    settings::read(dir)
}

fn cargo_config_dirs(cwd: &Path) -> impl Iterator<Item = std::path::PathBuf> + '_ {
    let home = env::var_os("CARGO_HOME")
        .filter(|p| !p.is_empty())
        .map(|p| cwd.join(p))
        .or_else(|| env::var_os("HOME").map(|p| Path::new(&p).join(".cargo")));
    cwd.ancestors().map(|dir| dir.join(".cargo")).chain(home)
}

// A user driver can reject a build or change what rustc sees. Only
// replace a known cache or this executable. A driver named "jato" in a
// package need not be us.
fn custom_wrapper(value: &OsStr, base: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    if value.is_empty()
        || Path::new(value)
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|name| LAUNCHERS.contains(&name))
    {
        return false;
    }
    let path = if value.as_bytes().contains(&b'/') {
        base.join(value)
    } else {
        let Some(path) = env::var_os("PATH").and_then(|paths| {
            env::split_paths(&paths)
                .map(|dir| dir.join(value))
                .find(|p| is_executable_file(p))
        }) else {
            return true;
        };
        path
    };
    if roots::own_jato_paths().contains(&path) {
        return false;
    }
    let identity = |p: &Path| std::fs::metadata(p).map(|m| (m.dev(), m.ino()));
    !matches!(
        (install_lock::executable().and_then(|p| identity(&p)), identity(&path)),
        (Ok(own), Ok(driver)) if own == driver
    )
}

// None asks the next configuration location. An explicit empty value
// shadows lower-priority settings. Includes and ambiguities need Cargo.
fn config_wrapper(config: &toml::Table, base: &Path) -> Option<bool> {
    if config.contains_key("include") {
        return Some(true);
    }
    let wrapper = config.get("build")?.get("rustc-wrapper")?;
    Some(
        wrapper
            .as_str()
            .is_none_or(|s| custom_wrapper(s.as_ref(), base)),
    )
}

fn wrapper_setting(text: &str, base: &Path) -> Option<bool> {
    if !text.contains("rustc-wrapper") && !text.contains("include") && !text.contains('\\') {
        return None;
    }
    match text.parse::<toml::Table>() {
        Ok(config) => config_wrapper(&config, base),
        Err(_) => Some(true),
    }
}

fn wrapper_override(args: &[OsString], cwd: &Path) -> Option<bool> {
    use std::os::unix::ffi::OsStrExt;
    let mut args = args.iter().take_while(|arg| *arg != "--");
    let mut cli = None;
    while let Some(arg) = args.next() {
        let value = if arg == "--config" {
            args.next().and_then(|v| v.to_str())
        } else if let Some(raw) = arg.as_bytes().strip_prefix(b"--config=") {
            std::str::from_utf8(raw).ok()
        } else if arg.as_bytes().starts_with(b"-C") {
            // Cargo may discover a different chain of config files.
            return Some(true);
        } else {
            continue;
        };
        let Some(value) = value else {
            return Some(true);
        };
        if !value.contains('=') || cwd.join(value).try_exists().unwrap_or(true) {
            // A command-line config file may be a pipe.
            return Some(true);
        }
        cli = wrapper_setting(value, cwd).or(cli);
    }
    if let Some(value) = env::var_os("RUSTC_WRAPPER") {
        return Some(custom_wrapper(&value, cwd));
    }
    cli.or_else(|| env::var_os("CARGO_BUILD_RUSTC_WRAPPER").map(|v| custom_wrapper(&v, cwd)))
}

fn caller_wraps_rustc(args: &[OsString], cwd: &Path) -> bool {
    wrapper_override(args, cwd)
        .or_else(|| {
            cargo_config_dirs(cwd).find_map(|dir| match read_cargo_config(&dir) {
                Ok(Some((_, text))) => wrapper_setting(&text, dir.parent().unwrap_or(cwd)),
                Ok(None) => None,
                Err(_) => Some(true),
            })
        })
        .unwrap_or(false)
}

fn native_cargo(args: &[OsString], options: CargoOptions) -> Result<Command> {
    let (cargo_exe, unset_cargo) = cargo_program()?;
    let mut cmd = Command::new(cargo_exe);
    if unset_cargo {
        cmd.env_remove("CARGO");
    }
    if options.dev {
        dev::args(&mut cmd, args);
    } else {
        cmd.args(args);
    }
    Ok(cmd)
}

fn cargo_command(args: &[OsString], options: CargoOptions) -> Result<Command> {
    let mut cmd = native_cargo(args, options)?;
    cmd.env("RUSTC_WRAPPER", install_lock::executable()?);
    why::pass(&mut cmd);
    cmd.env("JATO_BUILD_GROUP", std::process::id().to_string());
    if env::var_os("JATO_CACHE_DIR").is_some() {
        cmd.env("JATO_CACHE_DIR", cache_dir()?);
    }
    // A tool started through another cache does its work where it cannot
    // be watched, and the build could not be recorded.
    if env::var_os("JATO_DISABLE").is_none_or(|v| v != "1") {
        let cwd = env::current_dir()?;
        for (name, tool) in past_launchers(&cwd) {
            cmd.env(name, tool);
        }
        // The C compilers and assemblers that build scripts start ask for
        // their results too, by way of a directory at the head of PATH in
        // which their names lead back here.
        if let Ok(cache) = cache_dir() {
            tools::offer(&mut cmd, &cache);
        }
        toolchain::prepare(&mut cmd, args, &cwd);
    }
    Ok(cmd)
}

/// Carry location-changing options over to Cargo metadata. The program's
/// own arguments following a second `--` belong to the invoked program.
fn cargo_metadata(
    mut cmd: Command,
    job: &[OsString],
) -> Result<(std::process::Command, Vec<std::path::PathBuf>)> {
    use std::os::unix::ffi::OsStrExt;
    if let Some(toolchain) = job.first().filter(|s| s.as_bytes().starts_with(b"+")) {
        cmd.arg(toolchain);
    }
    let mut excluded = Vec::new();
    let mut manifests = Vec::new();
    let mut args = job.iter().take_while(|a| *a != "--");
    while let Some(arg) = args.next() {
        let bytes = arg.as_bytes();
        let (option, inline) = match bytes.iter().position(|b| *b == b'=') {
            Some(at) => (&bytes[..at], Some(OsStr::from_bytes(&bytes[at + 1..]))),
            None => (bytes, None),
        };
        match option {
            b"--manifest-path" | b"--config" | b"--target-dir" | b"-Z" | b"-C" => {
                let value = inline
                    .or_else(|| args.next().map(OsString::as_os_str))
                    .context("missing Cargo option value")?;
                if option == b"--target-dir" {
                    excluded.push(std::path::absolute(value)?);
                } else if option == b"--manifest-path" {
                    manifests.push(value);
                } else {
                    cmd.arg(OsStr::from_bytes(option)).arg(value);
                }
            }
            b"--offline" | b"--locked" | b"--frozen" => {
                cmd.arg(arg);
            }
            _ if option.starts_with(b"-Z") || option.starts_with(b"-C") => {
                cmd.arg(arg);
            }
            _ => (),
        }
    }
    cmd.args(["metadata", "--format-version", "1", "--no-deps"]);
    for manifest in manifests {
        cmd.arg("--manifest-path").arg(manifest);
    }
    Ok((cmd, excluded))
}

/// The Cargo subcommand among `args`, and where it stands.
fn subcommand(args: &[OsString]) -> Option<(usize, &str)> {
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let mut i = 0;
    while i < end {
        match args[i].to_str() {
            Some("--config" | "--color" | "-Z" | "-C" | "--explain") => i += 1,
            Some(word) if word.starts_with('-') || word.starts_with('+') => (),
            Some(word) => return Some((i, word)),
            None => return None,
        }
        i += 1;
    }
    None
}

/// Options of Cargo's building commands that are followed by their value.
const VALUED: &[&str] = &[
    "-p",
    "--package",
    "--exclude",
    "-j",
    "--jobs",
    "--bin",
    "--example",
    "--test",
    "--bench",
    "-F",
    "--features",
    "--target",
    "--target-dir",
    "--artifact-dir",
    "--profile",
    "--manifest-path",
    "--lockfile-path",
    "--message-format",
    "--color",
    "--config",
    "-Z",
];

/// Options of the same commands that stand alone.
const ALONE: &[&str] = &[
    "--lib",
    "--bins",
    "--examples",
    "--tests",
    "--benches",
    "--all-targets",
    "--workspace",
    "--all",
    "--all-features",
    "--no-default-features",
    "--release",
    "-r",
    "--no-run",
    "--no-fail-fast",
    "--keep-going",
    "--ignore-rust-version",
    "--locked",
    "--offline",
    "--frozen",
    "--future-incompat-report",
    "--timings",
    "-v",
    "-vv",
    "--verbose",
    "-q",
    "--quiet",
];

/// Hand Cargo the original command if sharing a regular build with
/// a quiet one, stripping execution options, or changing the subcommand
/// for a prebuild could hide an error or launch a different target.
fn requires_original_command(args: &[OsString], at: usize, name: &str) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let run = matches!(name, "run" | "r");
    let test = matches!(name, "test" | "t");
    let mut package = false;
    let mut selected = false;
    let mut doc = false;
    let mut no_fail_fast = false;
    let mut quiet = [false; 2];
    let mut verbose = false;
    let mut args = args.iter().enumerate();
    while let Some((index, arg)) = args.next() {
        if index == at {
            continue;
        }
        let bytes = arg.as_bytes();
        if bytes == b"--" || (run && index > at && (!bytes.starts_with(b"-") || bytes == b"-")) {
            break;
        }
        if index > at && (test || run) {
            let option = if bytes.starts_with(b"--") {
                bytes.split(|&b| b == b'=').next().unwrap()
            } else {
                bytes
            };
            match option {
                // Test execution can share the same prebuild with
                // either fail-fast setting. Repetitions are errors.
                b"--no-fail-fast" if test => {
                    if std::mem::replace(&mut no_fail_fast, true) {
                        return true;
                    }
                }
                b"--doc" if test => {
                    if std::mem::replace(&mut doc, true) || selected {
                        return true;
                    }
                }
                b"--bin" | b"--example" => {
                    if doc || (run && selected) {
                        return true;
                    }
                    selected = true;
                }
                b"--lib" | b"--bins" | b"--examples" | b"--test" | b"--tests" | b"--bench"
                | b"--benches" | b"--all-targets" => {
                    if run || doc {
                        return true;
                    }
                    selected = true;
                }
                // Cargo build accepts these even where Cargo run
                // cannot, or reports the wrong subcommand in its help.
                b"--doc"
                | b"--no-run"
                | b"--no-fail-fast"
                | b"--artifact-dir"
                | b"--build-plan"
                | b"--future-incompat-report"
                | b"--workspace"
                | b"--all"
                | b"--exclude"
                    if run =>
                {
                    return true;
                }
                b"--package" | b"-p" if run => {
                    if package {
                        return true;
                    }
                    package = true;
                }
                _ => {}
            }
        }
        if arg
            .to_str()
            .is_some_and(|s| VALUED.contains(&s) || s == "-C")
        {
            args.next();
            continue;
        }
        let flags = match bytes {
            b"--quiet" => b"q".as_slice(),
            b"--verbose" => b"v".as_slice(),
            _ => match bytes.strip_prefix(b"-") {
                Some(flags) => flags,
                None => continue,
            },
        };
        for flag in flags {
            match flag {
                b'q' => {
                    if std::mem::replace(&mut quiet[usize::from(index > at)], true) {
                        return true;
                    }
                }
                b'v' => verbose = true,
                b'r' => (),
                b'p' if run && index > at => {
                    if std::mem::replace(&mut package, true) {
                        return true;
                    }
                    break;
                }
                // The remainder can be a value, e.g. -Fverbose.
                _ => break,
            }
        }
    }
    verbose && quiet.contains(&true)
}

/// The build a `test`, `bench` or `run` command makes before it runs
/// anything, as a command of its own. `at` is where the subcommand stands.
/// A name to filter tests by and the arguments of the program to run do not
/// change what is built, so they are left out; a word that might be the
/// value of an option this does not know is kept. None if the command has
/// no build that can be asked for alone.
fn build_only(args: &[OsString], at: usize) -> Option<Vec<OsString>> {
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let run = matches!(args[at].to_str(), Some("run" | "r"));
    let doc = !run && args[at + 1..end].iter().any(|a| a == "--doc");
    let mut build: Vec<OsString> = args[..at].to_vec();
    build.push(if run || doc {
        "build".into()
    } else {
        args[at].clone()
    });
    let mut unknown = false;
    let mut named = false;
    let mut i = at + 1;
    while i < end {
        let arg = &args[i];
        let text = arg.to_str()?;
        if text == "--no-fail-fast" && matches!(args[at].to_str(), Some("test" | "t")) {
            // Only the execution phase decides whether to run the next binary.
            i += 1;
            continue;
        }
        if text == "--doc" {
            // Documentation tests compile against the package library:
            // build/restore the library and build scripts ahead of Cargo.
            i += 1;
            continue;
        }
        if text.starts_with('-') {
            build.push(arg.clone());
            if VALUED.contains(&text) {
                build.push(args.get(i + 1)?.clone());
                i += 1;
                unknown = false;
            } else {
                unknown = !(ALONE.contains(&text)
                    || text.contains('=')
                    || VALUED
                        .iter()
                        .any(|flag| flag.len() == 2 && text.starts_with(flag)));
            }
        } else if unknown {
            build.push(arg.clone());
            unknown = false;
        } else if run {
            // The program's arguments start here.
            break;
        } else if named {
            return None;
        } else {
            named = true;
        }
        i += 1;
    }
    if doc {
        build.push("--lib".into());
    } else if !run {
        build.push("--no-run".into());
    }
    Some(build)
}

/// Run Cargo with Jato as its compiler wrapper. A command that only builds
/// is looked up as a whole first, and recorded as a whole if it runs. One
/// that goes on to run what it built has its build filled in or made first,
/// so that it too is recorded as a whole, and is then left to Cargo.
fn cargo(args: &[OsString], options: CargoOptions) -> Result<i32> {
    if managed::active() && subcommand(args).is_some_and(|(_, name)| managed::supports(name)) {
        return managed::run(args, options);
    }
    if env::var_os("JATO_DISABLE").is_some_and(|v| v == "1")
        || args.iter().take_while(|a| *a != "--").any(|a| a == "--help" || a == "-h")
    {
        return command::passthrough(native_cargo(args, options)?);
    }
    install_lock::enter()?;
    let sub = subcommand(args);
    if let Some((
        _,
        name @ ("build" | "b" | "test" | "t" | "clippy" | "check" | "c" | "bench" | "run" | "r"),
    )) = sub
    {
        why::begin(name);
    }
    let cwd = env::current_dir()?;
    if caller_wraps_rustc(args, &cwd) {
        let unfollowed = cargo_config_dirs(&cwd).any(|dir| settings::names_a_stranger(&dir));
        let why = if unfollowed {
            "leaving the build to Cargo: its settings take in a file that is not beside them, or one it will turn down"
        } else {
            "leaving the caller's compiler wrapper to Cargo"
        };
        command::log("cargo", why);
        why::event("cargo", why);
        return command::passthrough(native_cargo(args, options)?);
    }
    let cmd = cargo_command(args, options)?;
    if let Some((at, name)) = sub
        && requires_original_command(args, at, name)
    {
        return command::passthrough(cmd);
    }
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let flag = |name: &str| args[..end].iter().any(|a| a == name);
    match sub {
        Some((_, "build" | "b" | "check" | "c" | "clippy")) => session::build(cmd, "cargo"),
        Some((_, "test" | "t" | "bench")) if flag("--no-run") => session::build(cmd, "cargo"),
        Some((at, "test" | "t")) => {
            let mut index = cas::CommandIndex::default();
            let mut verify_fallback = false;
            if let Some(code) = direct_test::try_run_direct_test(
                args,
                at,
                options.dev,
                &mut index,
                &mut verify_fallback,
            )? {
                return Ok(code);
            }
            let mut ready_exec = None;
            if let Some(build) = build_only(args, at) {
                match session::ready(
                    cargo_command(&build, options)?,
                    &mut index,
                    session::Dispatch::Test { verify_fallback },
                )? {
                    session::ReadyOutcome::Exit(code) => return Ok(code),
                    session::ReadyOutcome::Ready(exec) => ready_exec = exec,
                }
            }
            if let Some(exec) = ready_exec {
                direct_test::record_binding_from_ready(args, at, options.dev, &exec);
                if let Some(code) = direct_exec::try_run_test(args, at, &exec)? {
                    return Ok(code);
                }
            }
            // Keep the prebuild environment across Cargo dispatch, until
            // the runner's stores have finished using the same index.
            tests_cache::run(cmd, args, at, options.dev, &mut index)
        }
        Some((at, "run" | "r")) => {
            let mut index = cas::CommandIndex::default();
            let mut ready_exec = None;
            if let Some(build) = build_only(args, at) {
                // Session preparation already leaves Cargo's quiet flags out
                // of the recipe. Check the same build only once before locking.
                let build = cargo_command(&build, options)?;
                let live_started = std::time::Instant::now();
                if let Some(code) = session::try_run_fresh(args, at, &build, &mut index)? {
                    return Ok(code);
                }
                match session::ready(
                    build,
                    &mut index,
                    session::Dispatch::Run {
                        args,
                        at,
                        live_started,
                    },
                )? {
                    session::ReadyOutcome::Exit(code) => return Ok(code),
                    session::ReadyOutcome::Ready(exec) => ready_exec = exec,
                }
            }
            if let Some(exec) = ready_exec
                && let Some(code) = direct_exec::try_run_binary(args, at, &exec, &mut index)?
            {
                return Ok(code);
            }
            drop(index);
            command::passthrough(cmd)
        }
        Some((at, "bench")) => {
            if let Some(build) = build_only(args, at)
                && let session::ReadyOutcome::Exit(code) = session::ready(
                    cargo_command(&build, options)?,
                    &mut cas::CommandIndex::default(),
                    session::Dispatch::Bench,
                )?
            {
                return Ok(code);
            }
            command::passthrough(cmd)
        }
        _ => command::passthrough(cmd),
    }
}

fn mib(bytes: u64) -> String {
    format!("{:.1} MiB", bytes as f64 / 1048576.0)
}

/// Print, and end quietly if whoever was reading has stopped.
fn say(text: &str) -> Result<i32> {
    use std::io::Write;
    match std::io::stdout().write_all(text.as_bytes()) {
        Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => Err(e.into()),
        _ => Ok(0),
    }
}

fn stats_command(options: &[OsString]) -> Result<i32> {
    use std::os::unix::ffi::OsStrExt;
    const USAGE: &str =
        "usage: jato stats [--json] [--storage] [--target-dir DIR] [--disk [-- COMMAND...]]";
    let (mut json, mut storage, mut disk) = (false, false, false);
    let mut holdings = false;
    let mut retention = false;
    let mut victims = None;
    let mut target = None;
    let mut args = options.iter();
    while let Some(flag) = args.next() {
        match flag.to_str() {
            Some("--json") => json = true,
            Some("--storage") => storage = true,
            Some("--holdings") => holdings = true,
            Some("--retention") => retention = true,
            Some("--victims") => victims = Some(false),
            Some("--victims=all") => victims = Some(true),
            Some("--disk") => disk = true,
            Some("--") => {
                anyhow::ensure!(
                    disk && !args.as_slice().is_empty(),
                    "a measurement command follows --disk --"
                );
                break;
            }
            _ => {
                let value = if flag == "--target-dir" {
                    args.next()
                        .map(OsString::as_os_str)
                        .filter(|s| !s.as_bytes().starts_with(b"-"))
                } else {
                    flag.as_bytes()
                        .strip_prefix(b"--target-dir=")
                        .map(OsStr::from_bytes)
                };
                let path = Path::new(
                    value
                        .filter(|s| !s.is_empty() && target.is_none())
                        .context(USAGE)?,
                );
                let canonical = path.canonicalize().with_context(|| {
                    format!("cannot resolve target directory {}", path.display())
                })?;
                anyhow::ensure!(
                    canonical.is_dir(),
                    "expected a target directory at {}",
                    path.display()
                );
                target = Some(canonical);
            }
        }
    }
    let special = usize::from(holdings) + usize::from(retention) + usize::from(victims.is_some());
    anyhow::ensure!(
        special == 0 || (special == 1 && !disk && !storage && target.is_none()),
        "choose a single stats report. See jato stats --help"
    );
    let store = Store::open()?;
    if holdings {
        return say(&format!(
            "{}\n",
            serde_json::to_string_pretty(&store.holdings()?)?
        ));
    }
    if retention {
        return say(&format!(
            "{}\n",
            serde_json::to_string_pretty(&store.retention()?)?
        ));
    }
    if let Some(all) = victims {
        return say(&format!(
            "{}\n",
            serde_json::to_string_pretty(&store.next_victims(all)?)?
        ));
    }
    if disk {
        store.measure_disk(args.as_slice())?;
    }
    let stats = store.stats_with_target(storage, target.as_deref())?;
    if json {
        return say(&format!("{}\n", serde_json::to_string_pretty(&stats)?));
    }
    let mut text = report(&stats);
    text.push_str(&learned(&store.retention()?));
    say(&text)
}

/// What giving records up has cost, and what is kept longer for it.
fn learned(summary: &retain::Summary) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    if summary.regrets == 0 {
        return out;
    }
    let minutes = summary.regret_ms / 60_000;
    let _ = writeln!(
        out,
        "Given up   {} results were given up and made again from the same inputs ({} with the same bytes): {} h {} min of work, {}",
        summary.regrets,
        summary.regrets_exact,
        minutes / 60,
        minutes % 60,
        mib(summary.regret_bytes)
    );
    if summary.regrets_newer > 0 {
        let minutes = summary.regret_newer_ms / 60_000;
        let _ = writeln!(
            out,
            "           {} of them had gone for a newer result of the same command line, not for room: {} h {} min of work",
            summary.regrets_newer,
            minutes / 60,
            minutes % 60
        );
    }
    let named: Vec<String> = summary
        .regretted
        .iter()
        .filter(|class| !class.name.is_empty())
        .take(6)
        .map(|class| format!("{} ({:.1}x)", class.name, class.keep))
        .collect();
    if !named.is_empty() {
        let _ = writeln!(
            out,
            "           most often: {}. What is wanted again is kept longer: `jato stats --retention`",
            named.join(", ")
        );
    }
    out
}

/// What the cache holds and what it has done, for a person to read.
fn report(stats: &cas::Stats) -> String {
    use std::fmt::Write;
    let count = |name: &str| stats.counters.get(name).copied().unwrap_or(0);
    let mut out = String::new();
    let _ = writeln!(out, "Cache      {}", stats.directory.display());
    let _ = writeln!(
        out,
        "           {}",
        if stats.clones {
            "files are cloned here: results are kept and put back without copying"
        } else {
            "files are not cloned here: results are kept compressed and put back as copies (Btrfs and XFS can clone)"
        }
    );
    if !stats.clones && stats.memory_bytes == 0 {
        let _ = writeln!(
            out,
            "           On hosts with enough memory, try `jato memory 64GiB` to store hot objects uncompressed."
        );
    }
    let (whole, made, left) = (
        count("build_hit"),
        count("build_miss"),
        count("build_left_to_cargo"),
    );
    if whole + made + left > 0 {
        let _ = writeln!(
            out,
            "Builds     {whole} put back whole, {made} made and {} of those recorded, {left} left to Cargo in a built target",
            count("build_stored")
        );
        let near = count("build_near");
        if near > 0 {
            let _ = writeln!(
                out,
                "           {near} of those made started from an earlier build of other sources"
            );
        }
        let seeded = count("build_seeded");
        if seeded > 0 {
            let _ = writeln!(
                out,
                "           {seeded} of those made seeded an empty target from another command's build"
            );
        }
        let continued = count("build_continued");
        if continued > 0 {
            let _ = writeln!(
                out,
                "           {continued} of those made continued in-place in an already-built target"
            );
        }
        let (stayed, reused) = (count("build_kept_here"), count("kept_record_used"));
        if stayed + reused > 0 {
            let _ = writeln!(
                out,
                "           {stayed} recorded in their target directory alone, {reused} records found there that the cache had not"
            );
        }
        const LEFT_TO_CARGO_REASONS: &[(&str, &str)] = &[
            ("left_to_cargo_edit_window", "edit_window"),
            ("left_to_cargo_busy", "busy"),
            ("left_to_cargo_no_prior", "no_prior"),
            ("left_to_cargo_diverged", "diverged"),
            ("left_to_cargo_non_compiler", "non_compiler"),
            ("left_to_cargo_evicted", "evicted"),
            ("left_to_cargo_unreadable", "unreadable"),
            ("left_to_cargo_no_parts", "no_parts"),
            ("left_to_cargo_pinned", "pinned"),
            ("left_to_cargo_locked", "locked"),
            ("left_to_cargo_disabled", "disabled"),
            ("left_to_cargo_other", "other"),
        ];
        let mut ltc_parts: Vec<(u64, &str)> = LEFT_TO_CARGO_REASONS
            .iter()
            .filter_map(|&(key, label)| {
                let n = count(key);
                (n > 0).then_some((n, label))
            })
            .collect();
        ltc_parts.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
        if !ltc_parts.is_empty() {
            let summary: Vec<String> = ltc_parts
                .into_iter()
                .map(|(n, label)| format!("{label}={n}"))
                .collect();
            let _ = writeln!(out, "           left_to_cargo: {}", summary.join(", "));
        }
    }
    if let Some((ago, why)) = &stats.unrecorded {
        let ago = match *ago {
            s if s < 120 => format!("{s} s"),
            s if s < 7200 => format!("{} min", s / 60),
            s => format!("{} h", s / 3600),
        };
        let _ = writeln!(
            out,
            "           the last build made was not recorded ({ago} ago): {why}"
        );
    }
    if let Some((_, why)) = &stats.only_there {
        let _ = writeln!(
            out,
            "           the last recorded build requires pre-existing target files: {why}"
        );
    }
    let (hits, misses, edits) = (count("hit"), count("miss"), count("continued"));
    let _ = writeln!(
        out,
        "Compilers  {hits} results reused, {misses} run ({} of those could not be stored), {edits} run during edits",
        count("uncacheable")
    );
    let (hits, misses) = (count("tool_hit"), count("tool_miss"));
    if hits + misses > 0 {
        let _ = writeln!(
            out,
            "           of C compilers and assemblers in build scripts {hits} results reused, {misses} run ({} of those could not be stored)",
            count("tool_uncacheable")
        );
    }
    let (hits, misses) = (count("script_hit"), count("script_miss"));
    if hits + misses > 0 {
        let _ = writeln!(
            out,
            "Scripts    {hits} results reused, {misses} run ({} of those could not be stored)",
            count("script_uncacheable")
        );
    }
    let (hits, misses) = (count("test_hit"), count("test_miss"));
    if hits + misses > 0 {
        let _ = writeln!(
            out,
            "Tests      {hits} results reused, {misses} run ({} of those could not be stored)",
            count("test_uncacheable")
        );
    }
    let (diag_direct, diag_cargo) = (count("diag_direct"), count("diag_cargo"));
    if diag_direct + diag_cargo > 0 {
        let diag_rmeta = count("diag_rmeta_hit");
        let diag_inc = count("diag_inc_seeded");
        let diag_slow = count("diag_slow_goal");
        let mut diag_details: Vec<String> = Vec::new();
        if diag_rmeta > 0 {
            diag_details.push(format!("{diag_rmeta} upstream rmeta hits"));
        }
        if diag_inc > 0 {
            diag_details.push(format!("{diag_inc} inc seeds"));
        }
        if diag_slow > 0 {
            diag_details.push(format!("{diag_slow} past 600 s goal"));
        }
        if !diag_details.is_empty() {
            let _ = writeln!(
                out,
                "Diag       {diag_direct} direct incremental rustc checks ({}), {diag_cargo} Cargo replan fallbacks",
                diag_details.join(", ")
            );
        } else {
            let _ = writeln!(
                out,
                "Diag       {diag_direct} direct incremental rustc checks, {diag_cargo} Cargo replan fallbacks"
            );
        }
        const DIAG_FB: &[(&str, &str)] = &[
            ("diag_fb_guard", "guard"),
            ("diag_fb_upstream_plan", "upstream_plan"),
            ("diag_fb_no_plan", "no_plan"),
            ("diag_fb_missing_pkg", "missing_pkg"),
            ("diag_fb_unmapped", "unmapped"),
            ("diag_fb_test_harness", "test_harness"),
            ("diag_fb_proc_macro", "proc_macro"),
            ("diag_fb_missing_cas", "missing_cas"),
            ("diag_fb_rustc_extern", "rustc_extern"),
            ("diag_fb_rustc_inc", "rustc_inc"),
            ("diag_fb_rustc_failed", "rustc_failed"),
            ("diag_fb_uncovered", "uncovered"),
            ("diag_fb_forced", "forced"),
            ("diag_fb_targets", "targets"),
            ("diag_fb_selection", "selection"),
            ("diag_fb_build_script", "build_script"),
            ("diag_fb_plan_graph", "plan_graph"),
            ("diag_fb_other", "other"),
        ];
        let mut fb_parts: Vec<(u64, &str)> = DIAG_FB
            .iter()
            .filter_map(|&(key, label)| {
                let n = count(key);
                (n > 0).then_some((n, label))
            })
            .collect();
        fb_parts.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
        if !fb_parts.is_empty() {
            let summary: Vec<String> = fb_parts
                .into_iter()
                .map(|(n, label)| format!("{label}={n}"))
                .collect();
            let _ = writeln!(out, "           fallbacks: {}", summary.join(", "));
            let upstream: Vec<_> = crate::stamps::UPSTREAM_COUNTERS
                .iter()
                .filter_map(|&(reason, key)| {
                    let n = count(key);
                    (n > 0).then(|| format!("{reason}={n}"))
                })
                .collect();
            if !upstream.is_empty() {
                let _ = writeln!(out, "           upstream plans ({})", upstream.join(", "));
            }
        }
    }
    let direct_exec = count("direct_exec");
    if direct_exec > 0 {
        let _ = writeln!(
            out,
            "Direct     {direct_exec} run/test executions skipped the second Cargo launch"
        );
    }
    let (dt_direct, dt_cargo) = (count("direct_test_direct"), count("direct_test_cargo"));
    if dt_direct + dt_cargo > 0 {
        let dt_clean = count("direct_test_clean");
        let dt_unit_hit = count("direct_test_unit_hit");
        let dt_pipelined = count("direct_test_pipelined");
        let _ = writeln!(
            out,
            "DirectTest {dt_direct} direct single-target test runs ({dt_clean} clean instant, {dt_unit_hit} unit cache hits, {dt_pipelined} pipelined), {dt_cargo} Cargo fallbacks"
        );
        const DT_FB: &[(&str, &str)] = &[
            ("dt_fb_no_binding", "no_binding"),
            ("dt_fb_no_plan", "no_plan"),
            ("dt_fb_upstream_plan", "upstream_plan"),
            ("dt_fb_guard", "guard"),
            ("dt_fb_build_script", "build_script"),
            ("dt_fb_proc_macro", "proc_macro"),
            ("dt_fb_missing_cas", "missing_cas"),
            ("dt_fb_rustc_extern", "rustc_extern"),
            ("dt_fb_rustc_inc", "rustc_inc"),
            ("dt_fb_rustc_failed", "rustc_failed"),
            ("dt_fb_other", "other"),
        ];
        let mut dt_parts: Vec<(u64, &str)> = DT_FB
            .iter()
            .filter_map(|&(key, label)| {
                let n = count(key);
                (n > 0).then_some((n, label))
            })
            .collect();
        dt_parts.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
        if !dt_parts.is_empty() {
            let summary: Vec<String> = dt_parts
                .into_iter()
                .map(|(n, label)| format!("{label}={n}"))
                .collect();
            let _ = writeln!(out, "           fallbacks: {}", summary.join(", "));
            for (group, title) in [
                ("dt_fb_upstream_plan", "upstream plans"),
                ("dt_fb_guard", "guards"),
            ] {
                let details: Vec<_> = stamps::TestFallback::ALL
                    .iter()
                    .filter_map(|reason| {
                        let (parent, key, label) = reason.names();
                        let n = count(key);
                        (parent == group && n > 0).then(|| format!("{label}={n}"))
                    })
                    .collect();
                if !details.is_empty() {
                    let _ = writeln!(out, "           {title} ({})", details.join(", "));
                }
            }
        }
    }
    let ws_dep_guard = count("unverified_ws_dep_fallback");
    if ws_dep_guard > 0 {
        let _ = writeln!(
            out,
            "Guards     {ws_dep_guard} unverified workspace-dep materialization(s) refused (fell back to Cargo)"
        );
    }
    let (ev_unit, ev_build) = (
        count("evicted_reasked_1h"),
        count("build_evicted_reasked_1h"),
    );
    if ev_unit + ev_build > 0 {
        let _ = writeln!(
            out,
            "Churn      {ev_unit} other entries and {ev_build} whole builds republished within 1h of eviction"
        );
    }
    for (kind, row) in &stats.churn {
        if row.evicted > 0 || row.reasked_1h > 0 {
            let _ = writeln!(
                out,
                "Capacity   {kind}  {} evicted ({} bytes), {} of {} publications within 1h of eviction",
                row.evicted, row.evicted_bytes, row.reasked_1h, row.published
            );
        }
        if row.recipe_misses_1h > 0 {
            let _ = writeln!(
                out,
                "Misses     {kind}  {} empty local lookups within 1h of eviction of the same command",
                row.recipe_misses_1h
            );
        }
        if row.superseded > 0 || row.retired > 0 {
            let _ = writeln!(
                out,
                "Replaced   {kind}  {} superseded ({} bytes), {} retired ({} bytes)",
                row.superseded, row.superseded_bytes, row.retired, row.retired_bytes,
            );
        }
    }
    let _ = writeln!(
        out,
        "Saved      {:.1} s of earlier work not done again",
        count("saved_ms") as f64 / 1000.0
    );
    let permits = &stats.permits;
    if permits.minted == 0 {
        let _ = writeln!(out, "Permits    unlimited");
    } else if let (Some(held), Some(free)) = (permits.held, permits.available) {
        let fast_suffix = if permits.fast_minted > 0 {
            format!(
                " (+{} fast-lane, {} held)",
                permits.fast_minted,
                permits.fast_held.unwrap_or(0)
            )
        } else {
            String::new()
        };
        let link_suffix = match (permits.link_minted, permits.link_held, permits.link_waiting) {
            (0, ..) => String::new(),
            (n, Some(h), Some(0)) => format!(" (+{n} link-gate, {h} held)"),
            (n, Some(h), Some(w)) => format!(" (+{n} link-gate, {h} held, {w} builds waiting)"),
            (n, ..) => format!(" (+{n} link-gate, counts unavailable)"),
        };
        let eff_suffix = match permits.effective_limit {
            Some(eff) if eff < permits.minted => {
                let load = permits.host_load1.unwrap_or(0.0);
                let cpu = permits.host_cpu_psi10.unwrap_or(0.0);
                let io_p = permits.host_io_psi10.unwrap_or(0.0);
                let mem = permits.host_mem_psi10.unwrap_or(0.0);
                format!(
                    " ({eff} effective at load {load:.1}, PSI {cpu:.1}% cpu / {io_p:.1}% io / {mem:.1}% mem)"
                )
            }
            _ => String::new(),
        };
        let _ = writeln!(
            out,
            "Permits    {} configured{eff_suffix}, {} in shared pipe, {held} held, {free} available, {} builds waiting{fast_suffix}{link_suffix}",
            permits.minted,
            permits.in_pipe,
            permits
                .waiting
                .map_or_else(|| "unknown".into(), |n| n.to_string())
        );
    } else {
        let _ = writeln!(
            out,
            "Permits    {} configured, kernel lock counts unavailable",
            permits.minted
        );
    }
    if let Some(n) = permits.legacy_pipe_bytes {
        let _ = writeln!(out, "           legacy shared FIFO contains {n} bytes");
    }
    let (noted, reported) = (count("noted"), count("reported"));
    if noted + reported > 0 {
        let _ = writeln!(
            out,
            "Watching   {noted} file calls told of by the programs themselves, {reported} reported by the kernel"
        );
    }
    if count("queued") > 0 {
        let _ = writeln!(
            out,
            "Waiting    {} compiler waits across this cache, {:.1} s total ({:.0} ms per counted wait)",
            count("queued"),
            count("queued_ms") as f64 / 1000.0,
            count("queued_ms") as f64 / count("queued") as f64
        );
    }
    if count("load_throttled") > 0 {
        let lt = count("load_throttled");
        let lt_ms = count("load_throttled_ms");
        let _ = writeln!(
            out,
            "Load       {lt} compiler admissions yielded to host load/PSI, {:.1} s total ({:.0} ms avg)",
            lt_ms as f64 / 1000.0,
            lt_ms as f64 / lt as f64
        );
    }
    let coalesce_waits = count("coalesce_waits");
    if coalesce_waits > 0 {
        let coalesce_wait_ms = count("coalesce_wait_ms");
        let _ = writeln!(
            out,
            "Coalescing {coalesce_waits} waits on recipes.lock, {:.1} s total ({} hits)",
            coalesce_wait_ms as f64 / 1000.0,
            count("coalesced"),
        );
    }
    let _ = writeln!(
        out,
        "Results    {} stored, {} distinct files",
        stats.entries, stats.objects
    );
    let _ = writeln!(
        out,
        "Budget     {} charged of {} ({} object files, {} records and overhead)",
        mib(stats.stored_bytes),
        mib(stats.limit_bytes),
        mib(stats.object_stored_bytes),
        mib(stats.stored_bytes.saturating_sub(stats.object_stored_bytes))
    );
    if stats.artifact_bytes != stats.object_stored_bytes {
        let _ = writeln!(
            out,
            "           {} of distinct output content before cache packing",
            mib(stats.artifact_bytes)
        );
    }
    if let Some(sample) = &stats.disk_sample {
        let age = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .saturating_sub(sample.at_unix_seconds);
        let _ = writeln!(
            out,
            "Disk       {} object data, {} referenced ({}; sampled {age} s ago; includes data shared with targets)",
            mib(sample.object_data_bytes),
            mib(sample.referenced_bytes),
            sample.method
        );
    } else {
        let _ = writeln!(
            out,
            "Disk       object data not yet measured (jato stats --disk)"
        );
    }
    if let Some(free) = stats.filesystem_available_bytes {
        let _ = writeln!(out, "Filesystem {} available", mib(free));
    }
    if !stats.targets_incremental.is_empty() {
        let total_bytes: u64 = stats.targets_incremental.iter().map(|t| t.bytes).sum();
        let total_dirs: u64 = stats.targets_incremental.iter().map(|t| t.dirs).sum();
        let _ = writeln!(
            out,
            "Targets    {} incremental across {} target(s) ({} crate dirs)",
            mib(total_bytes),
            stats.targets_incremental.len(),
            total_dirs
        );
        for target in stats.targets_incremental.iter().take(5) {
            let _ = writeln!(
                out,
                "           {}  {} ({} dirs)",
                mib(target.bytes),
                target.path.escape_debug(),
                target.dirs
            );
        }
    }
    if stats.retired_dirs > 0 {
        let _ = writeln!(
            out,
            "Retired    {} old incremental dirs ({} reclaimable)",
            stats.retired_dirs,
            mib(stats.retired_bytes)
        );
    }
    let swept_dirs = count("incremental_swept_dirs");
    let swept_bytes = count("incremental_swept_bytes");
    if swept_dirs > 0 {
        let _ = writeln!(
            out,
            "Swept      {swept_dirs} old incremental dirs ({} reclaimed)",
            mib(swept_bytes)
        );
    } else if swept_bytes > 0 {
        let _ = writeln!(
            out,
            "Swept      {} reclaimed from old incremental dirs",
            mib(swept_bytes)
        );
    }
    let scratch_entries = count("scratch_swept_entries");
    if scratch_entries > 0 {
        let _ = writeln!(
            out,
            "Scratch    {scratch_entries} idle private-cache entries ({} of objects removed)",
            mib(count("scratch_swept_bytes"))
        );
    }
    if let Some(recent) = &stats.recent_storage {
        use std::collections::BTreeMap;
        let _ = writeln!(
            out,
            "New charges {} over the last {} s, by checkout and artifact (reporting writers)",
            mib(recent.admissions.iter().map(|r| r.bytes).sum()),
            recent
                .through_unix_seconds
                .saturating_sub(recent.since_unix_seconds)
        );
        let mut checkouts = BTreeMap::<&str, u64>::new();
        let mut kinds = BTreeMap::<(&str, &str), u64>::new();
        for row in &recent.admissions {
            *checkouts.entry(&row.checkout).or_default() += row.bytes;
            *kinds.entry((&row.producer, &row.artifact)).or_default() += row.bytes;
        }
        let mut checkouts: Vec<_> = checkouts.into_iter().collect();
        checkouts.sort_by_key(|(_, b)| std::cmp::Reverse(*b));
        for (checkout, bytes) in checkouts {
            let _ = writeln!(
                out,
                "           {}  {}",
                mib(bytes),
                checkout.escape_debug()
            );
        }
        for ((producer, artifact), bytes) in kinds {
            let _ = writeln!(out, "           {}  {producer} / {artifact}", mib(bytes));
        }
    }
    if let Some(targets) = &stats.targets_storage
        && !targets.is_empty()
    {
        let exclusive = targets
            .iter()
            .try_fold(0u64, |sum, t| Some(sum.saturating_add(t.exclusive_bytes?)));
        let total = targets
            .iter()
            .map(|t| t.total_bytes)
            .fold(0, u64::saturating_add);
        let amount = |bytes: Option<u64>| bytes.map(mib).unwrap_or_else(|| "unknown".into());
        let _ = writeln!(
            out,
            "Target disk {} exclusive, {} total across {} target(s)",
            amount(exclusive),
            mib(total),
            targets.len()
        );
        for t in targets {
            let _ = writeln!(
                out,
                "           {:>10} excl / {:>10} total ({:>10} shared, {})  {}",
                amount(t.exclusive_bytes),
                mib(t.total_bytes),
                amount(t.shared_bytes),
                t.method,
                t.path.escape_debug()
            );
        }
    }
    if stats.memory_bytes > 0 {
        let _ = writeln!(
            out,
            "Memory     {} budget ({} uncompressed hot objects in page cache)",
            mib(stats.memory_bytes),
            mib(stats.hot_bytes)
        );
    }
    if let Some(attic) = &stats.attic {
        let _ = writeln!(
            out,
            "Attic      {} ({} taken back, {} put there, {} of {})",
            attic.directory.display(),
            count("attic_hit"),
            count("attic_stored"),
            attic.stored_bytes.map_or_else(|| "not counted".into(), mib),
            mib(attic.limit_bytes)
        );
    }
    if count("debug_leftovers") != 0 {
        let _ = writeln!(
            out,
            "Leftovers  {} files of debugging information that nothing named any more taken out of target directories ({})",
            count("debug_leftovers"),
            mib(count("debug_leftovers_bytes"))
        );
    }
    if count("programs_packed") != 0 {
        let _ = writeln!(
            out,
            "Programs   {} large programs compressed in their place in target directories ({})",
            count("programs_packed"),
            mib(count("programs_packed_bytes"))
        );
    }
    if let Some(remote) = &stats.remote {
        let _ = writeln!(
            out,
            "Remote     {remote} ({} pulled, {} pushed)",
            count("remote_hit"),
            count("remote_push")
        );
    }
    let _ = writeln!(
        out,
        "Index      {}, {} file digests remembered",
        mib(stats.database_bytes),
        stats.remembered_files
    );
    if stats.damaged_indexes > 0 {
        let _ = writeln!(
            out,
            "Damaged    {} {} put aside ({})",
            stats.damaged_indexes,
            if stats.damaged_indexes == 1 {
                "index"
            } else {
                "indexes"
            },
            mib(stats.damaged_index_bytes),
        );
    }
    let reopened = count("index_opened_again");
    if reopened > 0 {
        let _ = writeln!(
            out,
            "Reopened   {reopened} {} for a lock file without mutexes",
            if reopened == 1 { "time" } else { "times" },
        );
    }
    if stats.plan_bytes > 0 {
        let _ = writeln!(
            out,
            "Plans      {} of the index, room for {}{}",
            mib(stats.plan_bytes),
            mib(stats.plan_room),
            if stats.plans_seen || stats.plan_bytes <= stats.plan_room {
                ""
            } else {
                ", none taken away until all were looked at once"
            }
        );
    }
    if count("index_writes") > 0 {
        let _ = writeln!(
            out,
            "Writers    {} commits, {} ms waiting, {} ms holding the index ({} waits and {} holds of at least 1 s)",
            count("index_writes"),
            count("index_wait_us") / 1000,
            count("index_held_us") / 1000,
            count("index_long_waits"),
            count("index_long_holds"),
        );
    }
    let joined = count("index_publish_joined");
    let retry = count("index_publish_retry");
    if joined > 0 || retry > 0 {
        let _ = writeln!(
            out,
            "Grouped    {joined} publications joined another writer's commit, {retry} retried separately"
        );
    }
    let joined = count("index_plan_joined");
    let retry = count("index_plan_retry");
    if joined > 0 || retry > 0 {
        let _ = writeln!(
            out,
            "Plans      {joined} plan updates shared a publication, {retry} retried"
        );
    }
    if count("index_unlinks") > 0 {
        let _ = writeln!(
            out,
            "Removal    {} files attempted, {} ms under the writer, {} files in {} ms after handoff, {} ms closing after release",
            count("index_unlinks"),
            count("index_unlink_us") / 1000,
            count("index_deferred_unlinks"),
            count("index_deferred_unlink_us") / 1000,
            count("index_close_us") / 1000,
        );
    }
    if count("index_room_unlinks") > 0 {
        let _ = writeln!(
            out,
            "           of those, {} files in {} ms to make room while Cargo ran",
            count("index_room_unlinks"),
            count("index_room_unlink_us") / 1000,
        );
    }
    if count("index_evict_rows") > 0 || count("index_evict_deferred") > 0 {
        let _ = writeln!(
            out,
            "Eviction   {} candidates scored, {} extra in {} extended scans ({} resumed), {} evicted from those extra candidates, {} optional batches deferred",
            count("index_evict_rows"),
            count("index_evict_extra_rows"),
            count("index_evict_extended"),
            count("index_evict_resumed"),
            count("index_evict_extra_entries"),
            count("index_evict_deferred"),
        );
    }
    if count("index_syncs") > 0 {
        let _ = writeln!(
            out,
            "Sync       {} attempts, {} forced, {} failed, {} by time, {} by commit count, {} retries, {} on a worker, {} with the pages written out ahead by a writer that held nothing",
            count("index_syncs"),
            count("index_forced_syncs"),
            count("index_sync_failures"),
            count("index_elapsed_syncs"),
            count("index_commit_syncs"),
            count("index_sync_retries"),
            count("index_worker_syncs"),
            count("index_flushes"),
        );
    }
    const SHOWN: &[&str] = &[
        "index_flushes",
        "index_syncs",
        "index_forced_syncs",
        "index_sync_failures",
        "index_elapsed_syncs",
        "index_commit_syncs",
        "index_sync_retries",
        "index_worker_syncs",
        "index_writes",
        "index_wait_us",
        "index_held_us",
        "index_begin_us",
        "index_claim_us",
        "index_check_us",
        "index_insert_us",
        "index_link_us",
        "index_storage_us",
        "index_trim_us",
        "index_unlinks",
        "index_unlink_us",
        "index_deferred_unlinks",
        "index_deferred_unlink_us",
        "index_room_unlinks",
        "index_room_unlink_us",
        "index_close_us",
        "index_commit_us",
        "index_sync_us",
        "index_publish_us",
        "index_publish_joined",
        "index_publish_retry",
        "index_plan_joined",
        "index_plan_retry",
        "index_evict_rows",
        "index_evict_extra_rows",
        "index_evict_extended",
        "index_evict_resumed",
        "index_evict_deferred",
        "index_evict_extra_entries",
        "index_long_waits",
        "index_long_holds",
        "scratch_swept_entries",
        "scratch_swept_bytes",
        "hit",
        "miss",
        "uncacheable",
        "saved_ms",
        "stored",
        "continued",
        "queued",
        "queued_ms",
        "build_hit",
        "build_miss",
        "build_stored",
        "build_left_to_cargo",
        "left_to_cargo_edit_window",
        "left_to_cargo_busy",
        "left_to_cargo_no_prior",
        "left_to_cargo_diverged",
        "left_to_cargo_non_compiler",
        "left_to_cargo_evicted",
        "left_to_cargo_unreadable",
        "left_to_cargo_no_parts",
        "left_to_cargo_pinned",
        "left_to_cargo_locked",
        "left_to_cargo_disabled",
        "left_to_cargo_other",
        "build_near",
        "build_seeded",
        "build_continued",
        "build_kept_here",
        "kept_record_used",
        "tool_hit",
        "tool_miss",
        "tool_stored",
        "tool_uncacheable",
        "script_hit",
        "script_miss",
        "script_stored",
        "script_uncacheable",
        "test_hit",
        "test_miss",
        "test_stored",
        "test_uncacheable",
        "remote_hit",
        "remote_push",
        "incremental_swept_dirs",
        "incremental_swept_bytes",
        "load_throttled",
        "load_throttled_ms",
        "direct_test_direct",
        "direct_test_clean",
        "direct_test_unit_hit",
        "direct_test_pipelined",
        "direct_test_cargo",
        "dt_fb_no_binding",
        "dt_fb_no_plan",
        "dt_fb_upstream_plan",
        "dt_fb_guard",
        "dt_fb_build_script",
        "dt_fb_proc_macro",
        "dt_fb_missing_cas",
        "dt_fb_rustc_extern",
        "dt_fb_rustc_inc",
        "dt_fb_rustc_failed",
        "dt_fb_other",
        "evicted_reasked_1h",
        "build_evicted_reasked_1h",
        "unverified_ws_dep_fallback",
    ];
    for (name, value) in &stats.counters {
        if *value > 0
            && !SHOWN.contains(&name.as_str())
            && !stamps::TestFallback::ALL
                .iter()
                .any(|reason| reason.names().1 == name)
        {
            let _ = writeln!(out, "{name:<18} {value}");
        }
    }
    out
}

fn command_help(name: &str) -> Result<i32> {
    use std::fmt::Write;
    let prefix = format!("  jato {name} ");
    let mut out = String::new();
    for line in COMMANDS.lines().take_while(|line| *line != "Examples") {
        if line.starts_with(&prefix) {
            let _ = writeln!(out, "{line}");
        }
    }
    anyhow::ensure!(!out.is_empty(), "unknown command {name:?}. Run jato help commands");
    say(&format!("Usage\n{out}"))
}

fn run() -> Result<i32> {
    let mut args: Vec<_> = env::args_os().skip(1).collect();
    let mut options = CargoOptions::default();
    let dev = args.first().is_some_and(|a| a == "dev");
    if dev {
        let mut flags = true;
        options.dev = true;
        args.retain(|word| {
            if word == "--" {
                flags = false;
            }
            if flags && word == "--cargo-profile" {
                options.dev = false;
                return false;
            }
            true
        });
    }
    let mut args = &args[..];
    if dev {
        args = &args[1..];
        if matches!(
            args.first().and_then(|a| a.to_str()),
            Some("-h" | "--help" | "help")
        ) {
            return say(dev::HELP);
        }
        let build = dev::default_build(args);
        let words = build.as_deref().unwrap_or(args);
        let command = words
            .strip_prefix(&[OsString::from("cargo")])
            .unwrap_or(words);
        if dev::isolated(command) {
            let share = env::var_os("JATO_MOUNT").is_none_or(|v| v != "0");
            configure_managed();
            return managed::development(command, options, share);
        }
        if build.is_some() {
            return cargo(words, options);
        }
    }
    #[cfg(target_os = "linux")]
    if args.first().is_some_and(|a| a == "__diag-learn")
        && let Some(names) = args.get(1).and_then(|s| s.to_str())
        && args.get(2).is_some_and(|s| s == "__diag-cargo")
        && matches!(
            args.get(4).and_then(|s| s.to_str()),
            Some("check" | "clippy")
        )
    {
        session::request_plan_observations(names);
        args = &args[2..];
    }
    #[cfg(target_os = "linux")]
    if args.first().is_some_and(|a| a == "__diag-cargo")
        && let Some(decision) = args.get(1).and_then(|s| s.to_str())
        && matches!(
            args.get(2).and_then(|s| s.to_str()),
            Some("check" | "clippy" | "__diag-retry")
        )
    {
        why::join_diagnostic(decision);
        args = &args[2..];
    }
    let first = args.first().map(OsString::as_os_str);
    let verb = first.and_then(OsStr::to_str);
    if verb == Some("help") && args.len() > 1 {
        anyhow::ensure!(args.len() == 2, "usage: jato help [COMMAND | commands | env]");
        let topic = args[1].to_str().context("expected a command name")?;
        match topic {
            "dev" => return say(dev::HELP),
            "managed" => return say(managed::HELP),
            "commands" => return say(COMMANDS),
            "env" => return say(ENV_HELP),
            "cargo" => return command::passthrough(native_cargo(&["--help".into()], options)?),
            verb if managed::supports(verb) => {
                return command::passthrough(native_cargo(&[verb.into(), "--help".into()], options)?);
            }
            _ => return command_help(topic),
        }
    }
    if let Some(name @ ("limit" | "memory" | "remote" | "attic" | "gc" | "sweep" | "why" | "stats")) = verb
        && args.iter().skip(1).take_while(|a| *a != "--").any(|a| a == "--help" || a == "-h")
    {
        return command_help(name);
    }
    if matches!(verb, Some("diag" | "def" | "refs" | "hover" | "symbols")) {
        install_lock::enter()?;
    }
    match verb {
        Some("--version" | "-V") => {
            return say(concat!("jato ", env!("CARGO_PKG_VERSION"), "\n"));
        }
        Some("--help" | "-h" | "help") => return say(HELP),
        Some("check" | "build" | "test" | "bench" | "run" | "clippy") => {
            return cargo(args, options);
        }
        #[cfg(target_os = "linux")]
        Some("__diag-retry")
            if matches!(
                args.get(2).and_then(|s| s.to_str()),
                Some("check" | "clippy")
            ) =>
        {
            install_lock::enter()?;
            return session::retry_diagnostic(
                cargo_command(&args[2..], options)?,
                std::path::Path::new(&args[1]),
            );
        }
        Some("managed") => return managed::run(&args[1..], options),
        Some("watch") => return watch::run(&args[1..], options),
        Some("rust-analyzer") => return ra::main(&args[1..]),
        Some("diag") => return diag::cli_diag(&args[1..]),
        Some("def") => return ra::cli_def(&args[1..]),
        Some("refs") => return ra::cli_refs(&args[1..]),
        Some("hover") => return ra::cli_hover(&args[1..]),
        Some("symbols") => return ra::cli_symbols(&args[1..]),
        Some("cargo") => return cargo(&args[1..], options),
        // Started by this program to see a command's stragglers out.
        Some("__answer") if args.len() == 2 => {
            let fd = args[1].to_str().and_then(|s| s.parse().ok());
            return Ok(observe::answer(fd.context("bad descriptor")?));
        }
        // Started by Cargo via CARGO_TARGET_<TRIPLE>_RUNNER for test caching.
        Some("__test") if args.len() >= 2 => {
            return tests_cache::runner(&args[1..]);
        }
        // Started by libjato_script.so for observed build-script caching.
        Some("__script") if args.len() >= 2 => {
            return scripts_cache::runner(&args[1..]);
        }
        Some("stats") => return stats_command(&args[1..]),
        Some("why") if args.len() > 1 => {
            use std::os::unix::ffi::OsStrExt;
            let ago = match &args[1..] {
                [flag, n] if flag == "--ago" => n.to_str(),
                [flag] => flag.to_str().and_then(|s| s.strip_prefix("--ago=")),
                _ => None,
            };
            if let Some(n) = ago {
                let ago = n
                    .parse::<usize>()
                    .ok()
                    .filter(|&n| n <= why::OLDER)
                    .context("jato why --ago takes a number from 0 to 7")?;
                return match why::last(&cache_dir()?, ago) {
                    Some(report) => say(&report),
                    None => say("No retained Jato report for that command here.\n"),
                };
            }
            let target = match &args[1..] {
                [flag, dir] if flag == "--target-dir" => Some(dir.as_os_str()),
                [flag] => flag
                    .as_bytes()
                    .strip_prefix(b"--target-dir=")
                    .map(OsStr::from_bytes),
                _ => None,
            };
            let target = Path::new(
                target
                    .filter(|s| !s.is_empty())
                    .context("usage: jato why [--ago N | --target-dir DIR]")?,
            );
            return match why::for_target(&cache_dir()?, target)? {
                Some(report) => say(&report),
                None => say(&format!(
                    "No retained Jato build report for {}.\n",
                    target.display()
                )),
            };
        }
        Some("why") => {
            let store = Store::open()?;
            let notes = store.build_notes()?;
            let mut out = String::new();
            use std::fmt::Write;
            let _ = writeln!(out, "Cache: {}", store.dir.display());
            if let Some(last) = why::last(&store.dir, 0) {
                out.push_str(&last);
                out.push_str("\nCache-wide build history\n");
            }
            match &notes.unrecorded {
                Some((ago, why)) => {
                    let _ = writeln!(out, "Last build not recorded ({ago} s ago): {why}");
                }
                None => {
                    let _ = writeln!(out, "No unrecorded build reported.");
                }
            }
            if let Some((ago, why)) = &notes.only_there {
                let _ = writeln!(
                    out,
                    "Last recorded build requires pre-existing target files ({ago} s ago): {why}"
                );
            }
            return say(&out);
        }
        Some("memory") if args.len() <= 2 => {
            let mut store = Store::open()?;
            let size = match args.get(1) {
                None => store.memory_budget()?,
                Some(arg) if arg == "--unset" || arg == "0" => store.set_memory_budget(None)?,
                Some(arg) => store.set_memory_budget(Some(parse_size(
                    arg.to_str().context("size must be UTF-8")?,
                )?))?,
            };
            println!("{size} bytes");
        }
        Some("limit") if args.len() <= 2 => {
            let mut store = Store::open()?;
            let size = match args.get(1) {
                None => store.budget()?,
                Some(arg) if arg == "--unset" => store.set_budget(None)?,
                Some(arg) => store.set_budget(Some(parse_size(
                    arg.to_str().context("size must be UTF-8")?,
                )?))?,
            };
            println!("{size} bytes");
        }
        Some("remote") if args.len() <= 2 => {
            anyhow::ensure!(args.get(1).is_none_or(|a| a == "--unset" || !a.as_encoded_bytes().starts_with(b"-")), "usage: jato remote [URL | --unset]");
            let mut store = Store::open()?;
            let url = match args.get(1) {
                None => store.remote_url()?,
                Some(arg) if arg == "--unset" => store.set_remote_url(None)?,
                Some(arg) => {
                    store.set_remote_url(Some(arg.to_str().context("remote URL must be UTF-8")?))?
                }
            };
            match url {
                Some(url) => println!("{url}"),
                None => println!("none"),
            }
        }
        Some("attic") if args.len() <= 3 => {
            if let Some(arg) = args.get(1) {
                anyhow::ensure!(
                    (!arg.is_empty() && !arg.as_encoded_bytes().starts_with(b"-"))
                        || (args.len() == 2 && (arg == "--fill" || arg == "--unset")),
                    "usage: jato attic [DIR [SIZE] | --fill | --unset]"
                );
            }
            let mut store = Store::open()?;
            match args.get(1) {
                None => (),
                Some(arg) if arg == "--unset" && args.len() == 2 => store.set_attic(None)?,
                Some(arg) if arg == "--fill" && args.len() == 2 => {
                    let tally = attic::fill(&mut store)?;
                    println!(
                        "looked at {} results, copied {} of them in {} bytes, removed {} files",
                        tally.seen, tally.results, tally.bytes, tally.removed
                    );
                }
                Some(arg) => {
                    let dir = std::path::absolute(arg)?;
                    let dir = dir.to_str().context("directory must be UTF-8")?;
                    let size = args
                        .get(2)
                        .map(|arg| parse_size(arg.to_str().context("size must be UTF-8")?))
                        .transpose()?;
                    store.set_attic(Some((dir, size)))?;
                }
            }
            match store.attic() {
                Some(attic) => println!(
                    "{} ({} of {} bytes)",
                    attic.directory().display(),
                    attic.size().unwrap_or(0),
                    attic.most()
                ),
                None => println!("none"),
            }
        }
        Some("sweep") => {
            let mut dry_run = false;
            let mut json = false;
            let mut targets = sweep::SweepTargets::default();
            let mut flags = args[1..].iter();
            while let Some(flag) = flags.next() {
                match flag.to_str() {
                    Some("--dry-run") => dry_run = true,
                    Some("--json") => json = true,
                    Some(option @ ("--only-target" | "--exclude-target")) => {
                        let dir = flags
                            .next()
                            .filter(|d| !d.is_empty() && !d.as_encoded_bytes().starts_with(b"-"))
                            .with_context(|| format!("{option} needs a directory"))?;
                        let dir = Path::new(dir);
                        let canonical = dir.canonicalize().with_context(|| {
                            format!("resolving {option} directory {}", dir.display())
                        })?;
                        anyhow::ensure!(
                            canonical.is_dir(),
                            "expected a directory at {}",
                            dir.display()
                        );
                        targets.add(canonical, option == "--only-target")?;
                    }
                    _ => bail!(
                        "usage: jato sweep [--dry-run] [--json] [--only-target DIR | --exclude-target DIR]..."
                    ),
                }
            }
            let mut store = Store::open()?;
            let report = sweep::sweep_tracked_targets(&mut store, dry_run, &targets)?;
            if json {
                return say(&format!("{}\n", serde_json::to_string_pretty(&report)?));
            }
            let mut out = String::new();
            use std::fmt::Write;
            let busy_count = report.targets.iter().filter(|t| t.skipped_busy).count();
            let active_count = report.targets.iter().filter(|t| t.dirs > 0).count();
            let verb = if dry_run { "Sweep dry-run" } else { "Swept" };
            let excl_part = match report.total_exclusive_bytes {
                Some(excl) => format!(", {} exclusive", mib(excl)),
                None => String::new(),
            };
            let _ = writeln!(
                out,
                "{verb}: {} dirs, {} logical{excl_part} across {active_count} of {} target(s) ({busy_count} busy skipped)",
                report.total_dirs,
                mib(report.total_logical_bytes),
                report.targets.len()
            );
            #[cfg(target_os = "linux")]
            for cache in &report.scratch_caches {
                let _ = writeln!(
                    out,
                    "  {} scratch objects in {} entries at {}",
                    mib(cache.object_bytes),
                    cache.entries,
                    cache.path.escape_debug()
                );
            }
            for t in &report.targets {
                if t.skipped_excluded {
                    let _ = writeln!(
                        out,
                        "  [excluded]                              {}",
                        t.path.escape_debug()
                    );
                } else if t.skipped_busy {
                    let _ = writeln!(
                        out,
                        "  [busy]                                  {}",
                        t.path.escape_debug()
                    );
                } else if t.dirs > 0 || t.skipped_locked_dirs > 0 {
                    let excl = match t.exclusive_bytes {
                        Some(b) => format!("{:>10} excl", mib(b)),
                        None => "       n/a excl".to_owned(),
                    };
                    let locked = if t.skipped_locked_dirs > 0 {
                        format!(" ({} locked skipped)", t.skipped_locked_dirs)
                    } else {
                        String::new()
                    };
                    let _ = writeln!(
                        out,
                        "  {excl} / {:>10} log  {:>4} dirs  {}{locked}",
                        mib(t.logical_bytes),
                        t.dirs,
                        t.path.escape_debug()
                    );
                }
            }
            return say(&out);
        }
        Some("gc") if args.len() <= 2 => {
            let limit = args
                .get(1)
                .map(|a| parse_size(a.to_str().context("size must be UTF-8")?))
                .transpose()?;
            let report = Store::open()?.prune(limit)?;
            println!("Evicted {} results", report.evicted);
            if report.earlier_bytes > 0 {
                println!(
                    "Removed {} left by earlier versions of Jato",
                    mib(report.earlier_bytes)
                );
            }
            if report.damaged_bytes > 0 {
                println!(
                    "Removed {} of damaged indexes put aside",
                    mib(report.damaged_bytes)
                );
            }
            if report.stamps_removed > 0 {
                println!(
                    "Pruned {} old remembered file digests",
                    report.stamps_removed
                );
            }
            if report.ra_sweep.removed_dirs > 0 || report.ra_sweep.targets_removed > 0 {
                println!(
                    "Reclaimed {} from rust-analyzer targets ({} targets, {} incremental dirs)",
                    mib(report.ra_sweep.reclaimed_bytes),
                    report.ra_sweep.targets_removed,
                    report.ra_sweep.removed_dirs
                );
            }
        }
        None => return say(HELP),
        // Cargo runs its compiler wrapper as `jato <compiler> <arguments>`,
        // and with a wrapper for the workspace's crates that one comes
        // first: `jato <wrapper> <compiler> <arguments>`. Cargo's settings
        // can give either by its name alone, and then nothing but the
        // call says what it is: Cargo asks for the compiler's version and
        // its targets without a variable of its own.
        _ if first.is_some_and(|driver| {
            Path::new(driver).components().count() > 1
                || driver == "rustc"
                || env::var_os("RUSTC_WORKSPACE_WRAPPER").as_deref() == Some(driver)
                || env::var_os("RUSTC").as_deref() == Some(driver)
                || args[1..].iter().any(|a| a == "--crate-name")
                || (args.len() > 2
                    && (args[2] == "-vV"
                        || Path::new(&args[1]).file_name() == Some(OsStr::new("rustc"))))
                || (env::var_os("CARGO").is_some()
                    && args[1..].iter().any(|a| {
                        a == "-vV"
                            || a == "--crate-name"
                            || a == "--print"
                            || a.as_encoded_bytes().starts_with(b"--print=")
                            || Path::new(a).file_name() == Some(OsStr::new("rustc"))
                    }))
        }) =>
        {
            return command::wrap(first.unwrap(), &args[1..]);
        }
        _ => bail!("unknown command or arguments. Run jato --help"),
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_compiler_named_behind_a_launcher_is_named_alone() {
        assert_eq!(behind_launcher("kache cc"), Some("cc"));
        assert_eq!(
            behind_launcher("/usr/bin/ccache  gcc -m64"),
            Some("gcc -m64")
        );
        assert_eq!(behind_launcher("cc"), None);
        assert_eq!(behind_launcher("kache"), None);
        assert_eq!(behind_launcher("clang --target=x"), None);
        for name in [
            "CC",
            "CXX",
            "HOST_CC",
            "TARGET_CXX",
            "CC_x86_64-unknown-linux-gnu",
        ] {
            assert!(names_c_compiler(name), "{name}");
        }
        for name in ["CCACHE_DIR", "CXXFLAGS", "RUSTC", "HOST_CCX", "ACC"] {
            assert!(!names_c_compiler(name), "{name}");
        }
    }

    fn words(text: &str) -> Vec<OsString> {
        text.split(' ').map(OsString::from).collect()
    }

    #[test]
    fn the_build_behind_a_test_or_a_program_is_asked_for_alone() {
        let build = |text: &str| {
            let args = words(text);
            let at = subcommand(&args).unwrap().0;
            build_only(&args, at).map(|b| {
                b.iter()
                    .map(|a| a.to_str().unwrap())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
        };
        let is = |text: &str| Some(text.to_owned());
        assert_eq!(build("test"), is("test --no-run"));
        assert_eq!(
            build("test --workspace --no-fail-fast"),
            is("test --workspace --no-run")
        );
        assert_eq!(
            build("test -p leaf parses_ --release -- --nocapture x"),
            is("test -p leaf --release --no-run")
        );
        assert_eq!(build("+nightly t -j4 name"), is("+nightly t -j4 --no-run"));
        assert_eq!(
            build("bench --bench speed"),
            is("bench --bench speed --no-run")
        );
        assert_eq!(
            build("run --bin app --features=a,b one --two -- three"),
            is("build --bin app --features=a,b")
        );
        assert_eq!(build("r -q"), is("build -q"));
        // A word after an option this does not know may be its value.
        assert_eq!(
            build("test --strange word name"),
            is("test --strange word --no-run")
        );
        // Documentation tests restore/build the library ahead of Cargo;
        // a command Cargo rejects is left alone.
        assert_eq!(build("test --doc"), is("build --lib"));
        assert_eq!(
            build("test --doc -p leaf doc_name"),
            is("build -p leaf --lib")
        );
        assert_eq!(build("test one two"), None);
        assert_eq!(build("test -p"), None);
    }

    #[test]
    fn resolve_cargo_guards_against_recursive_jato_invocation() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin_a = dir.path().join("bin-a");
        let bin_b = dir.path().join("bin-b");
        std::fs::create_dir_all(&bin_a).unwrap();
        std::fs::create_dir_all(&bin_b).unwrap();
        let fake_jato = bin_a.join("jato");
        let fake_cargo = bin_b.join("cargo");
        let symlink_to_jato = bin_a.join("my-wrapper");
        for file in [&fake_jato, &fake_cargo] {
            std::fs::write(file, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::os::unix::fs::symlink(&fake_jato, &symlink_to_jato).unwrap();
        let path_normal = env::join_paths([&bin_a, &bin_b]).unwrap();

        // Unset CARGO with real cargo first on PATH keeps bare "cargo".
        assert_eq!(
            resolve_cargo(None, Some(&path_normal), Some(&fake_jato)).unwrap(),
            (OsString::from("cargo"), false)
        );
        // Explicit custom non-jato CARGO is preserved untouched.
        assert_eq!(
            resolve_cargo(
                Some(fake_cargo.as_os_str()),
                Some(&path_normal),
                Some(&fake_jato)
            )
            .unwrap(),
            (fake_cargo.clone().into_os_string(), false)
        );
        // Poisoned CARGO pointing to jato (by path, bare name, or symlink) falls back to real cargo and unsets CARGO.
        for poisoned in [
            fake_jato.as_os_str(),
            OsStr::new("jato"),
            symlink_to_jato.as_os_str(),
            OsStr::new("my-wrapper"),
        ] {
            assert_eq!(
                resolve_cargo(Some(poisoned), Some(&path_normal), Some(&fake_jato)).unwrap(),
                (OsString::from("cargo"), true),
                "poisoned={poisoned:?}"
            );
        }
        // If `cargo` earlier on PATH is itself symlinked to jato, skip it and pick the real cargo further down PATH.
        let cargo_shim = bin_a.join("cargo");
        std::os::unix::fs::symlink(&fake_jato, &cargo_shim).unwrap();
        assert_eq!(
            resolve_cargo(None, Some(&path_normal), Some(&fake_jato)).unwrap(),
            (fake_cargo.clone().into_os_string(), false)
        );
        assert_eq!(
            resolve_cargo(
                Some(fake_jato.as_os_str()),
                Some(&path_normal),
                Some(&fake_jato)
            )
            .unwrap(),
            (fake_cargo.into_os_string(), true)
        );
        // When no real cargo exists anywhere on PATH, fail cleanly instead of self-exec looping.
        let path_only_jato = env::join_paths([&bin_a]).unwrap();
        assert!(
            resolve_cargo(
                Some(fake_jato.as_os_str()),
                Some(&path_only_jato),
                Some(&fake_jato)
            )
            .is_err()
        );
        assert!(resolve_cargo(None, Some(&path_only_jato), Some(&fake_jato)).is_err());
    }

    #[test]
    fn build_only_preserves_the_requested_quiet_flags() {
        let os = |list: &[&str]| -> Vec<OsString> { list.iter().map(OsString::from).collect() };
        for (args, at, expected) in [
            (
                os(&["run", "-q", "-p", "srv", "--", "migrate"]),
                0,
                os(&["build", "-q", "-p", "srv"]),
            ),
            (
                os(&["run", "-p", "srv", "--", "serve"]),
                0,
                os(&["build", "-p", "srv"]),
            ),
            (
                os(&["--quiet", "r", "-p", "srv", "--", "migrate"]),
                1,
                os(&["--quiet", "build", "-p", "srv"]),
            ),
        ] {
            assert_eq!(build_only(&args, at), Some(expected));
        }
    }
}
