//! Run a command, or reuse the result of an earlier run.
//!
//! Nothing here knows what a command computes. A result is the files the
//! command wrote and what it printed, and it may stand in for a later run of
//! the same command line when everything the earlier run looked at is as it
//! was. What it looked at is observed, not inferred from its arguments.
use crate::cas::{RecordIndex, Staged, Store, TestSelection, UpdateScope};
use crate::facts::{Facts, keyed};
use crate::manifest::{
    CompilerChange, Difference, Encoding, Env, Here, Input, Manifest, Output, Part, Place, Script,
    Stale, State, Told, Walk, path_dirs, which,
};
use crate::observe::{self, Kind, Report, Stamp};
use crate::roots::{self, Roots, Surroundings};
use crate::scan::Digest;
use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// Readable at exit even if the child finished before the first poll.
/// Older kernels and restricted processes can still use try_wait.
#[cfg(target_os = "linux")]
pub(crate) fn child_exit_fd(child: &std::process::Child) -> Option<std::os::fd::OwnedFd> {
    use std::os::fd::{FromRawFd, OwnedFd, RawFd};
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id(), 0u32) } as RawFd;
    (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Recalculate the remaining timeout on a signal, rounding up to a millisecond.
pub(crate) fn poll_until(
    fds: &mut [libc::pollfd],
    deadline: Option<Instant>,
) -> std::io::Result<()> {
    loop {
        let millis = deadline.map_or(-1, |d| {
            d.saturating_duration_since(Instant::now())
                .as_nanos()
                .div_ceil(1_000_000)
                .min(i32::MAX as u128) as i32
        });
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, millis) };
        if ready >= 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

pub(crate) fn shared_library(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext == "so" || ext == "dylib")
}

/// An earlier command can supply the starting build by its own recipe
/// in the target list. Retire that list whenever whole records change.
/// A compiler that lost a scratch directory race depends on the
/// compiler that created and removed it in the same build.
/// What Cargo keeps of a unit stays with what the unit's compiler wrote:
/// records from before v50 can hold the one without the other.
/// What a build script's own Cargo only asked about in the workspace is
/// no input of the script, which runs again for what that Cargo compiled,
/// and a record says what a script started: records from before v51 name
/// those files as the script's and say nothing of what it ran.
/// Before v52 a script could read another script's output and carry
/// its answer into a smaller build without that file.
/// Before v53 Make rules could name the compiler's private target.
/// Before v54 a compiler could read a default from Cargo and the
/// build would not depend on the caller leaving the variable unset.
/// Before v55 a test could restore the workspace's public library
/// copies or a Make rule for a library it did not publish.
/// Before v56 a directory made for a compiler's outputs could lose a
/// listing a later compiler used, even one made by a procedural macro.
/// From v59 a compiler can list a directory supplied by a script.
/// Keep its initial condition, including any files the script read
/// before replacing them, separate from the later compiler listing.
/// From v61 a record says what its command line said of the packages
/// Cargo makes primary, and what each compiler that saw the selection
/// was told. Another command that says the same keeps those compilers.
macro_rules! whole_build_version {
    () => {
        "v61"
    };
}

const EPOCH: &str = if cfg!(target_arch = "aarch64") {
    concat!(
        "jato whole build ",
        whole_build_version!(),
        " arm64 open flags"
    )
} else {
    concat!("jato whole build ", whole_build_version!())
};
/// Earlier Clippy recipes could answer a primary package from a
/// dependency-only run. Leave other build and unit epochs intact.
const CLIPPY_EPOCH: &[u8] = b"jato clippy primary package v1";
// A build recorded in a shared target may rely on an old compiler
// output with no corresponding source observations.
const MIXED_TARGET_EPOCH: &[u8] = b"jato verified shared target v1";
// Direct compiler caches also depend on the distinction between raw and placed inputs.
pub(crate) const DIRECT_PACKAGE_EPOCH: &[u8] = b"direct compiler package role v15";
// Cargo options such as --profile dev and --profile test can share a
// directory without selecting the same executable.
// Bind the selected package layout, upstream manifests, workspace
// discovery and the binary files that Cargo selected for this test.
// Bindings also say when a launch needs the complete build diagnostics.
pub(crate) const DIRECT_TEST_BINDING_EPOCH: &str = "jato direct_test binding v21";
// The compiler's private environment is not the runtime environment.
// Bind each launch to its verified build and its loader environment.
pub(crate) const EXEC_ENV_EPOCH: &str = "jato ready exec v10";
// Relearn the compiler's location checks in every kind of direct plan.
pub(crate) const SUPPLIED_ENV_EPOCH: u32 = 74;
// A checksummed selection summary precedes the same compressed plan.
// Existing plans remain readable with a full decode.
pub(crate) const BUILD_PLAN_EPOCH: &[u8; 4] = b"JBP2";
// Only the compressed body changes. JTB1 keeps the sources in JSON,
// JTB2 stores them alongside the other compact input lists.
pub(crate) const TEST_PLAN_BODY_EPOCH: &[u8; 4] = b"JTB2";
pub(crate) const LEGACY_TEST_PLAN_BODY_EPOCH: &[u8; 4] = b"JTB1";
// Only CheckPlans requiring live caller overrides use this epoch.
pub(crate) const DIAG_OVERRIDE_EPOCH: u32 = 75;
// Check-only integration binaries can have non-path compiler values.
pub(crate) const DIAG_INTEGRATION_EPOCH: u32 = 76;
// Keep Cargo’s unused dependency reporting mode with the compiler arguments.
pub(crate) const DIAG_EXTERN_EPOCH: u32 = 77;
// Direct compiler plans include the manifest at each declared path
// even when the dependency has changed its library name.
pub(crate) const DISCOVERY_EPOCH: &str = "jato workspace discovery v5";
/// Include the caller's Cargo configuration search through Cargo home.
pub(crate) const DIAG_ENV_EPOCH: &str = "jato diagnostic Cargo environment v4";
/// Keep ordinary files with a matching crate stem separate from the
/// compiler metadata substituted for an upstream dependency.
pub(crate) const DIAG_RESULT_EPOCH: u32 = 18;
/// Substitute only upstream crate artifacts in a direct test fingerprint.
/// Store rendered warnings with ANSI styling, without rustc’s trailing count.
pub(crate) const DIRECT_UNIT_EPOCH: u32 = 19;
/// Observed Cargo membership and targets for direct diagnostics.
pub(crate) const DIAG_INVENTORY_EPOCH: &str = "jato diagnostic inventory v9";
/// A plan can only answer diagnostics in the same Cargo feature context.
pub(crate) const DIAG_SELECTION_EPOCH: &str = "jato diagnostic selection v2";
pub(crate) const DIAG_PLAN_MAGIC: &[u8; 4] = b"JCP3";
// Linked plans also record whether rustc rendered diagnostics.
pub(crate) const TEST_PLAN_EPOCH: u32 = 80;
pub(crate) const TEST_OVERRIDE_EPOCH: u32 = 81;
// A linked test plan must retain Cargo's unused dependency reporting mode.
pub(crate) const TEST_EXTERN_EPOCH: u32 = 82;
// Only bindings requiring live overrides use this format.
pub(crate) const BINDING_OVERRIDE_EPOCH: u32 = 9;
// Execution records include the observed toolchain library directory
// and distinguish a rustup launch from a standalone Cargo.
pub(crate) const EXEC_OVERRIDE_EPOCH: &[u8; 4] = b"JEX3";
/// A build and optional launch after Cargo accepted generated paths in place.
pub(crate) const EXEC_APPLIED_EPOCH: &[u8; 4] = b"JEX5";
// Test results include conditional writes, temporary path probes and
// the names of abstract sockets that must still be available.
pub(crate) const TEST_EPOCH: &str = if cfg!(target_arch = "aarch64") {
    "jato test result v20 arm64 open flags"
} else {
    "jato test result v20"
};
// Both kinds of whole build can contain a script's verified inputs.
const TEST_BUILD_EPOCH: &str = if cfg!(target_arch = "aarch64") {
    concat!(
        "jato whole test build ",
        whole_build_version!(),
        " arm64 open flags"
    )
} else {
    concat!("jato whole test build ", whole_build_version!())
};
/// Older manifests could rebase an absolute input onto a new root.
/// Keep results with no inputs relative to either root. As with the
/// dep-info tag below, a bounded input count cannot start this way.
pub(crate) const ROOT_LOOKUP_EPOCH: &[u8] = b"\xff\xff\xff\xff\x0fJAW1";
/// A compilation can load a shared library through an upstream
/// dependency even if the command line does not mention it.
pub(crate) const MACRO_LOCATION_EPOCH: &[u8] = b"\xff\xff\xff\xff\x0fJML1";
/// Previously a compiler's large dep-info file could lose its environment
/// checks, and escaped names were checked literally. Separate just those
/// records. The prefix is an impossible input count for a bounded manifest.
pub(crate) const DEP_INFO_ENV_EPOCH: &[u8] = b"\xff\xff\xff\xff\x0fJDE1";
/// Opt-in incremental records have their own epoch. Other commands keep their
/// existing recipes when an experimental selection hint changes.
pub(crate) const RANKED_STATE_EPOCH: &str = "jato observed incremental state variants v1";
/// Earlier direct checks and tests could expose the private path of a restored
/// OUT_DIR. Keep native OUT_DIR fingerprints and Cargo recipes unchanged.
pub(crate) const REDIRECTED_OUT_DIR_EPOCH: u8 = 3;
/// A compiler or macro can observe missing files and socket availability.
const UNIT_EPOCH: &str = if cfg!(target_arch = "aarch64") {
    "jato command v24 arm64 open flags"
} else {
    "jato command v24"
};
const MAKE_RULE_EPOCH: &[u8] = b"jato rustc output names v1";
/// Where the workspace and target directory appear to be in compiled output.
/// A debugger started in the workspace resolves these to the real files.
const WORK_ALIAS: &str = "/proc/self/cwd";
const TARGET_ALIAS: &str = "/proc/self/cwd/target";
/// The descriptor a compiler is given its target directory on when that
/// directory is not inside the one it runs in, and the directory by that
/// name.
pub const HELD_FD: i32 = 219;
const HELD_ALIAS: &str = "/proc/self/fd/219";
/// The option by which gcc and clang write one directory's name for
/// another's: in debugging information, and where the source names its
/// own file.
const C_MAP: &str = "-ffile-prefix-map=";
pub(crate) const CAPTURE_LIMIT: usize = 4 << 20;
/// The file Cargo puts in a target directory it creates.
const TARGET_TAG: &str = "CACHEDIR.TAG";

pub fn exit_code(status: ExitStatus) -> i32 {
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(1))
}

pub fn passthrough(mut cmd: Command) -> Result<i32> {
    crate::install_lock::retain_for_exec()?;
    Err(cmd.exec()).context("starting the original command")
}

fn original(program: &OsStr, args: &[OsString]) -> Command {
    let mut cmd = Command::new(program);
    cmd.args(args);
    cmd
}

/// Explanations go to stderr, or are appended to the file JATO_LOG names,
/// there with the time of day and how long this process has been running.
pub fn log(name: &str, message: impl std::fmt::Display) {
    let Some(setting) = env::var_os("JATO_LOG") else {
        return;
    };
    if setting == "debug" {
        eprintln!("jato [{name}] {message}");
    } else if Path::new(&setting).is_absolute()
        && let Ok(mut file) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&setting)
    {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let line = format!(
            "{}.{:03} +{:.1}ms [{name}] {message}\n",
            now.as_secs(),
            now.subsec_millis(),
            started().elapsed().as_secs_f64() * 1000.0
        );
        let _ = file.write_all(line.as_bytes());
    }
}

/// What the person is told whatever JATO_LOG says: one line on stderr, and
/// a line in the file JATO_LOG names where it names one. (With
/// `JATO_LOG=debug`, `log` writes the line to stderr itself.)
pub fn tell(name: &str, message: impl std::fmt::Display) {
    if env::var_os("JATO_LOG").is_none_or(|setting| setting != "debug") {
        let _ = writeln!(io::stderr(), "jato: {message}");
    }
    log(name, message);
}

pub fn started() -> Instant {
    static STARTED: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    *STARTED.get_or_init(|| {
        umask();
        Instant::now()
    })
}

/// This process's file mode creation mask. It can only be read by setting
/// it, which other threads would see, so that is done once and before any
/// are started.
pub fn umask() -> u32 {
    static MASK: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *MASK.get_or_init(|| {
        let listed = fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|status| {
                let line = status.lines().find_map(|l| l.strip_prefix("Umask:"))?;
                u32::from_str_radix(line.trim(), 8).ok()
            });
        listed.unwrap_or_else(|| unsafe {
            let mask = libc::umask(0o077);
            libc::umask(mask);
            mask as u32
        })
    })
}

pub(crate) fn declares_env(env: &Env) -> bool {
    env.get(OsStr::new("JATO_KEY_ENV"))
        .is_some_and(|list| list.as_bytes().iter().any(|&b| b != b','))
}

/// Extra variables can be read by a proc macro without appearing in
/// dep-info. A program can turn even a path into a number. Do not mark
/// these values with roots, or include them in the recipe comparison log.
/// Leave the ordinary Cargo and compiler recipes alone.
pub(crate) fn declared_env_key(env: &Env) -> Option<Digest> {
    const DECLARED_ENV_EPOCH: &str = "jato literal declared compiler variables v1";
    let extra = env.get(OsStr::new("JATO_KEY_ENV"))?;
    let mut names = extra
        .as_bytes()
        .split(|b| *b == b',')
        .filter(|name| !name.is_empty())
        .peekable();
    names.peek()?;
    let mut hash = blake3::Hasher::new_derive_key(DECLARED_ENV_EPOCH);
    for name in names {
        field(&mut hash, name);
        match env.get(OsStr::from_bytes(name)) {
            Some(value) => field(&mut hash, value.as_bytes()),
            None => field(&mut hash, b"\0unset"),
        }
    }
    Some(*hash.finalize().as_bytes())
}

/// Cargo can supply the declared variable itself (e.g. OUT_DIR). The
/// compiler sees its exact value, but a whole build sees only the caller's
/// environment. Do not transfer these builds across different roots.
fn declared_build_key(key: Digest, roots: &Roots) -> Digest {
    let mut hash = blake3::Hasher::new_derive_key("jato declared build locations v1");
    hash.update(&key);
    for path in [roots.path(roots::WORK), roots.path(roots::TARGET)] {
        field(&mut hash, path.map_or(b"", |p| p.as_os_str().as_bytes()));
    }
    *hash.finalize().as_bytes()
}

pub(crate) fn current_declared_env() -> Option<Digest> {
    env::var_os("JATO_KEY_ENV")?;
    declared_env_key(&own_environment().collect())
}

pub fn field(hash: &mut blake3::Hasher, bytes: &[u8]) {
    hash.update(&(bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

// Direct plans reproduce these compiler variables from the Cargo run.
// They can become literal env! inputs on the next edit. A search path
// resolving the same programs or libraries cannot certify the string.
pub(crate) fn hash_direct_paths(h: &mut blake3::Hasher) {
    for name in ["PATH", "LD_LIBRARY_PATH", "HOME"] {
        let value = env::var_os(name);
        h.update(&[u8::from(value.is_some())]);
        if let Some(value) = value {
            field(h, value.as_bytes());
        }
    }
}

/// Hash Cargo's caller-side overrides before Cargo consumes them. A compiler
/// may never see the original environment, even when it changes the arguments.
/// Used by direct diagnostics and test selections.
pub(crate) fn hash_cargo_build_env(h: &mut blake3::Hasher) {
    hash_direct_paths(h);
    let mut env_affecting: Vec<(Vec<u8>, Vec<u8>)> = env::vars_os()
        .filter_map(|(k, v)| {
            let kb = k.as_bytes();
            let relevant = matches!(
                kb,
                b"RUSTFLAGS"
                    | b"CARGO_ENCODED_RUSTFLAGS"
                    | b"RUSTUP_TOOLCHAIN"
                    | b"RUSTC"
                    | b"RUSTC_WORKSPACE_WRAPPER"
            ) || (kb.starts_with(b"CARGO_BUILD_")
                && kb != b"CARGO_BUILD_TARGET_DIR")
                || kb.starts_with(b"CARGO_PROFILE_")
                || kb.starts_with(b"CARGO_UNSTABLE_")
                || (kb.starts_with(b"CARGO_TARGET_")
                    && (kb.ends_with(b"_RUSTFLAGS") || kb.ends_with(b"_LINKER")));
            relevant.then(|| (kb.to_vec(), v.as_bytes().to_vec()))
        })
        .collect();
    if let Some(key) = current_declared_env() {
        field(h, &key);
    }
    env_affecting.sort();
    h.update(&(env_affecting.len() as u64).to_le_bytes());
    for (k, v) in env_affecting {
        field(h, &k);
        field(h, &v);
    }
}

pub(crate) fn crate_id_collision(text: &str) -> bool {
    text.lines().any(|line| {
        line.contains("found crates (") && line.contains(") with colliding StableCrateId values")
    })
}

/// A command as it was asked for.
pub struct Request {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub cwd: PathBuf,
    pub env: Env,
    /// Whether the descriptor a target directory can be held on is unused
    /// in the process that will start the compiler.
    pub spare: bool,
}

/// F_GETFD also reports EBADF for a number outside the soft limit.
/// That number cannot be the destination of a dup2 in the child.
pub(crate) fn descriptor_fits(fd: i32) -> bool {
    let mut limit = std::mem::MaybeUninit::<libc::rlimit>::uninit();
    // SAFETY: getrlimit initializes the whole value on success.
    unsafe {
        libc::getrlimit(libc::RLIMIT_NOFILE, limit.as_mut_ptr()) == 0
            && (fd as libc::rlim_t) < limit.assume_init().rlim_cur
    }
}

pub fn descriptor_spare() -> bool {
    descriptor_fits(HELD_FD) && unsafe { libc::fcntl(HELD_FD, libc::F_GETFD) == -1 }
}

/// Pass a descriptor through exec, including when the original already
/// has the right number. dup2(fd, fd) would leave FD_CLOEXEC set.
pub(crate) fn inherit_descriptor(from: i32, to: i32) -> io::Result<()> {
    // SAFETY: only called in pre_exec, with the descriptor still open.
    let rc = unsafe {
        if from == to {
            libc::fcntl(from, libc::F_SETFD, 0)
        } else {
            libc::dup2(from, to)
        }
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

impl Request {
    pub fn current(program: &OsStr, args: &[OsString]) -> Result<Self> {
        Ok(Self {
            program: program.to_owned(),
            args: args.to_vec(),
            cwd: env::current_dir()?,
            env: own_environment().collect(),
            spare: descriptor_spare(),
        })
    }
}

/// This process's environment as whoever set it meant it: without what a
/// Jato watching this process added for its own use, the library it has
/// watched programs load and the socket that library writes to. A command
/// is the same command watched or not.
pub fn own_environment() -> impl Iterator<Item = (OsString, OsString)> {
    env::vars_os().filter_map(|(name, value)| {
        if name == "JATO_NOTES_TO"
            || name == "JATO_SCRIPT_BIN"
            || name == "JATO_SCRIPT_TARGET"
            || name == "JATO_SCRIPT_DIRECT"
        {
            return None;
        }
        if name != "LD_PRELOAD" {
            return Some((name, value));
        }
        let kept: Vec<&[u8]> = value
            .as_bytes()
            .split(|b| *b == b':' || *b == b' ')
            .filter(|entry| !entry.is_empty())
            .filter(|entry| {
                let p = Path::new(OsStr::from_bytes(entry));
                !observe::is_fast_library(p) && !observe::is_script_library(p)
            })
            .collect();
        (!kept.is_empty()).then(|| (name, OsString::from_vec(kept.join(&b':'))))
    })
}

/// The probe runs in the requesting command's directory and environment.
/// Keep its answer tied to those programs, including an in-place wrapper
/// replacement that preserved length and modification time.
fn probe_key(
    request: &Request,
    question: &str,
    programs: &[&OsStr],
    more: &[u8],
) -> Option<blake3::Hash> {
    use std::os::unix::fs::MetadataExt;
    let mut hash = blake3::Hasher::new_derive_key("jato learned about a program v2");
    field(&mut hash, question.as_bytes());
    let mut dirs = None;
    for &program in programs {
        field(&mut hash, program.as_bytes());
        let path = if program.as_bytes().contains(&b'/') {
            request.cwd.join(program)
        } else {
            let dirs = dirs.get_or_insert_with(|| path_dirs(&request.cwd, &request.env));
            which(program, dirs)?
        };
        field(&mut hash, path.as_os_str().as_bytes());
        let meta = fs::metadata(path).ok()?;
        if !meta.is_file() {
            return None;
        }
        let stamp = Stamp::of(&meta);
        hash.update(&stamp.dev.to_le_bytes());
        hash.update(&stamp.ino.to_le_bytes());
        hash.update(&stamp.size.to_le_bytes());
        hash.update(&stamp.mtime.to_le_bytes());
        hash.update(&stamp.ctime.to_le_bytes());
        hash.update(&meta.mode().to_le_bytes());
    }
    field(&mut hash, more);
    Some(hash.finalize())
}

/// Something found out about a program by trying it, remembered with the
/// cache for as long as the program's file stays as it is. An answer of no
/// is asked for again after a day: something passing may have been the
/// reason. `more` is whatever else decides the answer, and `attempt` is
/// given a directory of its own to try in.
fn learned(
    request: &Request,
    question: &str,
    programs: &[&OsStr],
    more: &[u8],
    attempt: impl FnOnce(&Path) -> Option<bool>,
) -> bool {
    const AGAIN_AFTER: u64 = 86_400;
    let Ok(cache) = crate::cas::cache_dir() else {
        return false;
    };
    let key = || probe_key(request, question, programs, more);
    let Some(name) = key() else {
        return false;
    };
    let Ok(store) = crate::cas::Store::open_at(cache) else {
        return false;
    };
    let aux_key = format!("{question}-{}", name.to_hex());
    let now_secs = || {
        std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64)
    };
    let answer = || {
        let (at, bytes) = store.get_aux(crate::index::AUX_KIND_PROBE, aux_key.as_bytes())?;
        if bytes.as_slice() == b"yes" {
            Some(true)
        } else if now_secs().saturating_sub(at) < AGAIN_AFTER as i64 {
            Some(false)
        } else {
            None
        }
    };
    if let Some(found) = answer() {
        return found;
    }
    // Of the compilers a build starts together, one finds out and the
    // rest wait for what it learns.
    let _turn = crate::ofd_lock::OfdLock::lock(
        &store.dir,
        "probes",
        crate::ofd_lock::key_offset("jato probe lock v1", aux_key.as_bytes()),
    )
    .ok();
    if _turn.is_some()
        && let Some(found) = answer()
    {
        return found && key() == Some(name);
    }
    let scratch = tempfile::Builder::new()
        .prefix(&format!("jato-probe-{question}-"))
        .tempdir()
        .or_else(|_| {
            tempfile::Builder::new()
                .prefix(&format!("jato-probe-{question}-"))
                .tempdir_in(&store.dir)
        });
    let found = scratch
        .ok()
        .and_then(|dir| attempt(dir.path()))
        .unwrap_or(false);
    // Do not publish a trial under the old identity after waiting
    // behind another probe or racing a program replacement.
    if key() != Some(name) {
        return false;
    }
    store.put_aux(
        crate::index::AUX_KIND_PROBE,
        aux_key.as_bytes(),
        if found { b"yes" } else { b"no" },
    );
    found
}

/// Whether the compiler this request starts still has a directory it was
/// started with on a descriptor when it comes to write: learned by having
/// it compile an empty crate into one. A program between Jato and the
/// compiler may close what it inherits, or hand the work to a process that
/// never had it.
fn keeps_descriptor(request: &Request) -> bool {
    // The compiler, after any wrappers of its own that Cargo named.
    let options = request
        .args
        .iter()
        .position(|a| a.as_bytes().starts_with(b"-"))
        .unwrap_or(0);
    let programs: Vec<&OsStr> = std::iter::once(&request.program)
        .chain(&request.args[..options])
        .map(OsString::as_os_str)
        .collect();
    // A proxy takes the compiler it starts from here.
    let toolchain = request.env.get(OsStr::new("RUSTUP_TOOLCHAIN"));
    let toolchain = toolchain.map_or(&b""[..], |t| t.as_bytes());
    learned(request, "held", &programs, toolchain, |scratch| {
        let mut cmd = Command::new(&request.program);
        cmd.args(&request.args[..options])
            .args(["-", "--crate-name", "jato_held", "--crate-type", "lib"])
            .args(["--emit=metadata", "--out-dir", HELD_ALIAS])
            .env_clear()
            .envs(&request.env)
            .current_dir(&request.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        hold(&mut cmd, scratch).ok()?;
        let done = cmd.status().ok()?;
        let kept = done.success() && scratch.join("libjato_held.rmeta").is_file();
        log(
            "rustc",
            format_args!(
                "the compiler {} a directory it is started with",
                if kept { "keeps" } else { "does not keep" }
            ),
        );
        Some(kept)
    })
}

/// Whether a C compiler takes the option that has it write another name
/// for a directory into what it compiles.
fn maps_prefixes(request: &Request, option: &str) -> bool {
    learned(
        request,
        "maps",
        &[request.program.as_os_str()],
        option.as_bytes(),
        |_| {
            let done = Command::new(&request.program)
                .arg(format!("{option}/jato/probe=/nowhere"))
                .args(["-E", "-x", "c", "/dev/null", "-o", "/dev/null"])
                .env_clear()
                .envs(&request.env)
                .current_dir(&request.cwd)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .ok()?;
            Some(done.success())
        },
    )
}

/// Have `cmd` start with the directory `dir` open on descriptor `HELD_FD`.
pub fn hold(cmd: &mut Command, dir: &Path) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    // Opened to name the place and nothing more: the directory cannot be
    // listed through it, which would go unseen.
    let dir = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY)
        .open(dir)?;
    unsafe {
        cmd.pre_exec(move || inherit_descriptor(dir.as_raw_fd(), HELD_FD));
    }
    Ok(())
}

/// What a command printed and how it ended.
pub struct Outcome {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

const HIDDEN_ORDER: std::sync::atomic::Ordering = std::sync::atomic::Ordering::Relaxed;
/// For how long a command is compiled where it is after its output named
/// the mountpoint, and after how long that is written down again while it
/// goes on being so.
const REAL_FOR: i64 = 7 * 86_400;
const REAL_AGAIN: i64 = 86_400;

fn real_key(recipe: &Digest) -> Vec<u8> {
    format!("real-{}", blake3::Hash::from(*recipe).to_hex()).into_bytes()
}

fn unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// What follows the place a workspace was shown at in the record of a
/// result that was compared with no other.
const UNPROVEN: &str = "#unproven";

/// Whether compilers are shown their workspace elsewhere with no result
/// of another checkout to compare theirs with, for measuring: what such a
/// compiler makes is believed where it does not hold the name of the
/// place, and answers only for commands that ask the same way.
fn hides_unproven() -> bool {
    env::var_os("JATO_HIDE").is_some_and(|v| v == "unproven")
}

/// The target directory and the name it is mounted under for a compiler
/// that is not to learn the first.
#[derive(Clone, Copy)]
pub struct Hide<'a> {
    pub real: &'a Path,
    pub mp: &'a Path,
    /// The compiler writes a library whose description of itself is packed,
    /// where no look at its bytes finds a name.
    pub packed: bool,
    /// The crate is one of a checkout. A macro it runs knows the directory
    /// the compiler runs in, and so nothing is gained by hiding the other.
    pub local: bool,
    /// The compiler keeps no saved state, which it would give up for
    /// another command line: the argument that names the directory, to
    /// have it written as the same name everywhere, is left out. Nothing
    /// this compiler is given goes by that name.
    pub bare: bool,
    /// The workspace and the name it is mounted under, for a compiler
    /// that is not to learn where its workspace is either: it is started
    /// in the directory there, and every variable and argument that names
    /// the workspace names that place. Nothing such a compiler says is
    /// passed on before it has ended and what it made was looked at.
    pub work: Option<(&'a Path, &'a Path)>,
    /// What a compiler in another checkout made of the same sources where
    /// it was told where its workspace is. Only whoever knows of the
    /// record has it: the process that starts a compiler for a build that
    /// is watched whole asks.
    pub proof: Option<&'a [Made]>,
    /// The compiler is given `CARGO_TARGET_DIR` naming the mountpoint
    /// where the build was started with the variable naming the end of
    /// the directory's name, and that end leads to the directory from
    /// where the compiler runs as it did from where Cargo was started.
    /// The directory's full name is replaced by the mountpoint like any
    /// other name of it, so both say the same to a compiler that is not
    /// to learn where the directory is. A variable that is not set stays
    /// so: whether it is set is something code can go by without a
    /// letter of the name. See [`says_no_more`].
    pub said: bool,
}

/// In the byte that says how a compiler is hidden from: it is given
/// `CARGO_TARGET_DIR` naming the mountpoint whatever its caller's says.
const SAYS_TARGET: u8 = 64;

const TARGET_DIR: &str = "CARGO_TARGET_DIR";

/// `JATO_SAY_TARGET=0`: every build's `CARGO_TARGET_DIR` is part of what
/// its compilers made exactly as it was set, as before 0.22.296.
fn says_alike() -> bool {
    env::var_os("JATO_SAY_TARGET").is_none_or(|v| v != "0")
}

/// What the process that started a compiler says of one it kept from its
/// target directory and gave `CARGO_TARGET_DIR` naming the mountpoint,
/// where one that only kept it says `1`.
pub const KEPT_AND_SAID: u8 = 3;

/// Whether `said`, the `CARGO_TARGET_DIR` a build was started with, says
/// no more of the target directory `real` to a compiler that runs in
/// `cwd` than that it is the one Cargo uses: not set, where Cargo went by
/// an argument, its configuration or the workspace; the directory's
/// name; or the end of that name, where it leads to the directory from
/// `cwd`. Cargo reads such a name from the directory it was started in,
/// and code a compiler runs reads it from the compiler's: a crate Cargo
/// keeps elsewhere, and any crate of a build started further down in the
/// workspace, is led somewhere else by it. A value that names another
/// directory says something else again. Those are left alone everywhere.
pub fn says_no_more(said: Option<&OsStr>, cwd: &Path, real: &Path) -> bool {
    match said {
        None => true,
        Some(said) => said == real.as_os_str() || names_from(said, cwd, real),
    }
}

/// Whether `said` is the end of the name of `real` and leads there from
/// `cwd`.
fn names_from(said: &OsStr, cwd: &Path, real: &Path) -> bool {
    let rest: PathBuf = Path::new(said)
        .components()
        .filter(|part| !matches!(part, std::path::Component::CurDir))
        .collect();
    roots::ends_as(real, said.as_bytes()) && cwd.join(rest) == real
}

/// Whether the dep-info `text` says that the crate's source asked for
/// `CARGO_TARGET_DIR`, with `env!` or `option_env!`.
fn asks_target_dir(text: &[u8]) -> bool {
    text.split(|b| *b == b'\n')
        .filter_map(|line| line.strip_prefix(b"# env-dep:"))
        .any(|line| {
            line.strip_prefix(TARGET_DIR.as_bytes())
                .is_some_and(|rest| rest.is_empty() || rest[0] == b'=')
        })
}

const ASKS_TARGET_DIR: &str = "its source asks for CARGO_TARGET_DIR, which the compiler was given otherwise than the build was started with";

impl<'a> Hide<'a> {
    /// As it is said to the process that starts the compiler.
    pub fn byte(&self) -> u8 {
        1 | u8::from(self.packed) << 1
            | u8::from(self.local) << 2
            | u8::from(self.bare) << 3
            | u8::from(self.work.is_some()) << 4
            | if self.said { SAYS_TARGET } else { 0 }
    }

    /// `work` is the directory the compiler would be started in and the
    /// place that directory is shown at, for a compiler that is said to
    /// be shown it there.
    pub fn of(
        byte: u8,
        real: &'a Path,
        mp: &'a Path,
        work: Option<(&'a Path, &'a Path)>,
    ) -> Option<Self> {
        (byte != 0).then_some(Hide {
            real,
            mp,
            packed: byte & 2 != 0,
            local: byte & 4 != 0,
            bare: byte & 8 != 0,
            work: work.filter(|_| byte & 16 != 0),
            proof: None,
            said: byte & SAYS_TARGET != 0,
        })
    }

    /// The workspace as the observer is told of it: where it is shown,
    /// and where it is.
    pub fn shown(&self) -> Option<(PathBuf, PathBuf)> {
        self.work.map(|(real, at)| (at.to_owned(), real.to_owned()))
    }

    /// The command line as the compiler is given it. One that keeps no
    /// saved state, or is shown its workspace elsewhere, is not given the
    /// argument that names where the target directory is; and every other
    /// argument names the workspace by the place it is shown at.
    pub fn argv(&self, argv: &[OsString]) -> Vec<OsString> {
        let left_out = (self.bare || self.work.is_some()).then(|| target_remap(self.real));
        let mut shown = Vec::with_capacity(argv.len());
        for (at, arg) in argv.iter().enumerate() {
            if at > 0 && Some(arg) == left_out.as_ref() {
                continue;
            }
            let named = self.work.filter(|_| at > 0).and_then(|(work, place)| {
                crate::mount::replace_root(
                    arg.as_bytes(),
                    work.as_os_str().as_bytes(),
                    place.as_os_str().as_bytes(),
                )
            });
            shown.push(named.map_or_else(|| arg.clone(), OsString::from_vec));
        }
        shown
    }
}

/// The argument by which Jato has a compiler write its workspace's name
/// as the same one everywhere.
fn work_remap(work: &Path) -> OsString {
    let mut arg = OsString::from("--remap-path-prefix=");
    arg.push(work);
    arg.push("=");
    arg.push(WORK_ALIAS);
    arg
}

/// The argument by which Jato has a compiler write its target directory's
/// name as the same one everywhere.
fn target_remap(real: &Path) -> OsString {
    let mut arg = OsString::from("--remap-path-prefix=");
    arg.push(real);
    arg.push("=");
    arg.push(TARGET_ALIAS);
    arg
}

/// What a compiler that is not to know where its target directory `real`
/// is has to be given for the variable `name` in place of `value`, where
/// that is something else. The directory is named as the mountpoint
/// `mp`. Where a shell was when the build was started, which Cargo hands
/// on as it found it, would say which checkout this is to a crate that is
/// compiled somewhere else: those two variables say where the compiler
/// runs. What Jato says to itself is not the compiler's to read, and is
/// left as it is.
///
/// A compiler that is not to know where its workspace is either is given
/// the place the workspace is shown at wherever a variable names the
/// workspace, after the target directory, which can be inside it.
fn given(name: &OsStr, value: &OsStr, hide: &Hide<'_>, cwd: &Path) -> Option<OsString> {
    if name.as_bytes().starts_with(b"JATO_") {
        return None;
    }
    let said = if matches!(name.as_bytes(), b"PWD" | b"OLDPWD") {
        cwd.as_os_str()
    } else {
        value
    };
    let mut named = crate::mount::replace_root(
        said.as_bytes(),
        hide.real.as_os_str().as_bytes(),
        hide.mp.as_os_str().as_bytes(),
    );
    if let Some((work, at)) = hide.work
        && let Some(shown) = crate::mount::replace_root(
            named.as_deref().unwrap_or(said.as_bytes()),
            work.as_os_str().as_bytes(),
            at.as_os_str().as_bytes(),
        )
    {
        named = Some(shown);
    }
    match named {
        Some(named) => Some(OsString::from_vec(named)),
        None => (said != value).then(|| said.to_owned()),
    }
}

/// What kind of command a job is, which decides the files that count as
/// the tool's own bookkeeping and the variables that are part of it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// One run of a compiler.
    Unit,
    /// A whole Cargo command.
    Build,
}

pub struct Job {
    /// Shared target directories may contain fresh-looking compiler
    /// outputs from older source files in another checkout.
    /// Keep the original recipe only for finding self-contained starts.
    pub mixed_target: Option<Digest>,
    pub request: Request,
    pub facts: Facts,
    pub roots: Roots,
    pub scope: Scope,
    /// An inner Cargo can have a different target, profile and feature set.
    /// Its compiler result can be cached but cannot select a direct plan.
    pub(crate) selected_by_caller: bool,
    /// True only for compilers of a supervised Cargo command with
    /// settings a plain diagnostic can use.
    pub(crate) record_check_plan: Option<std::sync::Arc<crate::diag::PlanSelection>>,
    /// Whether the compiler is told to write the roots' aliases in place of
    /// their real locations.
    remap: bool,
    /// Whether an argument of the compilation, or something in a directory
    /// it searches or writes to, leads out of the target directory by a way
    /// that a mount of the target would send somewhere else. Found once,
    /// before anything is aliased.
    escapes: bool,
    /// Whether the compiler can be given its target directory on a
    /// descriptor: the descriptor is free, and the program has been seen to
    /// keep one.
    descriptor: bool,
    /// Canonical target mountpoint when unprivileged user+mount namespaces are
    /// active for this compilation.
    mount: Option<PathBuf>,
    /// Whether the compiler is to be given the mountpoint's name for its
    /// target directory wherever it could learn the directory's own:
    /// in its environment as well as in its arguments. A compiler that
    /// cannot tell where the target directory is makes the same of the
    /// same inputs in every one. Decided before it runs, and taken back
    /// where its output turns out to hold the name.
    hidden: std::sync::atomic::AtomicBool,
    /// Whoever started the compiler left `CARGO_TARGET_DIR` as it was,
    /// where this would have had it name the mountpoint.
    unsaid: std::sync::atomic::AtomicBool,
    /// Whether the result this compiler is measured by says that
    /// `CARGO_TARGET_DIR` was set for its compiler: 1 not set, 2 set.
    measure_said: std::sync::atomic::AtomicU8,
    /// Where the compiler is shown its workspace, if it is not to learn
    /// where that is either: a crate of a checkout that may run code not
    /// its own. Decided with `hidden`, and of no account without it.
    shown: Option<PathBuf>,
    /// Whether the compilation was seen to go by where its target
    /// directory is, in ways it would anywhere: for what is remembered
    /// about a command that had to be compiled where it is.
    signs: std::sync::atomic::AtomicBool,
    /// What is remembered of this command having to be compiled where it
    /// is, and whether that is old enough to be written again.
    remembered: std::sync::atomic::AtomicU8,
    /// What a compiler in another checkout made of the same sources where
    /// it was told where its workspace is. A compiler that is shown its
    /// workspace elsewhere has to make the same, byte for byte, for its
    /// result to be one of any checkout.
    proof: std::sync::OnceLock<Vec<Made>>,
    /// Why this compiler is told where its workspace is although it may
    /// run code that is not its own: what keeps its result from being
    /// one of every checkout. Said when the cache holds what another
    /// checkout made of the same sources.
    told: std::sync::OnceLock<String>,
    /// A compiler other than rustc, started by a build script.
    pub tool: bool,
    path: Vec<PathBuf>,
    /// Further facts that tell this command from others like it.
    pub salt: Vec<u8>,
}

pub(crate) fn is_clippy_program(program: &Path) -> bool {
    program
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|n| n.contains("clippy-driver"))
}

/// Older targets can contain an executable from a different selection
/// alongside a fresh-looking Cargo marker, even with whole builds disabled.
pub(crate) fn legacy_target(target: &Path) -> bool {
    let previous = if cfg!(target_arch = "aarch64") {
        ".jato-builds-v18-arm64"
    } else {
        ".jato-builds-v18"
    };
    target.join(previous).is_file()
}

impl Job {
    fn producer(&self) -> &'static str {
        match (self.scope, self.tool, self.facts.compiles()) {
            (Scope::Build, _, _) => "whole build",
            (_, true, _) => "native tool",
            (_, _, true) if self.facts.test_harness => "Rust test harness",
            (_, _, true) => "Rust compiler",
            _ => "compiler probe",
        }
    }

    /// A compiler command as Cargo runs it. `target` is the target
    /// directory when whoever started the build knows it; otherwise it is
    /// found from the directory the command writes to.
    pub fn unit(request: Request, target: Option<&Path>) -> Self {
        let mut facts = Facts::parse(&request.args, &request.cwd);
        if facts.name == "rustc"
            && let Some(name) = request.env.get(OsStr::new("CARGO_CRATE_NAME"))
        {
            facts.name = name.to_string_lossy().into_owned();
        }
        let hint = facts
            .hint
            .clone()
            .or_else(|| request.env.get(OsStr::new("OUT_DIR")).map(PathBuf::from));
        // A target directory named in the environment reaches the compiler
        // with everything else in it.
        let named = ["CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR"]
            .iter()
            .find_map(|name| request.env.get(OsStr::new(name)))
            .map(|path| request.cwd.join(path));
        let roots = Roots::detect(&request.cwd, hint.as_deref(), target.or(named.as_deref()));
        let aliases = facts.compiles()
            && !facts.keeps_real_paths
            && cfg!(target_os = "linux")
            && env::var_os("JATO_REMAP").is_none_or(|v| v != "0")
            && (roots.work.is_some() || roots.target.is_some());
        // Decide before aliasing out-dir or choosing a saved-state recipe,
        // and once: this lists the directories the compiler searches and
        // writes to. A standalone wrapper can get a relative --out-dir.
        // aliased_out_dir sees that argument joined to cwd.
        let escapes = aliases
            && roots.path(roots::TARGET).is_some_and(|target| {
                let out = facts.out_dir_at.and(facts.hint.as_deref());
                crate::mount::target_unit_escapes_target(&request.args, out, target)
                    || (facts.dep_info
                        && out.is_some_and(|out| {
                            out.starts_with(target) && !can_name_dep_file(target, out, &facts)
                        }))
            });
        let remap = aliases && !escapes;
        let mut job = Self {
            path: path_dirs(&request.cwd, &request.env),
            request,
            facts,
            roots,
            scope: Scope::Unit,
            mixed_target: None,
            selected_by_caller: false,
            record_check_plan: None,
            remap,
            escapes,
            descriptor: true,
            mount: None,
            hidden: Default::default(),
            unsaid: Default::default(),
            measure_said: Default::default(),
            shown: None,
            signs: Default::default(),
            remembered: Default::default(),
            proof: Default::default(),
            told: Default::default(),
            tool: false,
            salt: Vec::new(),
        };
        // Asked only of a compilation that would be given one.
        job.descriptor = job.held().is_some()
            && job.request.spare
            && saved_state_wanted()
            && keeps_descriptor(&job.request);
        job
    }

    /// A C or C++ compiler or an assembler that a build script started.
    /// `target` is the target directory when whoever started the build
    /// knows it. Nothing is taken from the program's arguments: what it
    /// examines and writes is seen as it runs.
    pub fn tool(request: Request, target: Option<&Path>) -> Self {
        let program = Path::new(&request.program)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        // For whoever reads the log: the file it is given, if it says.
        let source = request.args.iter().find_map(|arg| {
            let arg = Path::new(arg);
            let kind = arg.extension()?.to_str()?;
            let known = ["c", "cc", "cpp", "cxx", "m", "mm", "s", "S", "asm", "o"];
            (!arg.as_os_str().as_bytes().starts_with(b"-") && known.contains(&kind))
                .then(|| arg.file_name())
                .flatten()
        });
        let name = match source {
            Some(source) => format!("{program} {}", source.to_string_lossy()),
            None => program.clone(),
        };
        let named = |variable: &str| request.env.get(OsStr::new(variable)).map(PathBuf::from);
        let out = named("OUT_DIR");
        let mut roots = Roots::of_script(
            &request.cwd,
            named("CARGO_MANIFEST_DIR").as_deref(),
            out.as_deref(),
            target,
        );
        // A tool can run inside its script's output directory. The
        // fallback working root would hide that this is a target file
        // when merging the tool's observations with its caller's.
        if roots.path(roots::WORK) == Some(request.cwd.as_path())
            && let Some(out) = out
            && request.cwd.starts_with(&out)
            && roots
                .path(roots::TARGET)
                .is_some_and(|dir| out.starts_with(dir))
        {
            roots.work = None;
        }
        // The compiler proper, started by name, takes other options.
        let front_end = request
            .args
            .first()
            .is_some_and(|arg| arg.as_bytes().starts_with(b"-cc1"));
        let remap = crate::tools::c_family(&program)
            && !front_end
            && env::var_os("JATO_REMAP").is_none_or(|v| v != "0")
            && (roots.work.is_some() || roots.target.is_some())
            && maps_prefixes(&request, C_MAP);
        let salt = if program == "protoc" {
            // Keep caller-supplied environment values out of recipe dumps.
            // The supervisor socket and jobserver descriptors are Jato/Cargo
            // transport, inaccessible to the built-in descriptor operation.
            let mut hash = blake3::Hasher::new_derive_key("jato protoc descriptor environment v1");
            for (k, v) in &request.env {
                if matches!(
                    k.as_bytes(),
                    b"JATO_SESSION"
                        | b"JATO_WHY_RUN"
                        | b"JATO_BUILD_GROUP"
                        | b"CARGO_MAKEFLAGS"
                        | b"MAKEFLAGS"
                        | b"MFLAGS"
                ) {
                    continue;
                }
                field(&mut hash, k.as_bytes());
                field(&mut hash, &roots.mark_os(v));
            }
            hash.finalize().as_bytes().to_vec()
        } else {
            Vec::new()
        };
        Self {
            path: path_dirs(&request.cwd, &request.env),
            facts: Facts {
                name,
                ..Facts::default()
            },
            request,
            roots,
            scope: Scope::Unit,
            mixed_target: None,
            selected_by_caller: false,
            record_check_plan: None,
            remap,
            escapes: false,
            descriptor: false,
            mount: None,
            hidden: Default::default(),
            unsaid: Default::default(),
            measure_said: Default::default(),
            shown: None,
            signs: Default::default(),
            remembered: Default::default(),
            proof: Default::default(),
            told: Default::default(),
            tool: true,
            salt,
        }
    }

    /// A Cargo command, with the workspace and target directory it uses.
    pub fn build(request: Request, name: &str, roots: Roots, salt: Vec<u8>) -> Self {
        let facts = Facts {
            name: name.to_owned(),
            ..Facts::default()
        };
        Self {
            path: path_dirs(&request.cwd, &request.env),
            request,
            facts,
            roots,
            scope: Scope::Build,
            mixed_target: None,
            selected_by_caller: false,
            record_check_plan: None,
            remap: false,
            escapes: false,
            descriptor: false,
            mount: None,
            hidden: Default::default(),
            unsaid: Default::default(),
            measure_said: Default::default(),
            shown: None,
            signs: Default::default(),
            remembered: Default::default(),
            proof: Default::default(),
            told: Default::default(),
            tool: false,
            salt,
        }
    }

    pub fn name(&self) -> &str {
        &self.facts.name
    }

    fn explain(&self, decision: &str) {
        // Cargo gives every package's build script the same crate name.
        if self.scope == Scope::Unit
            && let Some(package) = self.request.env.get(OsStr::new("CARGO_PKG_NAME"))
            && let Some(version) = self.request.env.get(OsStr::new("CARGO_PKG_VERSION"))
        {
            crate::why::event(
                self.name(),
                &format!(
                    "{decision} ({} {})",
                    package.to_string_lossy(),
                    version.to_string_lossy()
                ),
            );
        } else if self.scope == Scope::Build {
            crate::why::build_event(self.name(), decision);
        } else {
            crate::why::event(self.name(), decision);
        }
    }

    fn keyed(&self, name: &[u8]) -> bool {
        match self.scope {
            Scope::Unit => {
                keyed(name)
                    || (name == b"CARGO_PRIMARY_PACKAGE"
                        && is_clippy_program(Path::new(&self.request.program)))
            }
            // Cargo reads its configuration from variables that never reach
            // the compiler except as arguments.
            // And Cargo makes the compilers' library path out of its own.
            // RUST_LOG configures programs run after the build. Like a
            // compiler or script record, the build still checks env! and
            // rerun-if-env-changed inputs and declarations in JATO_KEY_ENV.
            Scope::Build => {
                !matches!(
                    name,
                    b"CARGO_MAKEFLAGS"
                        | b"RUST_LOG"
                        | b"RUSTC_WRAPPER"
                        | b"CARGO_TARGET_DIR"
                        | b"CARGO_BUILD_TARGET_DIR"
                ) && (keyed(name)
                    || name.starts_with(b"CARGO_")
                    || name.starts_with(b"RUST")
                    || matches!(
                        name,
                        b"CI" | b"TERM" | b"NO_COLOR" | b"CLICOLOR" | b"CLICOLOR_FORCE"
                    )
                    || name == crate::manifest::LIBRARY_PATH)
            }
        }
    }

    /// What this command line says of the packages Cargo makes primary,
    /// as `Manifest::tellers` keeps it. None where Jato cannot tell that
    /// the words it sees are all Cargo goes by: `check`, `build` and
    /// `test` are Cargo's own and cannot be given another meaning, and
    /// `clippy` is Clippy's where nothing Cargo is configured with
    /// mentions an alias.
    ///
    /// Cargo makes a package primary where the command asks for one of
    /// its targets. Which packages it asks about is said by the working
    /// directory and the arguments together with the manifests, and
    /// which of their targets by the arguments and the kind of command:
    /// `check`, `build` and Clippy's `check` ask for the same ones.
    pub(crate) fn chosen(&self) -> Option<Chosen> {
        if self.scope != Scope::Build {
            return None;
        }
        let args = &self.request.args;
        let lead = usize::from(
            args.first()
                .is_some_and(|arg| arg.as_bytes().starts_with(b"+")),
        );
        let word = args.get(lead)?.to_str()?;
        let rest = &args[lead + 1..];
        let end = rest.iter().position(|a| a == "--").unwrap_or(rest.len());
        let rest = &rest[..end];
        let kind = match word {
            "check" | "build" => crate::manifest::CHOSEN_BUILT,
            "clippy" if clippy_unaliased(&self.request, rest) => crate::manifest::CHOSEN_BUILT,
            "test" => crate::manifest::CHOSEN_TESTED,
            _ => return None,
        };
        // Cargo names a package by where it is kept. Only in the same
        // place do the same manifests name the same packages.
        let work = self.roots.path(roots::WORK)?;
        let mut hash = blake3::Hasher::new_derive_key("jato package selection v1");
        field(&mut hash, work.as_os_str().as_bytes());
        field(&mut hash, self.request.cwd.as_os_str().as_bytes());
        let mut named = false;
        let mut value = false;
        for arg in rest {
            let text = arg.to_str();
            // Whether to run what was built, and how much to say of it.
            let apart = !value
                && matches!(
                    text,
                    Some(
                        "--no-run"
                            | "--no-fail-fast"
                            | "--keep-going"
                            | "--locked"
                            | "--offline"
                            | "--frozen"
                            | "-q"
                            | "--quiet"
                            | "-v"
                            | "--verbose"
                    )
                );
            // Cargo reads one-letter flags written together: `-qp name`.
            named |= !value
                && text.is_none_or(|text| {
                    text.starts_with("--package")
                        || text.starts_with("--manifest-path")
                        || (text.starts_with('-') && !text.starts_with("--") && text.contains('p'))
                });
            value = !value && text.is_some_and(|text| crate::VALUED.contains(&text));
            if !apart {
                field(&mut hash, arg.as_bytes());
            }
        }
        Some(Chosen {
            said: (kind, *hash.finalize().as_bytes()),
            named,
            coded: matches!(word, "build" | "test"),
        })
    }

    pub fn clippy_no_deps(&self) -> bool {
        self.scope == Scope::Build
            && crate::subcommand(&self.request.args).is_some_and(|(at, sub)| {
                sub == "clippy"
                    && self.request.args[at + 1..]
                        .iter()
                        .take_while(|a| *a != "--")
                        .any(|a| a == "--no-deps")
            })
    }

    /// A test build must establish which sources produced its executables.
    pub fn test_build(&self) -> bool {
        self.scope == Scope::Build
            && matches!(
                crate::subcommand(&self.request.args),
                Some((_, "test" | "t"))
            )
    }

    /// A pre-v19 target can hold fresh-looking Cargo fingerprints beside an
    /// executable replayed by another selection. Verify the selected units
    /// on a miss; an exact current-epoch whole hit has already proved them.
    pub fn verify_target_units(&self) -> bool {
        self.test_build()
            || self.declares_env()
            || self.mixed_target.is_some()
            || self.roots.path(roots::TARGET).is_some_and(legacy_target)
    }

    // Cargo can supply a declared value through config, even when it is
    // unset in the shell. A command with other arguments can therefore
    // leave matching Cargo fingerprints and a different macro result.
    pub(crate) fn declares_env(&self) -> bool {
        declares_env(&self.request.env)
    }

    pub fn recipe(&self) -> Digest {
        self.recipe_and(None)
    }

    /// Everything the recipe is made of, a line for each thing, with the
    /// roots as their marks: for a person comparing two commands that
    /// should have been one.
    pub fn recipe_said(&self) -> Vec<u8> {
        let mut said = Vec::new();
        self.recipe_and(Some(&mut said));
        said
    }

    fn recipe_and(&self, mut said: Option<&mut Vec<u8>>) -> Digest {
        let mut hash = blake3::Hasher::new_derive_key(if self.test_build() {
            TEST_BUILD_EPOCH
        } else if self.scope == Scope::Build {
            EPOCH
        } else {
            UNIT_EPOCH
        });
        let roots = &self.roots;
        let mut field = |hash: &mut blake3::Hasher, bytes: &[u8]| {
            field(hash, bytes);
            if let Some(said) = said.as_deref_mut() {
                said.extend(bytes.iter().map(|byte| match byte {
                    0 => b'|',
                    b'\n' => b' ',
                    byte => *byte,
                }));
                said.push(b'\n');
            }
        };
        // A native tool can branch on the full output name and on whether
        // it already exists. Earlier tool records could omit that probe.
        if self.tool {
            field(&mut hash, b"native output probes v2");
        } else if self.scope == Scope::Unit && self.remap && self.facts.out_dir_at.is_some() {
            field(&mut hash, MAKE_RULE_EPOCH);
        }
        // Old records can omit files and listings under -L.
        if self.scope == Scope::Unit && !self.facts.search.is_empty() {
            field(&mut hash, b"library search inputs v2");
        }
        if let Some(identity) = roots.link_identity() {
            field(&mut hash, &identity);
        }
        if (self.scope == Scope::Unit && is_clippy_program(Path::new(&self.request.program)))
            || (self.scope == Scope::Build
                && matches!(crate::subcommand(&self.request.args), Some((_, "clippy"))))
        {
            field(&mut hash, CLIPPY_EPOCH);
        }
        if self.mixed_target.is_some() && !self.test_build() {
            field(&mut hash, MIXED_TARGET_EPOCH);
        }
        // Earlier unpacked incremental unit records can lack companions
        // referenced under a previous rustc session's name.
        if self.scope == Scope::Unit
            && self.facts.incremental.is_some()
            && self.facts.unpacked_debug
        {
            field(&mut hash, b"verified split DWARF companions v1");
        }
        // External shared libraries can also be named outside both
        // roots. Separate old recipes for explicit dynamic externs.
        if self.scope == Scope::Unit && self.facts.externs.iter().any(|p| shared_library(p)) {
            field(&mut hash, MACRO_LOCATION_EPOCH);
        }
        field(&mut hash, &roots.mark_os(&self.request.program));
        field(&mut hash, &roots.mark_os(self.request.cwd.as_os_str()));
        for (i, arg) in self.request.args.iter().enumerate() {
            if self.facts.skipped.contains(&i) {
                continue;
            }
            if self.facts.json_at == Some(i) {
                // Whether diagnostics are coloured only matters when there
                // are some. The manifest says so then.
                let plain = arg
                    .to_string_lossy()
                    .replace("diagnostic-rendered-ansi", "");
                field(&mut hash, plain.as_bytes());
                continue;
            }
            field(&mut hash, &roots.mark_os(arg));
        }
        field(&mut hash, b"environment");
        for (name, value) in &self.request.env {
            if self.keyed(name.as_bytes()) {
                field(&mut hash, name.as_bytes());
                field(&mut hash, &roots.mark_os(value));
            }
        }
        if let Some(key) = declared_env_key(&self.request.env) {
            let key = match self.scope {
                Scope::Unit => key,
                Scope::Build => declared_build_key(key, roots),
            };
            field(&mut hash, blake3::Hash::from(key).to_hex().as_bytes());
        }
        // Output files get their permissions from the mask.
        field(&mut hash, &umask().to_le_bytes());
        field(
            &mut hash,
            if self.remap {
                b"aliases"
            } else {
                b"real paths"
            },
        );
        if self.facts.native_cpu {
            field(&mut hash, &cpu());
        }
        field(&mut hash, &self.salt);
        *hash.finalize().as_bytes()
    }

    /// The output directory under a name that reads the same in every
    /// checkout, when the compiler saves incremental state. That state is
    /// only of use elsewhere if the compiler was told the same things
    /// there, and where its output goes is one of them. A path relative
    /// to where it runs would not do: rustc makes it absolute before it
    /// compares.
    ///
    /// Inside the directory the compiler runs in, the name goes through
    /// `/proc/self/cwd`. A target directory anywhere else is held open on
    /// a descriptor and named through that, for crates rustc writes
    /// itself: a linker would have to be trusted to keep the descriptor.
    /// Returns the argument to replace, and the directory to hold open.
    /// Enable canonical target bind-mounting for this compilation when
    /// unprivileged user+mount namespaces are permitted on this kernel.
    pub fn enable_mount(&mut self, cache: &Path) {
        if self.tool
            || !self.remap
            || !self.facts.compiles()
            || self.roots.path(roots::TARGET).is_none()
        {
            return;
        }
        if let Some(mp) = crate::mount::available(cache) {
            self.mount = Some(mp);
            self.descriptor = false;
            let (hidden, shown) = match self.can_hide() {
                Some(shown) => (true, shown),
                None => (false, None),
            };
            self.shown = shown;
            self.hidden.store(hidden, HIDDEN_ORDER);
        } else {
            let _ = self.told.set(
                "its target directory can be mounted nowhere else here (JATO_MOUNT=0, or the system does not allow it)"
                    .to_owned(),
            );
        }
    }

    /// Whether an option of the command line holds `word` in its value.
    fn said(&self, at: usize, option: &str, word: &[u8]) -> bool {
        let args = &self.request.args;
        let arg = args[at].as_bytes();
        let value = match arg.strip_prefix(option.as_bytes()) {
            Some(rest) => rest.strip_prefix(b"="),
            None => None,
        }
        .or_else(|| (at > 0 && args[at - 1] == option).then_some(arg));
        value.is_some_and(|value| memchr::memmem::find(value, word).is_some())
    }

    /// Whether the compiler writes a library that describes itself in
    /// packed bytes: one that other programs load.
    fn packed(&self) -> bool {
        (0..self.request.args.len()).any(|at| {
            self.said(at, "--crate-type", b"proc-macro") || self.said(at, "--crate-type", b"dylib")
        })
    }

    /// Whether the directory the compiler runs in is likely to be the same
    /// wherever this crate is compiled: one of Cargo's own copies of a
    /// crate. Only what is worth trying goes by this.
    fn used_elsewhere(&self) -> bool {
        env::var_os("JATO_HIDE").is_some_and(|v| v == "all")
            || in_cargo_sources(&self.request.cwd, &self.request.env)
    }

    /// Whether this compilation can be kept from learning where its target
    /// directory is, and be found out before anybody uses what it made if
    /// it wrote the directory's other name into that. With the place its
    /// workspace is shown at, where it is kept from learning that too.
    fn can_hide(&self) -> Option<Option<PathBuf>> {
        let (real, mp) = self.mounted()?;
        let wanted = env::var_os("JATO_HIDE");
        let args = &self.request.args;
        let options = 0..args.len();
        // Code that is not the compiler's own is known to have run only
        // when it has. A compilation that is likely to run some keeps
        // everything it says back until it is done, and that is worth it
        // where the result can be used elsewhere: for a crate of a
        // checkout only where the checkout is hidden from it as well,
        // since a macro knows the directory the compiler runs in; and
        // never for a library that cannot be looked at afterwards.
        let macros = self.facts.externs.iter().any(|path| shared_library(path));
        let elsewhere = self.used_elsewhere();
        // Clippy looks for its settings from the package's directory up,
        // by the name a variable gives it, and says of none that it read
        // one: its own code goes by where the workspace is.
        let lints = is_clippy_program(Path::new(&self.request.program));
        let names = |said: &OsStr| {
            memchr::memmem::find(said.as_bytes(), real.as_os_str().as_bytes()).is_some()
        };
        // A crate of a checkout can also find a macro through a library it
        // uses, in a directory the compiler searches. One that does would
        // be compiled twice the first time, for nothing. An older Cargo
        // keeps every library of a build in one directory: there a crate
        // that uses no other is still known to find none.
        let found = || {
            !self.facts.externs.is_empty()
                && self.facts.search.iter().any(|dir| {
                    fs::read_dir(dir).is_ok_and(|entries| {
                        entries
                            .flatten()
                            .any(|entry| shared_library(Path::new(&entry.file_name())))
                    })
                })
        };
        let possible = wanted.as_ref().is_none_or(|v| v != "0")
            && self.scope == Scope::Unit
            // The compiler says what it wrote as it goes: that is how its
            // output is looked at before Cargo hears of it.
            && options.clone().any(|at| self.said(at, "--json", b"artifacts"))
            // Nothing stands between Jato and the compiler whose libraries
            // are looked at while it runs. Clippy's is the compiler: Cargo
            // starts it as it starts whatever a workspace's crates go
            // through, with the compiler's name first, which it drops.
            && args.first().is_some_and(|first| {
                first.as_bytes().starts_with(b"-")
                    || (lints && Path::new(first).file_stem() == Some(OsStr::new("rustc")))
            })
            && self
                .roots
                .spellings()
                .iter()
                .filter(|(id, _)| *id == roots::TARGET)
                .count()
                == 1
            && crate::mount::plain(real)
            && crate::mount::plain(mp)
            // Code kept as LLVM's own packed bits holds a name where no
            // look at the bytes finds it.
            && !options.clone().any(|at| {
                self.said(at, "--emit", b"llvm-bc")
                    || self.said(at, "-C", b"linker-plugin-lto")
                    || self.said(at, "--codegen", b"linker-plugin-lto")
                    || args[at].as_bytes().starts_with(b"-Clinker-plugin-lto")
            })
            && !self.request.cwd.starts_with(real);
        if !possible {
            let _ = self.told.set(
                "nothing can be kept from this command (JATO_HIDE=0, a program between Jato and the compiler, a compiler that does not say what it writes, code kept as bitcode, a target directory with more than one name, or a crate inside it)"
                    .to_owned(),
            );
            return None;
        }
        let packed = self.packed();
        let mut hide = Hide {
            real,
            mp,
            packed,
            local: !elsewhere,
            bare: self.facts.incremental.is_none(),
            work: None,
            proof: None,
            said: false,
        };
        // Every variable that names the directory can be given the other
        // name: none is left that says where it is. Nor does an argument
        // other than the one Jato adds, which a compiler without saved
        // state is not given.
        let quiet = |hide: &Hide<'_>| -> Result<(), String> {
            let left = |said: &OsStr| {
                names(said)
                    || hide.work.is_some_and(|(work, _)| {
                        crate::mount::names_root(said.as_bytes(), work.as_os_str().as_bytes())
                    })
            };
            for (name, value) in &self.request.env {
                let given = given(name, value, hide, &self.request.cwd);
                if left(given.as_deref().unwrap_or(value)) {
                    return Err(format!(
                        "the variable {} names it in a way that cannot be replaced",
                        name.to_string_lossy()
                    ));
                }
            }
            let argv = self.argv();
            let kept = target_remap(real);
            if hide
                .argv(&argv)
                .iter()
                .skip(1)
                .any(|arg| *arg != kept && left(arg))
            {
                return Err("an argument names it in a way that cannot be replaced".to_owned());
            }
            Ok(())
        };
        if !(macros && (packed || !elsewhere)) && (elsewhere || !(lints || found())) {
            return match quiet(&hide) {
                Ok(()) => Some(None),
                Err(why) => {
                    let _ = self.told.set(why);
                    None
                }
            };
        }
        // A crate of a checkout that may run code not its own. It is
        // worth hiding only together with its checkout.
        if elsewhere {
            let _ = self.told.set(
                "it runs code that is not the compiler's own and writes a library that programs load, which cannot be looked at for the name of a place"
                    .to_owned(),
            );
            return None;
        }
        let at = crate::mount::work_mountpoint(mp);
        let shown = self.shows_work(&at, wanted.as_deref()).and_then(|work| {
            hide.work = Some((work, &at));
            hide.local = false;
            quiet(&hide)
        });
        match shown {
            // Whether it is, is decided once the cache was asked.
            Ok(()) => Some(Some(at)),
            Err(why) => {
                log(
                    self.name(),
                    format_args!("its compiler is told where its workspace is: {why}"),
                );
                let _ = self.told.set(why);
                None
            }
        }
    }

    /// Whether the compilation is of a kind that is shown its workspace
    /// at a place of Jato's own when it may run code that is not the
    /// compiler's. Nothing such a compiler says is passed on before it has
    /// ended. That is no loss where it says what Cargo waits for only at
    /// its end, as a compiler that writes nothing but metadata does, or
    /// where nobody waits for it: a program, a test. A library with code
    /// tells Cargo of its metadata long before its code is done, and the
    /// crates that use it start then: `JATO_HIDE_LIBRARIES=0` keeps such
    /// a library told, for measuring what that costs.
    fn nobody_waits(&self) -> bool {
        self.facts.metadata_only()
            || self.facts.links
            || env::var_os("JATO_HIDE_LIBRARIES").is_none_or(|v| v != "0")
    }

    /// What a compiler made of the same sources in another checkout, as
    /// it is said to a process that looks at what its compiler made
    /// itself.
    pub fn proof_said(&self) -> Option<Vec<u8>> {
        self.hide()?.proof.map(Made::said)
    }

    /// Whether a result made where `pins` say is one to measure this
    /// compilation by. The same bytes from two places say nothing of code
    /// that makes the same of both: a length where the two names are as
    /// long, a depth where they have as many parts, a last part where
    /// they end alike. So the workspace it was made in has to be named
    /// unlike the place this compiler is shown its workspace at in all
    /// three, and its target directory unlike that one's place in
    /// length: nearly every target directory ends alike, and is as far
    /// down as its workspace says.
    fn unlike_its_place(&self, pins: &[(u8, PathBuf)]) -> Result<(), String> {
        let (Some(at), Some(mp)) = (self.shown.as_deref(), self.mount.as_deref()) else {
            return Err("this compiler is shown its workspace nowhere else".to_owned());
        };
        let parts = |path: &Path| path.components().count();
        let mut placed = false;
        for (root, was) in pins {
            let (place, what) = match *root {
                roots::WORK => (at, "workspace"),
                roots::TARGET => (mp, "target directory"),
                _ => continue,
            };
            let work = *root == roots::WORK;
            let alike = if was.as_os_str().len() == place.as_os_str().len() {
                "is as long as"
            } else if work && parts(was) == parts(place) {
                "has as many parts as"
            } else if work && was.file_name() == place.file_name() {
                "ends like"
            } else {
                placed |= *root == roots::WORK;
                continue;
            };
            // Which place, is not said: Cargo keeps a wrapper's lines.
            return Err(format!(
                "the name of its {what}, {}, {alike} that of the place a compiler is shown one at",
                was.display()
            ));
        }
        if placed {
            Ok(())
        } else {
            Err("it does not say where its workspace was".to_owned())
        }
    }

    /// Whether a lookup for this compilation is to say what a compiler
    /// made of the same sources in another checkout.
    pub fn wants_proof(&self) -> bool {
        self.shown.is_some() && self.hidden()
    }

    /// After the cache was asked and before the compiler runs: a compiler
    /// is shown its workspace elsewhere only to find out whether what a
    /// compiler made of the same sources in another checkout, where it
    /// was told where its workspace is, comes out the same here. Code
    /// that is not the compiler's own can make something of the name it
    /// is given that does not hold the name, a length or a hash, and
    /// nothing it wrote would show that. Without a result to measure by,
    /// the compiler is told where its workspace is, as it always was, and
    /// its result is the one the next checkout measures by.
    pub fn settle_proof(&self, proof: Option<Vec<Made>>) {
        if !self.wants_proof() {
            return;
        }
        // Where the workspace is shown is not said: a wrapper's lines are
        // kept by Cargo with what the compiler said.
        let unproven = hides_unproven();
        match proof {
            Some(made) => {
                let _ = self.proof.set(made);
                log(
                    self.name(),
                    "its compiler is shown its workspace elsewhere: another checkout compiled the same sources, and what this one makes is compared with that",
                );
            }
            None if unproven => log(
                self.name(),
                "its compiler is shown its workspace elsewhere: JATO_HIDE=unproven, with nothing to compare what it makes with",
            ),
            None => {
                self.stay_real();
                log(
                    self.name(),
                    "its compiler is told where its workspace is: nothing another checkout made of the same sources is there to measure it by",
                );
            }
        }
    }

    /// The workspace this compilation can be shown at `at`, or why it
    /// cannot.
    fn shows_work(&self, at: &Path, wanted: Option<&OsStr>) -> Result<&Path, String> {
        if wanted.is_some_and(|v| v == "target") {
            return Err("JATO_HIDE=target".to_owned());
        }
        if self.packed() {
            return Err(
                "what it writes cannot be looked at for another name of the workspace".to_owned(),
            );
        }
        if !self.nobody_waits() {
            return Err(
                "JATO_HIDE_LIBRARIES=0 keeps a library with code saying what Cargo waits for"
                    .to_owned(),
            );
        }
        let Some(work) = self.roots.path(roots::WORK) else {
            return Err("it has no workspace".to_owned());
        };
        // Clippy looks for its settings in the directory it is told, or
        // in the package's, and then in every directory above: what is
        // above the workspace it finds only from where the workspace is.
        // Compiling twice to learn that again every day is not worth it.
        if is_clippy_program(Path::new(&self.request.program)) {
            if self
                .request
                .env
                .get(OsStr::new("CLIPPY_CONF_DIR"))
                .is_some_and(|dir| Path::new(dir).starts_with(work))
            {
                return Err("Clippy is told where in it its settings are".to_owned());
            }
            let settings = |dir: &Path| {
                [".clippy.toml", "clippy.toml"]
                    .iter()
                    .any(|name| fs::symlink_metadata(dir.join(name)).is_ok())
            };
            if work.ancestors().skip(1).any(settings) {
                return Err("Clippy's settings are above it".to_owned());
            }
            // Nor would it find nothing above the place it is shown.
            if at.ancestors().skip(1).any(settings) {
                return Err("there are settings for Clippy above the cache".to_owned());
            }
        }
        if work != self.request.cwd
            || self
                .roots
                .spellings()
                .iter()
                .filter(|(id, _)| *id == roots::WORK)
                .count()
                != 1
        {
            return Err("its workspace has more than one name".to_owned());
        }
        if !crate::mount::plain(work) || !crate::mount::plain(at) {
            return Err("its workspace has a name that would have to be quoted".to_owned());
        }
        let around = at.parent().unwrap_or(at);
        if around.starts_with(work) || work.starts_with(around) {
            return Err("the cache is inside it".to_owned());
        }
        // More than a checkout: the compiler, or what a person keeps at
        // home, would be named through the mountpoint as well.
        let inside = |path: &OsStr| Path::new(path).starts_with(work);
        if inside(&self.request.program)
            || ["HOME", "CARGO_HOME", "RUSTUP_HOME"]
                .iter()
                .filter_map(|name| self.request.env.get(OsStr::new(name)))
                .any(|value| inside(value))
        {
            return Err("the workspace holds the compiler or a home directory".to_owned());
        }
        Ok(work)
    }

    /// Whether the compiler is kept from learning where its target
    /// directory is.
    pub fn hidden(&self) -> bool {
        self.mount.is_some() && self.hidden.load(HIDDEN_ORDER)
    }

    /// From here on this compilation is one made where it is, as every
    /// compilation was before any could be hidden from.
    pub fn stay_real(&self) {
        self.hidden.store(false, HIDDEN_ORDER);
    }

    /// What whoever starts the compiler needs to hide the target directory
    /// from it.
    pub fn hide(&self) -> Option<Hide<'_>> {
        let (real, mp) = self.mounted().filter(|_| self.hidden())?;
        let work = self
            .shown
            .as_deref()
            .and_then(|at| Some((self.roots.path(roots::WORK)?, at)));
        Some(Hide {
            real,
            mp,
            packed: self.packed(),
            local: work.is_none() && !self.used_elsewhere(),
            bare: self.facts.incremental.is_none(),
            work,
            proof: self.proof.get().map(Vec::as_slice),
            said: self.says_target(real),
        })
    }

    /// Whether the compiler is given `CARGO_TARGET_DIR` naming the place
    /// its target directory is shown at, where the build was started with
    /// the variable naming the end of the directory's name.
    /// `JATO_SAY_TARGET=0` leaves the variable as it was.
    fn says_target(&self, real: &Path) -> bool {
        !self.unsaid.load(HIDDEN_ORDER)
            && says_alike()
            && self
                .request
                .env
                .get(OsStr::new(TARGET_DIR))
                .is_some_and(|said| names_from(said, &self.request.cwd, real))
    }

    /// The process that started the compiler did not say that it gave it
    /// the variable: one of another version of Jato, which left the
    /// variable as it was. What is recorded is what the compiler saw.
    pub fn left_unsaid(&self) {
        self.unsaid.store(true, HIDDEN_ORDER);
    }

    /// The `CARGO_TARGET_DIR` this build was started with, as a record
    /// keeps one, for a compiler that is kept from its target directory
    /// in a build whose variable said no more than which directory Cargo
    /// uses. A lookup for it takes a result made for a caller that said
    /// the same, as it always did; one whose compiler was told where its
    /// directory is by a variable that said no more, to measure this
    /// compiler by; and one that came out the same whether the variable
    /// was set or not.
    pub fn target_dir_said(&self) -> Option<Option<Vec<u8>>> {
        let hide = self.hide()?;
        let said = self.request.env.get(OsStr::new(TARGET_DIR));
        (says_alike() && says_no_more(said.map(|v| v.as_os_str()), &self.request.cwd, hide.real))
            .then(|| said.map(|said| self.roots.mark_os(said).into_owned()))
    }

    /// The lookup found a result to measure this compiler by, made by a
    /// compiler that was told where its target directory is: whether
    /// `CARGO_TARGET_DIR` was set for that one, where its record says.
    pub fn measured_by(&self, set: Option<bool>) {
        self.measure_said
            .store(set.map_or(0, |set| 1 + u8::from(set)), HIDDEN_ORDER);
    }

    /// Whether this compiler, which came out the same as one in another
    /// checkout, was given `CARGO_TARGET_DIR` where that one was not, or
    /// the reverse: neither went by whether the variable is set.
    fn either_way(&self) -> bool {
        let here = self.request.env.contains_key(OsStr::new(TARGET_DIR));
        self.proof.get().is_some()
            && self.target_dir_said().is_some()
            && match self.measure_said.load(HIDDEN_ORDER) {
                1 => here,
                2 => !here,
                _ => false,
            }
    }

    /// Before the compiler runs: a command whose output named the place it
    /// was compiled under is compiled where it is, for as long as that is
    /// remembered.
    pub fn settle_hidden(&self, store: &Store, recipe: &Digest) {
        if !self.hidden() {
            return;
        }
        let remembered = store
            .get_aux(crate::index::AUX_KIND_PROBE, &real_key(recipe))
            .map(|(at, said)| (unix_secs().saturating_sub(at), said))
            .filter(|(age, said)| said.as_slice() == b"yes" && (0..REAL_FOR).contains(age));
        let Some((age, _)) = remembered else {
            // A crate whose source asked for a variable that names its
            // workspace the last time it was compiled here would be
            // compiled twice: once to be found out.
            if let Some(why) = self.asked_before() {
                self.stay_real();
                let place = if self.shown.is_some() {
                    "workspace"
                } else {
                    "target directory"
                };
                log(
                    self.name(),
                    format_args!("compiled where its {place} is: {why}"),
                );
                let _ = self.told.set(why);
            }
            return;
        };
        self.stay_real();
        let _ = self.told.set(format!(
            "a compilation of it that was kept from learning where its {} is had to be made again where that is, which is remembered for the command",
            if self.shown.is_some() {
                "workspace"
            } else {
                "target directory"
            }
        ));
        // As long as the command is asked for, it is remembered.
        if age >= REAL_AGAIN {
            self.remember_real(store, recipe);
        }
        self.remembered.store(1, HIDDEN_ORDER);
        log(
            self.name(),
            if self.shown.is_some() {
                "compiled where its workspace is, as it had to be before"
            } else {
                "compiled where its target directory is, as it had to be before"
            },
        );
    }

    /// What the dep-info this compilation left in its output directory
    /// the last time says of a compiler that is to be shown its workspace
    /// elsewhere: that its source went by a variable which names the
    /// workspace, for more than including a file. Only where to compile
    /// goes by this. What is made of the compilation never does.
    fn asked_before(&self) -> Option<String> {
        let hide = self.hide()?;
        if !self.facts.dep_info || (hide.work.is_none() && !hide.said) {
            return None;
        }
        let name = format!("{}{}.d", self.facts.name, self.facts.extra_filename);
        let text = read_limited(&self.facts.hint.as_ref()?.join(name), MAX_DEP_INFO).ok()?;
        if hide.said && asks_target_dir(&text) {
            return Some(ASKS_TARGET_DIR.to_owned());
        }
        hide.work?;
        let asked: Vec<&[u8]> = text
            .split(|b| *b == b'\n')
            .filter_map(|line| line.strip_prefix(b"# env-dep:"))
            .map(|line| &line[..memchr::memchr(b'=', line).unwrap_or(line.len())])
            .filter(|name| {
                let name = OsStr::from_bytes(name);
                self.request
                    .env
                    .get(name)
                    .is_some_and(|value| given(name, value, &hide, &self.request.cwd).is_some())
            })
            .collect();
        let real = |path: &Path| self.request.cwd.join(path);
        match asks_for_more(&text, &asked, real) {
            Knows::Name(why) => Some(why),
            _ => None,
        }
    }

    /// After a compilation that had to be made again where it is because
    /// its output named the mountpoint.
    pub fn remember_real(&self, store: &Store, recipe: &Digest) {
        store.put_aux(crate::index::AUX_KIND_PROBE, &real_key(recipe), b"yes");
    }

    /// The variables as the compiler is given them. Where the target
    /// directory is hidden from it, every one that names the directory
    /// names the mountpoint, and one more says where that is: a result
    /// that went by any of them holds wherever a compiler is shown its
    /// target directory at the same place, and nowhere else.
    pub fn seen_env(&self) -> std::borrow::Cow<'_, Env> {
        let Some(hide) = self.hide() else {
            return std::borrow::Cow::Borrowed(&self.request.env);
        };
        let mut env = self.request.env.clone();
        env.insert(
            OsStr::from_bytes(crate::manifest::MOUNT_AT).to_owned(),
            hide.mp.into(),
        );
        if hide.said {
            // As a build that names the directory in full has it: the
            // compiler is given the same, and the result is one for both.
            env.insert(TARGET_DIR.into(), hide.real.into());
        }
        if self.target_dir_said().is_some() {
            // A result that says so came out the same with the variable
            // set and not set, and is one for a build that says no more
            // than which directory Cargo uses, either way.
            env.insert(
                OsStr::from_bytes(crate::manifest::SAID_ALIKE).to_owned(),
                "either".into(),
            );
        }
        if let Some((_, at)) = hide.work {
            // A result made without another to compare it with is one of
            // its own kind: it answers only where that is asked for.
            let mut at = at.as_os_str().to_owned();
            if hides_unproven() {
                at.push(UNPROVEN);
            }
            env.insert(OsStr::from_bytes(crate::manifest::WORK_AT).to_owned(), at);
        }
        std::borrow::Cow::Owned(env)
    }

    /// What the process that starts the compiler is told of this: nothing,
    /// to hide the directory, and that what is written cannot be looked at.
    pub fn hide_byte(&self) -> u8 {
        self.hide().map_or(0, |hide| hide.byte())
    }

    /// The compiler ran again knowing where its target directory is: what
    /// is recorded is that run, and where the first one's output named
    /// the mountpoint the next compilation starts that way.
    pub fn went_real(&self, store: &Store, recipe: &Digest, named: bool, why: &str) {
        let place = if self.shown.is_some() {
            "workspace"
        } else {
            "target directory"
        };
        log(
            self.name(),
            format_args!("runs again where its {place} is: {why}"),
        );
        // Twice the time, and for a crate of a checkout no result that
        // another checkout could use: worth knowing which and why.
        self.explain(&format!(
            "its compiler ran again where its {place} is: {why}"
        ));
        store.count_now("hidden_again", 1);
        self.stay_real();
        if named {
            self.remember_real(store, recipe);
        } else {
            // If it goes well this time, it failed for the name it was given.
            self.remembered.store(3, HIDDEN_ORDER);
        }
    }

    /// After a compilation made where it is was recorded: whether it still
    /// went by where its target directory is.
    pub fn review_real(&self, store: &Store, recipe: &Digest) {
        let remembered = self.remembered.load(HIDDEN_ORDER);
        if remembered == 0 {
            return;
        }
        if remembered == 3 {
            self.remember_real(store, recipe);
        } else if !self.signs.load(HIDDEN_ORDER) {
            store.put_aux(crate::index::AUX_KIND_PROBE, &real_key(recipe), b"no");
            log(
                self.name(),
                if self.shown.is_some() {
                    "no longer goes by where its workspace is"
                } else {
                    "no longer goes by where its target directory is"
                },
            );
        }
    }

    /// `(real_target, canonical_mountpoint)` when this compilation runs inside
    /// a private target mount namespace.
    pub fn mounted(&self) -> Option<(&Path, &Path)> {
        Some((self.roots.path(roots::TARGET)?, self.mount.as_deref()?))
    }

    fn aliased_out_dir(&self) -> Option<(usize, OsString, Option<&Path>)> {
        let at = self.facts.out_dir_at?;
        if !self.remap || self.tool || self.scope != Scope::Unit {
            return None;
        }
        let out = self.facts.hint.as_ref()?;
        // Only alias a directory we can reach through the target root
        // after the compiler exits. Paths Cargo must escape, for example,
        // are deliberately not treated as portable roots.
        let target = self.roots.path(roots::TARGET)?;
        let relative = out.strip_prefix(target).ok()?;
        let (alias, rest, held) = if let Some((_, mp)) = self.mounted() {
            (mp, relative, None)
        } else if let Ok(rest) = out.strip_prefix(&self.request.cwd) {
            (Path::new(WORK_ALIAS), rest, None)
        } else {
            if self.facts.incremental.is_none() || self.facts.links || !self.descriptor {
                return None;
            }
            (Path::new(HELD_ALIAS), relative, Some(target))
        };
        if rest.as_os_str().is_empty() || crate::mount::has_parent(rest) || self.escapes {
            return None;
        }
        let mut arg = OsString::new();
        if self.request.args[at].as_bytes().starts_with(b"--out-dir=") {
            arg.push("--out-dir=");
        }
        arg.push(alias.join(rest));
        Some((at, arg, held))
    }

    /// The directory the compiler has to be started with on descriptor
    /// `HELD_FD`, if its output directory is named through it.
    pub fn held(&self) -> Option<&Path> {
        self.aliased_out_dir()?.2
    }

    /// Whether what the compiler saves here is of use anywhere else.
    pub(crate) fn state_travels(&self) -> bool {
        self.facts.incremental.is_some() && self.aliased_out_dir().is_some()
    }

    /// Identifies the output directory as the compiler is given it.
    fn out_dir_given(&self) -> Digest {
        let given = match (self.aliased_out_dir(), self.facts.out_dir_at) {
            (Some((_, arg, _)), _) => arg,
            (None, Some(at)) => self.request.args[at].clone(),
            (None, None) => OsString::new(),
        };
        *blake3::hash(given.as_bytes()).as_bytes()
    }

    /// The command line to run, which for a compilation names aliases for
    /// the roots.
    pub fn argv(&self) -> Vec<OsString> {
        self.command_line(
            &self
                .aliased_out_dir()
                .map(|(at, arg, _)| (at, arg))
                .into_iter()
                .collect::<Vec<_>>(),
            None,
        )
    }

    /// The command line with some arguments replaced and one more option.
    fn command_line(&self, replaced: &[(usize, OsString)], extra: Option<&str>) -> Vec<OsString> {
        let args = &self.request.args;
        let mut argv = vec![self.request.program.clone()];
        // Another wrapper is given the compiler's path first. Options start
        // after it.
        let options = args
            .iter()
            .position(|a| a.as_bytes().starts_with(b"-"))
            .unwrap_or(0);
        let mounted = self.mounted();
        // When there is no bind mount, give the compiler its *own*
        // dependency arguments through the same directory as its
        // outputs. A literal absolute include in the source still
        // reaches the observer by its original name.
        let local = if mounted.is_none() && self.remap && !self.tool {
            self.roots.path(roots::TARGET).and_then(|target| {
                let alias = if let Ok(rest) = target.strip_prefix(&self.request.cwd) {
                    Path::new(WORK_ALIAS).join(rest)
                } else if self.held() == Some(target) {
                    PathBuf::from(HELD_ALIAS)
                } else {
                    return None;
                };
                Some((target, alias))
            })
        } else {
            None
        };
        let arg = |i: usize| {
            if let Some((_, new)) = replaced.iter().find(|(at, _)| *at == i) {
                return new.clone();
            }
            // Keep output redirection and the translation of Make rules
            // in agreement. A compiler with no alias sees the original.
            if self.facts.out_dir_at == Some(i) {
                return args[i].clone();
            }
            let prev = i.checked_sub(1).map(|p| args[p].as_os_str());
            let dirs = mounted.or_else(|| {
                let (target, alias) = local.as_ref()?;
                let arg = args[i].as_bytes();
                (matches!(
                    prev.map(OsStr::as_bytes),
                    Some(b"--extern" | b"-L" | b"--out-dir")
                ) || arg.starts_with(b"--extern=")
                    || arg.starts_with(b"--out-dir=")
                    || arg.starts_with(b"-L"))
                .then_some((*target, alias.as_path()))
            });
            if let Some((target, alias)) = dirs
                && let Some(rewritten) = crate::mount::rewrite_arg(prev, &args[i], target, alias)
            {
                return rewritten;
            }
            args[i].clone()
        };
        argv.extend((0..options).map(arg));
        argv.extend(extra.map(OsString::from));
        if self.remap {
            // Later options win, so the user's own remappings still apply,
            // and the target directory wins over a workspace containing it.
            let option = if self.tool {
                C_MAP
            } else {
                "--remap-path-prefix="
            };
            for (root, alias) in [(roots::WORK, WORK_ALIAS), (roots::TARGET, TARGET_ALIAS)] {
                if let Some(path) = self.roots.path(root) {
                    let mut arg = OsString::from(option);
                    arg.push(path);
                    arg.push("=");
                    arg.push(alias);
                    argv.push(arg);
                }
            }
            // Whatever the compiler writes of where its output went reads
            // as it would have under the directory's own name.
            if self.held().is_some() {
                argv.push(format!("--remap-path-prefix={HELD_ALIAS}={TARGET_ALIAS}").into());
            }
            if let Some((_, mp)) = mounted {
                let mut map = OsString::from("--remap-path-prefix=");
                map.push(mp);
                map.push("=");
                map.push(TARGET_ALIAS);
                argv.push(map);
            }
        }
        argv.extend((options..args.len()).map(arg));
        argv
    }

    /// This compilation's command line pointed at a crate of one line and
    /// at directories of its own, to learn what the compiler writes into
    /// its saved state for these options. `other` adds an option that
    /// changes nothing but that.
    fn probe(&self, source: &Path, scratch: &Path, other: bool) -> Option<Vec<OsString>> {
        let args = &self.request.args;
        let with = |at: usize, name: &str, path: PathBuf| {
            let mut arg = OsString::new();
            let text = args[at].to_string_lossy();
            if let Some(prefix) = text.find(name).filter(|_| !name.is_empty()) {
                arg.push(&text[..prefix + name.len()]);
            }
            arg.push(path);
            (at, arg)
        };
        let out_dir = self.facts.out_dir_at?;
        let out_name = if args[out_dir].as_bytes().starts_with(b"--out-dir=") {
            "--out-dir="
        } else {
            ""
        };
        let replaced = [
            (self.facts.source_at?, source.as_os_str().to_owned()),
            with(out_dir, out_name, scratch.join("out")),
            with(
                self.facts.incremental_at?,
                "incremental=",
                scratch.join("state"),
            ),
        ];
        let extra = other.then_some("--remap-path-prefix=/nonexistent/jato/probe=/nowhere");
        let mut argv = self.command_line(&replaced, extra);
        // A compiler that is shown its workspace elsewhere is given
        // another command line, and saves its state for that one.
        if let Some(hide) = self.hide().filter(|hide| hide.work.is_some()) {
            argv = hide.argv(&argv);
        }
        // Nothing is wanted from the probe but the state it saves. Which
        // linker runs is not among the options rustc compares.
        argv.extend(["-C", "linker=true"].map(OsString::from));
        Some(argv)
    }

    /// Files a tool keeps for its own later runs: locks, and what rustc
    /// saves to compile incrementally. They are neither inputs nor outputs.
    fn recorded_path<'a>(&self, path: &'a Path) -> Option<(u8, &'a Path)> {
        let name = path.file_name().and_then(OsStr::to_str).unwrap_or_default();
        if name.starts_with(".cargo-") && name.ends_with("lock")
            || name.starts_with(".package-cache")
            || name.starts_with(".global-cache")
        {
            return None;
        }
        let (root, rest) = self.roots.split(path);
        if root == roots::TARGET
            && rest
                .components()
                .take(3)
                .any(|c| c.as_os_str() == "incremental")
        {
            return None;
        }
        Some((root, rest))
    }

    /// Compilations are counted apart from the questions Cargo and build
    /// scripts ask the compiler, which take no time worth saving, and from
    /// whole builds.
    pub fn counter(&self, event: &'static str) -> &'static str {
        if self.tool {
            return match event {
                "hit" => "tool_hit",
                "miss" => "tool_miss",
                "stored" => "tool_stored",
                _ => "tool_uncacheable",
            };
        }
        match (self.scope, self.facts.compiles(), event) {
            (Scope::Unit, true, _) => event,
            (Scope::Unit, false, "hit") => "query_hit",
            (Scope::Unit, false, "miss") => "query_miss",
            (Scope::Unit, false, "stored") => "query_stored",
            (Scope::Unit, false, _) => "query_uncacheable",
            (Scope::Build, _, "hit") => "build_hit",
            (Scope::Build, _, "miss") => "build_miss",
            (Scope::Build, _, "stored") => "build_stored",
            (Scope::Build, ..) => "build_uncacheable",
        }
    }

    /// Whether this compiler writes below a profile named like `profile`
    /// in the same target directory.
    ///
    /// A script can give Cargo a directory it made several levels
    /// below the outer target. With --target, rustc also searches
    /// the host profile beside the directory for that machine.
    /// Match the profile to the compiler's output in either layout.
    fn own_profile(&self, profile: &Path) -> bool {
        let (Some(root), Some(out)) = (profile.parent(), self.facts.hint.as_deref()) else {
            return false;
        };
        out.strip_prefix(root)
            .ok()
            .and_then(crate::target_lock::profile)
            .is_some_and(|p| p.file_name() == profile.file_name())
    }

    /// The directories Cargo itself has rustc search for the libraries
    /// of other crates: the `deps` of a profile, or with a directory to
    /// each unit the one of every library further down the graph. rustc
    /// reads the names there before it opens the source, while the
    /// compilers of those crates still add files: a library's archive
    /// follows its metadata, which is all that Cargo waits for. It opens
    /// each crate it uses. In order, to be looked up in.
    fn cargo_searched(&self) -> Vec<PathBuf> {
        if !self
            .request
            .env
            .contains_key(OsStr::new("CARGO_CRATE_NAME"))
        {
            return Vec::new();
        }
        let shared = self.facts.search.iter().filter(|path| {
            path.ends_with("deps")
                && path
                    .parent()
                    .is_some_and(|profile| self.own_profile(profile))
        });
        // Cargo can name several hundred of these for one compilation.
        let units = self.facts.dependencies.iter().filter(|path| {
            library_unit_profile(path).is_some_and(|profile| self.own_profile(profile))
        });
        let mut searched: Vec<PathBuf> = shared.chain(units).cloned().collect();
        searched.sort_unstable();
        searched.dedup();
        searched
    }

    pub fn observer(&self, store: &Store) -> observe::Config {
        let mut ignore = vec![store.dir.clone()];
        ignore.extend(crate::roots::own_jato_paths().iter().cloned());
        ignore.extend(self.facts.incremental.clone());
        // The tokens a build shares among its compilers, where they are
        // in a pipe with a name.
        ignore.extend(
            crate::jobs::TOLD_IN
                .iter()
                .filter_map(|name| self.request.env.get(OsStr::new(name)))
                .filter_map(|said| crate::jobs::named_pipe(said)),
        );
        observe::Config {
            predecessors: None,
            recheck: None,
            roots: self.roots.clone(),
            test_event_limit: None,
            fast: observe::fast_library(&store.dir),
            ignore,
            // Only rustc's initial scan of the directories Cargo has it
            // search. A macro can use a listing there too.
            unlisted: if self.facts.source.is_some() {
                self.cargo_searched()
            } else {
                Vec::new()
            },
            state: self.facts.incremental.clone(),
            programs_in: None,
            vouched: Default::default(),
            mount: self
                .mounted()
                .map(|(real, mp)| (mp.to_owned(), real.to_owned())),
            shown: self.hide().and_then(|hide| hide.shown()),
        }
    }
}

/// The profile of `<profile>/build/<package>/<unit>/out`, where a Cargo
/// with separate output directories keeps one library's files. A build
/// script's `OUT_DIR` has the same form, a `run` directory beside it and
/// nobody writing to it once a compiler is told to search it.
fn library_unit_profile(path: &Path) -> Option<&Path> {
    if path.file_name()? != "out" {
        return None;
    }
    let unit = path.parent()?;
    let hash = unit.file_name()?.as_encoded_bytes();
    if hash.len() != 16 || !hash.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let build = unit.parent()?.parent()?;
    if build.file_name()? != "build" {
        return None;
    }
    match fs::symlink_metadata(unit.join("run")) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => build.parent(),
        _ => None,
    }
}

/// What tells one processor model from another, for code compiled to use
/// whatever this machine has.
fn cpu() -> Vec<u8> {
    let info = fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let mut id = Vec::new();
    for key in ["model name", "flags", "Features", "CPU part"] {
        if let Some(line) = info.lines().find(|l| l.starts_with(key)) {
            id.extend_from_slice(line.as_bytes());
        }
    }
    id
}

pub(crate) fn encode_detail(code: i32, stdout: &[u8], stderr: &[u8]) -> Vec<u8> {
    let mut detail = Vec::with_capacity(stdout.len() + stderr.len() + 12);
    detail.extend_from_slice(&code.to_le_bytes());
    detail.extend_from_slice(&(stdout.len() as u64).to_le_bytes());
    detail.extend_from_slice(stdout);
    detail.extend_from_slice(stderr);
    detail
}

pub(crate) fn decode_detail(detail: &[u8]) -> Option<(i32, &[u8], &[u8])> {
    let code = i32::from_le_bytes(detail.get(..4)?.try_into().ok()?);
    let len = u64::from_le_bytes(detail.get(4..12)?.try_into().ok()?) as usize;
    let rest = &detail[12..];
    (len <= rest.len()).then(|| (code, &rest[..len], &rest[len..]))
}

/// Cached manifest state inside `LookupCache`, lazily decoded only as far as
/// each lookup stage needs (`Raw` for pinned-out builds, `Core` for `reuse`,
/// `Full` for `mostly_built` and `start_from`).
enum CachedManifest {
    Raw(Vec<u8>),
    Core(Manifest, Vec<u8>),
    Full(Manifest),
}

impl CachedManifest {
    fn into_full(self) -> Result<Manifest> {
        match self {
            Self::Raw(raw) => Manifest::decode_from_raw(&raw),
            Self::Core(mut m, tail) => {
                m.decode_tail(&tail)?;
                Ok(m)
            }
            Self::Full(m) => Ok(m),
        }
    }
}

/// Decoded manifests and path observations shared across `reuse`,
/// `mostly_built`, and `start_from` for a single whole-build lookup so large
/// build manifests are decoded once and unchanged inputs are stat'd once.
#[derive(Default)]
pub struct LookupCache {
    candidates: Option<Vec<crate::cas::Candidate>>,
    manifests: HashMap<Digest, CachedManifest>,
    seen: crate::manifest::SeenCache,
    before: Option<libc::timespec>,
}

impl LookupCache {
    pub fn new(roots: &Roots) -> Self {
        Self {
            before: time_before(roots),
            ..Self::default()
        }
    }
}

/// A near restore can reuse source observations from the earlier exact
/// lookup. Its outputs must predate those observations as well.
fn restore_time(roots: &Roots, cache: Option<&LookupCache>) -> Option<libc::timespec> {
    cache.map_or_else(|| time_before(roots), |c| c.before)
}

#[cfg(target_os = "linux")]
fn prepare_unit_plans(
    job: &Job,
    store: &Store,
    manifest: &Manifest,
    report: Option<&Report>,
    recipe: &Digest,
) -> [crate::cas::PlanWrite; 2] {
    let mut check = crate::cas::PlanWrite::default();
    let mut build = crate::cas::PlanWrite::default();
    let mut guards = crate::diag::UnitGuards::new(job);
    let unit = crate::diag::UnitInputs::new(&job.roots, manifest, report);
    crate::diag::prepare_unit_plan(job, store, &unit, recipe, &mut check, guards.as_mut());
    crate::direct_test::prepare_unit_plan(job, store, &unit, recipe, &mut build, guards.as_mut());
    [check, build]
}

/// Restore one unit and prepare its plans while all of its files are
/// still in place. Only the index writes may wait for other hits.
pub fn reuse_unit(
    job: &Job,
    store: &mut Store,
    recipe: &Digest,
    checked: &mut UnitLookup,
    pending: Option<&mut [crate::cas::PlanWrite; 2]>,
) -> Result<Option<(Outcome, Manifest)>> {
    let found = lookup(job, store, recipe, Lookup::Unit(checked))?;
    #[cfg(target_os = "linux")]
    if let Some((_, manifest)) = &found
        && job.scope == Scope::Unit
        && job.selected_by_caller
    {
        let plans = prepare_unit_plans(job, store, manifest, None, recipe);
        if let Some(output) = pending {
            *output = plans;
        } else {
            store.refresh_unit_plans(plans);
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = pending;
    Ok(found)
}

/// Look for a recorded result that holds here and put its files in place.
/// For a whole build, `tree` leaves files that already hold the right bytes
/// and writes the others on several threads.
pub fn reuse_cached(
    job: &Job,
    store: &mut Store,
    recipe: &Digest,
    cache: &mut LookupCache,
) -> Result<Option<(Outcome, Manifest)>> {
    lookup(job, store, recipe, Lookup::Build(cache))
}

#[derive(Default)]
pub struct UnitLookup {
    // Keep exactly the variants seen by a missed lookup. Asking again
    // after the miss can hide a publication that landed during the check.
    candidates: Vec<crate::cas::Candidate>,
    // A scheduling hint for a tool, never evidence that a result holds.
    changed_input: Option<Digest>,
    // What a compiler made of the same sources in another checkout, where
    // it was told where its workspace is.
    proof: Option<Vec<Made>>,
}

impl UnitLookup {
    /// What the lookup found that a compiler in another checkout made of
    /// the same sources, for a compiler that is to be shown its workspace
    /// elsewhere.
    pub fn take_proof(&mut self) -> Option<Vec<Made>> {
        self.proof.take()
    }
}

/// A file as a compiler made it in another checkout: where it is in the
/// target directory, how long, and its digest.
pub struct Made {
    path: PathBuf,
    size: u64,
    digest: Digest,
    mode: u32,
    /// Not to compare with: to put in the place of what the compiler here
    /// made, once that came out the same. See [`adopt`].
    take: bool,
}

/// In the byte that says how a compiler is hidden from, to the process
/// that starts it and looks at what it made itself: what a compiler made
/// in another checkout follows.
pub const PROOF_FOLLOWS: u8 = 32;

impl Made {
    /// As said to the process that starts the compiler.
    fn said(made: &[Made]) -> Vec<u8> {
        let mut w = crate::wire::Writer(Vec::new());
        w.number(made.len() as u64);
        for file in made {
            w.bytes(file.path.as_os_str().as_bytes());
            w.number(file.size);
            w.bytes(&file.digest);
            w.number(u64::from(file.mode));
            w.0.push(file.take.into());
        }
        w.0
    }

    /// What [`Made::said`] wrote.
    pub fn heard(said: &[u8]) -> Result<Vec<Made>> {
        let mut r = crate::wire::Reader(said);
        let mut made = Vec::new();
        for _ in 0..r.count()? {
            let path = PathBuf::from(OsStr::from_bytes(r.bytes()?));
            let size = r.number()?;
            let digest = r.bytes()?.try_into().context("a digest")?;
            let mode = r.number()? as u32;
            let take = r.byte()? != 0;
            made.push(Made {
                path,
                size,
                digest,
                mode,
                take,
            });
        }
        Ok(made)
    }
}

/// What a lookup learned from a compiler's results that are tied to other
/// checkouts.
#[derive(Default)]
struct OtherCheckouts {
    /// The result the miss is explained by is one of them.
    nearest: bool,
    /// How many were compared with the sources here.
    asked: usize,
    /// One of them is of the same sources.
    same: bool,
    /// What of that checkout the result of the same sources is tied to.
    by: &'static str,
    /// What differs here for the first that is not.
    differs: Option<String>,
    /// Why one of the same sources is nothing to measure a compiler here
    /// by.
    no_measure: Option<String>,
}

impl OtherCheckouts {
    /// Why the lookup missed, for someone who wants to know whether
    /// another checkout's work could have been used: `why` is what the
    /// nearest result was turned down for.
    fn said(&self, job: &Job, store: &mut Store, why: &str, proof: bool) -> String {
        if proof {
            // The compiler runs once, as it would have anyway, and its
            // result is every checkout's if it comes out the same.
            store.count("place_proof", 1);
            return "another checkout compiled the same sources where its compiler was told its workspace; this compiler is not told, and what it makes is every checkout's if it is the same".to_owned();
        }
        if self.same {
            // The work was done before and is done again: the case that
            // is worth a reason every time.
            store.count("place_told", 1);
            let reason = self
                .no_measure
                .as_deref()
                .or(job.told.get().map(String::as_str))
                .map(|reason| format!(": {reason}"))
                .unwrap_or_default();
            return format!(
                "another checkout compiled the same sources, and its result is tied to where that checkout's {}; this compiler knows where its own is too{reason}",
                self.by
            );
        }
        match (&self.differs, self.nearest) {
            // The place was the first thing looked at, not the reason.
            (Some(differs), true) => {
                format!("{differs} (the nearest result is another checkout's)")
            }
            _ => why.to_owned(),
        }
    }
}

enum Lookup<'a> {
    Build(&'a mut LookupCache),
    Unit(&'a mut UnitLookup),
}

fn lookup(
    job: &Job,
    store: &mut Store,
    recipe: &Digest,
    mut lookup: Lookup<'_>,
) -> Result<Option<(Outcome, Manifest)>> {
    let lookup_start = Instant::now();
    let mut forget = Vec::new();
    let mut found = store.read(|s| search(job, s, recipe, &mut lookup, &mut forget, lookup_start));
    for key in forget {
        store.forget(key);
    }
    if matches!(&found, Ok(None)) && store.has_remote() {
        let given = job.seen_env();
        let mut here = Here::new(
            &job.roots,
            &given,
            &job.path,
            job.facts.width,
            job.facts.ansi,
        );
        here.target_dir_said = job.target_dir_said();
        if store.pull_remote(recipe, &mut here, &job.roots, true) {
            if let Lookup::Build(c) = &mut lookup {
                c.candidates = None;
                c.manifests.clear();
            }
            let mut forget_remote = Vec::new();
            found = store.read(|s| {
                search(
                    job,
                    s,
                    recipe,
                    &mut lookup,
                    &mut forget_remote,
                    lookup_start,
                )
            });
            for key in forget_remote {
                store.forget(key);
            }
        }
    }
    if let Err(e) = &found
        && crate::cas::damaged_index(e)
    {
        crate::cas::set_aside(&store.dir);
    }
    found
}

/// Cargo asks different questions of rustc when running Clippy. Only
/// Cargo may own this top-level cache. A nested Cargo, compiler or
/// build script can give the same name an entirely different meaning.
fn compiler_cache(manifest: &Manifest, index: usize) -> Option<&Output> {
    let out = manifest.outputs.get(index)?;
    let id = u32::try_from(index).ok()?;
    (out.root == roots::TARGET
        && out.path == Path::new(".rustc_info.json")
        && out.encoding == Encoding::Raw
        && (1..=1024 * 1024).contains(&out.size)
        && out.mode & 0o111 == 0
        && manifest.ours.contains(&id)
        && !manifest
            .inputs
            .iter()
            .any(|input| input.root == out.root && input.path == out.path)
        && !manifest
            .parts
            .iter()
            .any(|part| part.reads.contains(&id) || part.outputs.contains(&id))
        && !manifest
            .scripts
            .iter()
            .any(|script| script.program == id || script.outputs.contains(&id)))
    .then_some(out)
}

struct ActiveCompilerCache {
    index: usize,
    current: Output,
    dir: crate::target_cleanup::Directory,
}

/// Recognize the exact cache left here by the last recorded Cargo
/// selection. Check the other outputs we will keep under profile locks.
fn active_compiler_cache(
    job: &Job,
    store: &mut Store,
    manifest: &Manifest,
    failure: crate::cas::OutputMismatch,
    omitted: &[bool],
    _locks: &crate::target_lock::CargoLocks,
) -> Option<ActiveCompilerCache> {
    use std::os::unix::fs::MetadataExt;
    if job.mixed_target.is_some() || !matches!(failure.change, "size" | "contents") {
        return None;
    }
    let index = failure.index?;
    let out = compiler_cache(manifest, index)?;
    let target = job.roots.path(roots::TARGET)?;
    let dir = crate::target_cleanup::Directory::open(target).ok()?;
    let path = dir.anchored().join(&out.path);
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return None;
    }
    let (recipe, key) = builds_here(&job.roots).pop()?;
    if key == manifest.verified_key? {
        return None;
    }
    let entry = store.entry(&key).ok()??;
    let prior = build_manifest(store, &recipe, &entry, None)?;
    let other = prior
        .outputs
        .iter()
        .position(|o| o.root == out.root && o.path == out.path)?;
    let previous = compiler_cache(&prior, other)?;
    if previous.digest == out.digest || !store.holds(previous, &path, &job.roots) {
        return None;
    }
    let mut skip = if omitted.is_empty() {
        vec![false; manifest.outputs.len()]
    } else {
        if omitted.len() != manifest.outputs.len() || omitted[index] {
            return None;
        }
        omitted.to_vec()
    };
    skip[index] = true;
    if store
        .holds_all_parallel(&manifest.outputs, &skip, &job.roots)
        .0
        .is_some()
        || !dir.still_named(target)
        || Stamp::of(&fs::symlink_metadata(&path).ok()?) != Stamp::of(&meta)
    {
        return None;
    }
    Some(ActiveCompilerCache {
        index,
        current: previous.clone(),
        dir,
    })
}

/// Restore just the compiler cache of this exact selection. The only
/// allowed difference is the copy another recorded Cargo invocation
/// just put here. Recheck every other output before changing anything.
fn switch_compiler_cache(
    job: &Job,
    store: &mut Store,
    manifest: &Manifest,
    failure: crate::cas::OutputMismatch,
    locks: &crate::target_lock::CargoLocks,
) -> Option<(u64, Duration)> {
    let ActiveCompilerCache { index, dir, .. } =
        active_compiler_cache(job, store, manifest, failure, &[], locks)?;
    let out = &manifest.outputs[index];
    let target = job.roots.path(roots::TARGET)?;
    let path = dir.anchored().join(&out.path);
    let started = Instant::now();
    if !store
        .materialize_raw_object(&out.digest, out.size, out.mode, &path)
        .ok()?
        || !dir.still_named(target)
        || !store.holds(out, &path, &job.roots)
    {
        return None;
    }
    log(
        job.name(),
        "restored Cargo compiler cache after changing selections",
    );
    Some((out.size, started.elapsed()))
}

/// Count any compiler cache replacement separately from the checks.
fn verify_live_outputs(
    job: &Job,
    store: &mut Store,
    manifest: &Manifest,
    switch: Option<&crate::target_lock::CargoLocks>,
) -> Option<(u64, Duration)> {
    check_live_files(job, manifest)?;
    match store
        .holds_all_parallel(&manifest.outputs, &[], &job.roots)
        .0
    {
        None => Some((0, Duration::ZERO)),
        Some(failure) => switch_compiler_cache(job, store, manifest, failure, switch?),
    }
}

fn check_live_files(job: &Job, manifest: &Manifest) -> Option<()> {
    let target = job.roots.path(roots::TARGET)?;
    crate::target_cleanup::check_parents(
        Some(target),
        manifest
            .outputs
            .iter()
            .filter(|out| out.root == roots::TARGET)
            .map(|out| out.path.as_path()),
    )
    .ok()?;
    if !manifest.removals_hold(&job.roots) {
        return None;
    }
    Some(())
}

/// A script may have produced exactly the file a different cached run
/// took as its input. Give Cargo the chance to retain its current run
/// before switching to that other result.
fn current_script_candidate(job: &Job, recipe: &Digest, key: &Digest) -> bool {
    job.mixed_target.is_none()
        && builds_here(&job.roots)
            .into_iter()
            .rev()
            .find(|(r, _)| r == recipe)
            .is_some_and(|(_, local)| &local == key)
}

/// In a shared target only consider the very last build, under this
/// command's own recipe. History only chooses a candidate. All inputs
/// and outputs must hold, and Cargo must confirm the script in place.
fn script_to_confirm(job: &Job, recipe: &Digest, key: &Digest) -> bool {
    if job.mixed_target.is_some() {
        builds_here(&job.roots).last() == Some(&(*recipe, *key))
    } else {
        current_script_candidate(job, recipe, key)
    }
}

/// Only answer for an unchanged target after Cargo already kept the
/// generated files there. Restore the script's original conditions
/// even on a miss, before any attempt to reuse part of the record.
fn applied_build(
    job: &Job,
    store: &mut Store,
    candidate: &crate::cas::Candidate,
    manifest: &mut Manifest,
    here: &mut Here<'_>,
    expected: Option<Digest>,
    held: &mut Duration,
) -> Option<AppliedBuild> {
    let start = Instant::now();
    let target = job.roots.path(roots::TARGET)?;
    let mut locks = crate::target_lock::Profiles::manifest(manifest)
        .lock_existing(target)
        .ok()?;
    let nested = nested_script_locks(job, manifest, Reuse::LiveScript).ok()?;
    if (nested.is_some() || job.mixed_target.is_some()) && inherited_fingerprints(manifest) {
        return None;
    }
    let existing = live_script_paths(
        job,
        store,
        manifest,
        nested.as_ref(),
        Reuse::LiveScript,
        Some(&locks),
    );
    if let Some(profiles) = nested {
        profiles.keep(&mut locks);
    }
    let stamp = script_paths_stamp(&job.roots, manifest, &existing);
    let asked = Instant::now();
    let matches = stamp.is_some() && manifest.holds(here, store).is_ok();
    let checked = asked.elapsed();
    *held += checked;
    for (index, state) in existing {
        manifest.inputs[index].state = state;
    }
    if !matches {
        return None;
    }
    if stamp != expected {
        verify_live_outputs(job, store, manifest, None)?;
        return Some(AppliedBuild::NeedsCargo);
    }
    let (detail, cost) = store.detail(candidate)?;
    if blake3::hash(&detail).as_bytes() != &manifest.detail {
        return None;
    }
    let replacement = verify_live_outputs(job, store, manifest, Some(&locks))?;
    log(
        job.name(),
        "verified previously applied script outputs in place",
    );
    Some(AppliedBuild::Verified(crate::cas::Restored::in_place(
        locks,
        detail,
        cost,
        start.elapsed().saturating_sub(checked),
        replacement,
    )))
}

enum AppliedBuild {
    Verified(crate::cas::Restored),
    NeedsCargo,
}

fn search(
    job: &Job,
    store: &mut Store,
    recipe: &Digest,
    lookup: &mut Lookup<'_>,
    forget: &mut Vec<crate::cas::Rejected>,
    lookup_start: Instant,
) -> Result<Option<(Outcome, Manifest)>> {
    let mut cache = match lookup {
        Lookup::Build(c) => Some(&mut **c),
        Lookup::Unit(checked) => {
            **checked = UnitLookup::default();
            None
        }
    };
    let tree = cache.is_some();
    let candidates = if let Some(cached) = cache.as_ref().and_then(|c| c.candidates.as_ref()) {
        cached.clone()
    } else {
        let mut found = store.candidates(recipe)?;
        if tree {
            prefer_local_build(store, &job.roots, recipe, &mut found);
        }
        if let Some(c) = cache.as_deref_mut() {
            c.candidates = Some(found.clone());
        }
        found
    };
    // For someone finding out why two commands were not the same one:
    // each as it is known, in a file named for it.
    if let Some(dir) = env::var_os("JATO_RECIPES") {
        let name: String = job
            .name()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' {
                    c
                } else {
                    '-'
                }
            })
            .take(60)
            .collect();
        let hex = blake3::Hash::from(*recipe).to_hex();
        let file = Path::new(&dir).join(format!("{name}.{}", &hex.as_str()[..16]));
        let _ = fs::write(file, job.recipe_said());
    }
    if candidates.is_empty() {
        let why = store
            .miss_reason(recipe, job.producer())
            .unwrap_or_else(|| "no matching result in this cache".into());
        job.explain(&format!("miss: {why}"));
        log(job.name(), format_args!("miss: {why}"));
        if job.tool && env::var_os("JATO_LOG").is_some() {
            // Which command, with the roots as the record would have them:
            // what still names a place is what keeps it from being found.
            let line: Vec<u8> = job
                .request
                .args
                .iter()
                .flat_map(|arg| [b" ", job.roots.mark_os(arg).as_ref()].concat())
                .map(|byte| if byte == 0 { b'|' } else { byte })
                .take(600)
                .collect();
            log(
                job.name(),
                format_args!("  as:{}", String::from_utf8_lossy(&line)),
            );
        }
        return Ok(None);
    }
    let seen = cache
        .as_deref_mut()
        .map(|c| std::mem::take(&mut c.seen))
        .unwrap_or_default();
    let given = job.seen_env();
    let mut here = Here::with_seen(
        &job.roots,
        &given,
        &job.path,
        job.facts.width,
        job.facts.ansi,
        seen,
    );
    here.compiler = job.scope == Scope::Unit;
    here.target_dir_said = job.target_dir_said();
    let mut nearest = None;
    let mut input_mismatch = None;
    // Taken before anything is looked at: a source edited while a build
    // is being put back is newer than the build.
    let time = if tree {
        let Some(time) = restore_time(&job.roots, cache.as_deref()) else {
            return Ok(None);
        };
        Some(time)
    } else {
        None
    };
    let mut skipped_pins = 0;
    let mut skipped_edits = 0;
    let mut edits = crate::manifest::InputEdits::default();
    let mut retry: Option<(usize, PathBuf)> = None;
    let mut proof: Option<Vec<Made>> = None;
    // What a compiler's results that are tied to other checkouts say of
    // this one: whether one of them is of the same sources, and what
    // differs for the first that is not. A result that is tied elsewhere
    // is turned down for its place before anything else is looked at,
    // which alone says nothing of whether it would have been of use.
    let mut elsewhere = OtherCheckouts::default();
    let mut attempts = candidates.iter().enumerate();
    loop {
        let (idx, candidate, again) = if let Some((i, c)) = attempts.next() {
            (i, c, false)
        } else if let Some((i, path)) = retry.take() {
            // All alternatives have failed. Do this at most once, without
            // an index transaction or a writer lease. Discard every earlier
            // observation, including the source stamps.
            let started = Instant::now();
            let ready = here.recheck_metadata(&path);
            let elapsed = started.elapsed().as_micros() as u64;
            store.count("metadata_link_checks", 1);
            store.count("metadata_link_wait_us", elapsed);
            log(
                job.name(),
                format_args!("checking temporary metadata link ready={ready} elapsed_us={elapsed}"),
            );
            if !ready {
                break;
            }
            store.count("metadata_link_rechecks", 1);
            (i, &candidates[i], true)
        } else {
            break;
        };
        // Read the first candidate for a precise miss reason. A location
        // hint can rule out an exact hit after that. Keep the full candidate
        // list for partial restores, which still verify and decode any
        // record they need, including its unpinned parts.
        if tree && idx != 0 && store.built_elsewhere(&candidate.key, &job.roots) {
            skipped_pins += 1;
            continue;
        }
        // Skip decoding only on a contradiction with observed contents.
        // Partial restores can still use every candidate. A retry
        // after waiting on metadata needs a completely fresh check,
        // including any sources that changed while we waited.
        if !again && edits.rules_out(store, &candidate.key) {
            skipped_edits += 1;
            continue;
        }
        let (mut manifest, mut tail) = if let Some(cached) = cache
            .as_deref_mut()
            .and_then(|c| c.manifests.remove(&candidate.key))
        {
            match cached {
                CachedManifest::Full(m) => (m, None),
                CachedManifest::Core(m, t) => (m, Some(t)),
                CachedManifest::Raw(raw) => match Manifest::decode_from_raw(&raw) {
                    Ok(m) => (m, None),
                    Err(_) => {
                        nearest.get_or_insert("its record is unreadable".to_owned());
                        forget.push(candidate.rejected(None));
                        continue;
                    }
                },
            }
        } else {
            let stored = store.record(candidate).unwrap_or_default();
            let pin_roots = tree.then_some(&job.roots);
            match Manifest::decode_for_reuse(&stored, recipe, &candidate.key, pin_roots) {
                // The index said this result belongs to this command. Only a
                // record that says so itself is believed.
                Ok(crate::manifest::ReuseDecode::PinnedOut(why, raw)) => {
                    nearest.get_or_insert(why);
                    if tree
                        && idx < NEAR
                        && let Some(c) = cache.as_deref_mut()
                    {
                        c.manifests.insert(candidate.key, CachedManifest::Raw(raw));
                    }
                    continue;
                }
                Ok(crate::manifest::ReuseDecode::Core(manifest, tail)) => (*manifest, Some(tail)),
                Err(e) if e.is::<crate::manifest::OldRootLookups>() => {
                    nearest.get_or_insert_with(|| e.to_string());
                    continue;
                }
                Err(_) => {
                    nearest.get_or_insert("its record is unreadable".to_owned());
                    forget.push(candidate.rejected(None));
                    continue;
                }
            }
        };
        // When Cargo already kept a file its script made, the check
        // for an empty target will usually fail after reading the whole
        // workspace. Try the locked check first for this checkout's
        // current result. A failed attempt restores the original probes.
        let current = tree && idx == 0;
        let first = if current
            && manifest.inputs.len() >= 512
            && job.mixed_target.is_none()
            && manifest.inputs.iter().any(|i| {
                i.root == roots::TARGET
                    && matches!(
                        i.state,
                        State::RequiresAbsence | State::SuppliedDirectory(_)
                    )
                    && Manifest::is_build_script_out_path(&i.path)
            })
            && current_script_candidate(job, recipe, &candidate.key)
        {
            crate::direct_exec::applied_paths(store, &manifest)
        } else {
            None
        };
        let asked = Instant::now();
        let initial = first
            .is_none()
            .then(|| manifest.holds_detailed(&mut here, store));
        let mut held = asked.elapsed();
        let mut live = None;
        let mut defer = false;
        if first.is_some()
            || (current
                && matches!(&initial, Some(Err((_, Some(change)))) if change.script_probe(&manifest))
                && script_to_confirm(job, recipe, &candidate.key))
        {
            if let Some(bytes) = tail.take()
                && manifest.decode_tail(&bytes).is_err()
            {
                forget.push(candidate.rejected(None));
                continue;
            }
            let expected = first.or_else(|| crate::direct_exec::applied_paths(store, &manifest));
            if expected.is_some() || candidates.len() > 1 {
                match applied_build(
                    job,
                    store,
                    candidate,
                    &mut manifest,
                    &mut here,
                    expected,
                    &mut held,
                ) {
                    Some(AppliedBuild::Verified(hit)) => live = Some(hit),
                    Some(AppliedBuild::NeedsCargo) => defer = true,
                    None => {}
                }
            }
        }
        let matched = match initial {
            Some(checked) => checked,
            None if live.is_some() => {
                job.explain("verified the current build with its script outputs in one pass");
                Ok(())
            }
            None => {
                let asked = Instant::now();
                let result = manifest.holds_detailed(&mut here, store);
                held += asked.elapsed();
                result
            }
        };
        if (tree || (here.compiler && !job.tool))
            && let Err((_, Some(change))) = &matched
        {
            edits.learn(store, &candidate.key, &manifest, *change, job.scope);
        }
        if live.is_none()
            && let Err((why, detail)) = matched
        {
            if !tree
                && !job.tool
                && here.compiler
                && !again
                && retry.is_none()
                && let Some(path) = manifest.pending_metadata(&here, detail)
            {
                retry = Some((idx, path));
            }
            if nearest.is_none() || again {
                nearest = Some(why);
                input_mismatch = detail;
                elsewhere.nearest = !tree && manifest.placed(&job.roots).is_err();
            }
            // For a compiler that is to be shown its workspace elsewhere:
            // what a compiler made of these sources in another checkout,
            // where it was told where its workspace is. For any other
            // compiler of Rust the first two such results are looked at
            // all the same, to say what kept them from being used.
            if !tree
                && proof.is_none()
                && (job.wants_proof()
                    || (here.compiler && !job.tool && elsewhere.asked < 2 && !elsewhere.same))
                && let Some(held) = manifest.holds_but_for_its_place(&mut here, store)
            {
                elsewhere.asked += 1;
                if held.is_ok() {
                    elsewhere.same = true;
                    let pinned = |root| manifest.pins.iter().any(|(pin, _)| *pin == root);
                    elsewhere.by = match (pinned(roots::WORK), pinned(roots::TARGET)) {
                        (true, true) => "workspace and target directory are",
                        (false, true) => "target directory is",
                        _ => "workspace is",
                    };
                }
                match held {
                    Ok(()) if !job.wants_proof() => (),
                    Ok(()) => match job.unlike_its_place(&manifest.pins) {
                        Ok(()) => {
                            let mut made: Vec<Made> = manifest
                                .made_alike()
                                .into_iter()
                                .map(|(path, size, digest)| Made {
                                    path,
                                    size,
                                    digest,
                                    mode: 0,
                                    take: false,
                                })
                                .collect();
                            // A program whose objects keep their debugging
                            // information in files of their own names
                            // those for one run of the compiler: no two
                            // runs link the same, and a second one here
                            // would show nothing.
                            let program = made.iter().any(|made| made.path.extension().is_none());
                            if program && manifest.names_a_run() {
                                elsewhere.no_measure.get_or_insert_with(|| {
                                    "it is a program whose debugging information is kept in files named for one run of the compiler, which no two runs link the same"
                                        .to_owned()
                                });
                            } else {
                                made.extend(manifest.made_per_run().into_iter().map(
                                    |(path, size, digest, mode)| Made {
                                        path,
                                        size,
                                        digest,
                                        mode,
                                        take: true,
                                    },
                                ));
                                proof =
                                    Some(made).filter(|made| made.iter().any(|made| !made.take));
                                job.measured_by(
                                    manifest
                                        .env
                                        .iter()
                                        .find(|(name, _)| name == TARGET_DIR.as_bytes())
                                        .map(|(_, said)| said.is_some()),
                                );
                                if proof.is_none() {
                                    elsewhere.no_measure.get_or_insert_with(|| {
                                        "what the other checkout made holds no file a compiler makes the same every time"
                                            .to_owned()
                                    });
                                }
                            }
                        }
                        Err(why) => {
                            log(
                                job.name(),
                                format_args!(
                                    "what another checkout made is no measure here: {why}"
                                ),
                            );
                            elsewhere.no_measure.get_or_insert(why);
                        }
                    },
                    Err(why) => {
                        elsewhere.differs.get_or_insert(why);
                    }
                }
            }
            if tree
                && idx < NEAR
                && let Some(c) = cache.as_deref_mut()
            {
                let entry = match tail {
                    Some(t) => CachedManifest::Core(manifest, t),
                    None => CachedManifest::Full(manifest),
                };
                c.manifests.insert(candidate.key, entry);
            }
            if defer {
                log(
                    job.name(),
                    "keeping the current script run for Cargo to verify",
                );
                break;
            }
            continue;
        }
        let mut damaged = false;
        let how = crate::cas::Placing {
            build_tail: tail.as_deref(),
            tree,
            leave: None,
            time,
        };
        let restored = if live.is_some() {
            live
        } else {
            store.restore(candidate, &mut manifest, &job.roots, how, &mut damaged)?
        };
        let Some(restored) = restored else {
            if damaged {
                forget.push(candidate.rejected(Some(manifest.detail)));
            }
            nearest.get_or_insert("its outputs could not be placed in this target".into());
            continue;
        };
        let files_ready = Instant::now();
        let Some((code, stdout, stderr)) = decode_detail(&restored.detail) else {
            continue;
        };
        let (Some(stdout), Some(stderr)) = (job.roots.unmark(stdout), job.roots.unmark(stderr))
        else {
            continue;
        };
        store.count(job.counter("hit"), 1);
        if again {
            store.count("metadata_link_hits", 1);
        }
        store.count("saved_ms", restored.cost_ms);
        store.count("restored_bytes", restored.bytes);
        if tree {
            #[cfg(target_os = "linux")]
            crate::diag::adopt_plans_after_whole_build_restore(job, store, &manifest, None);
            job.explain("restored the complete build");
            note_build(&job.roots, recipe, &candidate.key);
            let finished = Instant::now();
            let finalize = finished.duration_since(files_ready);
            let other = finished
                .duration_since(lookup_start)
                .saturating_sub(held + restored.took.iter().sum::<Duration>() + finalize);
            job.explain(&format!(
                "whole restore {} inputs={} inputs_ms={} lookup_other_ms={} finalize_ms={}",
                restored.phases(manifest.outputs.len()),
                manifest.inputs.len(),
                held.as_millis(),
                other.as_millis(),
                finalize.as_millis(),
            ));
            let [looked, written, placed] = restored.took.map(|took| took.as_millis());
            log(
                job.name(),
                format_args!(
                    "hit: {} inputs as they were, seen in {} ms; {} of {} files to put back, {} MB, seen in {looked} ms, written in {written} ms, in place in {placed} ms",
                    manifest.inputs.len(),
                    held.as_millis(),
                    restored.files,
                    manifest.outputs.len(),
                    restored.bytes >> 20,
                ),
            );
        } else {
            log(job.name(), "hit");
        }
        let outcome = Outcome {
            code,
            stdout: stdout.into_owned(),
            stderr: stderr.into_owned(),
        };
        if let Some(c) = cache.as_deref_mut() {
            c.seen = here.into_seen();
        }
        return Ok(Some((outcome, manifest)));
    }
    if let Some(c) = cache {
        c.seen = here.into_seen();
    }
    let why = nearest.unwrap_or_else(|| "recorded output unavailable".into());
    if let Some(detail) = input_mismatch {
        log(job.name(), detail);
    }
    if tree {
        let mut skips = if skipped_pins > 0 {
            format!(", skipped_pinned={skipped_pins}")
        } else {
            String::new()
        };
        if skipped_edits > 0 {
            skips.push_str(&format!(", skipped_edits={skipped_edits}"));
        }
        job.explain(&format!(
            "miss: {why} (first recorded mismatch, candidates_checked={}{skips})",
            candidates.len() - skipped_pins - skipped_edits
        ));
    } else {
        if skipped_edits > 0 {
            log(
                job.name(),
                format_args!(
                    "unit lookup candidates_checked={} skipped_edits={skipped_edits}",
                    candidates.len() - skipped_edits
                ),
            );
        }
        let why = elsewhere.said(job, store, &why, proof.is_some());
        job.explain(&format!("miss: {why}"));
    }
    log(
        job.name(),
        format_args!("miss: {} (of {} recorded)", why, candidates.len()),
    );
    if let Lookup::Unit(checked) = lookup {
        checked.candidates = candidates;
        checked.proof = proof;
        if job.tool {
            checked.changed_input = input_mismatch.and_then(|m| m.workspace_contents());
        }
    }
    Ok(None)
}

/// Verify all outputs before launching a live program without locks.
/// A build script can supply runtime data anywhere under the target,
/// including files that no compiler reads. If one changed, let the
/// ordinary locked path decide whether to restore or rebuild it.
pub fn verify_live_run<T>(
    job: &Job,
    store: &mut Store,
    recipe: &Digest,
    mut select: impl FnMut(&crate::direct_exec::ReadyExec) -> Option<(PathBuf, T)>,
) -> Result<Option<(T, u64)>> {
    let mut candidates = store.candidates(recipe)?;
    prefer_local_build(store, &job.roots, recipe, &mut candidates);
    if candidates.is_empty() {
        return Ok(None);
    }
    let mut here = Here::new(
        &job.roots,
        &job.request.env,
        &job.path,
        job.facts.width,
        job.facts.ansi,
    );
    let mut edits = crate::manifest::InputEdits::default();
    let mut checked = 0;
    let mut skipped_edits = 0;
    for candidate in &candidates {
        if store.built_elsewhere(&candidate.key, &job.roots) {
            continue;
        }
        if edits.rules_out(store, &candidate.key) {
            skipped_edits += 1;
            continue;
        }
        checked += 1;
        let Some(stored) = store.record(candidate) else {
            continue;
        };
        let Ok(crate::manifest::ReuseDecode::Core(mut manifest, tail)) =
            Manifest::decode_for_reuse(&stored, recipe, &candidate.key, Some(&job.roots))
        else {
            continue;
        };
        let matched = manifest.holds_detailed(&mut here, store);
        if let Err((_, Some(change))) = &matched {
            edits.learn(store, &candidate.key, &manifest, *change, job.scope);
        }
        let needs_paths = matched.is_err();
        if needs_paths && !has_live_script_inputs(&manifest) {
            continue;
        }
        let Some((detail_bytes, cost_ms)) = store.detail(candidate) else {
            continue;
        };
        if blake3::hash(&detail_bytes).as_bytes() != &manifest.detail {
            continue;
        }
        let Some((code, _stdout, stderr_marked)) = decode_detail(&detail_bytes) else {
            continue;
        };
        if code != 0 {
            continue;
        }
        let Some(stderr) = job.roots.unmark(stderr_marked) else {
            continue;
        };
        if !crate::session::can_replay(job, &stderr) {
            continue;
        }
        let Some((ready, applied)) =
            crate::direct_exec::load_with_paths(store, &manifest, &job.roots, &stderr)
        else {
            continue;
        };
        if needs_paths {
            // Cargo may have already accepted this script run with the
            // paths it created. A fresh restore must still observe
            // its original input. Only consider an intact live build.
            let Some(expected) = applied else { continue };
            if manifest.decode_tail(&tail).is_err() {
                continue;
            }
            let existing = existing_script_paths(job, store, &mut manifest, None, None);
            if script_paths_stamp(&job.roots, &manifest, &existing) != Some(expected)
                || manifest.holds(&mut here, store).is_err()
            {
                continue;
            }
        }
        let Some((exe_rel, picked)) = select(&ready) else {
            continue;
        };
        if !manifest
            .outputs
            .iter()
            .any(|o| o.root == roots::TARGET && o.path == exe_rel)
        {
            continue;
        }
        if verify_live_outputs(job, store, &manifest, None).is_none() {
            continue;
        }
        job.explain("verified live binary without target lock");
        return Ok(Some((picked, cost_ms)));
    }
    if skipped_edits > 0 {
        log(
            "run",
            format_args!("live lookup candidates_checked={checked} skipped_edits={skipped_edits}"),
        );
    }
    Ok(None)
}

/// Materialize a complete build for this lookup. The cache contains only
/// records verified against this recipe and key, even when just probing
/// whether enough of the outputs exist to hand the target back to Cargo.
fn build_manifest(
    store: &Store,
    recipe: &Digest,
    candidate: &crate::cas::Candidate,
    cache: Option<&mut LookupCache>,
) -> Option<Manifest> {
    if let Some(cached) = cache.and_then(|c| c.manifests.remove(&candidate.key)) {
        return cached.into_full().ok();
    }
    Manifest::decode_verified(&store.record(candidate)?, recipe, &candidate.key).ok()
}

/// An edit can use only this target's last observed build of the command.
/// The history selects a candidate, never the launch or a freshness proof.
pub(crate) fn run_base<T>(
    job: &Job,
    store: &Store,
    recipe: &Digest,
    cache: &mut LookupCache,
    select: impl FnOnce(&Manifest, &crate::direct_exec::ReadyExec, &[u8]) -> T,
) -> Option<(Manifest, crate::direct_exec::ReadyExec, T)> {
    let (local, key) = builds_here(&job.roots).pop()?;
    if &local != recipe || store.built_elsewhere(&key, &job.roots) {
        return None;
    }
    let entry = store.entry(&key).ok()??;
    let manifest = build_manifest(store, recipe, &entry, Some(cache))?;
    let (detail, _) = store.detail(&entry)?;
    if blake3::hash(&detail).as_bytes() != &manifest.detail {
        return None;
    }
    let (0, b"", stderr) = decode_detail(&detail)? else {
        return None;
    };
    let stderr = job.roots.unmark(stderr)?;
    let ready = crate::direct_exec::load(store, &manifest, &job.roots, &stderr)?;
    // The launch's diagnostics omit progress and Finished. Inspect the
    // verified original here while its unmarked bytes are still borrowed.
    let selected = select(&manifest, &ready, &stderr);
    // A direct compilation may defer to Cargo precisely because another
    // source changed during the attempt. Recheck it on continuation too.
    cache.seen = Default::default();
    Some((manifest, ready, selected))
}

/// Collect the entire edit against the sealed build on each pass.
pub(crate) fn edited_part(
    job: &Job,
    store: &mut Store,
    manifest: &Manifest,
) -> Option<(usize, Vec<Difference>)> {
    const MAX_EDITS: usize = 64;
    let mut here = Here::new(
        &job.roots,
        &job.request.env,
        &job.path,
        job.facts.width,
        job.facts.ansi,
    );
    let differences = manifest
        .differences_with_seen(&mut here, store, MAX_EDITS, false)
        .ok()?;
    Some((manifest.sole_edited_part(&differences)?, differences))
}

/// Whether the target already holds most of what this command last
/// produced. Cargo will then find most of it up to date, and watching all
/// of Cargo's own work would cost more than recording it could give back.
pub fn mostly_built_cached(
    job: &Job,
    store: &Store,
    recipe: &Digest,
    mut cache: Option<&mut LookupCache>,
) -> bool {
    if job.roots.path(roots::TARGET).is_some_and(|t| !t.is_dir()) {
        return false;
    }
    let first = if let Some(cached) = cache.as_ref().and_then(|c| c.candidates.as_deref()) {
        match cached.first() {
            Some(first) => first.clone(),
            None => return false,
        }
    } else {
        let Ok(mut c) = store.candidates(recipe) else {
            return false;
        };
        prefer_local_build(store, &job.roots, recipe, &mut c);
        let Some(first) = c.first().cloned() else {
            return false;
        };
        if let Some(cache) = cache.as_deref_mut() {
            cache.candidates = Some(c);
        }
        first
    };
    let Some(manifest) = build_manifest(store, recipe, &first, cache.as_deref_mut()) else {
        return false;
    };
    // What this command's own compilers wrote is what tells. A build
    // rests on what a check left in the target directory, and its record
    // has the check's files in it: a target directory with only those is
    // not one in which the programs have been built.
    let theirs = |part: usize| manifest.theirs.binary_search(&(part as u32)).is_ok();
    let mut own: Vec<&Output> = manifest
        .parts
        .iter()
        .enumerate()
        .filter(|(part, _)| !theirs(*part))
        .flat_map(|(_, part)| &part.outputs)
        .map(|output| &manifest.outputs[*output as usize])
        .collect();
    if own.is_empty() {
        own = manifest.outputs.iter().collect();
    }
    // A sample is enough to tell a populated target from an empty one.
    let step = (own.len() / 64).max(1);
    let sample: Vec<_> = own.iter().step_by(step).collect();
    let present = sample
        .iter()
        .filter(|output| {
            job.roots
                .join(output.root, &output.path)
                .is_some_and(|path| path.exists())
        })
        .count();
    let result = !sample.is_empty() && present * 2 > sample.len();
    if let Some(c) = cache {
        c.manifests
            .insert(first.key, CachedManifest::Full(manifest));
    }
    result
}

/// Use one bounded capture for both pipes. A compiler can put all
/// its JSON on stderr, and Cargo can move that same stream to stdout.
#[derive(Default)]
pub(crate) struct Capture(std::sync::atomic::AtomicUsize);

impl Capture {
    /// Copy a stream through while keeping what passed, up to a limit.
    pub fn tee(
        &self,
        mut from: impl Read,
        mut to: impl Write,
    ) -> (Option<Vec<u8>>, io::Result<()>) {
        let mut kept = Some(Vec::new());
        let mut buffer = [0u8; 32 * 1024];
        loop {
            let n = match from.read(&mut buffer) {
                Ok(0) => return (kept, Ok(())),
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                // A terminal the command wrote to reports its end this way.
                Err(e) if e.raw_os_error() == Some(libc::EIO) => return (kept, Ok(())),
                Err(e) => return (None, Err(e)),
            };
            // Cargo starts dependent crates when it reads that metadata is
            // ready, so nothing may wait here.
            if let Err(e) = to.write_all(&buffer[..n]).and_then(|()| to.flush()) {
                return (None, Err(e));
            }
            if let Some(bytes) = &mut kept {
                // After a stream overflows, stop charging it. The counter
                // cannot grow beyond the limit plus two read buffers.
                if self.0.fetch_add(n, std::sync::atomic::Ordering::Relaxed) + n
                    <= 2 * CAPTURE_LIMIT
                {
                    bytes.extend_from_slice(&buffer[..n]);
                } else {
                    kept = None;
                }
            }
        }
    }
}

pub(crate) struct Streams {
    pub stdout: Option<Vec<u8>>,
    pub stderr: Option<Vec<u8>>,
    pub streamed: io::Result<()>,
}

pub(crate) fn stream_child(out: impl Read + Send, err: impl Read) -> Streams {
    let capture = Capture::default();
    std::thread::scope(|scope| {
        let copy_out = scope.spawn(|| capture.tee(out, io::stdout()));
        let (stderr, streamed) = capture.tee(err, io::stderr());
        let (stdout, streamed_out) = copy_out
            .join()
            .unwrap_or((None, Err(io::Error::other("output thread failed"))));
        Streams {
            stdout,
            stderr,
            streamed: streamed.and(streamed_out),
        }
    })
}

pub(crate) fn keep_bytes(kept: &mut Option<Vec<u8>>, chunk: &[u8], limit: usize) {
    if let Some(bytes) = kept {
        if chunk.len() <= limit.saturating_sub(bytes.len()) {
            bytes.extend_from_slice(chunk);
        } else {
            *kept = None;
        }
    }
}

/// A command that has run to its end.
pub struct Ran {
    pub code: i32,
    pub success: bool,
    pub stdout: Option<Vec<u8>>,
    pub stderr: Option<Vec<u8>>,
    pub millis: u64,
}

/// Start `argv`, pass its output through and keep it.
pub fn run_piped(
    argv: &[OsString],
    observed: Option<(&Job, &Store)>,
    held: Option<&Path>,
    mounted: Option<(&Path, &Path)>,
    place: Option<&crate::jobs::Place>,
) -> Result<(Ran, Report)> {
    run_piped_with_state(
        argv,
        observed.map(|(job, store)| job.observer(store)),
        held,
        mounted,
        false,
        place,
        None,
    )
}

/// Run a compiler for a record with an observer of its own: without
/// telling it where its target directory is wherever that can be kept from
/// it, and again where it is if what it made shows that it was not.
fn run_recorded(
    argv: &[OsString],
    job: &Job,
    store: &Store,
    recipe: &Digest,
    place: Option<&crate::jobs::Place>,
) -> Result<(Ran, Report)> {
    if let Some(hide) = job.hide() {
        let hidden = run_piped_hidden(
            argv,
            Some(job.observer(store)),
            job.held(),
            false,
            place,
            None,
            hide,
            &job.request.cwd,
            None,
        )?;
        match hidden {
            Piped::Done(done) => return Ok(*done),
            Piped::Again { named, why, .. } => job.went_real(store, recipe, named, &why),
        }
    }
    run_piped(argv, Some((job, store)), job.held(), job.mounted(), place)
}

pub fn run_piped_config(
    argv: &[OsString],
    observed: Option<observe::Config>,
    held: Option<&Path>,
    mounted: Option<(&Path, &Path)>,
    strip_session: bool,
    place: Option<&crate::jobs::Place>,
) -> Result<(Ran, Report)> {
    run_piped_with_state(argv, observed, held, mounted, strip_session, place, None)
}

/// Start `argv` with its output in pipes, watched as `observed` says.
#[allow(clippy::too_many_arguments)]
fn spawn_piped(
    argv: &[OsString],
    observed: Option<observe::Config>,
    held: Option<&Path>,
    mounted: Option<(&Path, &Path)>,
    strip_session: bool,
    place: Option<&crate::jobs::Place>,
    state_dir: Option<&Path>,
    hide: Option<Hide<'_>>,
) -> Result<(std::process::Child, Option<observe::Session>)> {
    let mut cmd = Command::new(&argv[0]);
    match &hide {
        Some(hide) => cmd.args(&hide.argv(argv)[1..]),
        None => cmd.args(&argv[1..]),
    }
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    crate::jobs::Place::attach(place, &mut cmd);
    let cwd = match &hide {
        Some(_) => Some(env::current_dir()?),
        None => None,
    };
    if let (Some(hide), Some(cwd)) = (&hide, &cwd) {
        for (name, value) in env::vars_os() {
            if let Some(new) = given(&name, &value, hide, cwd) {
                cmd.env(name, new);
            }
        }
        if hide.said {
            cmd.env(TARGET_DIR, hide.mp);
        }
    }
    // Where the compiler is started, for one that is shown its workspace
    // at a place of Jato's own.
    let shown = hide
        .and_then(|hide| hide.work)
        .zip(cwd.as_deref())
        .map(|((real, mp), cwd)| crate::mount::Shown { real, mp, cwd });
    if strip_session {
        cmd.env_remove("JATO_SESSION");
    }
    if let Some(dir) = held {
        hold(&mut cmd, dir)?;
    }
    Ok(match observed {
        Some(mut config) => {
            if config.mount.is_none()
                && let Some((real, mp)) = mounted
            {
                config.mount = Some((mp.to_owned(), real.to_owned()));
            }
            config.shown = hide.and_then(|hide| hide.shown());
            let (child, session) = observe::spawn(&mut cmd, config)?;
            (child, Some(session))
        }
        None => {
            if let Some(dir) = state_dir {
                cmd.env("JATO_STATE_DIR", dir);
            } else {
                cmd.env_remove("JATO_STATE_DIR");
            }
            if let Some((real, mp)) = mounted {
                crate::mount::attach_shown(&mut cmd, real, mp, shown)?;
            }
            (cmd.spawn()?, None)
        }
    })
}

/// How a compiler that was not to learn where its target directory is
/// came out.
pub enum Piped {
    Done(Box<(Ran, Report)>),
    /// Nothing it said was passed on, and what it wrote is not to be
    /// used: it has to run again, knowing where it is. With whether its
    /// output named the mountpoint, and what is to be said of it by a
    /// process whose writing nobody takes for the build's. `told` where
    /// whoever watches the compiler found that out and knows.
    Again {
        named: bool,
        why: String,
        told: bool,
    },
}

/// More than this a compiler is not kept waiting to say.
const HOLD_LIMIT: usize = 64 << 20;

/// What a compiler said that was not passed on yet, and whether anything was.
#[derive(PartialEq, Eq, Clone, Copy)]
enum Gate {
    /// Its macros have not all run.
    Deciding,
    /// It cannot have learned a name for its target directory that it
    /// would not have anywhere: what it says is passed on as it comes.
    Open,
    /// It may have. Nobody hears of what it wrote before that was looked at.
    Holding,
    /// What it writes cannot be looked at, or it said too much to keep.
    Given,
}

/// Takes away what a compiler made in the target directory whose run is
/// not the one that counts: it was ended before it was done, or what it
/// made went by a name for the directory that only it was given. The
/// compiler that runs in its place finds what the first one found, less
/// what that one wrote over, which it writes itself. A compiler that is
/// ended leaves behind what it would have removed at its end, and a name
/// nobody accounts for in a directory another compiler lists keeps that
/// one's result from being used anywhere else.
pub fn clear_made(report: &Report, target: &Path) {
    let mut made: Vec<&Path> = report
        .paths
        .iter()
        .filter(|(path, access)| access.created && path.starts_with(target))
        .map(|(path, _)| path.as_path())
        .filter(|path| *path != target)
        .collect();
    // What is in a directory goes before the directory.
    made.sort_by_key(|path| std::cmp::Reverse(path.as_os_str().len()));
    for path in made {
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.is_dir() => drop(fs::remove_dir(path)),
            Ok(_) => drop(fs::remove_file(path)),
            Err(_) => (),
        }
    }
}

/// What is known of a compiler once its macros have run.
pub enum Knows {
    /// Nothing of its target directory that it would not know anywhere.
    Nothing,
    /// It runs code that is not its own, which may have read the
    /// mountpoint's name from a variable: what it writes shows.
    Maybe,
    /// It cannot be kept from going by the name, or be found out.
    Name(String),
}

impl Knows {
    /// As one process says it to another.
    pub fn said(&self) -> Vec<u8> {
        match self {
            Knows::Nothing => vec![0],
            Knows::Maybe => vec![1],
            Knows::Name(why) => [&[2], why.as_bytes()].concat(),
        }
    }

    pub fn heard(said: &[u8]) -> Self {
        match said {
            [0] => Knows::Nothing,
            [1] => Knows::Maybe,
            [2, why @ ..] => Knows::Name(String::from_utf8_lossy(why).into_owned()),
            _ => Knows::Name("nobody could say what it knows".to_owned()),
        }
    }
}

/// Who looks at what a compiler made that was not told its target
/// directory, where the process that started it cannot: in a build that is
/// watched whole, whatever that process reads is taken for Cargo's own
/// reading, and a source file Cargo read leaves nothing to start from
/// once it is edited. There the supervisor looks, which nobody watches.
pub struct Elsewhere<'a> {
    /// The compiler with this process number said this line: it has
    /// written its dep-info.
    pub knows: &'a mut dyn FnMut(u32, &[u8]) -> Result<Knows>,
    /// The compiler is done and said it wrote these. Whether it has to
    /// run again, which whoever is asked then knows already.
    pub again: &'a mut dyn FnMut(&[u8]) -> Result<bool>,
}

/// The bytes before `at`, less the white space and then `word` at their end.
fn before<'a>(text: &'a [u8], word: &[u8]) -> Option<&'a [u8]> {
    text.trim_ascii_end().strip_suffix(word)
}

/// Whether `text` mentions the variable `name` only to include a file by
/// the path it holds, and how often it does. A path that is included is
/// read, and what is read is known by its bytes: the name it was read by
/// is in nothing the compiler writes but where it says which file its
/// code came from, and there every name of the target directory is given
/// as the same one. Any other use can fold the name into what is
/// compiled without leaving a letter of it.
fn only_includes(text: &[u8], name: &[u8]) -> Option<usize> {
    let mut found = 0;
    let mut from = 0;
    while let Some(at) = memchr::memmem::find(&text[from..], name) {
        let start = from + at;
        let end = start + name.len();
        from = end;
        let head = text[..start].strip_suffix(b"\"")?;
        let head = before(before(head, b"(")?, b"env!")?;
        let head = before(before(head, b"(")?, b"concat!")?;
        let head = before(head, b"(")?;
        let head = [b"include!".as_slice(), b"include_str!", b"include_bytes!"]
            .iter()
            .find_map(|word| before(head, word))?;
        if head
            .last()
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
        {
            return None;
        }
        let tail = text[end..].strip_prefix(b"\"")?;
        let tail = tail.trim_ascii_start().strip_prefix(b")")?;
        tail.trim_ascii_start().strip_prefix(b",")?;
        found += 1;
    }
    Some(found)
}

/// What the compiler `pid` can have made of the mountpoint's name, asked
/// when it has just written the dep-info that a line of its output names:
/// every macro has run. Its source may have asked for a variable that
/// holds the name, and code that is not the compiler's own may have read
/// any variable at all.
pub fn knows_mount(pid: u32, line: &serde_json::Value, cwd: &Path, hide: Hide<'_>) -> Knows {
    // The libraries Jato has every watched program load are its own.
    let ours = |path: &Path| observe::is_fast_library(path) || observe::is_script_library(path);
    let macros = match crate::mount::loaded_plugin(pid, ours) {
        Ok(None) => None,
        Ok(Some(code)) => Some(format!(
            "it runs code that is not the compiler's own, {}",
            code.display()
        )),
        Err(()) => Some("the code it runs could not be told".to_owned()),
    };
    let real = |path: &Path| {
        crate::mount::unmount_path(path, hide.mp, hide.real)
            .or_else(|| {
                let (work, at) = hide.work?;
                crate::mount::unmount_keeping(path, at, work)
            })
            .unwrap_or_else(|| cwd.join(path))
    };
    let Some(path) = line["artifact"].as_str().map(Path::new) else {
        return Knows::Name("it did not say where its dep-info is".to_owned());
    };
    let Ok(text) = read_limited(&real(path), MAX_DEP_INFO) else {
        return Knows::Name("its dep-info could not be read".to_owned());
    };
    // A source that asks for the variable gets what the build was started
    // with, and a compiler that fails for the lack of it has to fail.
    if hide.said && asks_target_dir(&text) {
        return Knows::Name(ASKS_TARGET_DIR.to_owned());
    }
    let asked: Vec<&[u8]> = text
        .split(|b| *b == b'\n')
        .filter_map(|line| line.strip_prefix(b"# env-dep:"))
        .filter(|line| crate::mount::names_mount(line, hide.mp))
        .map(|line| &line[..memchr::memchr(b'=', line).unwrap_or(line.len())])
        .collect();
    if let Knows::Name(why) = asks_for_more(&text, &asked, real) {
        return Knows::Name(why);
    }
    match macros {
        None => Knows::Nothing,
        Some(why) if hide.packed => Knows::Name(format!(
            "{why}, and what it writes cannot be looked at for another name of the directory"
        )),
        // It knows neither its checkout nor its target directory, and no
        // argument names either.
        Some(_) if hide.work.is_some() => Knows::Maybe,
        Some(why) if hide.local => {
            Knows::Name(format!("{why}, which knows the checkout it runs in"))
        }
        Some(why) if !hide.bare => Knows::Name(format!(
            "{why}, which is given an argument that names the directory"
        )),
        Some(_) => Knows::Maybe,
    }
}

/// Whether the source of a crate, as the dep-info `text` lists it, uses
/// one of the variables `asked` for more than including a file by the
/// path it holds. `real` says where a file the dep-info names is.
fn asks_for_more(text: &[u8], asked: &[&[u8]], real: impl Fn(&Path) -> PathBuf) -> Knows {
    if asked.is_empty() {
        return Knows::Nothing;
    }
    // Every file the crate was compiled from has a line of its own.
    let mut includes = vec![0; asked.len()];
    let mut read = 0;
    let lines = text.split(|b| *b == b'\n');
    for source in lines.filter_map(|line| line.strip_suffix(b":")) {
        let source = String::from_utf8_lossy(source).replace("\\ ", " ");
        let Ok(code) = read_limited(&real(Path::new(&source)), MAX_DEP_INFO - read) else {
            return Knows::Name(format!("its source {source} could not be read"));
        };
        read += code.len() as u64;
        for (name, includes) in asked.iter().zip(&mut includes) {
            match only_includes(&code, name) {
                Some(n) => *includes += n,
                None => {
                    return Knows::Name(format!(
                        "{source} uses {}, which names the directory, for more than including a file",
                        String::from_utf8_lossy(name)
                    ));
                }
            }
        }
    }
    if let Some(at) = includes.iter().position(|n| *n == 0) {
        return Knows::Name(format!(
            "its source asks for {}, which names the directory, where that cannot be read",
            String::from_utf8_lossy(asked[at])
        ));
    }
    Knows::Nothing
}

fn read_limited(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > limit {
        return Err(io::Error::other("unsupported file"));
    }
    let mut text = Vec::new();
    file.take(limit + 1).read_to_end(&mut text)?;
    if text.len() as u64 > limit {
        return Err(io::Error::other("file grew"));
    }
    Ok(text)
}

/// Whether anything a compiler said or wrote holds the mountpoint's name
/// where it would hold the target directory's own: which it was, or None.
fn said_mount<'a>(stderr: &'a [u8], stdout: &[u8], hide: Hide<'_>) -> Result<Vec<u8>, String> {
    if crate::mount::names_mount(stdout, hide.mp) {
        return Err("what it printed names the directory as only this run was given it".to_owned());
    }
    let mut artifacts: Vec<&'a [u8]> = Vec::new();
    for line in stderr.split(|b| *b == b'\n') {
        let artifact = memchr::memmem::find(line, b"\"artifact\"").is_some()
            && serde_json::from_slice::<serde_json::Value>(line)
                .is_ok_and(|message| message["$message_type"] == "artifact");
        if artifact {
            artifacts.push(line);
        } else if crate::mount::names_mount(line, hide.mp) {
            return Err(
                "what it said names the directory as only this run was given it".to_owned(),
            );
        }
    }
    Ok(artifacts.join(&b'\n'))
}

/// Which of the files a compiler said it wrote, in the lines `artifacts`,
/// names the mountpoint.
pub fn wrote_mount(artifacts: &[u8], cwd: &Path, hide: Hide<'_>) -> Option<String> {
    for path in reported_artifacts(artifacts, cwd, Some(hide.real), Some((hide.real, hide.mp))) {
        // Dep-info names what the compiler read by the names it was given.
        // Those are put right before anybody reads the file.
        if path.extension() == Some(OsStr::new("d")) {
            continue;
        }
        let named = "names the directory as only this run was given it";
        match crate::mount::file_names_mount(&path, hide.mp) {
            Ok(false) => (),
            Ok(true) => return Some(format!("{} {named}", path.display())),
            Err(e) => return Some(format!("{} could not be read: {e}", path.display())),
        }
    }
    // And what it made is what a compiler made of the same sources in
    // another checkout, where that one was told where its workspace is.
    for made in hide.proof.unwrap_or_default() {
        if made.take {
            continue;
        }
        let path = hide.real.join(&made.path);
        let same = crate::scan::digest_file(&path, &[])
            .is_ok_and(|(digest, stamp, _)| stamp.size == made.size && digest == made.digest);
        if !same {
            return Some(format!(
                "{} is not what a compiler made of the same sources in another checkout",
                path.display()
            ));
        }
    }
    None
}

/// Puts what a compiler in another checkout made in the place of what the
/// compiler here made of the same sources, once the two came out the same
/// in everything a compiler makes the same every time. An archive names
/// its objects for one run of the compiler, and so do the files an object's
/// debugging information is kept in, which each object names in turn and
/// marks with a number of its own: no two runs make those alike, and
/// whoever reads the archive here would find another file than whoever
/// read it there, of the same sources. With the other checkout's files
/// here, every result that was made from them there can be measured by
/// here too, and answers where this one answers.
///
/// Nothing is taken unless all of it is: the files named for the run
/// first, under names nothing has yet, and the archive last. What the
/// compiler here wrote under its own run's names goes, and `report` says
/// from then on that it wrote the others. Returns how many files were
/// taken, or why none was: what this compiler made then stands as it is.
pub fn adopt(store: &Store, hide: Hide<'_>, report: &mut Report) -> Result<usize, String> {
    let proof = hide.proof.unwrap_or_default();
    let named = |path: &Path| crate::split_debug::unit_name(path).is_some();
    let takes: Vec<&Made> = proof.iter().filter(|made| made.take).collect();
    if takes.is_empty() {
        return Ok(0);
    }
    let real = hide.real;
    // What the compiler here made has to be what the other made, file for
    // file but for the names of a run.
    let mut own = Vec::new();
    for (path, access) in &report.paths {
        if !access.written || access.removed {
            continue;
        }
        let Ok(rel) = path.strip_prefix(real) else {
            continue;
        };
        if proof.iter().any(|made| made.path == rel) || rel.extension() == Some(OsStr::new("d")) {
            continue;
        }
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.is_file() => (),
            _ => continue,
        }
        if !named(rel) {
            return Err(format!(
                "it also made {}, which the other did not",
                path.display()
            ));
        }
        own.push(path.clone());
    }
    let wrote = |path: &Path| {
        report
            .paths
            .get(path)
            .filter(|access| access.written && !access.removed)
    };
    for made in takes.iter().filter(|made| !named(&made.path)) {
        if wrote(&real.join(&made.path)).is_none() {
            return Err(format!("it did not make {}", made.path.display()));
        }
    }
    // The compiler here was told neither where its workspace is nor where
    // its target directory is, and nothing it wrote into the files that
    // go may say either, by the name it was shown or by the real one.
    // Had it found out all the same, the other compiler's files could say
    // where that checkout is, which nothing here looks for.
    let mut places = vec![
        crate::mount::trace(hide.mp),
        real.as_os_str().as_bytes().to_vec(),
    ];
    if let Some((work, _)) = hide.work {
        places.push(work.as_os_str().as_bytes().to_vec());
    }
    let replaced = takes
        .iter()
        .filter(|made| !named(&made.path))
        .map(|made| real.join(&made.path));
    for path in own.iter().cloned().chain(replaced) {
        match crate::mount::file_holds_any(&path, &places) {
            Ok(false) => (),
            Ok(true) => {
                return Err(format!(
                    "{} says where this checkout is, and the other's may say where that one is",
                    path.display()
                ));
            }
            Err(e) => return Err(format!("{} could not be read: {e}", path.display())),
        }
    }
    let Some(mut template) = own
        .first()
        .and_then(|path| wrote(path))
        .or_else(|| takes.iter().find_map(|made| wrote(&real.join(&made.path))))
        .cloned()
    else {
        return Err("nothing says how it wrote such a file".to_owned());
    };
    template.linked_to_state = false;
    let mut put: Vec<PathBuf> = Vec::new();
    let give_up = |put: &[PathBuf], why: String| {
        for path in put {
            let _ = fs::remove_file(path);
        }
        Err(why)
    };
    let in_order = takes
        .iter()
        .filter(|made| named(&made.path))
        .chain(takes.iter().filter(|made| !named(&made.path)));
    // With the modes this compiler gave its own: what the other's were
    // goes by the mask its target directory was made under.
    let mode_of = |path: &Path| {
        use std::os::unix::fs::PermissionsExt;
        fs::symlink_metadata(path)
            .ok()
            .map(|meta| meta.permissions().mode() & 0o777)
    };
    let archive_mode = takes
        .iter()
        .filter(|made| !named(&made.path))
        .find_map(|made| mode_of(&real.join(&made.path)));
    let debug_mode = own.first().and_then(|path| mode_of(path)).or(archive_mode);
    for made in in_order {
        let at = real.join(&made.path);
        let new = named(&made.path) && fs::symlink_metadata(&at).is_err();
        let mode = if named(&made.path) {
            debug_mode
        } else {
            archive_mode
        }
        .unwrap_or(made.mode);
        match store.materialize_raw_object(&made.digest, made.size, mode, &at) {
            Ok(true) => {
                if new {
                    put.push(at);
                }
            }
            Ok(false) => {
                return give_up(&put, format!("{} is no longer kept", made.path.display()));
            }
            Err(e) => return give_up(&put, format!("{}: {e:#}", made.path.display())),
        }
    }
    for path in own {
        if takes.iter().any(|made| real.join(&made.path) == path) {
            continue;
        }
        let _ = fs::remove_file(&path);
        report.paths.remove(&path);
    }
    for made in takes.iter().filter(|made| named(&made.path)) {
        report
            .paths
            .entry(real.join(&made.path))
            .or_insert_with(|| template.clone());
    }
    Ok(takes.len())
}

/// Start `argv` as [`run_piped_with_state`] does, for a compiler that is
/// given the mountpoint's name wherever it could learn its target
/// directory's own. Once its macros have run it is known whether it can
/// have used the name. If it cannot, what it says is passed on as it
/// comes. Otherwise all of it waits until what the compiler wrote has
/// been looked at: Cargo starts the crates that depend on this one when it
/// hears of the metadata, and a compilation that is made again says other
/// things about itself than the first.
#[allow(clippy::too_many_arguments)]
pub fn run_piped_hidden(
    argv: &[OsString],
    observed: Option<observe::Config>,
    held: Option<&Path>,
    strip_session: bool,
    place: Option<&crate::jobs::Place>,
    state_dir: Option<&Path>,
    hide: Hide<'_>,
    cwd: &Path,
    mut far: Option<Elsewhere<'_>>,
) -> Result<Piped> {
    use std::os::fd::AsRawFd;
    let begun = Instant::now();
    let (mut child, session) = spawn_piped(
        argv,
        observed,
        held,
        Some((hide.real, hide.mp)),
        strip_session,
        place,
        state_dir,
        Some(hide),
    )?;
    let pid = child.id();
    let mut pipes = [
        (
            Some(fs::File::from(std::os::fd::OwnedFd::from(
                child.stdout.take().unwrap(),
            ))),
            Vec::new(),
            Some(Vec::new()),
        ),
        (
            Some(fs::File::from(std::os::fd::OwnedFd::from(
                child.stderr.take().unwrap(),
            ))),
            Vec::new(),
            Some(Vec::new()),
        ),
    ];
    let mut gate = Gate::Deciding;
    let mut unseen = None;
    let mut scanned = 0;
    let mut total = 0;
    let mut buffer = vec![0u8; 32 * 1024];
    let forward = |which: usize, bytes: &[u8]| -> io::Result<()> {
        if which == 0 {
            let mut to = io::stdout();
            to.write_all(bytes).and_then(|()| to.flush())
        } else {
            let mut to = io::stderr();
            to.write_all(bytes).and_then(|()| to.flush())
        }
    };
    let mut streamed = Ok(());
    'read: while pipes.iter().any(|(pipe, ..)| pipe.is_some()) {
        let mut fds: Vec<libc::pollfd> = pipes
            .iter()
            .map(|(pipe, ..)| libc::pollfd {
                fd: pipe.as_ref().map_or(-1, |p| p.as_raw_fd()),
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();
        // SAFETY: `fds` is a valid array of that many entries.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if ready < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            streamed = Err(e);
            break;
        }
        for which in 0..pipes.len() {
            if fds[which].revents == 0 {
                continue;
            }
            let n = match pipes[which].0.as_mut().unwrap().read(&mut buffer) {
                Ok(0) => {
                    pipes[which].0 = None;
                    continue;
                }
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.raw_os_error() == Some(libc::EIO) => {
                    pipes[which].0 = None;
                    continue;
                }
                Err(e) => {
                    streamed = Err(e);
                    break 'read;
                }
            };
            let chunk = &buffer[..n];
            if gate == Gate::Given {
                // Nobody hears of this run. It is left to end as it
                // would: a compiler that is ended leaves behind what it
                // would have taken away, and whoever watches the build
                // takes what it did for a program's that nothing accounts
                // for.
                continue;
            }
            total += n;
            if total > 2 * CAPTURE_LIMIT {
                pipes[which].2 = None;
            } else if let Some(kept) = &mut pipes[which].2 {
                kept.extend_from_slice(chunk);
            }
            if gate == Gate::Open {
                if let Err(e) = forward(which, chunk) {
                    streamed = Err(e);
                    break 'read;
                }
                continue;
            }
            pipes[which].1.extend_from_slice(chunk);
            if pipes[0].1.len() + pipes[1].1.len() > HOLD_LIMIT {
                gate = Gate::Given;
                pipes[0].1 = Vec::new();
                pipes[1].1 = Vec::new();
                continue 'read;
            }
            if which == 0 || gate != Gate::Deciding {
                continue;
            }
            // The compiler says that it wrote its dep-info when every macro
            // has run, before it says anything of what it made.
            while let Some(end) = memchr::memchr(b'\n', &pipes[1].1[scanned..]) {
                let line = &pipes[1].1[scanned..scanned + end];
                scanned += end + 1;
                if memchr::memmem::find(line, b"\"artifact\"").is_none() {
                    continue;
                }
                let Ok(message) = serde_json::from_slice::<serde_json::Value>(line) else {
                    continue;
                };
                if message["$message_type"] != "artifact" {
                    continue;
                }
                let knows = if message["emit"] != "dep-info" {
                    Knows::Name("it wrote no dep-info first".to_owned())
                } else if let Some(far) = &mut far {
                    match (far.knows)(pid, line) {
                        Ok(knows) => knows,
                        Err(e) => {
                            streamed = Err(io::Error::other(e));
                            break 'read;
                        }
                    }
                } else {
                    knows_mount(pid, &message, cwd, hide)
                };
                gate = match knows {
                    // A compiler that runs where its workspace is not
                    // says nothing before all it wrote was looked at.
                    Knows::Nothing if hide.work.is_none() => Gate::Open,
                    Knows::Nothing | Knows::Maybe => Gate::Holding,
                    Knows::Name(why) => {
                        unseen = Some(why);
                        Gate::Given
                    }
                };
                break;
            }
            if gate == Gate::Open {
                for (which, pipe) in pipes.iter_mut().enumerate() {
                    let said = std::mem::take(&mut pipe.1);
                    if let Err(e) = forward(which, &said) {
                        streamed = Err(e);
                        break 'read;
                    }
                }
            }
        }
    }
    let end = |mut child: std::process::Child, session: Option<observe::Session>| {
        let _ = child.kill();
        let _ = child.wait();
        if let Some(session) = session {
            clear_made(&session.finish(), hide.real);
        }
    };
    if let Err(e) = streamed {
        // Whoever was reading has gone. The command has no reason to go on.
        end(child, session);
        return Err(e.into());
    }
    if gate == Gate::Given {
        let _ = child.wait();
        if let Some(session) = session {
            clear_made(&session.finish(), hide.real);
        }
        return Ok(Piped::Again {
            told: false,
            named: unseen.is_some(),
            why: unseen.unwrap_or_else(|| "it said more than is kept waiting".to_owned()),
        });
    }
    let status = child.wait()?;
    let watched = session.is_some();
    let mut report = session.map(observe::Session::finish).unwrap_or_default();
    let [(_, said_out, stdout), (_, said_err, stderr)] = pipes;
    if gate != Gate::Open {
        let again = |told: bool, named: bool, why: String| {
            if watched {
                clear_made(&report, hide.real);
            }
            Ok(Piped::Again { told, named, why })
        };
        if !status.success() && hide.work.is_none() {
            // It may have failed for the name it was given. What it says
            // of that is for whoever reads it to hear as Cargo's own
            // compiler would say it.
            return again(false, false, "it failed".to_owned());
        }
        // A compiler that was shown its workspace elsewhere is believed
        // when it fails as when it succeeds: where nothing it said or
        // wrote names the place, and it went nowhere from there that it
        // would not have gone. A crate of a checkout fails every time it
        // is compiled with a mistake in it, and is not compiled twice for
        // that.
        let artifacts = match said_mount(&said_err, &said_out, hide) {
            Ok(artifacts) => artifacts,
            Err(why) => return again(false, true, why),
        };
        match &mut far {
            // Whoever watched it knows whether it went looking above the
            // directory it was given, and looks at what it wrote.
            Some(far) => {
                if (far.again)(&artifacts)? {
                    return again(true, true, String::new());
                }
            }
            None => {
                if let Some(why) = report.incomplete.as_deref().and_then(observe::left_how) {
                    return again(false, true, why.to_owned());
                }
                if let Some(why) = wrote_mount(&artifacts, cwd, hide) {
                    return again(false, true, why);
                }
            }
        }
        // Before anybody hears of what it made. Where a supervisor
        // watches, it has done so already: this process reads and writes
        // nothing there.
        if far.is_none()
            && watched
            && status.success()
            && hide
                .proof
                .is_some_and(|proof| proof.iter().any(|made| made.take))
            && let Ok(store) = Store::open()
        {
            let _ = adopt(&store, hide, &mut report);
        }
        forward(0, &said_out)?;
        forward(1, &said_err)?;
    }
    Ok(Piped::Done(Box::new((
        Ran {
            code: exit_code(status),
            success: status.success(),
            stdout,
            stderr,
            millis: begun.elapsed().as_millis() as u64,
        },
        report,
    ))))
}

pub fn run_piped_with_state(
    argv: &[OsString],
    observed: Option<observe::Config>,
    held: Option<&Path>,
    mounted: Option<(&Path, &Path)>,
    strip_session: bool,
    place: Option<&crate::jobs::Place>,
    state_dir: Option<&Path>,
) -> Result<(Ran, Report)> {
    let begun = Instant::now();
    let (mut child, session) = spawn_piped(
        argv,
        observed,
        held,
        mounted,
        strip_session,
        place,
        state_dir,
        None,
    )?;
    let out = child.stdout.take().unwrap();
    let err = child.stderr.take().unwrap();
    let Streams {
        stdout,
        stderr,
        streamed,
    } = stream_child(out, err);
    if let Err(e) = streamed {
        // Whoever was reading has gone. The command has no reason to go on.
        let _ = child.kill();
        let _ = child.wait();
        if let Some(session) = session {
            session.finish();
        }
        return Err(e.into());
    }
    let status = child.wait()?;
    let report = session.map(observe::Session::finish).unwrap_or_default();
    Ok((
        Ran {
            code: exit_code(status),
            success: status.success(),
            stdout,
            stderr,
            millis: begun.elapsed().as_millis() as u64,
        },
        report,
    ))
}

/// Unix sockets that libc consults for user and host names. The observer
/// checks the caller of a Jato supervisor socket separately.
pub(crate) fn harmless_socket(path: &Path) -> bool {
    path.starts_with("/run/nscd")
        || path.starts_with("/var/run/nscd")
        || path.starts_with("/run/systemd/userdb")
}

impl Job {
    fn dep_directories(&self) -> Option<(PathBuf, PathBuf)> {
        if self.tool || self.scope != Scope::Unit {
            return None;
        }
        let (at, alias, _) = self.aliased_out_dir()?;
        let directory = |arg: &OsStr| {
            let bytes = arg.as_bytes();
            PathBuf::from(OsStr::from_bytes(
                bytes.strip_prefix(b"--out-dir=").unwrap_or(bytes),
            ))
        };
        let from = directory(&alias);
        let to = directory(&self.request.args[at]);
        (from != to).then_some((from, to))
    }

    /// The stable --out-dir lets rustc reuse incremental state. It also
    /// distinguishes lookups under this target from literal absolute
    /// inputs, even for a script's short-lived, nonincremental probe.
    /// Restore the caller's spelling before handing over the result.
    pub(crate) fn name_dep_outputs(&self, ran: &Ran, report: &mut Report) {
        if report.incomplete.is_some() {
            return;
        }
        let Some((from, to)) = self.dep_directories() else {
            return;
        };
        let (Some(target), Some(out)) =
            (self.roots.path(roots::TARGET), self.facts.hint.as_deref())
        else {
            return;
        };
        let wrote = |file: &Path| {
            report
                .paths
                .get(file)
                .is_some_and(|a| a.written && a.created && !a.removed)
        };
        for (file, access) in &report.paths {
            if !access.written
                || !access.created
                || access.removed
                || file.extension() != Some(OsStr::new("d"))
                || file.parent() != Some(out)
                || (!ran.success
                    && (!self.facts.dep_info
                        || file.file_name() != Some(OsStr::new(&dep_filename(&self.facts)))))
            {
                continue;
            }
            let named = name_dep_file(target, file, &from, &to, ran.success, self.hide(), |name| {
                wrote(&out.join(name))
            });
            if let Err(e) = named {
                report.incomplete.get_or_insert_with(|| {
                    format!(
                        "could not put the output names back in {}: {e}",
                        file.display()
                    )
                });
                break;
            }
        }
    }
}

const MAX_DEP_INFO: u64 = 64 << 20;

/// A compiler left to rustc during an edit spell has no observer report.
/// Watch just its output directory for the duration of the compilation.
/// No input or cache decision is based on these events. Older Cargos
/// share the directory, so only consider this crate's exact dep-info name.
pub(crate) struct DepWatch {
    #[cfg(target_os = "linux")]
    queue: inotify::Inotify,
    #[cfg(target_os = "linux")]
    directory: crate::target_cleanup::Directory,
}

impl Job {
    /// An edit with no observation report needs a watch to put back
    /// Make rule heads. If the watch cannot be set up, let rustc use
    /// the caller's paths and keep its state local to this target.
    pub(crate) fn compiler_invocation(&self, run: Run) -> (Run, Vec<OsString>, Option<DepWatch>) {
        if run == Run::Recorded || !self.facts.dep_info || self.dep_directories().is_none() {
            return (run, self.argv(), None);
        }
        if let Some(watch) = self.watch_dep_outputs() {
            return (run, self.argv(), Some(watch));
        }
        log(
            self.name(),
            "using the original output directory without a dependency file watch",
        );
        let argv = std::iter::once(&self.request.program)
            .chain(&self.request.args)
            .cloned()
            .collect();
        (Run::Continued, argv, None)
    }

    fn watch_dep_outputs(&self) -> Option<DepWatch> {
        #[cfg(not(target_os = "linux"))]
        return None;
        #[cfg(target_os = "linux")]
        {
            use inotify::WatchMask as Mask;
            let target =
                crate::target_cleanup::Target::open(self.roots.path(roots::TARGET)?).ok()?;
            let directory = target.directory(self.facts.hint.as_deref()?).ok()?;
            let queue = inotify::Inotify::init().ok()?;
            queue
                .watches()
                .add(
                    directory.anchored(),
                    Mask::ONLYDIR
                        | Mask::CLOSE_WRITE
                        | Mask::MOVED_TO
                        | Mask::CREATE
                        | Mask::DELETE
                        | Mask::MOVED_FROM,
                )
                .ok()?;
            Some(DepWatch { queue, directory })
        }
    }

    pub(crate) fn finish_dep_outputs(&self, watch: Option<&mut DepWatch>, success: bool) {
        #[cfg(not(target_os = "linux"))]
        let _ = (watch, success);
        #[cfg(target_os = "linux")]
        if let Some(watch) = watch
            && let Err(e) = watch.finish(self, success)
        {
            log(
                self.name(),
                format_args!("could not put the output names back: {e}"),
            );
        }
    }
}

#[cfg(target_os = "linux")]
impl DepWatch {
    fn finish(&mut self, job: &Job, success: bool) -> Result<()> {
        use inotify::EventMask as Mask;
        let out = job.facts.hint.as_deref().context("no output directory")?;
        let name = dep_filename(&job.facts);
        let mut written = HashSet::new();
        // Bound the work even if other processes are still writing.
        let mut buffer = [0; 8192];
        for _ in 0..32 {
            let events = match self.queue.read_events(&mut buffer) {
                Ok(events) => events,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if written.contains(OsStr::new(&name)) && self.directory.still_named(out) {
                        let target = job.roots.path(roots::TARGET).context("no target")?;
                        let (from, to) = job.dep_directories().context("no alias")?;
                        name_dep_file(target, &out.join(name), &from, &to, success, None, |n| {
                            written.contains(n)
                        })?;
                    }
                    return Ok(());
                }
                Err(e) => return Err(e.into()),
            };
            for event in events {
                anyhow::ensure!(
                    !event.mask.intersects(Mask::Q_OVERFLOW | Mask::IGNORED),
                    "lost output events"
                );
                let Some(file) = event.name else { continue };
                if event.mask.intersects(Mask::DELETE | Mask::MOVED_FROM) {
                    written.remove(file);
                } else if !event.mask.contains(Mask::ISDIR)
                    && (file != OsStr::new(&name) || !event.mask.contains(Mask::CREATE))
                {
                    written.insert(file.to_owned());
                }
            }
        }
        anyhow::bail!("too many output events")
    }
}

fn dep_filename(facts: &Facts) -> String {
    format!("{}{}.d", facts.name, facts.extra_filename)
}

// Only alias an output directory if we can put back the requested names.
// rustc follows links and writes through other names for the same inode.
// Replacing a linked file would leave the other names with private paths.
fn can_name_dep_file(target: &Path, out: &Path, facts: &Facts) -> bool {
    use std::os::unix::fs::MetadataExt;
    let name = dep_filename(facts);
    if Path::new(&name).file_name() != Some(OsStr::new(&name)) {
        return false;
    }
    let Ok(directory) =
        crate::target_cleanup::Target::open(target).and_then(|root| root.directory(out))
    else {
        return false;
    };
    match fs::symlink_metadata(directory.anchored().join(name)) {
        Ok(m) => m.is_file() && m.nlink() == 1,
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    }
}

/// The first rule names this very file. A successful compilation
/// must have written the products beside it. Before a type or link
/// error, rustc can write rules for products it never got to make.
/// Those rules repeat the first rule's prerequisites exactly. Never
/// translate the prerequisites themselves or any env-dep.
fn dep_output_names(
    input: &[u8],
    file: &OsStr,
    from: &Path,
    to: &Path,
    success: bool,
    wrote: impl Fn(&OsStr) -> bool,
) -> Result<Option<Vec<u8>>> {
    let first = from.join(file);
    if !input
        .strip_prefix(first.as_os_str().as_bytes())
        .is_some_and(|suffix| suffix.starts_with(b": "))
    {
        return Ok(None);
    }
    let mut result = Vec::with_capacity(input.len());
    let mut rest = input;
    let mut prerequisites = None;
    while let Some(rule) = rest
        .strip_prefix(from.as_os_str().as_bytes())
        .and_then(|r| r.strip_prefix(b"/"))
    {
        let line = &rule[..memchr::memchr(b'\n', rule).unwrap_or(rule.len())];
        let Some(end) = memchr::memmem::find(line, b": ") else {
            break;
        };
        let name = OsStr::from_bytes(&line[..end]);
        if Path::new(name).file_name() != Some(name) {
            break;
        }
        let body = &rule[end..];
        let len = memchr::memmem::find(body, b"\n\n").map_or(body.len(), |n| n + 2);
        if !wrote(name) && (success || prerequisites != Some(&body[..len])) {
            break;
        }
        prerequisites.get_or_insert(&body[..len]);
        let requested = to.join(name);
        anyhow::ensure!(
            result.len() + requested.as_os_str().len() + body.len() <= MAX_DEP_INFO as usize,
            "expanded dependency file too large"
        );
        result.extend_from_slice(requested.as_os_str().as_bytes());
        result.extend_from_slice(&body[..len]);
        rest = &body[len..];
    }
    if result.is_empty() {
        return Ok(None);
    }
    result.extend_from_slice(rest);
    Ok(Some(result))
}

/// Complete a single write while Cargo still waits for rustc. If the
/// kernel accepted only a prefix or could not shorten the file, put
/// back the original rules before declining to record the compilation.
fn finish_dep_write(
    file: &fs::File,
    original: &[u8],
    wanted: usize,
    written: usize,
    time: std::time::SystemTime,
) -> Result<()> {
    use std::os::unix::fs::FileExt;
    let result = if written != wanted {
        Err(io::ErrorKind::WriteZero.into())
    } else if wanted < original.len() {
        file.set_len(wanted as u64)
    } else {
        Ok(())
    };
    if let Err(e) = result {
        file.write_all_at(original, 0)?;
        if written > original.len() {
            file.set_len(original.len() as u64)?;
        }
        file.set_modified(time)?;
        return Err(e.into());
    }
    file.set_modified(time)?;
    Ok(())
}

fn name_dep_file(
    target: &Path,
    path: &Path,
    from: &Path,
    to: &Path,
    success: bool,
    hidden: Option<Hide<'_>>,
    wrote: impl Fn(&OsStr) -> bool,
) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let parent = path.parent().context("no output directory")?;
    let name = path.file_name().context("no output name")?;
    let directory = crate::target_cleanup::Target::open(target)?.directory(parent)?;
    let base = directory.anchored();
    let leaf = base.join(name);
    let file = fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&leaf)?;
    let meta = file.metadata()?;
    anyhow::ensure!(
        meta.is_file()
            && meta.nlink() == 1
            && meta.len() <= MAX_DEP_INFO
            && meta.mode() & 0o7000 == 0,
        "unsupported dependency file"
    );
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    (&file).take(meta.len() + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() as u64 == meta.len(),
        "dependency file size changed"
    );
    let mut new = dep_output_names(&bytes, name, from, to, success, wrote)?;
    // A compiler that was given the mountpoint's name in its variables
    // names what it read through them that way, and says what the
    // variables held. Cargo reads both where there is no such directory.
    for (shown, real) in hidden
        .iter()
        .flat_map(|hide| {
            [
                Some((hide.mp, hide.real)),
                hide.work.map(|(real, at)| (at, real)),
            ]
        })
        .flatten()
    {
        if let Some(real) = crate::mount::replace_root(
            new.as_deref().unwrap_or(&bytes),
            shown.as_os_str().as_bytes(),
            real.as_os_str().as_bytes(),
        ) {
            anyhow::ensure!(
                real.len() <= MAX_DEP_INFO as usize,
                "expanded dependency file too large"
            );
            new = Some(real);
        }
    }
    let Some(new) = new else {
        return Ok(());
    };
    // Usually this is a small file just written by rustc. The parent
    // has not received its answer yet. Avoid an extra directory entry
    // and waiting on the filesystem to retire the original inode.
    if bytes.len().max(new.len()) <= 4096
        && meta.uid() == unsafe { libc::geteuid() }
        && let Ok(output) = fs::File::options()
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&leaf)
    {
        use std::os::unix::fs::FileExt;
        let now = output.metadata()?;
        anyhow::ensure!(
            directory.still_named(parent)
                && now.nlink() == 1
                && Stamp::of(&now) == Stamp::of(&meta)
                && Stamp::of(&fs::symlink_metadata(&leaf)?) == Stamp::of(&meta),
            "dependency file changed"
        );
        let modified = meta.modified()?;
        let written = output.write_at(&new, 0)?;
        return finish_dep_write(&output, &bytes, new.len(), written, modified);
    }
    let mut tmp = tempfile::NamedTempFile::new_in(base)?;
    tmp.write_all(&new)?;
    tmp.as_file().set_permissions(meta.permissions())?;
    tmp.as_file().set_modified(meta.modified()?)?;
    anyhow::ensure!(
        directory.still_named(parent)
            && Stamp::of(&fs::symlink_metadata(&leaf)?) == Stamp::of(&meta),
        "dependency file changed"
    );
    tmp.persist(leaf)?;
    Ok(())
}

/// Match Cargo's Make rule by its target. Only the prefix is needed,
/// however many source files appear on the right of the colon.
fn cargo_depfile_target<'a>(depfile: &Path, artifacts: &'a [PathBuf]) -> Option<&'a Path> {
    let max = artifacts
        .iter()
        .map(|p| p.as_os_str().len())
        .max()
        .unwrap_or(0);
    let mut prefix = Vec::new();
    use std::os::unix::fs::OpenOptionsExt;
    let file = fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(depfile)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    file.take(max as u64 + 2).read_to_end(&mut prefix).ok()?;
    artifacts
        .iter()
        .find(|artifact| {
            prefix
                .strip_prefix(artifact.as_os_str().as_bytes())
                .is_some_and(|rest| rest.starts_with(b": "))
        })
        .map(PathBuf::as_path)
}

/// Extra conditions rustc puts in its observed .d output. The Make
/// prerequisites before them can span megabytes. Skip those lines without
/// collecting them. Missing the end must never mean "no environment reads".
fn env_deps(path: &Path) -> Result<Vec<Vec<u8>>> {
    use std::io::BufRead;
    use std::os::unix::fs::OpenOptionsExt;
    const MAX_LINE: u64 = 256 << 10;
    let file = fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    anyhow::ensure!(
        meta.is_file() && meta.len() <= MAX_DEP_INFO,
        "unsupported dep-info file"
    );
    let mut input = io::BufReader::with_capacity(
        meta.len().clamp(1, 64 << 10) as usize,
        file.take(meta.len() + 1),
    );
    let mut names = Vec::new();
    let mut line = Vec::new();
    let mut read = 0;
    while let Some(first) = input.fill_buf()?.first() {
        if *first != b'#' {
            read += input.skip_until(b'\n')? as u64;
            continue;
        }
        line.clear();
        let size = input.by_ref().take(MAX_LINE).read_until(b'\n', &mut line)? as u64;
        anyhow::ensure!(size < MAX_LINE, "oversized dep-info comment");
        read += size;
        let Some(rest) = line.strip_prefix(b"# env-dep:") else {
            continue;
        };
        let mut name = Vec::new();
        let mut bytes = rest.iter().copied();
        while let Some(ch) = bytes.next() {
            match ch {
                b'=' | b'\n' => break,
                b'\\' => name.push(match bytes.next() {
                    Some(b'n') => b'\n',
                    Some(b'r') => b'\r',
                    Some(b'\\') => b'\\',
                    _ => anyhow::bail!("unknown env-dep escape"),
                }),
                _ => name.push(ch),
            }
        }
        if !name.is_empty() {
            anyhow::ensure!(names.len() < 65536, "too many env-dep records");
            names.push(name);
        }
    }
    anyhow::ensure!(
        read == meta.len() && Stamp::of(&meta) == Stamp::of(&input.get_ref().get_ref().metadata()?),
        "dep-info changed while reading"
    );
    Ok(names)
}

/// How to refer to the program with this command line when saying why a
/// result was not kept.
fn named(program: Option<&str>) -> String {
    match program {
        Some(line) if !line.is_empty() => format!("`{line}`"),
        _ => "it".to_owned(),
    }
}

/// Paths the compiler reported writing, from its JSON messages.
fn reported_artifacts(
    stderr: &[u8],
    cwd: &Path,
    target: Option<&Path>,
    mounted: Option<(&Path, &Path)>,
) -> Vec<PathBuf> {
    stderr
        .split(|b| *b == b'\n')
        .filter(|line| memchr::memmem::find(line, b"\"artifact\"").is_some())
        .filter_map(|line| serde_json::from_slice::<serde_json::Value>(line).ok())
        .filter(|message| message["$message_type"] == "artifact")
        // Named as the output directory was: through the target mount
        // namespace, the directory the compiler ran in, or the one held open
        // for it.
        .filter_map(|message| {
            let path = Path::new(message["artifact"].as_str()?);
            if let Some((real, mp)) = mounted
                && let Some(original) = crate::mount::unmount_path(path, mp, real)
            {
                return Some(original);
            }
            if let (Ok(rest), Some(target)) = (path.strip_prefix(HELD_ALIAS), target) {
                return Some(target.join(rest));
            }
            Some(match path.strip_prefix(WORK_ALIAS) {
                Ok(rest) => cwd.join(rest),
                Err(_) => cwd.join(path),
            })
        })
        .collect()
}

/// The environment variables Cargo recorded for a crate it compiled
/// earlier, read from the file it keeps beside the crate's fingerprint.
/// Cargo compares them with the environment before deciding that the crate
/// need not be compiled again. None if the file is not laid out as known.
fn cargo_env_deps(bytes: &[u8]) -> Option<Vec<Vec<u8>>> {
    struct Bytes<'a>(&'a [u8]);
    impl<'a> Bytes<'a> {
        fn take(&mut self, n: usize) -> Option<&'a [u8]> {
            let (head, rest) = self.0.split_at_checked(n)?;
            self.0 = rest;
            Some(head)
        }
        fn count(&mut self) -> Option<usize> {
            let n = u32::from_le_bytes(self.take(4)?.try_into().ok()?) as usize;
            (n <= self.0.len()).then_some(n)
        }
        fn text(&mut self) -> Option<&'a [u8]> {
            let n = self.count()?;
            self.take(n)
        }
    }
    let mut b = Bytes(bytes);
    let mut files = b.count()?;
    // Later versions put a marker and a version where the first path's
    // kind would be, then the count again, and can keep a checksum.
    let checksums = b.0.first() == Some(&0xff);
    if checksums {
        b.take(2)?;
        files = b.count()?;
    }
    for _ in 0..files {
        b.take(1)?;
        b.text()?;
        if checksums && b.take(1)? != [0] {
            b.take(8)?;
            b.text()?;
        }
    }
    let mut names = Vec::new();
    for _ in 0..b.count()? {
        names.push(b.text()?.to_vec());
        if b.take(1)? != [0] {
            b.text()?;
        }
    }
    b.0.is_empty().then_some(names)
}

/// Cargo may keep an earlier Clippy decision on a change of primary
/// package. Request another lint decision for those units, as well as for
/// any marker whose layout we cannot interpret. This only adds checks to
/// markers already verified as part of the starting build.
pub(crate) fn clippy_marker(bytes: &[u8]) -> bool {
    memchr::memmem::find(bytes, b"CLIPPY_ARGS").is_some()
        || (bytes.get(4) == Some(&0xff) && !bytes.starts_with(b"\x01\0\0\0\xff\x01"))
        || cargo_env_deps(bytes).is_none()
}

/// The environment variables a build script asked Cargo to watch, from
/// what the script printed.
pub(crate) fn script_env_deps(printed: &[u8]) -> Vec<Vec<u8>> {
    printed
        .split(|b| *b == b'\n')
        .filter_map(|line| {
            line.strip_prefix(b"cargo::rerun-if-env-changed=")
                .or_else(|| line.strip_prefix(b"cargo:rerun-if-env-changed="))
        })
        .map(|name| name.trim_ascii().to_vec())
        .filter(|name| !name.is_empty())
        .collect()
}

struct RecordedCompiler {
    window: observe::ToolWindow,
    examined: Vec<u32>,
    wrote: Vec<Place>,
    names: bool,
    selection: bool,
    /// Of one that saw the selection: what it was told and asked for.
    /// Its place among the parts and the command that told it are known
    /// only once the record is laid out.
    told: Told,
}

/// Who wrote a name that a compiler found in a directory it listed.
#[derive(Clone, Copy)]
enum ListedWriter<'a> {
    Unit(usize),
    Script(&'a Scripted),
}

/// What the compilers of a build found in the directories they listed.
#[derive(Default)]
struct ListedDirectories {
    /// Each reader with the outputs that explain what it listed.
    dependencies: HashMap<usize, Vec<Place>>,
    /// The names a listed directory held that the build did not write,
    /// by their digest: files it found there and examined as they were.
    /// A directory with none is not here.
    found: HashMap<Place, Digest>,
}

/// Whose a listed name was when the reader started.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ListedOwner {
    /// The reader's own output, which its record leaves out of the listing.
    Reader,
    Unit,
    /// A build script of this build, by its number: the script itself,
    /// the tools it started, or the record that answered for it.
    Script(u16),
    /// A verified file of the build this one started from.
    Carried,
}

/// What one compiler found in a directory it listed, explained name by
/// name from what the build knows was there before that compiler started.
struct ListingProof<'a> {
    parts: &'a Parts,
    roots: &'a Roots,
    report: &'a Report,
    writers: &'a HashMap<&'a Place, Vec<ListedWriter<'a>>>,
    names: &'a crate::manifest::OutputNames<'a>,
    carried: &'a HashMap<Place, &'a Output>,
    reader: usize,
    before: u64,
}

impl ListingProof<'_> {
    fn access(&self, at: &Place) -> Option<&observe::Access> {
        self.roots
            .join(at.0, &at.1)
            .and_then(|path| self.report.paths.get(&path))
    }

    fn script_known(&self, id: u16) -> bool {
        id != 0 && usize::from(id) <= self.report.programs.len()
    }

    /// A live script made this name itself, before the reader started,
    /// and nothing else has used it since.
    fn made_live(&self, a: &observe::Access) -> Result<u16, &'static str> {
        if a.by.as_slice() != [a.wrote] {
            return Err("more than one build script used it");
        }
        self.made_before(a)
    }

    /// The same without asking who else used the name since: enough for
    /// a directory, which is there whoever looked into it.
    fn made_before(&self, a: &observe::Access) -> Result<u16, &'static str> {
        if !self.script_known(a.wrote) || a.stray || a.own_wrote {
            Err("a program that is no build script of this build wrote there")
        } else if a.removed {
            Err("its build script removed it")
        } else if !a.written || !a.created {
            Err("its build script changed what was there before the build")
        } else if a.link.is_some() || a.origin.is_some() {
            Err("it is a link or was moved there")
        } else if a.made == 0 || a.made >= self.before {
            Err("it was not finished when the compiler started")
        } else {
            Ok(a.wrote)
        }
    }

    /// A regular file is explained by one compiler that had finished, by
    /// the run of one build script, or by the build this one started from.
    fn file(&self, file: &Place) -> Result<ListedOwner, &'static str> {
        let parts = self.parts;
        let completed = |window: observe::ToolWindow| {
            window.before != 0 && window.before <= window.after && window.after < self.before
        };
        let kept = parts.outputs.contains_key(file);
        let owner = match self.writers.get(file).map(Vec::as_slice) {
            Some(&[ListedWriter::Unit(i)]) if i == self.reader => return Ok(ListedOwner::Reader),
            Some(&[ListedWriter::Unit(i)]) => {
                if !completed(parts.units[i].window) || !kept {
                    return Err("its compiler had not finished when the listing was read");
                }
                ListedOwner::Unit
            }
            // A script's tools can write one name several times, as the
            // C compiler does that is asked which flags it takes. Every
            // one of them has to be that script's and to have finished.
            Some(all @ &[ListedWriter::Script(first), ..]) => {
                let under = first.under;
                for writer in all {
                    match writer {
                        ListedWriter::Script(child) if child.under == under => {
                            if !completed(child.window) {
                                return Err(
                                    "a tool that wrote it had not finished when the listing was read",
                                );
                            }
                        }
                        ListedWriter::Script(_) => {
                            return Err("more than one build script wrote it");
                        }
                        ListedWriter::Unit(_) => {
                            return Err("a compiler and a build script both wrote it");
                        }
                    }
                }
                if !self.script_known(under) {
                    return Err("a program that is no build script of this build wrote it");
                }
                if !kept {
                    return Err("nothing is kept of what was written there");
                }
                if self.access(file).is_some_and(|a| a.written || a.removed) {
                    return Err("its build script changed it as well as a tool it started");
                }
                ListedOwner::Script(under)
            }
            Some(_) => return Err("more than one compiler wrote it"),
            None => {
                if kept {
                    return Err("nothing says which part of the build wrote it");
                }
                match self.access(file) {
                    Some(a) if a.written || a.removed => ListedOwner::Script(self.made_live(a)?),
                    _ if self.carried.contains_key(file) => ListedOwner::Carried,
                    _ => return Err("nothing the build knows of wrote it"),
                }
            }
        };
        if parts.removed.contains(file) {
            return Err("a part of the build removed it");
        }
        if parts.differing.contains_key(file) {
            return Err("two parts of the build found it in different states");
        }
        Ok(owner)
    }

    /// A file nobody of the build wrote, which the build examined as it
    /// found it: it was there before the build, and so before the reader.
    /// The record asks for it again by its bytes, and for the directory
    /// by this name beside the build's own.
    fn found(&self, file: &Place) -> Result<(), &'static str> {
        let parts = self.parts;
        if self.writers.contains_key(file) || parts.outputs.contains_key(file) {
            return Err("a part of the build wrote it and nothing is kept of that");
        }
        if parts.removed.contains(file) {
            return Err("a part of the build removed it");
        }
        if parts.differing.contains_key(file) {
            return Err("two parts of the build found it in different states");
        }
        if self.access(file).is_some_and(|a| {
            a.kind != Kind::File
                || a.written
                || a.created
                || a.removed
                || a.appeared
                || a.link.is_some()
                || a.origin.is_some()
        }) {
            return Err("it was there before the build and the build changed it");
        }
        let regular = self
            .roots
            .join(file.0, &file.1)
            .and_then(|path| fs::symlink_metadata(path).ok())
            .is_some_and(|meta| meta.is_file());
        if !regular {
            return Err("it is no regular file now");
        }
        Ok(())
    }

    /// A directory is explained by a kept file below it that was there
    /// when the reader started. Where a live script made the directory,
    /// the file has to be of that script's run, so that whoever listed
    /// the name is made again with the script. Putting the file back
    /// makes the directory again. `None` is a directory of the reader's.
    fn directory(&self, dir: &Place) -> Result<Option<Place>, &'static str> {
        // A directory other scripts looked into is still the one its
        // script made. Only which script's file keeps it is then open.
        let maker = match self.access(dir) {
            Some(a) if a.written || a.removed => {
                let maker = self.made_before(a)?;
                (a.by.as_slice() == [maker]).then_some(maker)
            }
            _ => None,
        };
        let mut why = "nothing below it is kept";
        let mut own = false;
        let mut pending = vec![dir.1.clone()];
        while let Some(at) = pending.pop() {
            let Some(children) = self.names.get(&(dir.0, at.as_path())) else {
                continue;
            };
            // Visit in one order, whatever order the names are kept in.
            let mut children: Vec<_> = children.iter().collect();
            children.sort_unstable_by(|a, b| b.cmp(a));
            let mut below = Vec::new();
            for name in children {
                let child = (dir.0, at.join(name));
                if self.names.contains_key(&(child.0, child.1.as_path())) {
                    below.push(child.1);
                    continue;
                }
                match self.file(&child) {
                    Ok(ListedOwner::Reader) => own = true,
                    Ok(owner) if maker.is_none_or(|id| owner == ListedOwner::Script(id)) => {
                        return Ok(Some(child));
                    }
                    Ok(_) => why = "nothing its build script wrote below it is kept",
                    Err(reason) => why = reason,
                }
            }
            pending.extend(below);
        }
        if own && maker.is_none() {
            return Ok(None);
        }
        Err(why)
    }

    /// Say what is in the directory now that the outputs do not explain.
    fn unexplained(&self, place: &Place, entries: &HashSet<&OsStr>, found: &[&OsStr]) -> String {
        let Some(path) = self.roots.join(place.0, &place.1) else {
            return String::new();
        };
        let Ok(dir) = fs::read_dir(&path) else {
            return String::new();
        };
        let mut other: Vec<_> = dir
            .filter_map(|entry| entry.ok().map(|entry| entry.file_name()))
            .filter(|name| {
                !entries.contains(name.as_os_str()) && !found.contains(&name.as_os_str())
            })
            .collect();
        other.sort_unstable();
        match other.as_slice() {
            [] => ": every name there now is an output, and one of them was another kind of \
                   file or not there when the listing was read"
                .into(),
            [first, rest @ ..] => format!(
                ": {} is there, and the build neither wrote it nor examined it as a file{}",
                Path::new(first).display(),
                if rest.is_empty() {
                    String::new()
                } else {
                    format!(", with {} more", rest.len())
                }
            ),
        }
    }
}

struct Scripted {
    under: u16,
    numbers: Vec<u32>,
    wrote: Vec<Place>,
    names: bool,
    window: observe::ToolWindow,
    contributor: usize,
    role: &'static str,
}

pub struct Contributor<'a> {
    pub name: &'a str,
    pub cargo: bool,
    pub under: u16,
    pub window: observe::ToolWindow,
    pub child: Option<&'a ChildReads>,
    /// Whether the command compiled a crate whose source is below the
    /// directory it ran in. Where that directory is outside the build's
    /// workspace it is the directory of a package Cargo keeps there: one
    /// it fetched, or one a manifest names by a way out.
    pub outside: bool,
    /// Whether it was asked for a description of the crate and no code.
    pub described: bool,
    /// Where the manifest of its package is kept, as Cargo told it.
    pub package: Option<&'a Path>,
}

/// Live diagnostic evidence only. A stored file condition cannot tell a
/// metadata probe from an open. Keep sparse input positions for the script
/// recorder and the whole build without keeping the child's report alive.
#[derive(Clone)]
pub(crate) struct ChildReads {
    role: &'static str,
    live: Option<Vec<(usize, &'static str)>>,
}

impl ChildReads {
    pub(crate) fn capture(job: &Job, manifest: &Manifest, observed: Option<&Report>) -> Self {
        let live = observed.map(|report| {
            let mut path = PathBuf::new();
            let mut reads = Vec::new();
            for (i, input) in manifest.inputs.iter().enumerate() {
                if input.root == roots::TARGET
                    && (input.state.is_file() || input.state.absent())
                    && Manifest::is_build_script_out_path(&input.path)
                    && job.roots.join_into(input.root, &input.path, &mut path)
                    && let Some(a) = report.paths.get(&path)
                {
                    let kind = match (a.read, a.probed) {
                        (true, true) => "read+probe",
                        (true, false) => "read",
                        (false, true) => "probe",
                        _ if a.executed => "execute",
                        _ if a.tried_removal => "unlink",
                        _ => "other",
                    };
                    reads.push((i, kind));
                }
            }
            reads
        });
        Self {
            role: if job.tool { "tool" } else { "compiler" },
            live,
        }
    }

    fn kind(&self, index: usize) -> &'static str {
        let Some(reads) = &self.live else {
            return "cached";
        };
        reads
            .binary_search_by_key(&index, |r| r.0)
            .map_or("unknown", |i| reads[i].1)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ChildRead {
    window: observe::ToolWindow,
    role: &'static str,
    kind: &'static str,
}

impl ChildRead {
    pub(crate) fn at(
        child: Option<&ChildReads>,
        window: observe::ToolWindow,
        index: usize,
    ) -> Self {
        Self {
            window,
            role: child.map_or("script", |c| c.role),
            kind: child.map_or("cached", |c| c.kind(index)),
        }
    }

    fn order(self, writer: observe::ToolWindow) -> &'static str {
        let read = self.window;
        if read.before == 0
            || read.after < read.before
            || writer.before == 0
            || writer.after < writer.before
        {
            "unknown"
        } else if writer.after_tool(read) {
            "prior"
        } else if read.after_tool(writer) {
            "later"
        } else {
            "overlap"
        }
    }

    pub(crate) fn before_write(
        self,
        access: &observe::Access,
        missing: bool,
        state: Option<&State>,
        path: &Path,
        script: &Path,
    ) -> std::result::Result<bool, String> {
        self.window.input_before_write(access, missing, path, script).map_err(|why| {
            let made = access.made;
            let order = self.order(observe::ToolWindow { before: made, after: made });
            format!(
                "{why} ({self} writer=script made={made} order={order} state={} missing={} write_link={})",
                state.map_or("unknown", state_label), u8::from(missing), u8::from(access.link.is_some())
            )
        })
    }
}

impl std::fmt::Display for ChildRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "reader={} access={} read_window={}..{}",
            self.role, self.kind, self.window.before, self.window.after
        )
    }
}

struct FirstRead {
    read: ChildRead,
    under: u16,
    contributor: usize,
}

impl FirstRead {
    fn refusal(
        &self,
        writer: &Scripted,
        state: &State,
        missing: bool,
        conditional: bool,
        differing: bool,
    ) -> String {
        // Equal event counters do not identify a child. Two invocations
        // can also run the same program under the same script.
        let (relation, order) = if self.contributor == writer.contributor {
            ("same_child", "within")
        } else {
            let relation = if self.under == writer.under {
                "other_child"
            } else {
                "other_script"
            };
            (relation, self.read.order(writer.window))
        };
        format!(
            "({} writer={} write_window={}..{} relation={relation} order={order} \
             state={} missing={} conditional={} differing={})",
            self.read,
            writer.role,
            writer.window.before,
            writer.window.after,
            state_label(state),
            u8::from(missing),
            u8::from(conditional),
            u8::from(differing)
        )
    }
}

/// Index into the names of recorded commands. A conflict refers to
/// recorder order, which can differ from execution order.
struct Disagreement {
    contributor: usize,
    before: &'static str,
    after: &'static str,
}

fn state_label(state: &State) -> &'static str {
    match state {
        State::RequiresAbsence => "required_absence",
        State::SuppliedDirectory(_) => "supplied_directory",
        State::Absent => "absent",
        State::Dir(Some(_), _) => "listing",
        State::Dir(None, _) => "directory",
        State::Program(..) => "program",
        State::Update(..) => "update",
        State::File(..) => "file",
        State::Failed(_) => "lookup",
        State::Replaced => "replaced",
        State::CreatedDirectory(_) => "created_directory",
    }
}

/// The old file belongs to a cached script. The compiler read the
/// replacement, which must still be the file staged by the whole build.
struct RestoredFile<'a> {
    number: u32,
    place: &'a Place,
    path: PathBuf,
    stamp: Stamp,
}

fn restored_file_stamp(path: &Path, output: &Output) -> Option<Stamp> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::symlink_metadata(path).ok()?;
    (meta.is_file()
        && meta.nlink() == 1
        && meta.len() == output.size
        && u32::from(observe::file_mode(&meta)) == output.mode & 0o7777)
        .then(|| Stamp::of(&meta))
}

fn replacement_matches(output: &Output, digest: &Digest, mode: u16) -> bool {
    output.needs_single_link()
        && output.encoding == Encoding::Raw
        && output.digest == *digest
        && output.mode & 0o7777 == u32::from(mode)
}

/// What the compiler commands inside a build relied on and wrote, gathered
/// from their own records as each one finishes.
#[derive(Default)]
pub struct Parts {
    inputs: HashMap<Place, (Option<Vec<u8>>, State)>,
    /// Target directory probes made in a part we answered by a hit.
    directory_targets: HashMap<PathBuf, PathBuf>,
    /// Every value each variable had for a command that read it.
    env: BTreeMap<Vec<u8>, BTreeSet<Option<Vec<u8>>>>,
    which: BTreeMap<Vec<u8>, Option<Place>>,
    pins: BTreeSet<Place>,
    outputs: HashMap<Place, Output>,
    /// Raw, already published bytes of observed scripts, never evidence
    /// of which paths were written or what a script examined.
    script_objects: HashSet<Digest>,
    removed: BTreeSet<Place>,
    conditional_outputs: HashSet<Place>,
    /// A script hit verified an absence or an old file and restored a
    /// new file there. Only later Cargo compilers can use that output.
    restored_probes: HashMap<Place, observe::ToolWindow>,
    /// Only one part may have listed this directory. Keep the exact
    /// names it excluded and guarded as its own regular files.
    script_listings: HashMap<Place, Option<HashSet<OsString>>>,
    /// Earliest start of a Cargo compiler that read a file in OUT_DIR
    /// or listed a target directory.
    /// The order in which recorders finish is not the order of the reads.
    compiler_reads: HashMap<u32, u64>,
    /// Input number to the compilers that listed this directory. A
    /// compiler that only looked up the directory is not a reader.
    directory_readers: HashMap<u32, Vec<usize>>,
    /// A tool can traverse a directory before a compiler lists it. A
    /// second listing by the tool needs a proof of its own.
    other_listings: HashSet<u32>,
    /// Places two commands found in different states. That is expected of
    /// what the build itself wrote in between, and nothing else.
    differing: BTreeMap<Place, Disagreement>,
    /// Compiler, observed input number and live mkdir evidence. A workspace
    /// twin and its absolute input must refer to the same observed name.
    directories: HashMap<u32, Vec<(usize, u32, observe::DirectoryAttempt)>>,
    /// Input numbers are assigned consecutively. Keep one boundary
    /// per command instead of a second path table or a name per read.
    contributors: Vec<(usize, Box<str>)>,
    /// Why the build as a whole cannot be recorded, if it cannot.
    pub unusable: Option<String>,
    /// A number for each place a command examined.
    numbers: HashMap<Place, u32>,
    /// The commands Cargo started itself, each by the numbers of the
    /// places it examined, by the places it wrote to, and by whether what
    /// it wrote names where the build is.
    units: Vec<RecordedCompiler>,
    /// Only for checking split debug replacements on a successful build
    /// which cannot be cached. Never used for freshness or publication.
    declined_units: Vec<Vec<Place>>,
    /// Something else wrote output that names where the build is: a
    /// command that Cargo cannot be had to run again by itself.
    unplaced: bool,
    /// The commands a build script started, each by the number of the
    /// script, the numbers of the places it examined, the places it wrote
    /// to, and whether what it wrote names where the build is.
    scripted: Vec<Scripted>,
    /// Earliest nested compiler to read or search for each generated file.
    script_reads: HashMap<Place, FirstRead>,
    /// The numbers of the places examined by commands that neither Cargo
    /// started as compilers nor a build script started.
    strayed: HashSet<u32>,
    /// The numbers of the places examined by commands that something else
    /// started, or that wrote nothing by which Cargo could tell them done.
    loose: HashSet<u32>,
    /// The build made before that this one started from, if it did.
    pub start: Option<Start>,
    /// Primary executable targets compiled or restored during this build, used
    /// by `direct_exec` to skip the second Cargo launch on `jato run` / `test`.
    pub exec_targets: Vec<crate::direct_exec::ExecTarget>,
    /// Finalized after Cargo exits. The current run can use these targets
    /// even if the build cannot be recorded for another run.
    pub ready_exec: Option<crate::direct_exec::ReadyExec>,
}

impl Parts {
    /// If a successful compilation changed an input, its dependency record
    /// is unusable. We can still verify which outputs that single compiler
    /// made. Otherwise a split debug session rename runs Cargo a second
    /// time, repeating the very side effects that prevented recording.
    pub fn declined_unit(&mut self, roots: &Roots, report: &Report) {
        if self.start.is_none()
            || self.unusable.is_none()
            || report.incomplete.is_some()
            || report.network
            || report.survivors
            || !report.sockets.is_empty()
        {
            return;
        }
        let mut wrote = Vec::new();
        let mut companion = false;
        for (path, access) in &report.paths {
            if !access.written || !access.created || access.removed {
                continue;
            }
            let (root, rel) = roots.split(path);
            if root == roots::TARGET {
                companion |= crate::split_debug::unit_name(rel).is_some();
                wrote.push((root, rel.to_owned()));
            }
        }
        if companion {
            self.declined_units.push(wrote);
        }
    }

    /// A reported create or rename is an attempt. Verify the surviving
    /// regular files after Cargo exits, under its profile locks.
    pub fn verify_declined_outputs(&mut self, roots: &Roots, overlapped: bool) {
        if self.declined_units.is_empty() {
            return;
        }
        let Some(target) = roots.path(roots::TARGET).filter(|_| !overlapped) else {
            self.declined_units.clear();
            return;
        };
        self.declined_units.retain_mut(|unit| {
            if crate::target_cleanup::check_parents(
                Some(target),
                unit.iter().map(|(_, path)| path.as_path()),
            )
            .is_err()
            {
                return false;
            }
            unit.retain(|(_, rel)| {
                target
                    .join(rel)
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_file())
            });
            unit.iter()
                .any(|(_, rel)| crate::split_debug::unit_name(rel).is_some())
        });
    }

    /// Session-named companions superseded by one completely observed rustc
    /// compilation of the same primary artifacts. A partial compilation, an
    /// unrelated .dwo, or a missing primary never satisfies this check.
    pub fn replaced_companions(&self) -> HashSet<u32> {
        let Some(start) = &self.start else {
            return HashSet::new();
        };
        self.replacements_for(&start.manifest)
    }

    fn replacements_for(&self, base: &Manifest) -> HashSet<u32> {
        if !base
            .outputs
            .iter()
            .any(|o| crate::split_debug::unit_name(&o.path).is_some())
        {
            return HashSet::new();
        }
        let mut owners = HashMap::new();
        let units = self
            .units
            .iter()
            .map(|unit| &unit.wrote)
            .chain(&self.declined_units);
        for (id, outputs) in units.enumerate() {
            for (root, path) in outputs {
                // Two compilers claiming a primary make its owner ambiguous.
                // Recorder completion order is not the order of the writes.
                owners
                    .entry((*root, path.as_path()))
                    .and_modify(|owner| {
                        if *owner != Some(id) {
                            *owner = None;
                        }
                    })
                    .or_insert(Some(id));
            }
        }
        let mut replaced = HashSet::new();
        for part in &base.parts {
            if !part
                .outputs
                .iter()
                .any(|&i| crate::split_debug::unit_name(&base.outputs[i as usize].path).is_some())
            {
                continue;
            }
            let mut owning_unit = None;
            let mut companions = Vec::new();
            let complete = part.outputs.iter().all(|&i| {
                let o = &base.outputs[i as usize];
                if o.root == roots::TARGET && crate::split_debug::unit_name(&o.path).is_some() {
                    companions.push(i);
                    true
                } else if let Some(&Some(unit)) = owners.get(&(o.root, o.path.as_path())) {
                    *owning_unit.get_or_insert(unit) == unit
                } else {
                    false
                }
            });
            if complete
                && !companions.is_empty()
                && let Some(unit) = owning_unit
            {
                let written = match self.units.get(unit) {
                    Some(unit) => &unit.wrote,
                    None => &self.declined_units[unit - self.units.len()],
                };
                let groups: HashSet<_> = written
                    .iter()
                    .filter(|(root, _)| *root == roots::TARGET)
                    .filter_map(|(_, p)| Some((p.parent()?, crate::split_debug::unit_name(p)?.0)))
                    .collect();
                replaced.extend(companions.into_iter().filter(|i| {
                    let o = &base.outputs[*i as usize];
                    if self.outputs.contains_key(&(o.root, o.path.clone())) {
                        return false;
                    }
                    o.path
                        .parent()
                        .zip(crate::split_debug::unit_name(&o.path).map(|(name, _)| name))
                        .is_some_and(|group| groups.contains(&group))
                }));
            }
        }
        replaced
    }

    pub fn wrote_target(&self, rel: &Path) -> bool {
        self.outputs.contains_key(&(roots::TARGET, rel.to_owned()))
    }

    pub fn target_outputs(&self) -> impl Iterator<Item = &Path> {
        self.outputs
            .keys()
            .chain(self.declined_units.iter().flatten())
            .filter(|(root, _)| *root == roots::TARGET)
            .map(|(_, p)| p.as_path())
    }

    /// The parts of a build that starts from `start`, if from any.
    pub fn starting_from(start: Option<Start>) -> Self {
        Self {
            start,
            ..Self::default()
        }
    }

    /// An observed script's own record is already committed before Cargo
    /// continues. Retain only a bounded set of content digests. In particular
    /// a script outside this workspace may have scanned for different roots.
    #[cfg(target_os = "linux")]
    pub fn remember_script_objects(&mut self, record: &Manifest, from: &Roots, to: &Roots) {
        const MAX: usize = 16_384;
        if self.script_objects.len() == MAX
            || record.outputs.is_empty()
            || !record.pins.is_empty()
            || from.spellings() != to.spellings()
        {
            return;
        }
        self.script_objects.extend(
            record
                .outputs
                .iter()
                .filter(|o| o.root == roots::TARGET && !o.encoding.is_marked())
                .map(|o| o.digest)
                .take(MAX - self.script_objects.len()),
        );
    }

    /// Immediately after adding a successful live compiler. A cached
    /// compilation supplies no evidence about temporary directories.
    pub(crate) fn compiler_directories(&mut self, report: &Report, from: &Roots, to: &Roots) {
        use observe::DirectoryAttempt::*;
        let Some(unit) = self.units.len().checked_sub(1) else {
            return;
        };
        for (path, &attempt) in &report.directories {
            let Some(a) = report.paths.get(path) else {
                continue;
            };
            if a.link.is_some()
                || a.origin.is_some()
                || a.appeared
                || a.read
                || a.updated
                || a.listing.is_some()
            {
                continue;
            }
            match attempt {
                Occupied { .. } if a.kind == Kind::Dir && !a.repeated && a.probed => {}
                Removing { .. } if a.kind == Kind::Absent && a.exclusive_create && a.removed => {}
                _ => continue,
            }
            let mut remember = |name: &Path, source: Option<u32>| {
                let (root, rest) = to.split(name);
                let at = *self.numbers.get(&(root, rest.to_owned()))?;
                if !self.units[unit].examined.contains(&at) {
                    return None;
                }
                let seen = self.directories.entry(at).or_default();
                if seen.len() < 3 {
                    seen.push((unit, source.unwrap_or(at), attempt));
                }
                Some(at)
            };
            // An absolute input near WORK can also appear in the same
            // unit as a workspace_twin. Only share this mkdir with that
            // exact input, never with a separately observed lookup.
            if let Some(source) = remember(path, None)
                && from.split(path).0 == roots::ABSOLUTE
                && let Some(work) = from.path(roots::WORK)
            {
                let (up, rest) = Surroundings::above_work(work, path);
                let twin = work.join(Surroundings::from_inside(up, rest));
                if !report.paths.contains_key(&twin) {
                    let _ = remember(&twin, Some(source));
                }
            }
        }
    }

    // A second mkdir can lose to another compiler whose directory was
    // absent on entry and is gone on exit. Its individual command still
    // needs the positive probe. The whole build needs the initial miss.
    fn temporary_supplier(
        &self,
        place: &Place,
        report: &Report,
        roots: &Roots,
    ) -> Option<(u32, (usize, usize))> {
        let at = *self.numbers.get(place)?;
        let &[(left, source, a), (right, other, b)] = self.directories.get(&at)?.as_slice() else {
            return None;
        };
        // Recorders can finish in either order.
        let pair = if a.supplied(b) {
            (left, right)
        } else if b.supplied(a) {
            (right, left)
        } else {
            return None;
        };
        let path = roots.join(place.0, &place.1)?;
        // Only leading ascents from the actual workspace may be removed.
        // Keep checking both spellings and reject links, re-entry into
        // either root, and any other use of the directory by Cargo.
        let absolute = match place.0 {
            roots::ABSOLUTE => path.clone(),
            roots::WORK if place.1.starts_with("..") => {
                let work = roots.path(roots::WORK)?;
                let mut base = work;
                let mut rest = place.1.as_path();
                while let Ok(tail) = rest.strip_prefix("..") {
                    base = base.parent()?;
                    rest = tail;
                }
                let plain = base.join(rest);
                if work.canonicalize().ok()? != work
                    || self
                        .numbers
                        .get(&(roots::ABSOLUTE, plain.clone()))
                        .copied()
                        .unwrap_or(at)
                        != source
                    || roots.split(&plain).0 != roots::ABSOLUTE
                    || path.parent()?.canonicalize().ok()? != plain.parent()?
                    || report.paths.contains_key(&plain)
                {
                    return None;
                }
                plain
            }
            _ => return None,
        };
        if left == right
            || source != other
            || !path.is_absolute()
            || self.loose.contains(&at)
            || self.removed.contains(place)
            || self.outputs.contains_key(place)
            || report.paths.contains_key(&path)
            || self
                .units
                .iter()
                .filter(|u| u.examined.contains(&at))
                .count()
                != 2
            || !matches!(
                self.inputs.get(place),
                Some((None, State::RequiresAbsence | State::Dir(None, _)))
            )
            || absolute.parent()?.canonicalize().ok()? != absolute.parent()?
            || fs::symlink_metadata(path).err()?.kind() != io::ErrorKind::NotFound
        {
            return None;
        }
        Some((at, pair))
    }

    fn disagreement(&self, place: &Place, conflict: &Disagreement, path: &Path) -> String {
        let first = self
            .numbers
            .get(place)
            .and_then(|&number| {
                let end = self
                    .contributors
                    .partition_point(|(start, _)| *start <= number as usize);
                self.contributors[..end].last()
            })
            .map_or("unknown", |(_, name)| name.as_ref());
        format!(
            "{} changed while the build ran (first recorded by {:?}, conflict from {:?}, {} -> {})",
            path.display(),
            first,
            self.contributors[conflict.contributor].1,
            conflict.before,
            conflict.after
        )
    }

    /// The listing in a unit record excludes the unit's own files.
    /// Reconstruct every other name and its type from what was there
    /// before the reader started: a completed unit's output, a file one
    /// build script's run left (the script, the tools it started, or
    /// its record), or a verified file retained from the previous build.
    /// A name that is a directory is explained by such a file below it.
    /// If any name or type differs, the digest alone cannot explain why.
    fn listing_dependencies(
        &self,
        roots: &Roots,
        report: &Report,
        listings: HashMap<&Place, (u32, Digest)>,
        names: &crate::manifest::OutputNames<'_>,
        carried: &HashMap<Place, &Output>,
        found: &crate::manifest::OutputNames<'_>,
    ) -> Result<ListedDirectories, String> {
        let mut listed = ListedDirectories::default();
        if listings.is_empty() {
            return Ok(listed);
        }
        // Compile records and restored scripts have their own observation
        // windows. A live script's writes are in the enclosing report.
        let mut writers: HashMap<&Place, Vec<ListedWriter<'_>>> = HashMap::new();
        let units = self
            .units
            .iter()
            .enumerate()
            .map(|(i, u)| (ListedWriter::Unit(i), &u.wrote));
        let scripts = self
            .scripted
            .iter()
            .map(|s| (ListedWriter::Script(s), &s.wrote));
        for (writer, files) in units.chain(scripts) {
            for file in files {
                if file.0 == roots::TARGET {
                    writers.entry(file).or_default().push(writer);
                }
            }
        }
        for (place, (number, digest)) in listings {
            let entries = names.get(&(place.0, place.1.as_path())).ok_or_else(|| {
                format!(
                    "a compiler listed a missing output directory: {}",
                    place.1.display()
                )
            })?;
            // What the build found there and did not write is the same
            // for every reader. Keep one order for the digest.
            let mut others: Vec<&OsStr> = found
                .get(&(place.0, place.1.as_path()))
                .into_iter()
                .flatten()
                .copied()
                .filter(|name| !entries.contains(name))
                .collect();
            others.sort_unstable();
            for &reader in &self.directory_readers[&number] {
                let proof = ListingProof {
                    parts: self,
                    roots,
                    report,
                    writers: &writers,
                    names,
                    carried,
                    reader,
                    before: self.units[reader].window.before,
                };
                let mut seen = Vec::with_capacity(entries.len() + others.len());
                let edges = listed.dependencies.entry(reader).or_default();
                for &name in entries {
                    let file = (place.0, place.1.join(name));
                    let refused = |what: &str, why: &str| {
                        format!(
                            "a compiler listed {} without a single prior writer for {}{what}: {why}",
                            place.1.display(),
                            file.1.display()
                        )
                    };
                    let kind = if names.contains_key(&(file.0, file.1.as_path())) {
                        // Only the name and its type were listed. One file
                        // that was already there keeps the directory.
                        match proof.directory(&file).map_err(|why| refused("/", why))? {
                            Some(below) => edges.push(below),
                            None => continue,
                        }
                        libc::DT_DIR
                    } else {
                        // Older Cargo puts the reader's own files in the same
                        // directory as all the libraries.
                        if proof.file(&file).map_err(|why| refused("", why))? == ListedOwner::Reader
                        {
                            continue;
                        }
                        edges.push(file);
                        libc::DT_REG
                    };
                    seen.push(observe::ListedEntry {
                        name: name.to_owned(),
                        kind,
                    });
                }
                for &name in &others {
                    let file = (place.0, place.1.join(name));
                    proof.found(&file).map_err(|why| {
                        format!(
                            "a compiler listed {} without a single prior writer for {}: {why}",
                            place.1.display(),
                            file.1.display()
                        )
                    })?;
                    seen.push(observe::ListedEntry {
                        name: name.to_owned(),
                        kind: libc::DT_REG,
                    });
                }
                if observe::listing_digest(seen) != digest {
                    return Err(format!(
                        "a compiler listed other entries in {}{}",
                        place.1.display(),
                        proof.unexplained(place, entries, &others)
                    ));
                }
            }
            if !others.is_empty() {
                let others = others.iter().map(|name| observe::ListedEntry {
                    name: (*name).to_owned(),
                    kind: libc::DT_REG,
                });
                listed
                    .found
                    .insert(place.clone(), observe::listing_digest(others.collect()));
            }
        }
        Ok(listed)
    }

    /// Index only when a nested Cargo and a compiler both listed an
    /// output directory. A directory split among writers has no single
    /// output we can use to invalidate every compiler that listed it.
    fn directory_producers(&self) -> HashMap<&Path, Option<usize>> {
        let mut writers = HashMap::new();
        for (i, unit) in self.units.iter().enumerate() {
            for (root, file) in &unit.wrote {
                if *root == roots::TARGET
                    && let Some(parent) = file.parent()
                {
                    let owner = writers.entry(parent).or_insert(Some(i));
                    if *owner != Some(i) {
                        *owner = None;
                    }
                }
            }
        }
        writers
    }

    /// Cargo listed a directory to clear it. A compiler later listed
    /// the directory a dependency had filled. The former listing can
    /// lose the build's own names only after checking the latter against
    /// exactly those names, kinds and the writer's completed outputs.
    fn nested_listing(
        &self,
        place: &Place,
        parent: &observe::Access,
        names: &[observe::ListedEntry],
        previous: &Digest,
        writer: usize,
    ) -> Option<(u32, Place)> {
        let &number = self.numbers.get(place)?;
        let &before = self.compiler_reads.get(&number)?;
        let unit = self.units.get(writer)?;
        if place.0 != roots::TARGET
            || self.loose.contains(&number)
            || self.differing.contains_key(place)
            || self.outputs.contains_key(place)
            || self.removed.contains(place)
            || !matches!(self.inputs.get(place), Some((None, State::Dir(Some(d), _))) if d == previous)
            || !parent.nested_cargo
            || parent.kind != Kind::Dir
            || !parent.written
            || !parent.created
            || !parent.tried_removal
            || parent.updated
            || parent.executed
            || parent.exclusive_create
            || parent.removed
            || parent.appeared
            || parent.own_read
            || parent.own_wrote
            || parent.stray
            || parent.link.is_some()
            || parent.origin.is_some()
            || parent.wrote == 0
            || parent.by.as_slice() != [parent.wrote]
            || parent.first >= parent.made
            || !unit.window.after_creation(parent)
            || unit.window.before > unit.window.after
            || unit.window.after >= before
            || names.is_empty()
            || !names.iter().all(|entry| {
                let child = (place.0, place.1.join(&entry.name));
                entry.kind == libc::DT_REG
                    && self.outputs.contains_key(&child)
                    && !self.differing.contains_key(&child)
                    && !self.removed.contains(&child)
            })
            || observe::listing_digest(names.to_vec()) != *previous
        {
            return None;
        }
        let name = names.iter().map(|e| &e.name).min()?;
        Some((number, (place.0, place.1.join(name))))
    }

    fn script_listing_holds(&self, place: &Place, names: &HashSet<&OsStr>) -> bool {
        let Some(Some(guarded)) = self.script_listings.get(place) else {
            return false;
        };
        guarded.len() == names.len()
            && !names.is_empty()
            && !self.differing.contains_key(place)
            && names.iter().all(|name| {
                let child = (place.0, place.1.join(name));
                guarded.contains(*name)
                    && !self.differing.contains_key(&child)
                    && !self.removed.contains(&child)
                    && matches!(self.inputs.get(&child), Some((None, State::File(_, _, 1))))
            })
    }

    /// A script supplied a directory's contents before rustc listed it. Check the
    /// compiler's observed names and types against the actual outputs.
    /// Only files that the same script supplied before the first reader
    /// count. One of them identifies the writer for every reader.
    fn supplied_listing(
        &self,
        roots: &Roots,
        report: &Report,
        place: &Place,
        names: &HashSet<&OsStr>,
        initial: Kind,
        rewritten: &HashSet<&Path>,
    ) -> Option<(u32, u16, Place)> {
        let (None, State::Dir(Some(digest), dir)) = self.inputs.get(place)? else {
            return None;
        };
        let &number = self.numbers.get(place)?;
        let &before = self.compiler_reads.get(&number)?;
        let path = roots.join(place.0, &place.1)?;
        let parent = report.paths.get(&path)?;
        if parent.kind != initial
            || self.loose.contains(&number)
            || self.outputs.contains_key(place)
            || self.differing.contains_key(place)
            || self.removed.contains(place)
            || parent.appeared
            || parent.removed
            || parent.tried_removal
            || parent.link.is_some()
            || parent.origin.is_some()
            || parent.listing.is_some()
            || parent.by.len() != 1
            || parent.by[0] == 0
            || parent.own_read
            || parent.own_wrote
            || parent.stray
            || parent.nested_cargo
            || parent.updated
            || parent.read
            || parent.executed
        {
            return None;
        }
        let ready = if initial == Kind::Dir {
            // The script probed the directory without changing it. It
            // must stay a directory input, even in an empty target.
            let original = parent.stamp?;
            let meta = crate::target_cleanup::link_free_metadata(&path)?;
            let current = Stamp::of(&meta);
            if !parent.probed
                || parent.written
                || parent.created
                || parent.exclusive_create
                || parent.wrote != 0
                || parent.mode != dir.mode
                || !meta.is_dir()
                || observe::file_mode(&meta) != dir.mode
                || (current.dev, current.ino) != (original.dev, original.ino)
            {
                return None;
            }
            parent.first
        } else {
            // Restore creates ordinary parents under the command's mask.
            if initial != Kind::Absent
                || !parent.exclusive_create
                || !parent.created
                || !parent.written
                || parent.wrote != parent.by[0]
                || parent.made == 0
                || parent.made >= before
                || u32::from(dir.mode) != 0o777 & !umask()
            {
                return None;
            }
            parent.made
        };
        let mut entries = Vec::with_capacity(names.len());
        for &name in names {
            let child = path.join(name);
            let file = report.paths.get(&child)?;
            let replaced = initial == Kind::Dir
                && file.kind == Kind::File
                && rewritten.contains(child.as_path());
            if file.wrote != parent.by[0]
                || file.by != parent.by
                || !(file.kind == Kind::Absent || replaced)
                || file.appeared
                || file.stray
                || file.own_wrote
                || file.nested_cargo
                || !file.written
                || !file.created
                || file.made <= ready
                || file.made >= before
                || file.removed
                || file.link.is_some()
                || file.origin.is_some()
            {
                return None;
            }
            entries.push(observe::ListedEntry {
                name: name.to_owned(),
                kind: libc::DT_REG,
            });
        }
        let first = names.iter().min()?;
        (observe::listing_digest(entries) == *digest)
            .then(|| (number, dir.mode, (place.0, place.1.join(first))))
    }

    /// An earlier compiler may already have recorded the old bytes
    /// before the script hit was merged. Check the earliest start as
    /// well as the individual reads, and bracket staging with a stamp.
    fn restored_files(
        &self,
        roots: &Roots,
        report: &Report,
    ) -> Result<Vec<RestoredFile<'_>>, String> {
        let mut files = Vec::new();
        for (place, writer) in &self.restored_probes {
            let number = self.numbers[place];
            let Some(&before) = self.compiler_reads.get(&number) else {
                continue;
            };
            let (link, state) = &self.inputs[place];
            if *state == State::RequiresAbsence {
                continue;
            }
            let path = roots.join(place.0, &place.1).ok_or("missing output root")?;
            let output = &self.outputs[place];
            let stamp = restored_file_stamp(&path, output)
                .ok_or_else(|| format!("a restored script output changed at {}", path.display()))?;
            // Cargo can canonicalize the name in rustc's dep-info.
            // Only its own readlink of this exact regular file after
            // the restore can be accounted for by the replacement.
            let cargo_probe = report.paths.get(&path).is_none_or(|a| {
                a.first > writer.after
                    && a.probed
                    && a.link_only
                    && !a.others
                    && !a.stray
                    && !a.written
                    && !a.tried_removal
                    && !a.removed
                    && a.kind == Kind::File
                    && a.link.is_none()
                    && a.origin.is_none()
                    && a.links == 1
                    && u32::from(a.mode) == output.mode & 0o7777
                    && a.stamp == Some(stamp)
            });
            if before <= writer.after
                || link.is_some()
                || !matches!(state, State::File(_, _, 1))
                || self.differing.contains_key(place)
                || self.strayed.contains(&number)
                || !cargo_probe
                || report.cargo_links.contains(&path)
            {
                return Err(format!(
                    "could not verify the restored script output at {}",
                    path.display()
                ));
            }
            files.push(RestoredFile {
                number,
                place,
                stamp,
                path,
            });
        }
        if let Err(rel) = crate::target_cleanup::check_parents(
            roots.path(roots::TARGET),
            files.iter().map(|f| f.place.1.as_path()),
        ) {
            return Err(format!(
                "unsafe parent of a restored script output at {}",
                rel.display()
            ));
        }
        Ok(files)
    }

    /// Take in the record of one command. Its paths are relative to the
    /// roots of that command and are restated for the build's. `cargo`
    /// says whether Cargo started the command itself.
    /// `under` is the number of the build script the command was started
    /// in the doing of, where it was one's.
    pub fn add(&mut self, manifest: &Manifest, from: &Roots, to: &Roots, part: Contributor<'_>) {
        let Contributor {
            name,
            cargo,
            under,
            window,
            child,
            outside,
            described,
            package,
        } = part;
        let contributor = self.contributors.len();
        self.contributors.push((self.numbers.len(), name.into()));
        let place = |root: u8, path: &Path| -> Option<Place> {
            let absolute = from.join(root, path)?;
            let (root, rest) = to.split(&absolute);
            Some((root, rest.to_owned()))
        };
        let nested_outputs = if !cargo && under != 0 {
            self.conditional_outputs.extend(
                manifest
                    .inputs
                    .iter()
                    .filter(|i| i.script_condition())
                    .filter_map(|i| place(i.root, &i.path)),
            );
            Some(
                manifest
                    .outputs
                    .iter()
                    .map(|out| ((out.root, &out.path), out))
                    .collect::<HashMap<_, _>>(),
            )
        } else {
            None
        };

        let text = |marked: &[u8]| -> Option<Vec<u8>> {
            Some(to.mark(&from.unmark(marked)?).into_owned())
        };
        let mut lost = false;
        let apart = cargo && !manifest.outputs.is_empty();
        let mut examined = Vec::with_capacity(manifest.inputs.len());
        let mut listed = HashSet::new();
        for (index, input) in manifest.inputs.iter().enumerate() {
            if input.root == roots::ORIGINAL
                && matches!(input.state, State::Dir(None, _))
                && from.path(roots::TARGET) == to.path(roots::TARGET)
                && let Some(target) = manifest.origin_targets.get(&input.path)
            {
                self.directory_targets
                    .insert(input.path.clone(), target.clone());
            }
            // A hit from an earlier checkout can have both the current
            // path and a second condition on its original spelling.
            let at = if input.root == roots::ORIGINAL {
                Some((input.root, input.path.clone()))
            } else {
                place(input.root, &input.path)
            };
            let Some(at) = at else {
                lost = true;
                continue;
            };
            // A restored script can have listed the directory it then
            // rebuilt. Every old name must still have its own guard.
            // A second listing might exclude a different set of names.
            // Invalidate any earlier proof even if this one cannot be used.
            if at.0 == roots::TARGET
                && let State::Dir(Some(digest), _) = input.state
                && Manifest::is_build_script_out_path(&at.1)
                && self.script_listings.insert(at.clone(), None).is_none()
                && nested_outputs.is_some()
                && input.root == at.0
                && input.path == at.1
                && input.link.is_none()
                && digest == observe::listing_digest(Vec::new())
            {
                listed.insert(input.path.as_path());
            }
            if let Some(outputs) = &nested_outputs
                && (input.state.is_file() || input.state.absent())
                && let Some(written) = outputs.get(&(input.root, &input.path))
            {
                // An assembler can inspect a previous object before
                // replacing it. Keep its condition on the tool record.
                // For this build only, an earlier tool of the same script
                // can supply that exact object. Any initial condition
                // recorded by that earlier tool is still in force.
                if input.root == roots::TARGET
                    && at.0 == roots::TARGET
                    && input.link.is_none()
                    && let State::File(digest, mode, 1) = &input.state
                    && let Some(old) = self.outputs.get(&at)
                    && old.encoding == Encoding::Raw
                    && old.digest == *digest
                    && old.mode & 0o7777 == u32::from(*mode)
                    && Manifest::is_build_script_out_path(&at.1)
                    && let Some(writer) = self.scripted.iter().rev().find(|s| s.wrote.contains(&at))
                    && writer.under == under
                    && window.after_tool(writer.window)
                {
                    continue;
                }
                if written.needs_single_link()
                    && written.encoding == Encoding::Raw
                    && input.root == roots::TARGET
                    && at.0 == roots::TARGET
                    && input.link.is_none()
                    && (input.state == State::RequiresAbsence
                        || (child.is_none() && matches!(input.state, State::File(_, _, 1))))
                    && !self.removed.contains(&at)
                    && window.before != 0
                    && window.before <= window.after
                    && Manifest::is_build_script_out_path(&at.1)
                    && !self.outputs.contains_key(&at)
                {
                    self.restored_probes.insert(at.clone(), window);
                }
                self.conditional_outputs.insert(at.clone());
            }
            if !cargo
                && under != 0
                && window.before != 0
                && at.0 == roots::TARGET
                && (input.state.is_file() || input.state.absent())
                && Manifest::is_build_script_out_path(&at.1)
            {
                let read = || FirstRead {
                    read: ChildRead::at(child, window, index),
                    under,
                    contributor,
                };
                let first = self.script_reads.entry(at.clone()).or_insert_with(read);
                if window.before < first.read.window.before {
                    *first = read();
                }
            }
            let next = self.numbers.len() as u32;
            let number = *self.numbers.entry(at.clone()).or_insert(next);
            if at.0 == roots::TARGET
                && matches!(input.state, State::Dir(Some(_), _))
                && (!apart || under != 0 || input.root != at.0 || input.link.is_some())
            {
                self.other_listings.insert(number);
            }
            if apart {
                examined.push(number);
                if under == 0
                    && input.root == roots::TARGET
                    && at.0 == roots::TARGET
                    && input.link.is_none()
                    && (matches!(input.state, State::Dir(Some(_), _))
                        || (matches!(input.state, State::File(_, _, 1))
                            && Manifest::is_build_script_out_path(&at.1)))
                {
                    if matches!(input.state, State::Dir(Some(_), _)) {
                        self.directory_readers
                            .entry(number)
                            .or_default()
                            .push(self.units.len());
                    }
                    self.compiler_reads
                        .entry(number)
                        .and_modify(|first| *first = (*first).min(window.before))
                        .or_insert(window.before);
                }
            } else {
                self.loose.insert(number);
                if cargo || under == 0 {
                    self.strayed.insert(number);
                } else {
                    examined.push(number);
                }
            }
            let link = match &input.link {
                Some(link) => match text(link) {
                    Some(link) => Some(link),
                    None => {
                        lost = true;
                        continue;
                    }
                },
                None => None,
            };
            // Keep the script's original condition. The compiler's
            // number above still binds its read to the script output.
            if apart
                && under == 0
                && at.0 == roots::TARGET
                && let Some(writer) = self.restored_probes.get(&at)
            {
                if input.root == roots::TARGET
                    && link.is_none()
                    && let State::File(digest, mode, 1) = &input.state
                    && window.after_tool(*writer)
                    && !self.differing.contains_key(&at)
                    && matches!(
                        self.inputs.get(&at),
                        Some((None, State::RequiresAbsence | State::File(_, _, 1)))
                    )
                    && let Some(output) = self.outputs.get(&at)
                    && replacement_matches(output, digest, *mode)
                {
                    continue;
                }
                // Even a read equal to the predecessor must not merge
                // away a disagreement with the restored file.
                if matches!(self.inputs.get(&at), Some((None, State::File(..)))) {
                    self.differing.entry(at.clone()).or_insert(Disagreement {
                        contributor,
                        before: "restored",
                        after: state_label(&input.state),
                    });
                }
            }
            let value = (link, input.state.clone());
            match self.inputs.get_mut(&at) {
                None => drop(self.inputs.insert(at, value)),
                Some(earlier) => {
                    if earlier.0 != value.0 || !earlier.1.merge(&value.1) {
                        self.differing.entry(at).or_insert_with(|| Disagreement {
                            contributor,
                            before: state_label(&earlier.1),
                            after: state_label(&value.1),
                        });
                    }
                }
            }
        }
        if !listed.is_empty()
            && let Some(outputs) = &nested_outputs
        {
            for input in &manifest.inputs {
                if input.root == roots::TARGET
                    && input.link.is_none()
                    && matches!(input.state, State::File(_, _, 1))
                    && let Some(parent) = input.path.parent()
                    && listed.contains(parent)
                    && let Some(name) = input.path.file_name()
                    && outputs
                        .get(&(input.root, &input.path))
                        .is_some_and(|out| out.needs_single_link())
                    && let Some(names) = self
                        .script_listings
                        .get_mut(&(input.root, parent.to_owned()))
                {
                    names
                        .get_or_insert_with(HashSet::new)
                        .insert(name.to_owned());
                }
            }
        }
        for (name, value) in &manifest.env {
            let value = match value {
                Some(value) => match text(value) {
                    Some(value) => Some(value),
                    None => {
                        lost = true;
                        continue;
                    }
                },
                None => None,
            };
            self.env.entry(name.clone()).or_default().insert(value);
        }
        for (name, found) in &manifest.which {
            let found = found.as_ref().and_then(|(root, path)| place(*root, path));
            self.which.insert(name.clone(), found);
        }
        // An output that names the command's own root names a place inside
        // one of the build's roots, or a place no build root covers.
        let mut names = false;
        for (_, named) in &manifest.pins {
            for id in [roots::WORK, roots::TARGET] {
                if let Some(root) = to.path(id)
                    && named.starts_with(root)
                {
                    self.pins.insert((id, root.to_owned()));
                    names = true;
                }
            }
        }
        // What a compiler made that was shown its workspace elsewhere is
        // for a compilation that is shown it at the same place, and its
        // result says so. A build has no such thing to say: it is tied to
        // its checkout by that compilation as it was when the compiler
        // was told, and in another checkout the compilation is asked for
        // again, where a result of its kind answers and an earlier Jato
        // makes its own.
        if manifest
            .env
            .iter()
            .any(|(name, _)| name == crate::manifest::WORK_AT)
            && let Some(root) = to.path(roots::WORK)
        {
            self.pins.insert((roots::WORK, root.to_owned()));
            names = true;
        }
        let mut wrote = Vec::with_capacity(manifest.outputs.len());
        for output in &manifest.outputs {
            match place(output.root, &output.path) {
                Some(at) => {
                    let output = Output {
                        root: at.0,
                        path: at.1.clone(),
                        ..output.clone()
                    };
                    wrote.push(at.clone());
                    if let Some(old) = self.outputs.insert(at, output)
                        && !self.restored_probes.is_empty()
                    {
                        let place = (old.root, old.path);
                        // Retain the original window so final verification
                        // also sees the conflict if recorders finish out of order.
                        if self.restored_probes.contains_key(&place) {
                            self.differing.entry(place).or_insert(Disagreement {
                                contributor,
                                before: "restored",
                                after: "replaced",
                            });
                        }
                    }
                }
                None => lost = true,
            }
        }
        if apart {
            let told = manifest
                .env
                .iter()
                .find(|(name, _)| name == b"CARGO_PRIMARY_PACKAGE");
            self.units.push(RecordedCompiler {
                window,
                examined,
                wrote,
                names,
                selection: told.is_some(),
                told: Told {
                    primary: told.is_some_and(|(_, value)| value.is_some()),
                    outside: outside
                        && to.path(roots::WORK).is_some()
                        && (from.path(roots::WORK))
                            .is_some_and(|ran| to.split(ran).0 == roots::ABSOLUTE)
                        && package.is_some_and(names_no_workspace),
                    described,
                    // By its place in the workspace, where it has one:
                    // another checkout keeps the same package there.
                    package: package.map_or(0, |dir| {
                        let (root, rest) = to.split(dir);
                        let mut hash = blake3::Hasher::new_derive_key("jato package v1");
                        field(&mut hash, &[root]);
                        field(&mut hash, rest.as_os_str().as_bytes());
                        let mark = hash.finalize();
                        u64::from_le_bytes(mark.as_bytes()[..8].try_into().unwrap()).max(1)
                    }),
                    ..Told::default()
                },
            });
        } else if !cargo && under != 0 {
            self.scripted.push(Scripted {
                under,
                numbers: examined,
                wrote,
                names,
                window,
                contributor,
                role: child.map_or("script", |c| c.role),
            });
        } else {
            self.unplaced |= names;
        }
        for (root, path) in &manifest.removed {
            match place(*root, path) {
                Some(at) => {
                    if self.restored_probes.contains_key(&at) {
                        self.differing.entry(at.clone()).or_insert(Disagreement {
                            contributor,
                            before: "restored",
                            after: "removed",
                        });
                    }
                    self.removed.insert(at);
                }
                None => lost = true,
            }
        }
        if lost {
            self.unusable
                .get_or_insert("a compiler's record could not be restated".into());
        }
    }
}

/// A script can carry a copy of a compiled program in OUT_DIR. Equal
/// bytes do not make that file a Cargo uplift. Only the decision to rerun
/// or drop its script can remove it along with the script's other outputs.
fn script_outputs(manifest: &Manifest) -> HashSet<u32> {
    manifest
        .scripts
        .iter()
        .flat_map(|script| script.outputs.iter().copied())
        .collect()
}

/// Two commands can run different builds of a script which starts
/// Cargo in the same target. Cargo reads its own saved answers and
/// fingerprints there. The script may also run a compiler product
/// published in the profile. Those runs are recorded in Script::started.
fn nested_cargo_use(
    manifest: &Manifest,
    script: &Script,
    output: &Output,
    access: &observe::Access,
) -> bool {
    if output.root != roots::TARGET || !(access.nested_cargo || access.executed) {
        return false;
    }
    script.outputs.iter().any(|&at| {
        let marker = &manifest.outputs[at as usize];
        if marker.root != roots::TARGET {
            return false;
        }
        let Some((profile, _)) = cargo_dep_unit(&marker.path) else {
            return false;
        };
        let parent = output.path.parent();
        if access.nested_cargo {
            return (parent == profile.parent() && output.path.ends_with(".rustc_info.json"))
                || (output.path.starts_with(profile)
                    && script_dir_at(&output.path, profile).is_none());
        }
        parent == Some(profile)
            && manifest
                .parts
                .iter()
                .flat_map(|part| &part.outputs)
                .any(|&at| {
                    let product = &manifest.outputs[at as usize];
                    product.root == roots::TARGET
                        && product.path.starts_with(profile)
                        && product.digest == output.digest
                })
    })
}

/// A script may look straight into a sibling package's OUT_DIR. Its
/// result then depends on that run even if Cargo never asks about the
/// sibling again. Script inputs refer to external files, so they cannot
/// express that dependency on an output of this build. Keep the unit
/// records and let Cargo make the selection.
fn check_script_readers<'a>(
    manifest: &Manifest,
    roots: &Roots,
    report: &Report,
    children: &[Scripted],
    produced: &[Option<u32>],
    program: impl Fn(u16) -> &'a Path,
) -> Result<(), String> {
    if report.programs.is_empty() || manifest.scripts.is_empty() {
        return Ok(());
    }
    // A tool or a script served from its record need never open the
    // file in this run. Its recorded inputs still identify the output.
    let mut cached: HashMap<u32, Vec<u16>> = HashMap::new();
    for child in children {
        for &n in &child.numbers {
            if let Some(at) = produced[n as usize] {
                cached.entry(at).or_default().push(child.under);
            }
        }
    }
    let mut path = PathBuf::new();
    for script in &manifest.scripts {
        let writer = &manifest.outputs[script.program as usize];
        for &at in &script.outputs {
            let output = &manifest.outputs[at as usize];
            let check = |reader: u16, access: Option<&observe::Access>| {
                let reader = program(reader);
                if roots.split(reader) == (writer.root, &writer.path)
                    || access.is_some_and(|a| nested_cargo_use(manifest, script, output, a))
                {
                    return Ok(());
                }
                Err(format!(
                    "{} examined {} written by a different build script, {}",
                    reader.display(),
                    output.path.display(),
                    writer.path.display(),
                ))
            };
            if roots.join_into(output.root, &output.path, &mut path)
                && let Some(access) = report.paths.get(&path)
            {
                for &reader in &access.by {
                    check(reader, Some(access))?;
                }
            }
            if let Some(readers) = cached.get(&at) {
                for &reader in readers {
                    check(reader, None)?;
                }
            }
        }
    }
    Ok(())
}

/// Match a generated file to Cargo's script run in either top-level
/// layout. A nested Cargo inside OUT_DIR has no lock of its own here.
fn script_run_dir(rel: &Path) -> Option<PathBuf> {
    script_dir_at(rel, crate::target_lock::profile(rel)?)
}

/// The script directory is meaningful relative to a locked profile.
/// A profile can be deeper when a build script invokes Cargo itself.
fn script_dir_at(rel: &Path, profile: &Path) -> Option<PathBuf> {
    script_output_at(rel, profile).map(|(dir, _)| dir)
}

/// Return the run's fingerprint directory and the name below OUT_DIR.
fn script_output_at<'a>(rel: &'a Path, profile: &Path) -> Option<(PathBuf, &'a Path)> {
    use std::path::Component::Normal;
    let mut tail = rel
        .strip_prefix(profile)
        .ok()?
        .strip_prefix("build")
        .ok()?
        .components();
    let (Normal(pkg), Some(Normal(next))) = (tail.next()?, tail.next()) else {
        return None;
    };
    let hash = |h: &[u8]| h.len() == 16 && h.iter().all(u8::is_ascii_hexdigit);
    let dir = if next == "out" {
        let (name, id) = pkg
            .as_bytes()
            .split_at_checked(pkg.len().checked_sub(16)?)?;
        if name.len() < 2 || !name.ends_with(b"-") || !hash(id) {
            return None;
        }
        profile.join(".fingerprint").join(pkg)
    } else {
        if !hash(next.as_bytes()) || tail.next()? != Normal(OsStr::new("out")) {
            return None;
        }
        profile
            .join("build")
            .join(pkg)
            .join(next)
            .join("fingerprint")
    };
    if tail.as_path().as_os_str().is_empty() || !rel.components().all(|c| matches!(c, Normal(_))) {
        return None;
    }
    Some((dir, tail.as_path()))
}

/// Cargo names the marker after the build script, which need not be
/// build.rs. Resolve it from the recorded outputs, never from a listing
/// of the live target. Ignore JSON companions and refuse ambiguous runs.
fn script_run_markers(outputs: &[Output]) -> HashMap<&Path, Option<&Output>> {
    let mut runs = HashMap::new();
    for output in outputs {
        if output.root == roots::TARGET
            && let Some(name) = output.path.file_name()
            && let Some(stem) = name
                .as_bytes()
                .strip_prefix(b"run-build-script-build-script-")
            && !stem.is_empty()
            && stem
                .iter()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
            && let Some(dir) = output.path.parent()
            && output
                .path
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
        {
            runs.entry(dir)
                .and_modify(|e| *e = None)
                .or_insert((output.mode & 0o111 == 0).then_some(output));
        }
    }
    runs
}

/// The directives belong to the same run as the marker in both Cargo layouts.
fn script_stdout(marker: &Path) -> Option<PathBuf> {
    let profile = crate::target_lock::profile(marker)?;
    let dir = marker.parent()?;
    let parent = dir.parent()?;
    if parent == profile.join(".fingerprint") {
        Some(profile.join("build").join(dir.file_name()?).join("output"))
    } else if dir.ends_with("fingerprint") && parent.parent()?.parent()? == profile.join("build") {
        Some(parent.join("run/stdout"))
    } else {
        None
    }
}

/// A crate can get a script's result from Cargo in an argument or
/// environment variable. Look for Cargo reading the run marker and
/// the saved directives, even when no compiler opened a generated
/// file. Require one distinct recorded run per program, identified by
/// what it wrote under OUT_DIR. A nested build, an ambiguous program
/// or a script that wrote nothing keeps the larger build together.
fn unused_scripts(
    base: &Manifest,
    target: &Path,
    report: &Report,
    dropped: &[bool],
) -> Option<Vec<bool>> {
    if base.scripts.is_empty() {
        return Some(Vec::new());
    }
    let mut runs = script_run_markers(&base.outputs);
    if runs.len() != base.scripts.len() {
        return None;
    }
    let mut programs = HashMap::new();
    for (part, &unused) in base.parts.iter().zip(dropped) {
        for &at in &part.outputs {
            let file = &base.outputs[at as usize];
            if file.root == roots::TARGET && file.mode & 0o111 != 0 && file.size > 0 {
                programs
                    .entry(file.digest)
                    .and_modify(|p| *p = None)
                    .or_insert(Some(unused));
            }
        }
    }
    let mut unused = Vec::with_capacity(runs.len());
    for script in &base.scripts {
        let program = &base.outputs[script.program as usize];
        if program.root != roots::TARGET || !script.started.is_empty() {
            return None;
        }
        let drop = (*programs.get(&program.digest)?)?;
        if report.paths.contains_key(&target.join(&program.path)) == drop {
            return None;
        }
        let mut dir = None;
        for &at in &script.outputs {
            let out = &base.outputs[at as usize];
            if out.root != roots::TARGET
                || drop && report.paths.contains_key(&target.join(&out.path))
            {
                return None;
            }
            let profile = crate::target_lock::profile(&out.path)?;
            let (here, name) = script_output_at(&out.path, profile)?;
            if name.components().count() != 1 || dir.get_or_insert_with(|| here.clone()) != &here {
                return None;
            }
        }
        let dir = dir?;
        let marker = runs.remove(dir.as_path())??;
        let stdout = script_stdout(&marker.path)?;
        let stdout = base.output_at(roots::TARGET, &stdout)?;
        if marker.size != 16 || marker.encoding != Encoding::Raw {
            return None;
        }
        for file in [marker, stdout] {
            let pos = base.outputs.binary_search(file).ok()?;
            base.ours.binary_search(&(pos as u32)).ok()?;
            let path = target.join(&file.path);
            if drop {
                if report.paths.contains_key(&path) {
                    return None;
                }
            } else {
                cargo_read_in_place(report, &path)?;
            }
        }
        unused.push(drop);
    }
    Some(unused)
}

/// Cargo can reuse the script's stdout even after a file it generated
/// was removed. Under the profile locks, invalidate only the exact run
/// marker observed in this target. Cargo decides whether to run the
/// script. Do not transplant any file from another selection.
fn recheck_incomplete_scripts(
    job: &Job,
    store: &mut Store,
    manifest: &Manifest,
    target: &Path,
    placed: Option<&[bool]>,
) -> bool {
    if manifest.scripts.is_empty() {
        return false;
    }
    let Ok(root) = target.canonicalize() else {
        return false;
    };
    let markers = script_run_markers(&manifest.outputs);
    let mut missing = BTreeSet::new();
    for script in &manifest.scripts {
        for &idx in &script.outputs {
            if placed.is_some_and(|files| files[idx as usize]) {
                continue;
            }
            let output = &manifest.outputs[idx as usize];
            if output.root == roots::TARGET
                && let Some(dir) = script_run_dir(&output.path)
                && let Some(Some(marker)) = markers.get(dir.as_path())
                && !missing.contains(&marker.path)
                && matches!(root.join(&output.path).symlink_metadata(), Err(e) if e.kind()==io::ErrorKind::NotFound)
            {
                missing.insert(&marker.path);
            }
        }
    }
    if missing.is_empty() {
        return false;
    }
    let mut removed = false;
    for output in &manifest.outputs {
        if output.root != roots::TARGET
            || !missing.contains(&output.path)
            || output.mode & 0o111 != 0
        {
            continue;
        }
        let marker = root.join(&output.path);
        if let Some(parent) = marker.parent()
            && parent.canonicalize().is_ok_and(|real| real == parent)
            && store.holds(output, &marker, &job.roots)
            && fs::remove_file(&marker).is_ok()
        {
            removed = true;
            let reason = format!(
                "rechecking {} because a recorded build script output is missing",
                output.path.display()
            );
            job.explain(&reason);
            log(job.name(), reason);
        }
    }
    removed
}

impl Start {
    /// The freshness records a light script's Cargo may go by: those of
    /// the units a compiler of the earlier build wrote for, with all it
    /// wrote in its place and nothing of it to be made again. The
    /// earlier build's record says what each of those compilations
    /// examined, and this build's record takes that in.
    fn kept_markers(&self) -> HashSet<PathBuf> {
        let manifest = &self.manifest;
        let mut kept: HashSet<(&Path, &[u8])> = HashSet::new();
        let mut made: HashSet<(&Path, &[u8])> = HashSet::new();
        for (part, again) in manifest.parts.iter().zip(&self.again) {
            let whole = !*again && part.outputs.iter().all(|at| self.placed[*at as usize]);
            for &at in &part.outputs {
                let out = &manifest.outputs[at as usize];
                if out.root == roots::TARGET {
                    units_at_any_depth(&out.path, |profile, hash| {
                        if whole {
                            kept.insert((profile, hash));
                        } else {
                            made.insert((profile, hash));
                        }
                    });
                }
            }
        }
        let mut markers = HashSet::new();
        for &script in &self.light {
            for at in manifest.kept_with_cargo(script as usize) {
                let out = &manifest.outputs[at as usize];
                if self.placed[at as usize]
                    && let Some(unit) = cargo_dep_unit(&out.path)
                    && kept.contains(&unit)
                    && !made.contains(&unit)
                {
                    markers.insert(out.path.clone());
                }
            }
        }
        markers
    }
}

/// A build made before that another starts from. Its files are put in the
/// target directory, all but those written by the compilers whose inputs
/// have changed since. Cargo finds those missing and runs their compilers
/// again, and after them whatever uses what they make.
pub struct Start {
    pub manifest: Manifest,
    /// Which of its parts have to be made again.
    again: Vec<bool>,
    /// Which of its outputs are in place: put there, or found there.
    placed: Vec<bool>,
    /// Indices of live Cargo-published programs that were already in the
    /// target before this selection started. Excluding one from a record
    /// must not unlink it from an occupied target during pruning or retry.
    preserved_programs: HashSet<usize>,
    /// Which of those left out Cargo has to have made again: what this
    /// command's own compilers wrote. What another command's wrote, in a
    /// build this one rests on, is left out when its inputs have changed
    /// and made again only if this command needs it.
    owed: Vec<bool>,
    /// The build is another command's, found in the target directory or
    /// seeded into an empty one.
    other: bool,
    /// Exclude parts of another command that Cargo never asked about.
    /// Only remove unused files from disk when we seeded them into an empty target.
    prune_unused: bool,
    /// What the files hold now that Cargo had asked about and that have
    /// changed since, by their positions among the inputs.
    now: HashMap<u32, State>,
    /// The inputs that differ and are Cargo's own to plan the build with
    /// again, by their positions: manifests, lock files, and directories
    /// it finds packages and targets in. With any of these the build is
    /// Cargo's to lay out anew: a compilation of the earlier build may
    /// no longer be part of it.
    replanned: Vec<u32>,
    /// The programs of the build scripts that have to run again, by
    /// their positions among the outputs.
    rerun: Vec<u32>,
    /// Which of the build scripts run again for their own Cargos'
    /// compilations alone, by their positions among the scripts: what
    /// those Cargos hold in their profiles was left in place.
    light: Vec<u32>,
    /// Whether this build is continuing in-place from a recorded build already
    /// sitting in the target directory (so compiled crates should also mark
    /// their edit window timestamps).
    pub in_place: bool,
    /// Every output the build starts with was verified where it stood.
    /// Even a partial restore can find that it has no files to put back.
    found_all: bool,
    /// What the next Cargo pass can confirm about the live script outputs.
    applied_paths: Option<ScriptConfirmation>,
    /// How long the build took that this one starts from.
    cost_ms: u64,
}

/// Profile directory and unit hash of a Cargo freshness record in either
/// layout. The profile includes the target triple in a cross build.
pub(crate) fn cargo_dep_unit(path: &Path) -> Option<(&Path, &[u8])> {
    path.file_name()?.as_bytes().strip_prefix(b"dep-")?;
    let dir = path.parent()?;
    let parent = dir.parent()?;
    let (profile, hash) = if parent.file_name()? == ".fingerprint" {
        (
            parent.parent()?,
            dir.file_name()?.as_bytes().rsplit(|c| *c == b'-').next()?,
        )
    } else {
        let build = parent.parent()?.parent()?;
        if dir.file_name()? != "fingerprint" || build.file_name()? != "build" {
            return None;
        }
        (build.parent()?, parent.file_name()?.as_bytes())
    };
    (hash.len() == 16 && hash.iter().all(u8::is_ascii_hexdigit)).then_some((profile, hash))
}

fn cargo_dep_marker(path: &Path) -> bool {
    cargo_dep_unit(path).is_some()
}

fn unit_hash(hash: &[u8]) -> bool {
    hash.len() == 16 && hash.iter().all(u8::is_ascii_hexdigit)
}

/// The unit a file is about that Cargo keeps for itself beside what the
/// unit's compiler or build script wrote: its freshness record, and what
/// a build script printed. By the unit's profile directory and its hash,
/// in either layout.
pub(crate) fn cargo_unit(path: &Path) -> Option<(&Path, &[u8])> {
    let dir = path.parent()?;
    let name = dir.file_name()?;
    let above = dir.parent()?;
    fn last(name: &OsStr) -> Option<&[u8]> {
        name.as_bytes().rsplit(|c| *c == b'-').next()
    }
    let (profile, hash) = if above.file_name()? == ".fingerprint" {
        (above.parent()?, last(name)?)
    } else if name == "fingerprint" || (name == "run" && script_transcript(path).is_some()) {
        let build = above.parent()?.parent()?;
        if build.file_name()? != "build" {
            return None;
        }
        (build.parent()?, above.file_name()?.as_bytes())
    } else if above.file_name()? == "build" && script_transcript(path).is_some() {
        (above.parent()?, last(name)?)
    } else {
        return None;
    };
    (unit_hash(hash) && crate::target_lock::profile(path) == Some(profile))
        .then_some((profile, hash))
}

/// The units a file names that a compiler or a build script wrote: by a
/// directory of the unit, or by the hash a compiler puts at the end of a
/// name before what kind of file it is.
fn units_named<'a>(path: &'a Path, mut found: impl FnMut((&'a Path, &'a [u8]))) {
    let Some(profile) = crate::target_lock::profile(path) else {
        return;
    };
    let Ok(below) = path.strip_prefix(profile) else {
        return;
    };
    for name in below.components() {
        let name = name.as_os_str().as_bytes();
        let stem = name.split(|c| *c == b'.').next().unwrap_or(name);
        if let Some(at) = stem.len().checked_sub(16)
            && unit_hash(&stem[at..])
            && (at == 0 || stem[at - 1] == b'-')
        {
            found((profile, &stem[at..]));
        }
    }
}

/// The units a file names that a compiler wrote for a Cargo at whatever
/// depth below the target, as a build script's own is: each with the
/// profile directory above `build`, `deps` or `examples`.
pub(crate) fn units_at_any_depth<'a>(path: &'a Path, mut found: impl FnMut(&'a Path, &'a [u8])) {
    for dir in path.ancestors().skip(1) {
        if !dir
            .file_name()
            .is_some_and(|name| name == "build" || name == "deps" || name == "examples")
        {
            continue;
        }
        let (Some(profile), Ok(below)) = (dir.parent(), path.strip_prefix(dir)) else {
            continue;
        };
        for name in below.components() {
            let name = name.as_os_str().as_bytes();
            let stem = name.split(|c| *c == b'.').next().unwrap_or(name);
            if let Some(at) = stem.len().checked_sub(16)
                && unit_hash(&stem[at..])
                && (at == 0 || stem[at - 1] == b'-')
            {
                found(profile, &stem[at..]);
            }
        }
    }
}

/// Only recognize Cargo's own top-level profile or target/triple/profile
/// layout. A script can run another Cargo deeper inside this target.
fn in_profile(rel: &Path) -> bool {
    cargo_dep_unit(rel)
        .is_some_and(|(profile, _)| crate::target_lock::profile(rel) == Some(profile))
}

pub(crate) fn profile_marker(path: &Path, target: &Path) -> bool {
    path.strip_prefix(target)
        .is_ok_and(|rel| in_profile(rel) && plain_marker(path, target, rel))
}

/// A nested build can use an arbitrary path as a Cargo configuration
/// file, including a name shaped like a fingerprint. Check for a binary
/// dep-info prefix on the very file below the observed target.
pub(crate) fn nested_marker(path: &Path, target: &Path) -> bool {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    if !path.strip_prefix(target).is_ok_and(cargo_dep_marker) {
        return false;
    }
    let Ok(dir) = crate::target_cleanup::Target::open(target)
        .and_then(|root| root.directory(path.parent().unwrap()))
    else {
        return false;
    };
    let Ok(mut file) = fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.anchored().join(path.file_name().unwrap()))
    else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    // Old records start with a little-endian count and a path
    // discriminator. Checksum records start with a version and 0xff.
    let mut prefix = [0; 5];
    meta.is_file()
        && meta.permissions().mode() & 0o111 == 0
        && meta.len() >= 8
        && file.read_exact(&mut prefix).is_ok()
        && (prefix[4] == 0xff
            || (prefix.contains(&0)
                && u64::from(u32::from_le_bytes(prefix[..4].try_into().unwrap())) <= meta.len()))
}

fn plain_marker(path: &Path, target: &Path, rel: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    // A link in the configured target is legitimate. Links in the
    // profile could make this another unit's marker.
    fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 == 0)
        && crate::target_cleanup::check_parents(Some(target), std::iter::once(rel)).is_ok()
}

/// Descend from the configured root without following links below it,
/// and check the leaf in the same directory used for removal.
pub(crate) fn invalidate_marker(
    root: &crate::target_cleanup::Target<'_>,
    path: &Path,
) -> io::Result<()> {
    let dir = root.directory(path.parent().unwrap())?;
    // Early rechecks skip executable files. After Cargo has actually
    // consumed a marker, a changed mode still needs a recheck. Reject
    // links and special files at either stage.
    let marker = dir.anchored().join(path.file_name().unwrap());
    if !fs::symlink_metadata(marker)?.is_file() {
        return Err(io::Error::other(
            "expected a regular Cargo freshness record",
        ));
    }
    dir.remove_file(path)
}

// Bound both the stored hint and the work of preparing it. A hint can
// request recompilation, but can never make a fingerprint trustworthy.
const MAX_SELECTION: usize = 128 * 1024;
const MAX_SELECTION_RAW: usize = 1024 * 1024;

/// Keep just the markers Cargo actually examined. The build's key binds
/// the payload at publication. Include the recipe too, since a target's
/// build list is only a local hint about which key belongs to a command.
fn selected_markers(
    manifest: &Manifest,
    target: &Path,
    report: &Report,
    recipe: &Digest,
) -> Option<TestSelection> {
    let len = manifest.ours.len().div_ceil(8);
    if len > 64 * 1024 {
        return None;
    }
    let mut selected = vec![0u8; len];
    let mut files = Manifest::default();
    let mut room = Some(MAX_SELECTION_RAW - 1024);
    for (bit, &index) in manifest.ours.iter().enumerate() {
        let output = &manifest.outputs[index as usize];
        if output.root == roots::TARGET
            && cargo_dep_marker(&output.path)
            && report
                .paths
                .get(&target.join(&output.path))
                .is_some_and(|a| a.own_read || a.own_wrote)
        {
            selected[bit / 8] |= 1 << (bit % 8);
            room = room.and_then(|left| left.checked_sub(output.path.as_os_str().len() + 64));
            if room.is_some() {
                files.outputs.push(output.clone());
            }
        }
    }
    if room.is_some()
        && !files.outputs.is_empty()
        && let Ok((_, packed)) = files.encode_with_key(recipe)
        && packed.len() + recipe.len() <= MAX_SELECTION
    {
        return Some(TestSelection::Files([recipe.as_slice(), &packed].concat()));
    }
    (!manifest.theirs.is_empty()).then_some(TestSelection::Bits(selected))
}

fn selection_files(payload: &[u8], recipe: &Digest, key: &Digest) -> Option<Vec<Output>> {
    let (body, stamp) = payload.split_at_checked(payload.len().checked_sub(32)?)?;
    if body.len() > MAX_SELECTION || blake3::keyed_hash(key, body).as_bytes() != stamp {
        return None;
    }
    let packed = body.strip_prefix(recipe.as_slice())?;
    let raw = crate::wire::decompress_record(packed, MAX_SELECTION_RAW).ok()?;
    Some(Manifest::decode_from_raw(&raw).ok()?.outputs)
}

/// Older records and oversized selections need the full manifest to
/// interpret their positions. Its absence costs a retry.
fn previous_markers(store: &mut Store, recipe: &Digest, key: &Digest) -> Option<Vec<Output>> {
    if let Some((_, payload)) = store.get_aux(crate::index::AUX_KIND_TEST_FILES, key) {
        return selection_files(&payload, recipe, key);
    }
    let entry = store.entry(key).ok()??;
    let manifest = Manifest::decode_verified(&store.record(&entry)?, recipe, key).ok()?;
    let selected = if manifest.theirs.is_empty() {
        None
    } else {
        let (_, bytes) = store.get_aux(crate::index::AUX_KIND_TEST_MARKERS, key)?;
        let (bits, stamp) = bytes.split_at_checked(manifest.ours.len().div_ceil(8))?;
        if blake3::keyed_hash(key, bits).as_bytes() != stamp {
            return None;
        }
        Some(bytes)
    };
    Some(
        manifest
            .ours
            .iter()
            .enumerate()
            .filter(|(bit, _)| {
                selected
                    .as_ref()
                    .is_none_or(|bits| bits[bit / 8] & (1 << (bit % 8)) != 0)
            })
            .filter_map(|(_, &i)| manifest.outputs.get(i as usize))
            .filter(|o| o.root == roots::TARGET && cargo_dep_marker(&o.path))
            .cloned()
            .collect(),
    )
}

fn runner_file(work: &Path) -> Option<(PathBuf, toml::Table)> {
    let dir = work.join(".cargo");
    if !dir.symlink_metadata().ok()?.is_dir() {
        return None;
    }
    let (name, other) = match dir.join("config").symlink_metadata() {
        Ok(meta) if meta.is_file() => ("config", "config.toml"),
        Err(err) if err.kind() == io::ErrorKind::NotFound => ("config.toml", "config"),
        _ => return None,
    };
    if !crate::target_cleanup::link_free_metadata(&dir.join(name))?.is_file()
        || !matches!(dir.join(other).symlink_metadata(),Err(e) if e.kind()==io::ErrorKind::NotFound)
    {
        return None;
    }
    let (found, text) = crate::read_cargo_config(&dir).ok()??;
    if name != found {
        return None;
    }
    let config = text.parse::<toml::Table>().ok()?;
    Some((Path::new(".cargo").join(name), config))
}

fn runner_only(config: &toml::Table) -> bool {
    let Some(targets) = config.get("target").and_then(toml::Value::as_table) else {
        return false;
    };
    config.len() == 1
        && !targets.is_empty()
        && targets.values().all(|v| {
            v.as_table()
                .is_some_and(|t| t.len() == 1 && t.contains_key("runner"))
        })
}

fn workspace_driver(job: &Job) -> bool {
    let setup = job.roots.path(roots::WORK).and_then(runner_file);
    uses_workspace_driver(setup.as_ref())
}

fn uses_workspace_driver(setup: Option<&(PathBuf, toml::Table)>) -> bool {
    [
        "RUSTC_WORKSPACE_WRAPPER",
        "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
    ]
    .into_iter()
    .any(|key| env::var_os(key).is_some_and(|v| !v.is_empty()))
        || setup.is_some_and(|(_, config)| {
            config
                .get("build")
                .and_then(|t| t.get("rustc-workspace-wrapper"))
                .and_then(toml::Value::as_str)
                .is_some_and(|p| !p.is_empty())
        })
}

fn script_marker(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.as_bytes().starts_with(b"dep-build-script-"))
}

/// A runner added to an existing checkout is a setting. Cargo must see
/// it and choose how to run the tests. In particular do not restore a
/// build, answer for Cargo or publish a new build from that transition.
/// A forced recompile of an unchanged script program can itself change
/// the tests if that script looks for an output before creating it.
/// Check all its live files under the profile locks before letting
/// Cargo make its own freshness decisions about these exact markers.
pub(crate) fn verified_script_markers(
    job: &Job,
    store: &mut Store,
    recipe: &Digest,
) -> Option<HashSet<PathBuf>> {
    if env::var_os("JATO_NEAR").is_some_and(|v| v == "0")
        || !matches!(
            crate::subcommand(&job.request.args),
            Some((_, "build" | "b" | "check" | "c" | "test" | "t"))
        )
        || job.mixed_target.is_some()
        || job.declares_env()
    {
        return None;
    }
    let work = job.roots.path(roots::WORK)?;
    let setup = runner_file(work);
    let runner = setup
        .as_ref()
        .and_then(|(path, config)| runner_only(config).then_some(path.as_path()));
    let wrapper = uses_workspace_driver(setup.as_ref());
    if runner.is_none() && !wrapper {
        return None;
    }
    let target = job.roots.path(roots::TARGET)?;
    let recent = builds_here(&job.roots);
    let (source, key) = recent
        .iter()
        .rev()
        .find(|(r, _)| r == recipe)
        .or_else(|| recent.last())?;
    let other = source != recipe;
    if other && runner.is_none() {
        return None;
    }
    let entry = store.entry(key).ok()??;
    let mut manifest = build_manifest(store, source, &entry, None)?;

    if !has_live_script_inputs(&manifest)
        || inherited_fingerprints(&manifest)
        || manifest.placed(&job.roots).is_err()
    {
        return None;
    }
    let locks = crate::target_lock::Profiles::manifest(&manifest)
        .lock_existing(target)
        .ok()?;
    if nested_script_locks(job, &manifest, Reuse::LiveScript)
        .ok()?
        .is_some()
    {
        return None;
    }
    let existing = live_script_paths(
        job,
        store,
        &mut manifest,
        None,
        Reuse::LiveScript,
        Some(&locks),
    );

    if existing.is_empty() {
        return None;
    }
    let mut here = Here::new(
        &job.roots,
        &job.request.env,
        &job.path,
        job.facts.width,
        job.facts.ansi,
    );
    let changes = manifest
        .differences_with_seen(&mut here, store, MOST, false)
        .ok()?;
    let mut added = false;
    let mut edits = Vec::new();
    for change in changes {
        let i = change.input;
        let input = &manifest.inputs[i as usize];
        if input.root != roots::WORK
            || runner.is_none_or(|rel| input.path != rel && input.path != Path::new(".cargo"))
        {
            edits.push(change);
            continue;
        }
        if input.state != State::Absent
            || input.link.is_some()
            || manifest.cargos.binary_search(&i).is_err()
            || manifest.strays.binary_search(&i).is_ok()
            || manifest
                .parts
                .iter()
                .any(|part| part.inputs.binary_search(&i).is_ok())
            || manifest
                .scripts
                .iter()
                .any(|part| part.inputs.binary_search(&i).is_ok())
        {
            return None;
        }
        added |= runner == Some(input.path.as_path());
    }

    let probe = if !added && wrapper && !other {
        let index = manifest.outputs.iter().position(|out| {
            out.root == roots::TARGET && out.path == Path::new(".rustc_info.json")
        })?;
        let cache = compiler_cache(&manifest, index)?;
        let path = target.join(&cache.path);
        let meta = path.symlink_metadata().ok()?;
        if !meta.is_file()
            || std::os::unix::fs::MetadataExt::nlink(&meta) != 1
            || store.holds(cache, &path, &job.roots)
        {
            return None;
        }
        Some(index)
    } else if !added {
        return None;
    } else {
        None
    };

    let stale = manifest.stale_for_selection(&edits, false, other).ok()?;
    if !stale.replanned.is_empty() || stale.scripts.contains(&true) {
        return None;
    }
    if other
        || probe.is_some()
        || stale.again.contains(&true)
        || verify_live_outputs(job, store, &manifest, None).is_none()
    {
        return live_script_programs(job, store, &manifest, &stale, probe);
    }
    let markers: HashSet<_> = manifest
        .outputs
        .iter()
        .filter(|o| o.root == roots::TARGET && in_profile(&o.path))
        .map(|o| o.path.clone())
        .collect();
    (!markers.is_empty()).then_some(markers)
}

/// A test and its program can both have changed since Cargo first
/// saw the runner. Keep only the fingerprints of unchanged build-script
/// programs. Their scripts, the scripts' outputs and Cargo's run records
/// must still agree. Cargo rechecks all other compilations as usual.
fn live_script_programs(
    job: &Job,
    store: &mut Store,
    manifest: &Manifest,
    stale: &Stale,
    probe: Option<usize>,
) -> Option<HashSet<PathBuf>> {
    let again = omissions(manifest, &stale.again, &stale.scripts, false, &[]);
    if !again.compilers_only(manifest) {
        return None;
    }
    let mut kept = HashSet::new();
    let mut profiles = HashSet::new();
    let mut dirs = HashSet::new();
    let mut program_dirs = HashSet::new();
    for script in &manifest.scripts {
        let program = &manifest.outputs[script.program as usize];
        if program.root != roots::TARGET {
            return None;
        }
        // Require the directory of the actual program, with its
        // matching recorded marker. A nested Cargo is out of scope.
        let profile = crate::target_lock::profile(&program.path)?;
        profiles.insert(profile);
        let dir = if let Some(dir) = script_dir_at(&program.path, profile) {
            dir
        } else {
            let parent = program.path.parent()?;
            if parent.parent()? != profile.join("build") {
                return None;
            }
            profile.join(".fingerprint").join(parent.file_name()?)
        };
        dirs.insert(dir);
        program_dirs.insert(program.path.parent()?);
        kept.insert(script.program);
        kept.extend(script.outputs.iter().copied());
    }
    if dirs.is_empty() {
        return None;
    }
    // Cargo keeps stdout, including rustc-env, even for a run with
    // no generated files. Require the complete run and fingerprint
    // directories, also when the script only created a directory.
    let mut runs = HashSet::new();
    for (dir, marker) in script_run_markers(&manifest.outputs) {
        let path = &marker?.path;
        if !profiles.contains(crate::target_lock::profile(path)?) {
            return None;
        }
        runs.insert(script_stdout(path)?.parent()?.to_owned());
        runs.insert(dir.to_owned());
    }
    if runs.is_empty()
        || manifest
            .scripts
            .iter()
            .flat_map(|s| &s.outputs)
            .filter_map(|&id| script_run_dir(&manifest.outputs[id as usize].path))
            .any(|dir| !runs.contains(&dir))
    {
        return None;
    }
    let mut leave = Vec::with_capacity(manifest.outputs.len());
    let mut markers = HashSet::new();
    let mut matched = HashSet::new();
    for (i, out) in manifest.outputs.iter().enumerate() {
        let path = &out.path;
        let dir = path.parent()?;
        let program = dirs.contains(dir);
        if program && in_profile(path) {
            if !path
                .file_name()?
                .as_bytes()
                .starts_with(b"dep-build-script-build-script-")
            {
                return None;
            }
            if out.root != roots::TARGET || kept.contains(&(i as u32)) || !matched.insert(dir) {
                return None;
            }
            markers.insert(path.clone());
        }
        let require = out.root != roots::TARGET
            || kept.contains(&(i as u32))
            || program
            || program_dirs.contains(dir)
            || runs.contains(dir)
            || (crate::target_lock::profile(path).is_none() && !profiles.contains(dir));
        if require && again.leave[i] {
            return None;
        }
        leave.push(!require || probe == Some(i));
    }
    if matched.len() != dirs.len() {
        return None;
    }
    check_live_files(job, manifest)?;
    store
        .holds_all_parallel(&manifest.outputs, &leave, &job.roots)
        .0
        .is_none()
        .then_some(markers)
}

/// Request previously selected units whose markers this start cannot vouch
/// for. Historical fingerprints tell us what to recheck, never what to trust.
pub(crate) fn recheck_previous_selection(
    job: &Job,
    store: &mut Store,
    recipe: &Digest,
    start: Option<&Start>,
    verified_markers: Option<&HashSet<PathBuf>>,
) {
    if let Some(start) = start {
        if !start.other {
            return;
        }
        job.explain("using verified files from another Cargo command for this selection");
    }
    let Some(target) = job.roots.path(roots::TARGET) else {
        return;
    };
    let mut keys = builds_here(&job.roots)
        .into_iter()
        .rev()
        .take(RECENT_BUILDS)
        .filter_map(|(r, key)| (&r == recipe).then_some(key));
    let Some(key) = keys.next() else {
        return;
    };
    let previous = if let Some(files) = previous_markers(store, recipe, &key) {
        files
    } else if let Some(files) = keys.find_map(|older| {
        // The newest build may have been evicted or made with a private
        // cache. Only consult compact hints for the same command in this
        // target. Never load a succession of whole build manifests.
        let (_, payload) = store.get_aux(crate::index::AUX_KIND_TEST_FILES, &older)?;
        selection_files(&payload, recipe, &older)
    }) {
        job.explain("using an older selection in this target for fingerprint recheck");
        files
    } else {
        job.explain("previous test selection unavailable for fingerprint recheck");
        return;
    };
    // The selected start owns these paths. Leave them to its normal
    // placement and verification, including any inherited prerequisites.
    let protected: HashSet<&Path> = start
        .into_iter()
        .flat_map(|s| {
            s.manifest
                .outputs
                .iter()
                .filter(|o| o.root == roots::TARGET)
                .map(|o| o.path.as_path())
                .chain(
                    s.manifest
                        .inputs
                        .iter()
                        .filter(|i| i.root == roots::TARGET)
                        .map(|i| i.path.as_path()),
                )
                .filter(|p| cargo_dep_marker(p))
        })
        .collect();
    // Cargo may reject a workspace wrapper before it even selects
    // a unit. Ask for script compilers when Cargo actually consults
    // their markers, keeping the old run intact on a failed probe.
    let defer_scripts =
        env::var_os("JATO_EARLY_RECHECK").is_none_or(|v| v != "0") || workspace_driver(job);
    let markers: Vec<_> = previous
        .iter()
        .filter_map(|output| {
            if output.root != roots::TARGET
                || protected.contains(output.path.as_path())
                || verified_markers.is_some_and(|set| set.contains(&output.path))
            {
                return None;
            }
            if defer_scripts && script_marker(&output.path) {
                return None;
            }
            let (profile, _) = cargo_dep_unit(&output.path)?;
            // Only touch a marker covered by the lock on its own profile.
            (crate::target_lock::profile(&output.path) == Some(profile)
                && output
                    .path
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
                && target.join(profile).is_dir())
            .then_some(output)
        })
        .collect();
    if markers.is_empty() {
        return;
    }
    let Ok(root) = target.canonicalize() else {
        return;
    };
    let profiles = crate::target_lock::Profiles::new(markers.iter().map(|o| o.path.as_path()));
    let Ok(_locks) = profiles.lock(&root) else {
        return;
    };
    let Ok(cleanup) = crate::target_cleanup::Target::open(&root) else {
        return;
    };
    let mut removed = 0;
    for output in markers {
        let dest = root.join(&output.path);
        let parent = dest.parent().unwrap();
        if parent.canonicalize().is_ok_and(|p| p == parent)
            && store.holds(output, &dest, &job.roots)
            && invalidate_marker(&cleanup, &dest).is_ok()
        {
            removed += 1;
        }
    }
    if removed > 0 {
        crate::why::build_event(
            job.name(),
            &format!(
                "rechecking {removed} fingerprints from the previous selection before Cargo runs"
            ),
        );
    }
}

/// A test executable can already be in use by name. Leave it for the
/// linker and invalidate Cargo's observed dep-info marker for its unit
/// instead. Stay within one profile (including its target triple) and
/// match Cargo's unit hash in either layout.
pub(crate) fn keep_live_tests(
    manifest: &Manifest,
    target: &Path,
    leave: &mut [bool],
) -> HashSet<usize> {
    let mut markers = HashMap::new();
    for &index in &manifest.ours {
        let out = &manifest.outputs[index as usize];
        if out.root == roots::TARGET
            && out
                .path
                .file_name()
                .is_some_and(|n| n.as_bytes().starts_with(b"dep-test-"))
            && let Some(unit) = cargo_dep_unit(&out.path)
        {
            markers.insert(unit, index as usize);
        }
    }
    if markers.is_empty() {
        return HashSet::new();
    }
    let mut keep = HashSet::new();
    for (i, out) in manifest.outputs.iter().enumerate() {
        if !leave[i] || out.root != roots::TARGET || out.mode & 0o111 == 0 {
            continue;
        }
        let Some((_, hash)) = out
            .path
            .file_stem()
            .and_then(OsStr::to_str)
            .and_then(|n| n.rsplit_once('-'))
        else {
            continue;
        };
        let Some(dir) = out.path.parent() else {
            continue;
        };
        let profile = match dir.file_name().and_then(OsStr::to_str) {
            Some("deps") => dir.parent(),
            Some("out") if dir.parent().and_then(Path::file_name) == Some(OsStr::new(hash)) => {
                dir.ancestors().nth(4)
            }
            _ => None,
        };
        if let Some(marker) = profile.and_then(|p| markers.get(&(p, hash.as_bytes())))
            && target
                .join(&out.path)
                .symlink_metadata()
                .is_ok_and(|m| m.is_file())
        {
            leave[*marker] = true;
            keep.insert(i);
        }
    }
    keep
}

/// A failed probe for a different unit's fingerprint cannot supply a
/// freshness decision. The normal manifest checks still verify the absence.
/// Keep rejecting records that relied on a pre-existing marker or a link.
fn inherited_fingerprints(manifest: &Manifest) -> bool {
    inherited_marker(manifest, false).is_some()
}

/// A verified test can read another unit's dep-info as script data.
/// A nested Cargo can also replace its own dep-info unchanged below
/// a separate target. Preserve those inputs, without treating them as
/// an unobserved compiler decision by the outer Cargo.
fn inherited_marker(manifest: &Manifest, same_test: bool) -> Option<&Path> {
    manifest.inputs.iter().enumerate().find_map(|(at, i)| {
        if i.root != roots::TARGET
            || (i.state.absent() && i.link.is_none())
            || !cargo_dep_marker(&i.path)
        {
            return None;
        }
        let at = at as u32;
        if manifest.theirs.is_empty()
            && i.link.is_none()
            && i.state.is_file()
            && manifest.own.binary_search(&at).is_ok()
            && manifest.cargos.binary_search(&at).is_err()
            && manifest.read.binary_search(&at).is_err()
            && manifest.strays.binary_search(&at).is_err()
        {
            let rewritten =
                if !same_test && matches!(i.state, State::Update(..)) && !in_profile(&i.path) {
                    manifest
                        .outputs
                        .binary_search_by(|o| (o.root, &o.path).cmp(&(i.root, &i.path)))
                        .ok()
                } else {
                    None
                };
            if manifest.scripts.iter().any(|s| {
                s.inputs.binary_search(&at).is_ok()
                    && (same_test
                        || rewritten
                            .is_some_and(|out| s.outputs.binary_search(&(out as u32)).is_ok()))
            }) {
                return None;
            }
        }
        Some(i.path.as_path())
    })
}

impl Start {
    /// A replan can change the runtime values Cargo supplies even
    /// when rustc does not run (for example a new package description).
    pub fn prior_launch(
        &self,
        store: &Store,
        roots: &Roots,
    ) -> Option<crate::direct_exec::ReadyExec> {
        if !self.replanned.is_empty() || !self.rerun.is_empty() {
            return None;
        }
        // A command in a subdirectory can share the placed binary and
        // the observed package environment of a matching earlier command.
        // New Cargo settings or an unverified file make that ambiguous.
        let mut prior = crate::direct_exec::load(store, &self.manifest, roots, &[])?;
        if self.other && !prior.same_settings() {
            return None;
        }
        prior.targets.retain(|t| {
            self.manifest
                .outputs
                .binary_search_by(|o| (o.root, &o.path).cmp(&(roots::TARGET, &t.exe_rel)))
                .is_ok_and(|i| self.placed[i])
        });
        Some(prior)
    }

    /// A verified starting build can only vouch for its actual outputs
    /// that are in place. Only protect the outer Cargo's own profiles,
    /// before and after selection. A deeper nested marker is never proof.
    fn placed_markers(&self) -> impl Iterator<Item = &Path> {
        self.manifest
            .outputs
            .iter()
            .zip(&self.placed)
            .filter(|(o, placed)| **placed && o.root == roots::TARGET && in_profile(&o.path))
            .map(|(o, _)| o.path.as_path())
    }
}

/// With --no-deps, Cargo can keep a dependency's unlinted result when
/// it becomes a primary package. Only the same selection with an unchanged
/// package graph can vouch for its own prior Clippy decisions.
pub(crate) fn clippy_guards(start: Option<&Start>) -> HashSet<PathBuf> {
    start
        .filter(|s| !s.other && s.replanned.is_empty())
        .into_iter()
        .flat_map(Start::placed_markers)
        .map(Path::to_owned)
        .collect()
}

/// Do not trust an existing dependency on a checkout switch, even on
/// the original selection. Only verified and placed outputs count.
pub(crate) fn shared_guards(start: Option<&Start>, clippy_no_deps: bool) -> observe::VerifiedUnits {
    let start = start.filter(|s| !inherited_fingerprints(&s.manifest));
    observe::VerifiedUnits {
        recheck_clippy: clippy_no_deps && start.is_some_and(|s| s.other || !s.replanned.is_empty()),
        paths: start
            .into_iter()
            .flat_map(Start::placed_markers)
            .map(Path::to_owned)
            .collect(),
    }
}

/// The freshness records that a Cargo started by a build script keeps
/// below the target, where the build this one starts from vouches for
/// them: all of its files are in their places, looked at under that
/// Cargo's locks, every one of its inputs is as it was, and nothing of
/// it is to be made again. Its record says what each of those
/// compilations examined, and this build's record takes that in. Any
/// other start leaves that Cargo to be asked for everything again.
pub(crate) fn nested_guards(start: Option<&Start>) -> HashSet<PathBuf> {
    // A script that runs again for its Cargo's compilations alone: that
    // Cargo finds the records of the units it is not to make again.
    if let Some(start) = start.filter(|s| {
        s.in_place
            && !s.light.is_empty()
            && !s.other
            && s.replanned.is_empty()
            && !inherited_fingerprints(&s.manifest)
    }) {
        return start.kept_markers();
    }
    start
        .filter(|s| {
            s.other
                && s.replanned.is_empty()
                && s.rerun.is_empty()
                && s.placed.iter().all(|placed| *placed)
                && s.again.iter().all(|again| !again)
                && s.owed.iter().all(|owed| !owed)
                && !inherited_fingerprints(&s.manifest)
        })
        .into_iter()
        .flat_map(|s| &s.manifest.outputs)
        .filter(|o| o.root == roots::TARGET && !in_profile(&o.path) && cargo_dep_marker(&o.path))
        .map(|o| o.path.clone())
        .collect()
}

/// Protect only the markers the final verification can also trust.
/// An inherited freshness decision leaves none. Recheck during Cargo's
/// selection in that case too: the consumer can fail on a stale API
/// before a second pass is possible. Scripts still see the real files.
pub(crate) fn selection_guards(start: Option<&Start>) -> HashSet<PathBuf> {
    start
        .filter(|s| inherited_marker(&s.manifest, !s.other).is_none())
        .into_iter()
        .flat_map(Start::placed_markers)
        .map(Path::to_owned)
        .collect()
}

/// Cargo can declare a pre-existing test (or its library dependency) fresh
/// by mtime alone. Only markers from a verified start carry evidence for
/// such a decision. On the first encounter with an unverified marker, have
/// Cargo redo the selected units. Include markers Cargo just wrote so the
/// retry can stand alone and will record the actual compiler inputs.
pub fn recheck_target_units(
    job: &Job,
    report: &Report,
    start: Option<&Start>,
    target: &Path,
    verified_markers: Option<&HashSet<PathBuf>>,
) -> Result<bool> {
    // A build from a populated target can have inherited some of Cargo's
    // freshness decisions without observing the corresponding compilers.
    let inherited = start.and_then(|s| inherited_marker(&s.manifest, job.test_build() && !s.other));
    let trusted: HashSet<_> = start
        .filter(|_| inherited.is_none())
        .into_iter()
        .flat_map(Start::placed_markers)
        .collect();
    let mut markers = Vec::new();
    let mut unknown = None;
    for (path, access) in &report.paths {
        if !(access.own_read || access.own_wrote) || !cargo_dep_marker(path) {
            continue;
        }
        let Ok(rel) = path.strip_prefix(target) else {
            anyhow::ensure!(
                !access.own_read || access.own_wrote || access.kind != Kind::File,
                "cannot verify Cargo's pre-existing freshness record outside {}: {}",
                target.display(),
                path.display()
            );
            continue;
        };
        if access.kind == Kind::File
            && access.own_read
            && !access.own_wrote
            && !trusted.contains(rel)
            && !verified_markers.is_some_and(|checked| checked.contains(rel))
        {
            unknown.get_or_insert((path, rel));
        }
        // The next pass verifies the script and its fingerprint
        // again. Only spare the exact file Cargo read unchanged.
        if !verified_markers.is_some_and(|checked| checked.contains(rel))
            || !script_marker(rel)
            || access.own_wrote
        {
            markers.push(path);
        }
    }
    let Some((unknown, rel)) = unknown else {
        return Ok(false);
    };
    let explanation = match (start, inherited) {
        (None, _) => "no verified starting build".to_owned(),
        (_, Some(path)) => format!(
            "starting build depends on an existing fingerprint at {}",
            path.display()
        ),
        (Some(s), None)
            if s.manifest
                .outputs
                .iter()
                .any(|o| o.root == roots::TARGET && o.path == rel) =>
        {
            "the selected fingerprint was left out of the restore".to_owned()
        }
        _ => "the selected fingerprint was absent from the starting build's outputs".to_owned(),
    };
    let detail = format!("rechecking Cargo freshness because {explanation}");
    job.explain(&detail);
    log(job.name(), detail);
    // Cargo is about to run a second time and name every selected unit as
    // "Compiling": the person is told why, whatever JATO_LOG says.
    let reason = format!(
        "Cargo used a pre-existing freshness record at {} without a verified compilation; rechecking the selected units, so Cargo runs once more",
        unknown.display()
    );
    let cleanup = crate::target_cleanup::Target::open(target)?;
    for path in markers {
        anyhow::ensure!(
            path.strip_prefix(target).is_ok_and(in_profile),
            "cannot verify freshness record outside a locked profile: {}",
            path.display()
        );
        match invalidate_marker(&cleanup, path) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e).with_context(|| format!("invalidating {}", path.display())),
        }
    }
    job.explain(&reason);
    tell(job.name(), &reason);
    Ok(true)
}

impl Start {
    fn place(&self, output: u32) -> Place {
        let output = &self.manifest.outputs[output as usize];
        (output.root, output.path.clone())
    }

    /// A file that was left out for Cargo to have made again, and is
    /// still missing after a build that Cargo called done. Cargo runs a
    /// compiler again when what it wrote is gone. If it ever did not, what
    /// had been built on the missing file would be out of date and nothing
    /// else would say so. For a program left live, its existence alone
    /// proves nothing. Check that this build wrote or restored it.
    ///
    /// Where Cargo planned the build again, a compilation that was left
    /// out may be none of this build's any more, under another name or
    /// gone. Cargo asks about what each compilation of a build wrote
    /// before it decides anything, so a file it never asked about is one
    /// it did not have to make.
    pub fn unmade(&self, roots: &Roots, report: &Report, parts: &Parts) -> Option<PathBuf> {
        let replaced = parts.replaced_companions();
        let owed = self.manifest.outputs.iter().zip(&self.owed);
        owed.enumerate()
            .filter(|(i, (_, owed))| **owed && !replaced.contains(&(*i as u32)))
            .find_map(|(i, (output, _))| {
                let path = roots.join(output.root, &output.path)?;
                let access = report.paths.get(&path);
                if !self.replanned.is_empty() && access.is_none() {
                    return None;
                }
                let rebuilt = !self.preserved_programs.contains(&i)
                    || access.is_some_and(|a| a.written)
                    || parts
                        .outputs
                        .contains_key(&(output.root, output.path.clone()));
                (!rebuilt || !path.exists()).then_some(path)
            })
    }

    /// A build script that had to run again, whose program is there and
    /// was not run. Cargo runs a build script when its program has been
    /// made again. If it ever did not, what the script wrote before would
    /// stand for inputs it never saw.
    pub fn unrun(&self, roots: &Roots, report: &Report) -> Option<PathBuf> {
        self.rerun
            .iter()
            .filter_map(|program| {
                let (root, path) = self.place(*program);
                roots.join(root, &path)
            })
            .find(|path| {
                let ran = report.paths.get(path).is_some_and(|access| access.executed);
                path.exists() && !ran
            })
    }

    /// When the whole previous build is still there and Cargo ran no
    /// compiler, we may be able to record just the selection it found
    /// fresh. Check every script run and the retained producers below.
    fn fresh_selection(&self, parts: &Parts) -> bool {
        self.other
            && !self.prune_unused
            && self.replanned.is_empty()
            && self.manifest.removed.is_empty()
            && !self.again.contains(&true)
            && self.rerun.is_empty()
            && !self.placed.contains(&false)
            && parts.units.is_empty()
            && parts.scripted.is_empty()
            && parts.removed.is_empty()
            && parts.outputs.is_empty()
    }

    /// Exclude only compilations whose files Cargo and its compilers
    /// never asked about. A new plan or a seed can leave out any such
    /// compilation. A build resting on another selection keeps the other
    /// command's files unless Cargo found the new selection fresh,
    /// a library was replaced or a script had to run again. What a script
    /// prints reaches compilers through Cargo, which made again every one
    /// it asked about that the script has a say in. One of another
    /// command's that it did not ask about may be one of those, and
    /// nothing says which.
    fn dropped(&self, roots: &Roots, report: &Report, parts: &Parts) -> (Vec<bool>, bool) {
        let fresh_selection = self.fresh_selection(parts) && report.programs.is_empty();
        let borrowing = self.replanned.is_empty() && !self.prune_unused;
        let mut candidates = if borrowing {
            let mut readers = if self.other && !parts.outputs.is_empty() {
                self.manifest.displaced_readers(|prior| {
                    parts
                        .outputs
                        .get(&(prior.root, prior.path.clone()))
                        .is_some_and(|now| now.digest != prior.digest)
                })
            } else {
                vec![fresh_selection; self.manifest.parts.len()]
            };
            if !self.rerun.is_empty() {
                for (at, reader) in readers.iter_mut().enumerate() {
                    *reader |=
                        self.other || self.manifest.theirs.binary_search(&(at as u32)).is_ok();
                }
            }
            if !readers.contains(&true) {
                return (readers, false);
            }
            readers
        } else {
            vec![true; self.manifest.parts.len()]
        };
        let touched = |output: u32| {
            let output = &self.manifest.outputs[output as usize];
            let place = (output.root, output.path.clone());
            parts.inputs.contains_key(&place)
                || (borrowing && parts.outputs.contains_key(&place))
                || roots
                    .join(output.root, &output.path)
                    .is_some_and(|path| report.paths.contains_key(&path))
        };
        // Any build script whose program or outputs were touched keeps the
        // part that built its program.
        let mut keep_digests: HashSet<Digest> = HashSet::new();
        let mut keep_outputs: HashSet<u32> = HashSet::new();
        for script in &self.manifest.scripts {
            if touched(script.program) || script.outputs.iter().any(|&out| touched(out)) {
                keep_outputs.insert(script.program);
                let prog = &self.manifest.outputs[script.program as usize];
                if prog.size > 0 {
                    keep_digests.insert(prog.digest);
                }
            }
        }
        if borrowing {
            // Cargo can publish a second copy under another name. In
            // a fresh selection an output of another compiler is never
            // such a copy, even for the many identical empty metadata
            // files Clippy writes when checking test targets.
            let mut written = fresh_selection.then(|| vec![false; self.manifest.outputs.len()]);
            let mut copies = HashSet::new();
            for (part, &candidate) in self.manifest.parts.iter().zip(&candidates) {
                if candidate {
                    for &at in &part.outputs {
                        copies.insert(self.manifest.outputs[at as usize].digest);
                        if let Some(written) = &mut written {
                            written[at as usize] = true;
                        }
                    }
                }
            }
            for (i, file) in self.manifest.outputs.iter().enumerate() {
                if written.as_ref().is_none_or(|w| !w[i])
                    && copies.contains(&file.digest)
                    && touched(i as u32)
                {
                    keep_digests.insert(file.digest);
                }
            }
        }
        for (part, candidate) in self.manifest.parts.iter().zip(&mut candidates) {
            if *candidate
                && part.outputs.iter().any(|&out| {
                    touched(out)
                        || keep_outputs.contains(&out)
                        || keep_digests.contains(&self.manifest.outputs[out as usize].digest)
                })
            {
                *candidate = false;
            }
        }
        if fresh_selection
            && !roots
                .path(roots::TARGET)
                .and_then(|target| unused_scripts(&self.manifest, target, report, &candidates))
                .is_some_and(|scripts| self.manifest.keeps_producers(&candidates, &scripts))
        {
            candidates.fill(false);
            return (candidates, false);
        }
        (candidates, fresh_selection)
    }

    /// Leave a verified unit's own Cargo files with the compiler
    /// outputs already in place. Only a script that did not run can
    /// still have the files it left in the previous build.
    fn keep_companions(&self, leave: &mut HashSet<u32>, ran: &HashSet<Place>) {
        if leave.is_empty() {
            return;
        }
        let base = &self.manifest;
        let present = |at: &u32| self.placed[*at as usize];
        for script in &base.scripts {
            if leave.contains(&script.program)
                && !ran.contains(&self.place(script.program))
                && script.outputs.iter().all(present)
            {
                leave.extend(&script.outputs);
            }
        }
        let mut units = HashSet::new();
        for &at in leave.iter() {
            let file = &base.outputs[at as usize];
            if file.root == roots::TARGET {
                units_named(&file.path, |unit| {
                    units.insert(unit);
                });
            }
        }
        for &at in &base.ours {
            let file = &base.outputs[at as usize];
            if present(&at)
                && file.root == roots::TARGET
                && cargo_unit(&file.path).is_some_and(|u| units.contains(&u))
            {
                leave.insert(at);
            }
        }
    }

    /// Take out of the target directory everything that was put in place,
    /// and everything the build that started from it wrote there, with the
    /// directories that leaves empty: what a build from nothing is to find
    /// is nothing.
    pub fn undo(&self, roots: &Roots, report: &Report, parts: &Parts) -> (usize, usize) {
        let Some(target) = roots.path(roots::TARGET) else {
            return (0, 0);
        };
        let keep: HashSet<_> = self
            .preserved_programs
            .iter()
            .map(|&i| target.join(&self.manifest.outputs[i].path))
            .collect();
        let placed = self
            .manifest
            .outputs
            .iter()
            .zip(&self.placed)
            .filter(|(output, placed)| **placed && output.root == roots::TARGET)
            .map(|(output, _)| target.join(&output.path));
        let made = parts
            .outputs
            .keys()
            .filter(|place| place.0 == roots::TARGET);
        let made = made.map(|place| target.join(&place.1));
        let written = report.paths.iter().filter(|(_, access)| access.written);
        let written = written
            .map(|(path, _)| path.clone())
            .filter(|path| path.starts_with(target));
        // A path can be in all three groups. Keep removals in directory
        // order and issue at most one unlink per name.
        let mut paths: Vec<_> = placed.chain(made).chain(written).collect();
        paths.sort_unstable_by(|a, b| a.as_os_str().cmp(b.as_os_str()));
        paths.dedup_by(|a, b| a.as_os_str() == b.as_os_str());
        paths.retain(|path| !crate::target_lock::cargo_lock(path) && !keep.contains(path));
        // Open each parent once for a run of files. Split very large
        // runs so one directory does not serialize a metadata stall.
        let Ok(cleanup) = crate::target_cleanup::Target::open(target) else {
            return (0, 0);
        };
        let groups: Vec<_> = paths
            .chunk_by(|a, b| a.parent() == b.parent())
            .flat_map(|group| group.chunks(32))
            .collect();
        let (workers, removed) = crate::cas::process_files(groups.len(), |i| {
            let group = groups[i];
            let parent = group[0].parent()?;
            let dir = cleanup.directory(parent).ok()?;
            let files = group
                .iter()
                .filter(|path| dir.remove_file(path).is_ok())
                .count();
            (files > 0).then_some((parent, files))
        });
        let mut directories = BTreeSet::new();
        let mut count = 0;
        for (parent, files) in removed.into_iter().flatten() {
            count += files;
            for dir in parent.ancestors() {
                // The first child already added every higher parent.
                if dir == target || !directories.insert(dir) {
                    break;
                }
            }
        }
        for directory in directories.into_iter().rev() {
            let _ = cleanup.remove_dir(directory);
        }
        (count, workers)
    }
}

/// How many recorded builds are looked at for one to start from, and how
/// many inputs may differ from the one chosen.
const NEAR: usize = 4;

/// How many times in a row a build may start from one whose manifests
/// differed. What a compilation or a build script wrote that is no
/// longer part of the build is taken away each time, and so is what
/// Cargo kept for itself in a directory it no longer looks at. A file of
/// Cargo's in a directory it shares among compilations, a list of a
/// program's sources beside the program, stays behind as it does where
/// Cargo is used alone, and a build made from nothing does not have it.
const REPLANS: u32 = 32;
const MOST: usize = 4096;

/// Look for a recorded build of this command that differs from the present
/// only in what compilers read, and put its files in place except those the
/// compilers wrote whose inputs differ.
pub fn start_from_cached(
    job: &Job,
    store: &mut Store,
    recipe: &Digest,
    cache: Option<&mut LookupCache>,
) -> Option<Start> {
    if env::var_os("JATO_NEAR").is_some_and(|v| v == "0") {
        return None;
    }
    let begun = Instant::now();
    match try_near(job, store, recipe, cache, begun, None) {
        Ok(start) => start,
        Err(key) => {
            // A different build may omit the file that blocked placement.
            // Reopen the index and verify from scratch. Bound the extra work
            // to one search and never hold two candidate sets across attempts.
            let line = "checking another starting build after a partial restore was declined";
            job.explain(line);
            log(job.name(), line);
            try_near(job, store, recipe, None, begun, Some(key))
                .ok()
                .flatten()
        }
    }
}

fn try_near(
    job: &Job,
    store: &mut Store,
    recipe: &Digest,
    mut cache: Option<&mut LookupCache>,
    begun: Instant,
    excluded: Option<Digest>,
) -> Result<Option<Start>, Digest> {
    let Some(time) = restore_time(&job.roots, cache.as_deref()) else {
        return Ok(None);
    };
    store.begin_read();
    let mut candidates = match cache.as_ref().and_then(|c| c.candidates.as_ref()) {
        Some(cached) => cached.clone(),
        None => {
            let mut candidates = store.candidates(recipe).unwrap_or_default();
            prefer_local_build(store, &job.roots, recipe, &mut candidates);
            candidates
        }
    };
    // A first checkout switch can still start from an ordinary build
    // of this command. Check its original recipe and all its inputs,
    // reject inherited target files, and always run Cargo afterwards.
    let mut source_recipe = recipe;
    if candidates.is_empty()
        && let Some(original) = &job.mixed_target
        && original != recipe
    {
        source_recipe = original;
        candidates = store.candidates(original).unwrap_or_default();
        prefer_local_build(store, &job.roots, original, &mut candidates);
    }
    let seen = cache
        .as_deref_mut()
        .map(|c| std::mem::take(&mut c.seen))
        .unwrap_or_default();
    let mut here = Here::with_seen(
        &job.roots,
        &job.request.env,
        &job.path,
        job.facts.width,
        job.facts.ansi,
        seen,
    );
    // The one with the fewest compilations to make again.
    struct Near {
        count: usize,
        causes: crate::manifest::RebuildCauses,
        far: usize,
        at: usize,
        manifest: Manifest,
        again: Vec<bool>,
        differences: Vec<Difference>,
        replanned: Vec<u32>,
        scripts: Vec<bool>,
    }
    let mut best: Option<Near> = None;
    let mut why = None;
    let limit = candidates.len().min(NEAR);
    for (at, candidate) in candidates.iter().enumerate().take(limit) {
        if excluded == Some(candidate.key) {
            continue;
        }
        let Some(mut manifest) =
            build_manifest(store, source_recipe, candidate, cache.as_deref_mut())
        else {
            continue;
        };
        if source_recipe != recipe
            && manifest
                .inputs
                .iter()
                .any(|i| i.root == roots::TARGET && (i.link.is_some() || i.state.is_file()))
        {
            continue;
        }
        if manifest.parts.is_empty() {
            continue;
        }
        // Made somewhere else, with output that says so: of use here if
        // the record tells which compilers wrote that output.
        let elsewhere = manifest.placed(&job.roots).err();
        if let Some(reason) = &elsewhere
            && manifest.pinned.is_empty()
        {
            why.get_or_insert_with(|| reason.clone());
            continue;
        }
        // An earlier script may have created or replaced a file it
        // checked. Never restore on that basis. If the retained
        // files still match, let Cargo decide whether to keep that run.
        let current_script = excluded.is_none()
            && at == 0
            && elsewhere.is_none()
            && source_recipe == recipe
            && has_live_script_inputs(&manifest)
            && !inherited_fingerprints(&manifest)
            && script_to_confirm(job, recipe, &candidate.key);
        if current_script {
            match continue_live_edit(
                job,
                store,
                &mut manifest,
                &mut here,
                Reuse::LiveScript,
                Some(time),
            ) {
                Ok(start) => return Ok(Some(start)),
                Err(miss) => {
                    let line = format!("live script continuation skipped reason={}", miss.reason);
                    job.explain(&line);
                    log(job.name(), line);
                    // A script of the build this target holds has to run
                    // again. Nothing of it may be put back before it has
                    // run, and nothing it examines here may be taken away:
                    // go on from the build where it stands, as a build
                    // that is not checked unit by unit does.
                    if miss.stage == "script"
                        && job.mixed_target.is_none()
                        && env::var_os("JATO_RECORD_EDITS").is_none_or(|v| v != "0")
                    {
                        match continue_live_edit(
                            job,
                            store,
                            &mut manifest,
                            &mut here,
                            Reuse::Same,
                            Some(time),
                        ) {
                            Ok(start) => return Ok(Some(start)),
                            Err(miss) => {
                                let line = format!(
                                    "in-place continuation skipped reason={} stage={}{}",
                                    miss.reason, miss.stage, miss.fields
                                );
                                job.explain(&line);
                                log(job.name(), line);
                            }
                        }
                    }
                }
            }
        }
        let save_seen = at + 1 < limit;
        let differences = match manifest.differences_with_seen(&mut here, store, MOST, save_seen) {
            Ok(differences) => differences,
            Err(reason) => {
                why.get_or_insert(reason.why);
                continue;
            }
        };
        match manifest.restore_parts(&differences, elsewhere.is_some(), false) {
            Ok(stale) if !stale.replanned.is_empty() && manifest.replans >= REPLANS => {
                why.get_or_insert_with(|| {
                    format!(
                        "{} differs, and the nearest build has been planned again {REPLANS} times",
                        manifest.named(stale.replanned[0], &job.roots)
                    )
                });
            }
            Ok(Stale {
                causes,
                again,
                scripts,
                replanned,
                ..
            }) => {
                let count = again.iter().filter(|again| **again).count();
                // A manifest that differs may have Cargo compile nothing
                // or everything. It is taken for a few compilations, so
                // that of two builds the one whose manifests are the
                // same is the nearer.
                let far = count + 8 * replanned.len();
                if best.as_ref().is_none_or(|best| far < best.far) {
                    best = Some(Near {
                        causes,
                        count,
                        far,
                        at,
                        manifest,
                        again,
                        differences,
                        replanned,
                        scripts,
                    });
                }
                // Near enough: looking at another costs as much as these
                // few compilations might.
                if far == 0 || (far <= 4 && !crate::accelerated()) {
                    break;
                }
            }
            Err((position, reason)) => {
                why.get_or_insert_with(|| {
                    format!("{} differs, {reason}", manifest.named(position, &job.roots))
                });
            }
        }
    }
    let Some(Near {
        mut causes,
        mut count,
        far,
        at,
        mut manifest,
        mut again,
        differences,
        replanned,
        scripts,
    }) = best
    else {
        store.end_read();
        if let Some(why) = why {
            log(job.name(), format_args!("nothing to start from: {why}"));
        }
        return Ok(None);
    };
    // On an empty target directory, if our same-recipe candidate still has
    // stale compilations, check whether a fresher same-class whole build from
    // another compatible command (e.g. `check --locked --message-format=short`
    // from a landing/gate check on this exact commit) keeps strictly more
    // compilations with fewer stale parts.
    let near_kept = manifest.parts.len().saturating_sub(count);
    if far > 0 && target_is_empty(&job.roots) && env::var_os("JATO_SEED").is_none_or(|v| v != "0") {
        let wanted = crate::accelerated().then(|| SeedCoverage::from_near(&manifest, &again));
        if let Some(seeded) = seed_from_in_read(
            job,
            store,
            recipe,
            Some((far, near_kept, wanted.as_ref())),
            &mut here,
            begun,
        ) {
            store.end_read();
            return Ok(Some(seeded));
        }
    }
    // On a populated target directory, never overwrite or invalidate verified
    // fresh compiled outputs from another command's up-to-date build already
    // on disk (for example `jato test --no-run --message-format=json` followed
    // by `jato test`) with an older stale build of this recipe.
    if (count > 0 || !replanned.is_empty())
        && let Some(rested) = rest_on_over_stale(
            job,
            store,
            recipe,
            &manifest,
            &again,
            &mut here,
            begun,
            Instead::PutBack {
                replanned: !replanned.is_empty(),
            },
        )
    {
        store.end_read();
        return Ok(Some(rested));
    }
    let candidate = &candidates[at];
    let Omissions {
        mut leave,
        owed,
        rerun,
    } = omissions(&manifest, &again, &scripts, !replanned.is_empty(), &[]);
    let mut failure = crate::cas::RestoreFailure::default();
    let how = crate::cas::Placing {
        build_tail: None,
        tree: true,
        leave: Some(&mut leave),
        time: Some(time),
    };
    let narrowing = source_recipe == recipe
        && replanned.is_empty()
        && !rerun.is_empty()
        && !manifest.theirs.is_empty()
        && !job.declares_env()
        && manifest.placed(&job.roots).is_ok();
    let borrowed = narrowing.then_some(BorrowedOmissions {
        again: &mut again,
        causes: &mut causes,
        scripts: &scripts,
        rerun: &rerun,
        owed: &owed,
    });
    let restored = store.restore_with_failure(
        candidate,
        &mut manifest,
        &job.roots,
        how,
        &mut failure,
        borrowed,
    );
    store.end_read();
    let restored = match restored {
        Ok(Some(restored)) => restored,
        Ok(None) => {
            if failure.damaged {
                store.forget(candidate.rejected(Some(manifest.detail)));
            }
            if failure.before_staging && excluded.is_none() && limit > 1 && source_recipe == recipe
            {
                return Err(candidate.key);
            }
            log(
                job.name(),
                "nothing to start from: the earlier build's outputs could not be placed here",
            );
            return Ok(None);
        }
        Err(e) => {
            log(job.name(), format_args!("nothing to start from: {e:#}"));
            return Ok(None);
        }
    };
    if narrowing {
        count = again.iter().filter(|&&left| left).count();
    }
    let now = manifest.current_probes(&differences);
    store.count("build_near", 1);
    store.count("restored_bytes", restored.bytes);
    job.explain(&format!(
        "partial restore from this recipe {}",
        restored.phases(manifest.outputs.len())
    ));
    #[cfg(target_os = "linux")]
    crate::diag::adopt_plans_after_whole_build_restore(job, store, &manifest, Some(&leave));
    let first = differences
        .first()
        .map(|difference| manifest.named(difference.input, &job.roots));
    let differs = match (first, differences.len()) {
        (None, _) => String::new(),
        (Some(first), 1) => format!(", {first} differs"),
        (Some(first), more) => format!(", {first} differs and {} more", more - 1),
    };
    let named = match manifest.placed(&job.roots) {
        Ok(()) => "",
        Err(_) => ", what they wrote names where it was made",
    };
    let planned = match replanned.len() {
        0 => "",
        _ => ", and Cargo plans the build again",
    };
    let scripted = match rerun.len() {
        0 => String::new(),
        1 => ", with a build script to run again".to_owned(),
        more => format!(", with {more} build scripts to run again"),
    };
    if !replanned.is_empty() {
        store.count("build_replanned", 1);
    }
    let reason = format!(
        "starting from an earlier build in {} ms: {count} of its {} compilations to make again{differs}{named}{planned}{scripted}",
        begun.elapsed().as_millis(),
        manifest.parts.len(),
    );
    job.explain(&reason);
    log(job.name(), reason);
    if let Some(line) = causes.explain(&manifest, count) {
        job.explain(&line);
        log(job.name(), line);
    }
    Ok(Some(Start {
        preserved_programs: restored.preserved_programs,
        placed: leave.iter().map(|left| !left).collect(),
        owed,
        other: false,
        prune_unused: false,
        manifest,
        again,
        now,
        replanned,
        rerun,
        light: Vec::new(),
        in_place: false,
        found_all: restored.files == 0,
        applied_paths: None,
        cost_ms: restored.cost_ms,
    }))
}

/// The directories above a profile that the Cargo building there marks
/// when it makes them: its target directory, and the one for a machine
/// it was told. The top of this build's own target directory is not one
/// of them: its mark is always the build's.
fn marked_above(profile: &Path) -> impl Iterator<Item = &Path> {
    profile
        .ancestors()
        .skip(1)
        .take(2)
        .filter(|dir| !dir.as_os_str().is_empty())
}

/// An on-disk continuation and a partial restore must omit the same
/// compiler outputs, Cargo copies and generated files.
struct Omissions {
    leave: Vec<bool>,
    owed: Vec<bool>,
    rerun: Vec<u32>,
}

impl Omissions {
    fn compilers_only(&self, manifest: &Manifest) -> bool {
        self.rerun.is_empty()
            && manifest
                .outputs
                .iter()
                .zip(&self.leave)
                .all(|(o, left)| !*left || o.root == roots::TARGET)
    }
}

/// Identify one program that looked for a missing input. Prefer a build
/// script because the record can name its executable.
fn looked_for(manifest: &Manifest, roots: &Roots, position: usize) -> String {
    let index = position as u32;
    if let Some(script) = manifest
        .scripts
        .iter()
        .find(|script| script.inputs.binary_search(&index).is_ok())
        && let Some(program) = manifest.outputs.get(script.program as usize)
    {
        let program = roots
            .join(program.root, &program.path)
            .unwrap_or_else(|| program.path.clone());
        return format!("the build script {} or a child process", program.display());
    }
    let listed = |group: &Vec<u32>| group.binary_search(&index).is_ok();
    if listed(&manifest.strays) {
        "a program outside any build script".into()
    } else if manifest
        .parts
        .iter()
        .any(|part| part.inputs.binary_search(&index).is_ok())
    {
        "a compiler".into()
    } else if listed(&manifest.read) || listed(&manifest.cargos) || listed(&manifest.asked) {
        "Cargo".into()
    } else {
        "a program of the build".into()
    }
}

/// The files one compiler of the build wrote and nobody else: no build
/// script, and not Cargo itself.
fn compiler_files(manifest: &Manifest) -> Vec<bool> {
    let mut writers = vec![0u8; manifest.outputs.len()];
    for part in &manifest.parts {
        for &at in &part.outputs {
            let n = &mut writers[at as usize];
            *n = n.saturating_add(1);
        }
    }
    let mut files: Vec<bool> = manifest
        .outputs
        .iter()
        .zip(&writers)
        .map(|(out, &n)| n == 1 && out.root == roots::TARGET)
        .collect();
    for script in &manifest.scripts {
        files[script.program as usize] = false;
        for &at in &script.outputs {
            files[at as usize] = false;
        }
    }
    for &at in &manifest.ours {
        files[at as usize] = false;
    }
    files
}

/// Match one of Cargo's published copies with a compiler product from
/// the same profile, in either the deps or per-unit output layout.
#[derive(PartialEq, Eq, Hash)]
struct ProfileProduct<'a> {
    profile: &'a Path,
    digest: Digest,
    size: u64,
    mode: u32,
}

impl<'a> ProfileProduct<'a> {
    fn new(output: &Output, profile: &'a Path) -> Option<Self> {
        (output.root == roots::TARGET && output.size > 0 && output.encoding == Encoding::Raw)
            .then_some(Self {
                profile,
                digest: output.digest,
                size: output.size,
                mode: output.mode,
            })
    }

    fn source(output: &'a Output) -> Option<Self> {
        let profile = crate::target_lock::profile(&output.path)?;
        let dir = output.path.parent()?;
        if (dir.ends_with("deps") && dir.parent() == Some(profile))
            || (dir.ends_with("out") && script_dir_at(&output.path, profile).is_some())
        {
            Self::new(output, profile)
        } else {
            None
        }
    }

    fn published(output: &'a Output) -> Option<Self> {
        Self::new(output, output.path.parent()?)
    }
}

/// Cargo publishes compiler products under a second name in the
/// profile. If only that name is missing, let Cargo publish it again.
/// A matching compiler copy must still pass the ordinary output checks.
fn cargo_product_copy(manifest: &Manifest, out: &Output) -> bool {
    let Some(copy) = ProfileProduct::published(out) else {
        return false;
    };
    manifest
        .parts
        .iter()
        .flat_map(|part| &part.outputs)
        .any(|&at| {
            let source = &manifest.outputs[at as usize];
            source.digest == out.digest && ProfileProduct::source(source).as_ref() == Some(&copy)
        })
}

/// The build can forget borrowed outputs that are already absent only
/// if none of its own work depends on them. Check under the profile
/// locks, after verifying everything that will remain in place.
pub(crate) struct BorrowedOmissions<'a> {
    again: &'a mut Vec<bool>,
    causes: &'a mut crate::manifest::RebuildCauses,
    scripts: &'a [bool],
    rerun: &'a [u32],
    owed: &'a [bool],
}

impl BorrowedOmissions<'_> {
    pub(crate) fn apply(
        self,
        base: &Manifest,
        store: &Store,
        roots: &Roots,
        missing: &[usize],
        skip: &mut [bool],
    ) -> bool {
        let mut next = Stale {
            again: self.again.clone(),
            scripts: vec![false; self.scripts.len()],
            causes: self.causes.clone(),
            ..Stale::default()
        };
        let mut copies = Vec::new();
        for &index in missing {
            if base.ours.contains(&(index as u32)) {
                if !borrowed_publication(base, index, store, roots) {
                    return false;
                }
                copies.push(index);
            } else if let Some(changed) =
                base.without_compiler_file(&next, index, CompilerChange::MissingBorrowed)
            {
                next = changed;
            } else {
                return false;
            }
        }
        let mut plan = omissions(base, &next.again, self.scripts, false, &[]);
        for at in copies {
            plan.leave[at] = true;
        }
        if plan.rerun != self.rerun
            || plan.owed != self.owed
            || missing.iter().any(|&at| !plan.leave[at])
            || plan.leave.iter().enumerate().any(|(i, &left)| {
                left && !skip[i]
                    && (base.outputs[i].root != roots::TARGET || base.outputs[i].mode & 0o111 != 0)
            })
        {
            return false;
        }
        for (old, left) in skip.iter_mut().zip(plan.leave) {
            *old |= left;
        }
        *self.again = next.again;
        *self.causes = next.causes;
        true
    }
}

/// Neither a compiler nor a script may use an omitted Cargo copy.
fn cargo_output_alone(manifest: &Manifest, id: u32, out: &Output) -> bool {
    out.root == roots::TARGET
        && manifest.ours.contains(&id)
        && !manifest
            .parts
            .iter()
            .any(|part| part.outputs.contains(&id) || part.reads.contains(&id))
        && !manifest.scripts.iter().any(|script| {
            script.program == id || script.outputs.contains(&id) || script.started.contains(&id)
        })
        && !manifest
            .inputs
            .iter()
            .any(|input| input.root == roots::TARGET && input.path == out.path)
}

/// A published library needs a compiler copy in the same profile that
/// belongs solely to the other command. Match the target in a missing
/// Make rule against that library by the verified bytes in the cache.
fn borrowed_publication(base: &Manifest, at: usize, store: &Store, roots: &Roots) -> bool {
    let output = &base.outputs[at];
    if !cargo_output_alone(base, at as u32, output) {
        return false;
    }
    let library = |file: &Output| {
        let Some(copy) = ProfileProduct::published(file) else {
            return false;
        };
        if file.path.extension() != Some(OsStr::new("rlib")) {
            return false;
        }
        let mut found = false;
        for (i, part) in base.parts.iter().enumerate() {
            if part.outputs.iter().any(|&id| {
                let source = &base.outputs[id as usize];
                source.digest == file.digest
                    && ProfileProduct::source(source).as_ref() == Some(&copy)
            }) {
                if base.theirs.binary_search(&(i as u32)).is_err() {
                    return false;
                }
                found = true;
            }
        }
        found
    };
    if output.path.extension() != Some(OsStr::new("d")) {
        return library(output);
    }
    let target = output.path.with_extension("rlib");
    base.ours.iter().any(|&id| {
        let file = &base.outputs[id as usize];
        file.path == target
            && cargo_output_alone(base, id, file)
            && library(file)
            && roots.join(file.root, &file.path).is_some_and(|path| {
                let mut prefix = path.into_os_string().into_vec();
                prefix.extend_from_slice(b": ");
                store
                    .recorded_text_starts_with(output, roots, &prefix)
                    .unwrap_or(false)
            })
    })
}

/// In a live target, Cargo can replace a missing dep marker or copy
/// directly. A missing or changed compiler file needs its producer and
/// all observed consumers. Make both decisions together so that missing
/// markers remain owed when a library also needs to be made again.
fn leave_incomplete(
    manifest: &Manifest,
    stale: &Stale,
    missing: &[usize],
    replaced: &[(usize, &'static str)],
) -> Option<(Stale, Omissions)> {
    let mut next = stale.clone();
    for &index in missing {
        let out = manifest.outputs.get(index)?;
        let id = u32::try_from(index).ok()?;
        if (in_profile(&out.path) || cargo_product_copy(manifest, out))
            && cargo_output_alone(manifest, id, out)
        {
            continue;
        }
        next = manifest.without_compiler_file(&next, index, CompilerChange::Missing)?;
    }
    for &(index, _) in replaced {
        next = manifest.without_compiler_file(&next, index, CompilerChange::Replaced)?;
    }
    let mut retry = omissions(manifest, &next.again, &next.scripts, false, &next.light);
    if !retry.compilers_only(manifest) || replaced.iter().any(|&(i, _)| !retry.leave[i]) {
        return None;
    }
    for index in missing
        .iter()
        .copied()
        .chain(replaced.iter().map(|&(i, _)| i))
    {
        // Including dependencies from another command. Withhold these
        // names from the verified set. Start::unmade checks every one.
        retry.leave[index] = true;
        retry.owed[index] = true;
    }
    Some((next, retry))
}

fn omissions(
    manifest: &Manifest,
    again: &[bool],
    scripts: &[bool],
    replanned: bool,
    light: &[u32],
) -> Omissions {
    // What the compilers to be run again wrote is left out, and with it
    // any copy Cargo made under another name: for a program, the copy is
    // where Cargo looks.
    let mut leave = vec![false; manifest.outputs.len()];
    let mut owed = vec![false; manifest.outputs.len()];
    let mut kept = script_outputs(manifest);
    // What the Cargos of light scripts hold: a copy one of them made of
    // what its compiler wrote goes with that, and is its to make again.
    let light_kept: Vec<HashSet<u32>> = light
        .iter()
        .map(|script| manifest.kept_with_cargo(*script as usize))
        .collect();
    // What was left out, by its bytes, and whether it is owed.
    let mut gone: HashMap<Digest, bool> = HashMap::new();
    for (at, (part, again)) in manifest.parts.iter().zip(again).enumerate() {
        let own = manifest.theirs.binary_search(&(at as u32)).is_err();
        for &output in &part.outputs {
            if *again {
                leave[output as usize] = true;
                owed[output as usize] = own;
                *gone
                    .entry(manifest.outputs[output as usize].digest)
                    .or_default() |= own;
            } else {
                kept.insert(output);
            }
        }
    }
    for (at, output) in manifest.outputs.iter().enumerate() {
        if output.size > 0
            && !kept.contains(&(at as u32))
            && let Some(own) = gone.get(&output.digest)
        {
            leave[at] = true;
            owed[at] |= *own;
        } else if output.size > 0
            && gone.contains_key(&output.digest)
            && light_kept.iter().any(|kept| kept.contains(&(at as u32)))
        {
            leave[at] = true;
        }
        // With manifests that differ, what the earlier build wrote
        // outside the target directory, a lock file for one, is not
        // what this build would write there. The files that are there
        // are the ones this build is of.
        if replanned && output.root != roots::TARGET {
            leave[at] = true;
            owed[at] = false;
        }
    }
    // What a build script wrote that has to run again — either because an
    // input it examined differs or because its own program is being rebuilt —
    // is left out with its program: the script writes what it writes this
    // time where nothing of the last time is.
    //
    // A light script runs again for its Cargo's compilations alone, in
    // the target the build was made in. What that Cargo holds in its
    // profiles stays for it to find: Cargo makes again what it finds
    // missing and what follows from that, as the build's own Cargo does.
    let mut rerun: Vec<u32> = Vec::new();
    for (index, (script, again)) in manifest.scripts.iter().zip(scripts).enumerate() {
        if *again || leave[script.program as usize] {
            rerun.push(script.program);
            let kept = light
                .binary_search(&(index as u32))
                .ok()
                .map(|at| &light_kept[at]);
            for &output in &script.outputs {
                if kept.is_some_and(|kept| kept.contains(&output)) {
                    continue;
                }
                if !leave[output as usize] {
                    leave[output as usize] = true;
                    owed[output as usize] = false;
                }
            }
        }
    }
    // What Cargo keeps of a unit says the unit is as its sources are, and
    // it stays with what the unit's compiler wrote. Where that is another
    // command's, is out of date and is left out, nobody makes it again in
    // this build: put back, Cargo's record of it would get a time later
    // than a change no compiler has seen. It is left out with the rest.
    let mut left: HashSet<(&Path, &[u8])> = HashSet::new();
    let mut there: HashSet<(&Path, &[u8])> = HashSet::new();
    for (at, (part, again)) in manifest.parts.iter().zip(again).enumerate() {
        let theirs = manifest.theirs.binary_search(&(at as u32)).is_ok();
        let units = if *again && theirs {
            &mut left
        } else {
            &mut there
        };
        for &output in &part.outputs {
            let file = &manifest.outputs[output as usize];
            if file.root == roots::TARGET {
                units_named(&file.path, |unit| {
                    units.insert(unit);
                });
            }
        }
    }
    if !left.is_empty() {
        for &at in &manifest.ours {
            let file = &manifest.outputs[at as usize];
            if !leave[at as usize]
                && file.root == roots::TARGET
                && let Some(unit) = cargo_unit(&file.path)
                && left.contains(&unit)
                && !there.contains(&unit)
            {
                leave[at as usize] = true;
                owed[at as usize] = false;
            }
        }
    }
    // The mark of a directory that a Cargo made for itself is put back
    // with anything else below it, and only then: where nothing is, that
    // Cargo makes the directory again and marks it, or a build script
    // does that has to find none.
    let marks = manifest.inner_marks();
    for &(at, dir) in &marks {
        let stays = manifest
            .outputs
            .iter()
            .zip(&leave)
            .enumerate()
            .any(|(other, (file, left))| {
                !left
                    && file.root == roots::TARGET
                    && file.path.starts_with(dir)
                    && !marks.iter().any(|(mark, _)| *mark == other)
            });
        leave[at] = !stays;
        owed[at] = false;
    }
    Omissions { leave, owed, rerun }
}

/// A continuation can try more than one record and then borrow from a
/// different command. Carry only fixed labels and redacted observations
/// until the caller knows whether it actually has to fall back.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ContinuationMiss {
    pub reason: &'static str,
    pub stage: &'static str,
    pub fields: String,
}

impl ContinuationMiss {
    fn new(reason: &'static str, stage: &'static str) -> Self {
        Self {
            reason,
            stage,
            fields: String::new(),
        }
    }

    fn with_fields(mut self, fields: String) -> Self {
        self.fields = fields;
        self
    }
}

/// Continue an edited build in-place in an already-built target directory so
/// the resulting build is recorded whole (and any hidden inputs Cargo would
/// miss, such as files read only by proc macros or older mtimes, are
/// recompiled) without rewriting unchanged files or disturbing `incremental/`.
///
/// Respects `JATO_EDIT_WINDOW` and `JATO_BUSY`: rapid follow-up edits within
/// an editing spell or on an overloaded machine fall back to
/// `supervise_unwatched`.
pub fn continue_from_cached(
    job: &Job,
    store: &mut Store,
    recipe: &Digest,
    mut cache: Option<&mut LookupCache>,
) -> std::result::Result<Start, ContinuationMiss> {
    if env::var_os("JATO_NEAR").is_some_and(|v| v == "0")
        || env::var_os("JATO_RECORD_EDITS").is_some_and(|v| v == "0")
    {
        return Err(ContinuationMiss::new("left_to_cargo_disabled", "disabled"));
    }
    let Some(target) = job.roots.path(roots::TARGET) else {
        return Err(ContinuationMiss::new("left_to_cargo_other", "no_target"));
    };
    if !target.is_dir() {
        return Err(ContinuationMiss::new(
            "left_to_cargo_other",
            "target_directory",
        ));
    }
    let window = edit_window();
    if window > 0 && busy_for_whole_build() {
        return Err(ContinuationMiss::new("left_to_cargo_busy", "busy"));
    }
    let mut edit_hash = blake3::Hasher::new_derive_key("jato edited build here v1");
    edit_hash.update(recipe);
    edit_hash.update(target.as_os_str().as_bytes());
    let edit_key = *edit_hash.finalize().as_bytes();
    if window > 0 {
        let recent = store
            .since_noted(&edit_key)
            .is_some_and(|seconds| seconds < window);
        if recent {
            return Err(ContinuationMiss::new(
                "left_to_cargo_edit_window",
                "edit_window",
            ));
        }
    }
    // Find the most recent recorded build of this exact command in this target.
    // If that build was poisoned by pre-existing `TARGET` `OUT_DIR` inputs
    // (such as `aws-lc-sys` `flag_check.c` / `include/openssl/*.h` from an
    // earlier release), prefer a clean cached candidate for `recipe` whose
    // kept outputs match this target so persistent lanes heal into portable
    // whole builds automatically without `cargo clean`.
    let mut miss = ContinuationMiss::new("left_to_cargo_no_prior", "history");
    for (r, key) in builds_here(&job.roots).into_iter().rev() {
        if r != *recipe {
            continue;
        }
        let Some(entry) = store
            .entry(&key)
            .map_err(|_| ContinuationMiss::new("left_to_cargo_unreadable", "entry"))?
        else {
            miss = ContinuationMiss::new("left_to_cargo_evicted", "entry");
            continue;
        };
        let Some(manifest) = build_manifest(store, recipe, &entry, cache.as_deref_mut()) else {
            // A concurrent eviction can remove the record between reads.
            if matches!(store.entry(&key), Ok(None)) {
                miss = ContinuationMiss::new("left_to_cargo_evicted", "record");
                continue;
            }
            return Err(ContinuationMiss::new("left_to_cargo_unreadable", "record"));
        };
        // Keep the verified fallback while testing at most one alternative
        // at a time. Pass the same decoded record on for output validation.
        if needs_script_outputs(&manifest) {
            if let Ok(candidates) = store.candidates(recipe) {
                for cand in candidates.iter().take(12) {
                    if cand.key != key
                        && let Some(clean) =
                            build_manifest(store, recipe, cand, cache.as_deref_mut())
                        && !needs_script_outputs(&clean)
                        && let Ok(start) =
                            continue_in_target(job, store, clean, cache.as_deref_mut(), Reuse::Same)
                    {
                        return Ok(start);
                    }
                }
            }
            return continue_in_target(job, store, manifest, cache, Reuse::Same);
        }
        match continue_in_target(job, store, manifest, cache.as_deref_mut(), Reuse::Same) {
            Ok(start) => return Ok(start),
            Err(why) => {
                if !matches!(store.entry(&key), Ok(None)) {
                    return Err(why);
                }
                miss = ContinuationMiss::new("left_to_cargo_evicted", "validation");
            }
        }
    }
    Err(miss)
}

fn needs_script_outputs(manifest: &Manifest) -> bool {
    manifest.inputs.iter().any(|i| {
        i.root == roots::TARGET && i.state.is_file() && Manifest::is_build_script_out_path(&i.path)
    })
}

/// Cargo may keep a script's products on an unchanged pass, or
/// while compiling a consumer. In the latter case we need either
/// a prior confirmation or a read of each exact, unchanged run marker.
enum ScriptConfirmation {
    Unchanged(Digest),
    FromPreviousBuild(Digest),
    ReadMarkers(Digest, Vec<(PathBuf, Stamp)>),
}

/// existing_script_paths has matched the probes against files their
/// script made, under Cargo's profile locks. A first confirmation while
/// compiling is only for regular files in the outer build. Directories,
/// nested profiles and replaced inputs still need an unchanged pass.
fn run_markers_to_check(
    manifest: &Manifest,
    existing: &[(usize, State)],
    target: &Path,
) -> Option<Vec<(PathBuf, Stamp)>> {
    let markers = script_run_markers(&manifest.outputs);
    let readers = script_readers(manifest);
    let mut runs = BTreeMap::new();
    for &(i, ref state) in existing {
        let input = &manifest.inputs[i];
        if *state != State::RequiresAbsence
            || input.root != roots::TARGET
            || readers[i] != 1
            || manifest.output_at(input.root, &input.path).is_none()
        {
            return None;
        }
        let profile = crate::target_lock::profile(&input.path)?;
        let (dir, name) = script_output_at(&input.path, profile)?;
        if name.components().count() != 1 {
            return None;
        }
        let marker = markers.get(dir.as_path())?.as_ref()?;
        runs.insert(&marker.path, marker);
    }
    runs.into_iter()
        .map(|(path, output)| {
            let index = manifest.outputs.binary_search(output).ok()?;
            manifest.ours.binary_search(&(index as u32)).ok()?;
            if output.encoding != Encoding::Raw || output.size != 16 {
                return None;
            }
            let path = target.join(path);
            let stamp = restored_file_stamp(&path, output)?;
            let (digest, observed, _) = crate::scan::digest_file(&path, &[]).ok()?;
            (digest == output.digest && observed == stamp).then_some((path, stamp))
        })
        .collect()
}

/// Cargo alone read the original file, which still has the same identity.
fn cargo_read_in_place(report: &Report, path: &Path) -> Option<Stamp> {
    let a = report.paths.get(path)?;
    let stamp = a.stamp?;
    (a.kind == Kind::File
        && a.own_read
        && a.read
        && !a.written
        && !a.removed
        && !a.tried_removal
        && !a.others
        && !a.stray
        && a.by.is_empty()
        && a.link.is_none()
        && a.links == 1
        && a.origin.is_none()
        && !report.cargo_links.contains(path)
        && fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && Stamp::of(&m) == stamp))
    .then_some(stamp)
}

fn cargo_kept_runs(report: &Report, markers: &[(PathBuf, Stamp)]) -> bool {
    !markers.is_empty()
        && markers
            .iter()
            .all(|(path, stamp)| cargo_read_in_place(report, path) == Some(*stamp))
}

/// A consumer can add a stat to the readlink probes of an ordinary
/// workspace directory, or vice versa. Both require the same directory
/// and permissions. Keep the distinction outside the workspace, where
/// a link probe can describe the route to a named tool directory.
fn same_script_input(a: &Input, b: &Input) -> bool {
    a == b
        || (a.root == roots::WORK
            && b.root == a.root
            && a.link.is_none()
            && b.link.is_none()
            && a.path.as_os_str() == b.path.as_os_str()
            && a.path
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
            && matches!((&a.state, &b.state), (State::Dir(None, x), State::Dir(None, y)) if x.mode == y.mode))
}

fn same_script_runs(before: &Manifest, after: &Manifest) -> bool {
    before.removed == after.removed
        && before.scripts.len() == after.scripts.len()
        && before.scripts.iter().zip(&after.scripts).all(|(old, new)| {
            before.outputs[old.program as usize] == after.outputs[new.program as usize]
                && old.inputs.len() == new.inputs.len()
                && old.inputs.iter().zip(&new.inputs).all(|(&i, &j)| {
                    same_script_input(&before.inputs[i as usize], &after.inputs[j as usize])
                })
                && old
                    .started
                    .iter()
                    .map(|&i| &before.outputs[i as usize])
                    .eq(new.started.iter().map(|&i| &after.outputs[i as usize]))
                && old
                    .outputs
                    .iter()
                    .map(|i| &before.outputs[*i as usize])
                    .eq(new.outputs.iter().map(|i| &after.outputs[*i as usize]))
        })
        && script_run_markers(&before.outputs) == script_run_markers(&after.outputs)
}

/// Bind an observed continuation to this checkout, target and exact set
/// of paths. The manifest alone describes a build from scratch.
fn script_paths_stamp(
    roots: &Roots,
    manifest: &Manifest,
    existing: &[(usize, State)],
) -> Option<Digest> {
    if existing.is_empty() {
        return None;
    }
    // A proof for inner profiles must come from a run with those
    // profiles locked and the calling script's parent probes checked.
    const NESTED_PATHS_EPOCH: &str = "jato applied nested script paths v2";
    let context = if existing
        .iter()
        .any(|(i, _)| crate::target_lock::profile(&manifest.inputs[*i].path).is_none())
    {
        NESTED_PATHS_EPOCH
    } else {
        "jato applied script paths v2"
    };
    let mut h = blake3::Hasher::new_derive_key(context);
    // A second Cargo can refresh .rustc_info.json after a wrapper
    // change. Let the observed Cargo see that change before we rely
    // on a live script run. This proof is local to the installation,
    // not part of the recipe for an empty target.
    let exe = crate::install_lock::executable().ok()?;
    let wrapper = Stamp::of(&fs::metadata(&exe).ok()?);
    field(&mut h, exe.as_os_str().as_bytes());
    h.update(&wrapper.dev.to_le_bytes());
    h.update(&wrapper.ino.to_le_bytes());
    h.update(&wrapper.size.to_le_bytes());
    h.update(&wrapper.mtime.to_le_bytes());
    // Not when its entry last changed: Cargo goes by the file's length
    // and the times it was made and written, and another name for the
    // file changes none of those. Jato gives its executable one itself.
    let mut paths: Vec<_> = existing
        .iter()
        .map(|(i, _)| manifest.inputs[*i].path.as_path())
        .collect();
    paths.sort_unstable();
    for path in [roots.path(roots::WORK)?, roots.path(roots::TARGET)?]
        .into_iter()
        .chain(paths)
    {
        let bytes = path.as_os_str().as_bytes();
        h.update(&(bytes.len() as u64).to_le_bytes());
        h.update(bytes);
    }
    if let Some(identity) = roots.link_identity() {
        h.update(&identity);
    }
    Some(*h.finalize().as_bytes())
}

/// Check nested profiles for a live continuation of this exact
/// command. Lock every inner profile with observed compilation fingerprints,
/// including host tools of a cross build. A busy or missing lock leaves
/// their freshness entirely to Cargo.
fn nested_script_locks(
    job: &Job,
    manifest: &Manifest,
    reuse: Reuse,
) -> std::result::Result<Option<crate::target_lock::NestedProfiles>, ContinuationMiss> {
    use crate::target_lock::{NestedProfiles, profile};
    if reuse == Reuse::Other
        || !manifest.inputs.iter().any(|i| {
            i.root == roots::TARGET
                && i.state == State::RequiresAbsence
                && profile(&i.path).is_none()
                && (reuse == Reuse::LiveScript
                    || i.path.components().any(|c| c.as_os_str() == "build"))
        })
    {
        return Ok(None);
    }
    let mut profiles = BTreeSet::new();
    for output in &manifest.outputs {
        if output.root == roots::TARGET
            && let Some((dir, _)) = cargo_dep_unit(&output.path)
            && profile(&output.path).is_none()
            && dir.components().count() > 2
        {
            profiles.insert(dir.to_owned());
            if profiles.len() > 32 {
                return Err(ContinuationMiss::new(
                    "left_to_cargo_locked",
                    "nested_limit",
                ));
            }
        }
    }
    if profiles.is_empty() {
        return Ok(None);
    }
    let target = job
        .roots
        .path(roots::TARGET)
        .ok_or_else(|| ContinuationMiss::new("left_to_cargo_other", "no_target"))?;
    NestedProfiles::lock(target, profiles)
        .map(Some)
        .map_err(|_| ContinuationMiss::new("left_to_cargo_locked", "nested_lock"))
}

/// A script can create the inner target before it starts Cargo. Its
/// original absence probes still matter on a restore. For the current
/// build only, check the ancestors of a locked profile against the
/// script's own compilation markers. Cargo will decide whether to
/// retain the script. All generated files must still verify in place.
fn existing_nested_roots(
    job: &Job,
    store: &mut Store,
    manifest: &mut Manifest,
    profiles: &crate::target_lock::NestedProfiles,
    existing: &mut Vec<(usize, State)>,
) {
    let Some(target) = job.roots.path(roots::TARGET) else {
        return;
    };
    // One representative per profile, even for thousands of crates.
    let mut marked = BTreeMap::new();
    for script in &manifest.scripts {
        for &id in &script.outputs {
            let out = &manifest.outputs[id as usize];
            if out.root == roots::TARGET
                && let Some((profile, _)) = cargo_dep_unit(&out.path)
                && profiles.contains(profile)
            {
                marked.entry(profile).or_insert((script, out));
            }
        }
    }
    // Say why a directory that was not there for the recorded build is
    // not taken for its script's: once for each, and for a few.
    let mut told: BTreeSet<PathBuf> = BTreeSet::new();
    let mut unknown = |dir: &Path, why: String| {
        if told.len() < 4 && told.insert(dir.to_path_buf()) {
            let line = format!(
                "{} is not known to be its build script's to make: {why}",
                target.join(dir).display()
            );
            job.explain(&line);
            log(job.name(), line);
        }
    };
    for (profile, (script, marker)) in marked {
        let mut verified = None;
        for dir in profile
            .ancestors()
            .skip(1)
            .take_while(|d| !d.as_os_str().is_empty())
        {
            let Ok(at) = manifest
                .inputs
                .binary_search_by(|i| (i.root, i.path.as_path()).cmp(&(roots::TARGET, dir)))
            else {
                continue;
            };
            let index = at as u32;
            let input = &manifest.inputs[at];
            if input.state != State::RequiresAbsence {
                continue;
            }
            let listed = |group: &Vec<u32>| group.binary_search(&index).is_ok();
            let why = if input.link.is_some() {
                Some("it was a link")
            } else if script.inputs.binary_search(&index).is_err() {
                Some("the script whose Cargo compiled below it did not look for it")
            } else if listed(&manifest.strays) {
                Some("a program outside any build script looked for it")
            } else if listed(&manifest.read) || listed(&manifest.cargos) || listed(&manifest.asked)
            {
                Some("Cargo looked for it")
            } else if manifest
                .scripts
                .iter()
                .filter(|s| s.inputs.binary_search(&index).is_ok())
                .nth(1)
                .is_some()
            {
                Some("a second build script looked for it")
            } else {
                None
            };
            if let Some(why) = why {
                unknown(dir, why.to_string());
                continue;
            }
            // An inner compiler can also have looked up a component
            // while resolving its output. No unrelated reader may
            // inherit the script's exception. Where the directory is
            // itself the target directory of the script's Cargo, what
            // that Cargo builds for the host is in a profile directly
            // below it, which reads like one of the outer Cargo's for
            // another machine and is locked with those.
            let below = |file: &Output| {
                file.root == roots::TARGET
                    && file.path.starts_with(dir)
                    && (file
                        .path
                        .ancestors()
                        .skip(1)
                        .any(|path| profiles.contains(path))
                        || crate::target_lock::profile(&file.path)
                            .is_some_and(|host| host.parent() == Some(dir)))
            };
            if let Some(part) = manifest.parts.iter().find(|part| {
                part.inputs.binary_search(&index).is_ok()
                    && (part.outputs.is_empty()
                        || !part
                            .outputs
                            .iter()
                            .all(|&i| below(&manifest.outputs[i as usize])))
            }) {
                let elsewhere = part
                    .outputs
                    .iter()
                    .map(|&i| &manifest.outputs[i as usize])
                    .find(|file| !below(file));
                unknown(
                    dir,
                    match elsewhere {
                        Some(file) => format!(
                            "a compiler that wrote {} looked for it",
                            job.roots
                                .join(file.root, &file.path)
                                .unwrap_or_else(|| file.path.clone())
                                .display()
                        ),
                        None => "a compiler that wrote nothing looked for it".to_string(),
                    },
                );
                continue;
            }
            let path = target.join(dir);
            if let Some(meta) = crate::target_cleanup::link_free_metadata(&path)
                && meta.is_dir()
                && *verified.get_or_insert_with(|| {
                    store.holds(marker, &target.join(&marker.path), &job.roots)
                })
            {
                existing.push((at, State::RequiresAbsence));
                manifest.inputs[at].state = State::directory(None, observe::file_mode(&meta));
            } else {
                unknown(
                    dir,
                    format!(
                        "{} is not as its Cargo left it",
                        target.join(&marker.path).display()
                    ),
                );
            }
        }
    }
}

/// Only the current Cargo run can confirm a directory that its script
/// created outside the target. Never recreate it on that basis. Include
/// the directory itself and all direct names, even those of outputs.
/// Files written there must also pass the normal checks on every output.
struct DirectoryChecks {
    directories: usize,
    entries: usize,
}

impl DirectoryChecks {
    fn new() -> Self {
        Self {
            directories: 8192,
            entries: 65536,
        }
    }

    fn witness(&mut self, path: &Path) -> Option<(Digest, u16)> {
        use std::os::unix::fs::MetadataExt;
        self.directories = self.directories.checked_sub(1)?;
        let before = crate::target_cleanup::link_free_metadata(path)?;
        if !before.is_dir() {
            return None;
        }
        let mut names = Vec::new();
        for entry in fs::read_dir(path).ok()? {
            self.entries = self.entries.checked_sub(1)?;
            let entry = entry.ok()?;
            let name = observe::ListedEntry::read(&entry, entry.file_name()).ok()?;
            if !matches!(name.kind, libc::DT_REG | libc::DT_DIR) {
                return None;
            }
            names.push(name);
        }
        let after = crate::target_cleanup::link_free_metadata(path)?;
        if observe::Stamp::of(&before) != observe::Stamp::of(&after) {
            return None;
        }
        let mut h = blake3::Hasher::new_derive_key("jato script directory v1");
        h.update(&before.dev().to_le_bytes());
        h.update(&before.ino().to_le_bytes());
        h.update(&before.mode().to_le_bytes());
        h.update(&observe::listing_digest(names));
        Some((*h.finalize().as_bytes(), observe::file_mode(&before)))
    }
}

fn created_directory_inputs(manifest: &Manifest) -> impl Iterator<Item = usize> + '_ {
    let mut readers = None;
    manifest
        .inputs
        .iter()
        .enumerate()
        .filter_map(move |(i, input)| {
            let index = i as u32;
            (input.root == roots::ABSOLUTE
                && input.link.is_none()
                && matches!(
                    input.state,
                    State::RequiresAbsence | State::CreatedDirectory(_)
                )
                && manifest.read.binary_search(&index).is_err()
                && manifest.cargos.binary_search(&index).is_err()
                && manifest.strays.binary_search(&index).is_err()
                && readers.get_or_insert_with(|| script_readers(manifest))[i] > 0)
                .then_some(i)
        })
}

/// Convert only a creation actually observed under a script. A failed
/// lookup followed by a directory from another process proves nothing.
fn record_created_directories(manifest: &mut Manifest, report: &Report) {
    let mut checks = DirectoryChecks::new();
    let mut found = Vec::new();
    for i in created_directory_inputs(manifest) {
        let input = &manifest.inputs[i];
        if input.state == State::RequiresAbsence
            && let Some(a) = report.paths.get(&input.path)
            && a.kind == Kind::Absent
            && a.wrote != 0
            && a.by.contains(&a.wrote)
            && a.created
            && a.written
            && a.exclusive_create
            && !a.appeared
            && !a.removed
            && !a.tried_removal
            && !a.stray
            && !a.own_read
            && !a.own_wrote
            && !a.executed
            && !a.read
            && !a.updated
            && a.link.is_none()
            && a.origin.is_none()
            && let Some((witness, _)) = checks.witness(&input.path)
        {
            found.push((i, witness));
        }
    }
    for (i, witness) in found {
        manifest.inputs[i].state = State::CreatedDirectory(witness);
    }
}

fn existing_created_directories(manifest: &mut Manifest, existing: &mut Vec<(usize, State)>) {
    let mut checks = DirectoryChecks::new();
    let mut verified = Vec::new();
    for i in created_directory_inputs(manifest) {
        let input = &manifest.inputs[i];
        if let State::CreatedDirectory(expected) = input.state
            && let Some((actual, mode)) = checks.witness(&input.path)
            && expected == actual
        {
            verified.push((i, mode));
        }
    }
    for (i, mode) in verified {
        let state = &mut manifest.inputs[i].state;
        existing.push((i, std::mem::replace(state, State::directory(None, mode))));
    }
}

fn has_live_script_inputs(manifest: &Manifest) -> bool {
    manifest.inputs.iter().any(|i| {
        matches!(i.state, State::CreatedDirectory(_))
            || i.root == roots::TARGET
                && (matches!(
                    i.state,
                    State::RequiresAbsence | State::SuppliedDirectory(_)
                ) || (matches!(i.state, State::File(_, _, 1))
                    && Manifest::is_build_script_out_path(&i.path)))
    })
}

/// Leave out compiler inputs and questions Cargo asked. The caller
/// checks reads and strays separately. A replacement requires one
/// reader. Several scripts can try to create the same directory and
/// each must keep that condition.
fn script_readers(manifest: &Manifest) -> Vec<u8> {
    let mut readers = vec![0u8; manifest.inputs.len()];
    for &i in manifest.scripts.iter().flat_map(|s| &s.inputs) {
        let n = &mut readers[i as usize];
        *n = n.saturating_add(1);
    }
    for &i in manifest
        .parts
        .iter()
        .flat_map(|p| &p.inputs)
        .chain(&manifest.asked)
    {
        readers[i as usize] = 0;
    }
    readers
}

/// Cargo can keep a script's previous run in this target. Its generated
/// headers and their parents can now exist, or the archive it replaced
/// can contain new bytes. Only consider paths that script made, with its
/// own run marker.
/// Callers recheck exact output contents and modes and put the original
/// conditions back before carrying the record forward. Never use this
/// exception to restore a build.
fn existing_script_paths(
    job: &Job,
    store: &mut Store,
    manifest: &mut Manifest,
    nested: Option<&crate::target_lock::NestedProfiles>,
    verify_all: Option<&crate::target_lock::CargoLocks>,
) -> Vec<(usize, State)> {
    use std::os::unix::fs::MetadataExt;
    let mut existing = Vec::new();
    let Some(target) = job.roots.path(roots::TARGET) else {
        return existing;
    };
    let mut checked = HashMap::new();
    let mut markers = None;
    let mut readers = None;
    for script in &manifest.scripts {
        let mut generated: Option<HashMap<&Path, Option<&Output>>> = None;
        let mut checked_parent = PathBuf::new();
        let mut verified_parent: Option<PathBuf> = None;
        for &index in &script.inputs {
            let input = &manifest.inputs[index as usize];
            let replaced = matches!(input.state, State::File(_, _, 1));
            if input.root != roots::TARGET
                || (!replaced
                    && !matches!(
                        input.state,
                        State::RequiresAbsence | State::SuppliedDirectory(_)
                    ))
                || input.link.is_some()
                || manifest.read.binary_search(&index).is_ok()
                || manifest.strays.binary_search(&index).is_ok()
            {
                continue;
            }
            // For the same script and exact parent, the run marker and
            // profile are the same. Only applied_build holds the locks
            // here and checks every output and parent before returning
            // either answer. Leave a sibling file to those checks. A
            // replacement, directory or unowned probe needs its own proof.
            if !replaced
                && let Some(ref parent) = verified_parent
                && input
                    .path
                    .parent()
                    .is_some_and(|dir| dir.as_os_str() == parent.as_os_str())
                && input.path.file_name().is_some()
                && matches!(
                    generated
                        .as_ref()
                        .and_then(|files| files.get(input.path.as_path())),
                    Some(Some(_))
                )
            {
                let state = &mut manifest.inputs[index as usize].state;
                existing.push((index as usize, std::mem::replace(state, State::Absent)));
                continue;
            }
            let (dir, inner) = if let Some(dir) = script_run_dir(&input.path) {
                (dir, false)
            } else if let Some(profiles) = nested
                && let Some(dir) = input.path.ancestors().skip(1).find_map(|p| {
                    let parent = p.parent()?;
                    if p.file_name()? == "build" && profiles.contains(parent) {
                        script_dir_at(&input.path, parent)
                    } else {
                        None
                    }
                })
            {
                (dir, true)
            } else {
                continue;
            };
            let Some(Some(marker)) = markers
                .get_or_insert_with(|| script_run_markers(&manifest.outputs))
                .get(dir.as_path())
            else {
                continue;
            };
            // Index each ancestor once. Many scripts generate whole
            // trees and would otherwise rescan every output per probe.
            let generated = generated.get_or_insert_with(|| {
                let mut generated = HashMap::new();
                for &i in &script.outputs {
                    let output = &manifest.outputs[i as usize];
                    if output.root == roots::TARGET {
                        generated.insert(output.path.as_path(), Some(output));
                        for dir in output.path.ancestors().skip(1) {
                            if generated.insert(dir, None).is_some() {
                                break;
                            }
                        }
                    }
                }
                generated
            });
            let Some(&file) = generated.get(input.path.as_path()) else {
                continue;
            };
            let path = target.join(&input.path);
            // The inner profiles are locked. As before, consecutive
            // files in the same inner directory need only check the
            // final component, without following it.
            let same_parent =
                inner && file.is_some() && path.parent() == Some(checked_parent.as_path());
            let meta = if same_parent {
                path.symlink_metadata().ok()
            } else {
                crate::target_cleanup::link_free_metadata(&path)
            };
            let Some(meta) = meta else { continue };
            if (!meta.is_file() && !meta.is_dir())
                || file.is_some() != meta.is_file()
                // The enclosing script can own both writes. When Cargo
                // started a tracked child script, Cargo owns its marker
                // and the child itself must belong to a locked profile.
                || (inner && !matches!(generated.get(marker.path.as_path()), Some(Some(_))) && !{
                    let program = &manifest.outputs[script.program as usize];
                    program.root == roots::TARGET && nested.is_some_and(|profiles| {
                        program.path.ancestors().skip(1).any(|p| {
                            p.file_name() == Some(OsStr::new("build"))
                                && p.parent().is_some_and(|dir| profiles.contains(dir))
                        })
                    })
                })
                || !*checked
                    .entry(&marker.path)
                    .or_insert_with(|| store.holds(marker, &target.join(&marker.path), &job.roots))
            {
                continue;
            }
            // Cargo can retain the result of the script that read
            // the old file only in the presence of its exact replacement.
            // Never transfer this exception to another reader or restore.
            if replaced
                && (inner
                    || !meta.is_file()
                    || meta.nlink() != 1
                    || readers.get_or_insert_with(|| script_readers(manifest))[index as usize] != 1
                    || !file.is_some_and(|o| store.holds(o, &path, &job.roots)))
            {
                continue;
            }
            if inner
                && meta.is_file()
                && !same_parent
                && let Some(parent) = path.parent()
            {
                checked_parent = parent.to_owned();
            }
            if verify_all.is_some() && meta.is_file() {
                verified_parent = input.path.parent().map(Path::to_owned);
            }
            // For a file, Absent accepts the manifest's own exact
            // output. The live check also requires every file on disk.
            let live = if let State::SuppliedDirectory(mode) = input.state {
                if !meta.is_dir() || observe::file_mode(&meta) != mode {
                    continue;
                }
                State::directory(Some(observe::listing_digest(Vec::new())), mode)
            } else if meta.is_dir() {
                State::directory(None, observe::file_mode(&meta))
            } else {
                State::Absent
            };
            let state = &mut manifest.inputs[index as usize].state;
            existing.push((index as usize, std::mem::replace(state, live)));
        }
    }
    existing
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Reuse {
    Same,
    Other,
    /// The same build, optionally with compiler-only edits.
    /// All scripts and their generated files must be intact.
    LiveScript,
}

/// For a different Cargo selection, borrow a recorded build only when every
/// retained output verifies and the differences belong solely to compilers.
/// An unselected stale compilation owes the new selection no outputs.
fn continue_in_target(
    job: &Job,
    store: &mut Store,
    mut manifest: Manifest,
    cache: Option<&mut LookupCache>,
    reuse: Reuse,
) -> std::result::Result<Start, ContinuationMiss> {
    let time = restore_time(&job.roots, cache.as_deref());
    let seen = cache
        .map(|c| std::mem::take(&mut c.seen))
        .unwrap_or_default();
    let mut here = Here::with_seen(
        &job.roots,
        &job.request.env,
        &job.path,
        job.facts.width,
        job.facts.ansi,
        seen,
    );
    continue_live_edit(job, store, &mut manifest, &mut here, reuse, time)
}

fn live_script_paths(
    job: &Job,
    store: &mut Store,
    manifest: &mut Manifest,
    nested: Option<&crate::target_lock::NestedProfiles>,
    reuse: Reuse,
    verify_all: Option<&crate::target_lock::CargoLocks>,
) -> Vec<(usize, State)> {
    let mut existing = existing_script_paths(job, store, manifest, nested, verify_all);
    if reuse != Reuse::Other
        && manifest
            .inputs
            .iter()
            .any(|i| matches!(i.state, State::CreatedDirectory(_)))
        && (reuse == Reuse::LiveScript
            || (!inherited_fingerprints(manifest)
                && manifest
                    .verified_key
                    .is_some_and(|key| current_script_candidate(job, &job.recipe(), &key))))
    {
        existing_created_directories(manifest, &mut existing);
    }
    if reuse == Reuse::LiveScript
        && let Some(profiles) = nested
    {
        existing_nested_roots(job, store, manifest, profiles, &mut existing);
    }
    existing
}

/// A failed attempt to keep a script's outputs must leave its original
/// script inputs in force for the normal restore and the next candidate.
fn continue_live_edit(
    job: &Job,
    store: &mut Store,
    manifest: &mut Manifest,
    here: &mut Here<'_>,
    reuse: Reuse,
    time: Option<libc::timespec>,
) -> std::result::Result<Start, ContinuationMiss> {
    let nested = nested_script_locks(job, manifest, reuse)?;
    let mut existing = live_script_paths(job, store, manifest, nested.as_ref(), reuse, None);
    if reuse == Reuse::LiveScript && existing.is_empty() {
        return Err(ContinuationMiss::new(
            "left_to_cargo_no_script_probe",
            "script_probe",
        ));
    }
    // A script that runs again finds the directories it made for a Cargo
    // of its own. They are known to be its doing as in the live check, by
    // what that Cargo compiled below them under its locks, and they count
    // only where a script does run again: see `continue_checked`.
    let proven = existing.len();
    let inner = if reuse == Reuse::Same && nested.is_none() {
        nested_script_locks(job, manifest, Reuse::LiveScript)
            .ok()
            .flatten()
    } else {
        None
    };
    if reuse == Reuse::Same
        && let Some(profiles) = nested.as_ref().or(inner.as_ref())
    {
        existing_nested_roots(job, store, manifest, profiles, &mut existing);
    }
    let result = continue_checked(
        job,
        store,
        manifest,
        here,
        reuse,
        (&mut existing, proven),
        time,
    );
    if result.is_err() {
        for (i, original) in existing {
            manifest.inputs[i].state = original;
        }
    }
    result
}

/// Cargo keeps a build script's transcript beside OUT_DIR. These
/// names are diagnostic labels only, never evidence of ownership.
fn script_transcript(path: &Path) -> Option<&'static str> {
    let dir = path.parent()?;
    let modern = dir.ends_with("run");
    if modern {
        let unit = dir.parent()?;
        if !is_hex16(unit.file_name()?.to_str()?) || !unit.parent()?.parent()?.ends_with("build") {
            return None;
        }
    } else if !dir.parent()?.ends_with("build") || !strip_cargo_hash(dir.file_name()?.to_str()?).1 {
        return None;
    }
    match (modern, path.file_name()?.to_str()?) {
        (true, "stdout") | (false, "output") => Some("script_stdout"),
        (_, "stderr") => Some("script_stderr"),
        (_, "root-output") => Some("script_root"),
        (_, "invoked.timestamp") => Some("script_timestamp"),
        _ => None,
    }
}

/// The directory of the unit whose transcript this is: where Cargo ran a
/// build script, with what the script wrote for the crate below it.
fn script_unit_dir(path: &Path) -> Option<&Path> {
    script_transcript(path)?;
    let dir = path.parent()?;
    if dir.ends_with("run") {
        dir.parent()
    } else {
        Some(dir)
    }
}

fn in_fingerprint_dir(path: &Path) -> bool {
    path.parent().is_some_and(|dir| {
        dir.ends_with("fingerprint")
            || dir
                .parent()
                .is_some_and(|parent| parent.ends_with(".fingerprint"))
    })
}

/// Only fixed labels are safe to keep in aggregate traces. Attribute the
/// actual failed check, even when another build replaces the file later.
fn output_mismatch_fields(manifest: &Manifest, failure: crate::cas::OutputMismatch) -> String {
    let change = failure.change;
    let Some(index) = failure.index else {
        return format!(" output_change={change}");
    };
    let out = &manifest.outputs[index];
    let root = crate::manifest::root_name(out.root);
    let kind = if out.root == roots::TARGET && out.path == Path::new(".rustc_info.json") {
        "rustc_info"
    } else if cargo_dep_marker(&out.path) {
        "dep_marker"
    } else if out.root == roots::TARGET
        && manifest.ours.contains(&(index as u32))
        && let Some(kind) = script_transcript(&out.path)
    {
        kind
    } else if in_fingerprint_dir(&out.path) {
        "fingerprint"
    } else {
        match crate::manifest::path_kind(&out.path) {
            "other" if out.mode & 0o111 != 0 => "executable",
            other => other,
        }
    };
    let index = index as u32;
    let producer = if let Some(part) = manifest
        .parts
        .iter()
        .position(|part| part.outputs.contains(&index))
    {
        if manifest.theirs.binary_search(&(part as u32)).is_ok() {
            "compiler output_borrowed=true"
        } else {
            "compiler output_borrowed=false"
        }
    } else if manifest
        .scripts
        .iter()
        .any(|script| script.outputs.contains(&index))
    {
        "script"
    } else if manifest.ours.contains(&index) {
        "cargo"
    } else {
        "other"
    };
    format!(
        " output_root={root} output_kind={kind} output_change={change} output_producer={producer}"
    )
}

fn continuation_input(input: &Input) -> String {
    let root = crate::manifest::root_name(input.root);
    let kind = crate::manifest::path_kind(&input.path);
    let state = state_label(&input.state);
    format!(" input_root={root} input_kind={kind} recorded={state}")
}

/// The ordinary lookup reports the first difference, even if the
/// following check verified that very probe against the live target.
/// Describe what actually stopped that check without printing names.
fn live_script_mismatch(
    job: &Job,
    stage: &str,
    probes: usize,
    differences: Option<usize>,
    input: Option<&Input>,
) {
    use std::fmt::Write;
    let mut line = format!("live script validation failed stage={stage} candidate_paths={probes}");
    if let Some(count) = differences {
        let _ = write!(line, " differences={count}");
    }
    if let Some(input) = input {
        line.push_str(&continuation_input(input));
    }
    job.explain(&line);
    log(job.name(), line);
}

/// In Cargo's per-package layout, the compiler products and the
/// transcripts Cargo keeps for a package are in separate unit directories.
/// This is only a grouping for timestamps of already verified outputs.
#[cfg(target_os = "linux")]
fn product_package<'a>(file: &'a Path, subdir: &str) -> Option<&'a Path> {
    let dir = file.parent()?;
    if dir.file_name()? != subdir {
        return None;
    }
    let unit = dir.parent()?;
    let package = unit.parent()?;
    let build = package.parent()?;
    (unit_hash(unit.file_name()?.as_bytes())
        && build.ends_with("build")
        && crate::target_lock::profile(file) == Some(build.parent()?)
        && file
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_))))
    .then_some(package)
}

/// A second command can have made a dependency again byte for byte.
/// Cargo compares its time with the time of the library built from it.
/// Under the profile locks, give verified readers that are now older
/// the latest such dependency time. A script's compiler and the output
/// Cargo kept from running it must agree too. Cargo can pass that output
/// to another script without either script opening a file of the other.
///
/// Never use a time to decide what to keep. Every input and retained
/// output has already passed the ordinary checks. Leave Cargo its own
/// decision wherever we cannot safely advance a file.
#[cfg(target_os = "linux")]
fn advance_products(
    job: &Job,
    store: &mut Store,
    manifest: &Manifest,
    cleanup: &crate::target_cleanup::Target<'_>,
    leave: &[bool],
    differences: &[Difference],
    before: libc::timespec,
) -> usize {
    use std::os::unix::fs::MetadataExt;
    use std::time::UNIX_EPOCH;

    let Some(target) = job.roots.path(roots::TARGET) else {
        return 0;
    };
    let limit = before.tv_sec * 1_000_000_000 + before.tv_nsec;
    let mut stamps = vec![None; manifest.outputs.len()];
    let mut readers = vec![Vec::new(); stamps.len()];
    let mut packages = HashMap::<&Path, Vec<u32>>::new();
    let programs: HashSet<_> = manifest.scripts.iter().map(|s| s.program).collect();
    let mut include = |at: u32, transcript: bool| {
        let i = at as usize;
        let out = &manifest.outputs[i];
        if leave[i] || out.root != roots::TARGET {
            return;
        }
        let Some(package) = product_package(&out.path, if transcript { "run" } else { "out" })
        else {
            return;
        };
        if transcript {
            if !out.path.ends_with("stdout") {
                return;
            }
        } else if !programs.contains(&at)
            && !matches!(
                out.path.extension().and_then(OsStr::to_str),
                Some("rlib" | "rmeta" | "so")
            )
        {
            return;
        }
        let Ok(meta) = target.join(&out.path).symlink_metadata() else {
            return;
        };
        let stamp = Stamp::of(&meta);
        if meta.is_file() && (1..=limit).contains(&stamp.mtime) {
            stamps[i] = Some(stamp);
            packages.entry(package).or_default().push(at);
        }
    };
    for (i, part) in manifest.parts.iter().enumerate() {
        if part.outputs.iter().any(|&at| leave[at as usize]) {
            continue;
        }
        for &at in &part.reads {
            readers[at as usize].push(i);
        }
        for &at in &part.outputs {
            include(at, false);
        }
    }
    for &at in &manifest.ours {
        include(at, true);
    }

    let mut pending = Vec::new();
    let mut queued = vec![false; manifest.parts.len()];
    let mut moment = 0;
    let mtime = |&at: &u32| stamps[at as usize].map(|stamp| stamp.mtime);
    for (i, part) in manifest.parts.iter().enumerate() {
        if let Some(latest) = part.reads.iter().filter_map(mtime).max()
            && part.outputs.iter().filter_map(mtime).any(|t| t < latest)
        {
            moment = moment.max(latest);
            queued[i] = true;
            pending.extend_from_slice(&part.outputs);
        }
    }
    // Cargo may have asked about a changed file on a script's behalf.
    // Do not let a transcript overtake it, even for a backdated edit.
    if moment == 0
        || differences.iter().any(|d| {
            let input = &manifest.inputs[d.input as usize];
            job.roots
                .join(input.root, &input.path)
                .and_then(|p| p.metadata().ok())
                .is_none_or(|meta| !meta.is_file() || Stamp::of(&meta).mtime <= moment)
        })
    {
        return 0;
    }

    let time = UNIX_EPOCH + Duration::from_nanos(moment as u64);
    let mut count = 0;
    while let Some(at) = pending.pop() {
        let i = at as usize;
        let Some(stamp) = stamps[i].take() else {
            continue;
        };
        if stamp.mtime >= moment {
            continue;
        }
        let out = &manifest.outputs[i];
        let path = target.join(&out.path);
        let Ok(file) = cleanup.open_predecessor(&path) else {
            continue;
        };
        // Recheck the descriptor after checking the path. It must still
        // point to the verified file and have no other name.
        if !store.holds(out, &path, &job.roots)
            || !file
                .metadata()
                .is_ok_and(|meta| meta.is_file() && meta.nlink() == 1 && Stamp::of(&meta) == stamp)
            || file.set_modified(time).is_err()
        {
            continue;
        }
        count += 1;
        if programs.contains(&at)
            && let Some(package) = product_package(&out.path, "out")
            && let Some(files) = packages.remove(package)
        {
            pending.extend(files);
        }
        for reader in readers[i].drain(..) {
            if !std::mem::replace(&mut queued[reader], true) {
                pending.extend_from_slice(&manifest.parts[reader].outputs);
            }
        }
    }
    count
}

fn continue_checked(
    job: &Job,
    store: &mut Store,
    manifest: &mut Manifest,
    here: &mut Here<'_>,
    reuse: Reuse,
    (existing, proven): (&mut Vec<(usize, State)>, usize),
    _time: Option<libc::timespec>,
) -> std::result::Result<Start, ContinuationMiss> {
    let other = reuse == Reuse::Other;
    let Some(target) = job.roots.path(roots::TARGET) else {
        return Err(ContinuationMiss::new("left_to_cargo_other", "no_target"));
    };
    if manifest.parts.is_empty() {
        return Err(ContinuationMiss::new("left_to_cargo_no_parts", "parts"));
    }
    let begun = Instant::now();
    let mut timing = RecordMetrics::new("inputs", begun, true);
    store.begin_read();
    let elsewhere = manifest.placed(&job.roots).err();
    if elsewhere.is_some() && manifest.pinned.is_empty() {
        store.end_read();
        return Err(ContinuationMiss::new("left_to_cargo_pinned", "placement"));
    }
    let differences = match manifest.differences_with_seen(here, store, MOST, false) {
        Ok(d) => d,
        Err(why) => {
            if reuse == Reuse::LiveScript {
                live_script_mismatch(job, "comparison", existing.len(), None, None);
            }
            store.end_read();
            return Err(
                ContinuationMiss::new("left_to_cargo_non_compiler", "comparison")
                    .with_fields(format!(" check={}", why.check)),
            );
        }
    };
    timing.next("selection");
    let live = reuse == Reuse::Same && !inherited_fingerprints(manifest);
    let told = if other {
        told_alike(job, manifest)
    } else {
        Vec::new()
    };
    let mut stale = match manifest.stale_told(&differences, elsewhere.is_some(), other, live, &told)
    {
        Ok(s) => s,
        Err((at, why)) => {
            let input = &manifest.inputs[at as usize];
            if reuse == Reuse::LiveScript {
                live_script_mismatch(
                    job,
                    "selection",
                    existing.len(),
                    Some(differences.len()),
                    Some(input),
                );
            }
            store.end_read();
            return Err(
                ContinuationMiss::new("left_to_cargo_non_compiler", "selection").with_fields(
                    format!(
                        " check={} differences={}{}",
                        why.check,
                        differences.len(),
                        continuation_input(input)
                    ),
                ),
            );
        }
    };
    let Stale {
        scripts, replanned, ..
    } = &stale;
    if !manifest.removals_hold(&job.roots) {
        if reuse == Reuse::LiveScript {
            live_script_mismatch(
                job,
                "removals",
                existing.len(),
                Some(differences.len()),
                None,
            );
        }
        store.end_read();
        return Err(ContinuationMiss::new("left_to_cargo_diverged", "removals"));
    }
    if reuse != Reuse::Same
        && (elsewhere.is_some()
            || !replanned.is_empty()
            || scripts.iter().any(|s| *s)
            || (other && differences.is_empty() && !stale.again.contains(&true)))
    {
        let (stage, at) = if elsewhere.is_some() {
            ("placement", None)
        } else if let Some(&at) = replanned.first() {
            ("cargo", Some(at))
        } else if scripts.contains(&true) {
            ("script", stale.causes.first_script_input)
        } else {
            ("other_selection", None)
        };
        if reuse == Reuse::LiveScript {
            let input = at.map(|i| &manifest.inputs[i as usize]);
            live_script_mismatch(job, stage, existing.len(), Some(differences.len()), input);
        }
        store.end_read();
        return Err(ContinuationMiss::new("left_to_cargo_non_compiler", stage));
    }
    // Another command may have made since the edit what this record
    // holds stale: a test the library that a build is about to ask for.
    // Going on from this record would take that away to have it made
    // again. Go on from the other command's build instead where that
    // leaves less to make, by the count a start from the cache goes by.
    if !other
        && !differences.is_empty()
        && elsewhere.is_none()
        && replanned.is_empty()
        && !scripts.contains(&true)
        && stale.again.contains(&true)
        && env::var_os("JATO_SAME_SELECTION").is_none_or(|v| v != "0")
    {
        // Once for a command: a second record of its own that it tries
        // would be weighed against the same builds.
        static LOOKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        let recipe = job.recipe();
        let newest = builds_here(&job.roots).pop();
        if newest.is_some_and(|(theirs, _)| theirs != recipe)
            && !LOOKED.swap(true, std::sync::atomic::Ordering::Relaxed)
            && let Some(start) = rest_on_over_stale(
                job,
                store,
                &recipe,
                manifest,
                &stale.again,
                here,
                begun,
                Instead::InPlace,
            )
        {
            store.end_read();
            return Ok(start);
        }
    }
    if other
        && manifest.outputs.iter().any(|output| {
            output.root == roots::TARGET
                && output
                    .path
                    .components()
                    .any(|c| !matches!(c, std::path::Component::Normal(_)))
        })
    {
        store.end_read();
        return Err(ContinuationMiss::new("left_to_cargo_other", "output_path"));
    }
    if !replanned.is_empty() && manifest.replans >= REPLANS {
        store.end_read();
        return Err(
            ContinuationMiss::new("left_to_cargo_non_compiler", "replan_limit")
                .with_fields(continuation_input(&manifest.inputs[replanned[0] as usize])),
        );
    }
    let mut outputs = omissions(
        manifest,
        &stale.again,
        scripts,
        !replanned.is_empty(),
        &stale.light,
    );
    let shared_run = reuse == Reuse::LiveScript && job.mixed_target.is_some();
    if (reuse != Reuse::Same && !outputs.compilers_only(manifest))
        || (shared_run && (!differences.is_empty() || outputs.leave.contains(&true)))
    {
        if reuse == Reuse::LiveScript {
            live_script_mismatch(
                job,
                "outputs",
                existing.len(),
                Some(differences.len()),
                None,
            );
        }
        store.end_read();
        return Err(ContinuationMiss::new(
            "left_to_cargo_non_compiler",
            "omissions",
        ));
    }
    // What follows `proven` are directories taken as they are for the
    // script that made them, if that script runs again. Where one script
    // runs again, another that does not and keeps everything it wrote has
    // its directory as it has where no script runs at all: every file it
    // wrote is checked in its place below. For any other the recorded
    // absence stands, and the build is checked as it was before those
    // directories were looked at.
    if existing.len() > proven {
        let roots: Vec<(usize, State)> = existing.drain(proven..).collect();
        let stays = |script: &Script| {
            !outputs.rerun.is_empty()
                && !outputs.rerun.contains(&script.program)
                && !outputs.leave[script.program as usize]
                && script.outputs.iter().all(|&at| !outputs.leave[at as usize])
        };
        for (i, original) in roots {
            let index = i as u32;
            if manifest.scripts.iter().any(|script| {
                script.inputs.binary_search(&index).is_ok()
                    && (outputs.rerun.contains(&script.program) || stays(script))
            }) {
                existing.push((i, original));
            } else {
                manifest.inputs[i].state = original;
            }
        }
    }
    let existing = &existing[..];
    timing.next("profile_lock");
    let cargo_locks = match crate::target_lock::Profiles::manifest(manifest).lock(target) {
        Ok(locks) => locks,
        Err(_) => {
            store.end_read();
            return Err(ContinuationMiss::new(
                "left_to_cargo_locked",
                "profile_lock",
            ));
        }
    };
    timing.next("target_inputs");
    if (reuse == Reuse::LiveScript
        || existing
            .iter()
            .any(|(i, _)| crate::target_lock::profile(&manifest.inputs[*i].path).is_none()))
        && !manifest.target_outputs_avoid_symlinks(target)
    {
        if reuse == Reuse::LiveScript {
            live_script_mismatch(job, "paths", existing.len(), Some(differences.len()), None);
        }
        store.end_read();
        return Err(ContinuationMiss::new("left_to_cargo_diverged", "paths"));
    }
    let mut live_tests = keep_live_tests(manifest, target, &mut outputs.leave);
    let target_check = manifest.check_target(&job.roots, store, Some(&outputs.leave), true);
    let inputs_hold = target_check.is_ok();
    timing.next("check_outputs");
    // Do not restore over a generated file the script originally saw
    // missing. In an otherwise verified live build, let Cargo remake a
    // few missing compiler files or dep markers. Bound the graph walks
    // when the target is empty or has been substantially pruned.
    const MAX_GAPS: usize = 16;
    let mut missing = Vec::new();
    let mut replaced = Vec::new();
    // Another command can have compiled a shared library differently.
    // Only try to remake it for this same command, with no replanning
    // and no script to run. A different mode, type or link still fails.
    let repair = !other
        && job.mixed_target.is_none()
        && elsewhere.is_none()
        && replanned.is_empty()
        && outputs.compilers_only(manifest);
    let live_script = reuse == Reuse::LiveScript && !shared_run;
    let (mut mismatch, hashed) = if !inputs_hold {
        (None, 0)
    } else if live_script || repair {
        let compilers = repair.then(|| compiler_files(manifest));
        let pending = std::sync::Mutex::new((&mut missing, &mut replaced));
        store.check_outputs(
            &manifest.outputs,
            &outputs.leave,
            &job.roots,
            |index, change| {
                let mut lists = pending.lock().unwrap();
                if lists.0.len() + lists.1.len() >= MAX_GAPS {
                    return false;
                }
                match change {
                    "missing" if live_script => lists.0.push(index),
                    "contents" | "size" if compilers.as_ref().is_some_and(|files| files[index]) => {
                        lists.1.push((index, change))
                    }
                    _ => return false,
                }
                true
            },
        )
    } else {
        store.holds_all_parallel(&manifest.outputs, &outputs.leave, &job.roots)
    };
    // After a compiler-only edit Cargo is going to run. Leave the
    // current cache in place and let Cargo decide whether to update it.
    // No script or compiler may depend on either version. Other changed
    // files must already be due to be remade by this selection.
    // What a build script left here is checked as it is without this:
    // the cache is Cargo's alone, and Clippy has it written anew every
    // time it follows another command. A build that goes on that way
    // confirms no script's files for a later launch.
    let mut active = None;
    if let Some(failure) = mismatch
        && reuse != Reuse::Other
        && elsewhere.is_none()
        && !differences.is_empty()
        && replanned.is_empty()
        && missing.is_empty()
        && replaced.is_empty()
        && outputs.compilers_only(manifest)
        && let Some(verified) =
            active_compiler_cache(job, store, manifest, failure, &outputs.leave, &cargo_locks)
    {
        active = Some((verified.index, verified.current));
        mismatch = None;
    }
    if let Some(failure) = mismatch
        && !existing.is_empty()
        && !other
        && elsewhere.is_none()
        && differences.is_empty()
        && missing.is_empty()
        && replaced.is_empty()
        && !outputs.leave.iter().any(|&skip| skip)
        && let Some((bytes, _)) = switch_compiler_cache(job, store, manifest, failure, &cargo_locks)
    {
        store.count("restored_bytes", bytes);
        mismatch = None;
    }
    if mismatch.is_none() && (!missing.is_empty() || !replaced.is_empty()) {
        missing.sort_unstable();
        replaced.sort_unstable();
        let first = |index, change| crate::cas::OutputMismatch {
            index: Some(index),
            change,
        };
        let gap = missing
            .first()
            .map(|&i| ("missing", missing.len(), first(i, "missing")));
        let different = replaced
            .first()
            .map(|&(i, change)| ("replaced", replaced.len(), first(i, change)));
        let retry = leave_incomplete(manifest, &stale, &missing, &replaced).and_then(
            |(next, mut retry)| {
                let tests = keep_live_tests(manifest, target, &mut retry.leave);
                // These locks cover the files already checked. The new
                // plan may only remove files from that verified set.
                outputs
                    .leave
                    .iter()
                    .zip(&retry.leave)
                    .all(|(old, new)| !*old || *new)
                    .then_some((next, retry, tests))
            },
        );
        if let Some((next, retry, tests)) = retry {
            for (kind, count, failure) in gap.into_iter().chain(different) {
                let line = format!(
                    "rechecking in-place with {kind} outputs {kind}_outputs={count}{}",
                    output_mismatch_fields(manifest, failure)
                );
                job.explain(&line);
                log(job.name(), line);
            }
            live_tests = tests;
            outputs = retry;
            stale = next;
        } else {
            mismatch = gap.or(different).map(|(_, _, failure)| failure);
        }
    }
    let Stale {
        again,
        replanned,
        causes,
        light,
        ..
    } = stale;
    let count = again.iter().filter(|a| **a).count();
    let Omissions {
        leave,
        mut owed,
        rerun,
    } = outputs;
    let applied_paths = if !other && differences.is_empty() && !leave.iter().any(|&skip| skip) {
        script_paths_stamp(&job.roots, manifest, existing).map(ScriptConfirmation::Unchanged)
    } else if !other
        && active.is_none()
        && !existing.is_empty()
        && !differences.is_empty()
        && replanned.is_empty()
        && rerun.is_empty()
        && elsewhere.is_none()
        && inputs_hold
        && mismatch.is_none()
        && let Some(key) = manifest.verified_key
        && current_script_candidate(job, &job.recipe(), &key)
    {
        match crate::direct_exec::applied_paths(store, manifest) {
            Some(stamp) if Some(stamp) == script_paths_stamp(&job.roots, manifest, existing) => {
                Some(ScriptConfirmation::FromPreviousBuild(stamp))
            }
            None if !inherited_fingerprints(manifest) => {
                run_markers_to_check(manifest, existing, target).and_then(|paths| {
                    let stamp = script_paths_stamp(&job.roots, manifest, existing)?;
                    Some(ScriptConfirmation::ReadMarkers(stamp, paths))
                })
            }
            _ => None,
        }
    } else {
        None
    };
    // If Cargo must run the script again, its earlier probe may now
    // succeed. Removing that path would change what Cargo sees in this
    // live target. Leave it as a new input, never a retained output.
    let mut probed = HashSet::new();
    for (i, original) in existing {
        let input = &mut manifest.inputs[*i];
        input.state = original.clone();
        if !rerun.is_empty() && input.root == roots::TARGET {
            probed.insert(target.join(&input.path));
        }
    }
    if !rerun.is_empty() {
        // After a second run the script may now have observed the
        // directory itself, rather than a failed lookup. Emptying it
        // still must not turn a later mkdir into a successful creation.
        for input in &manifest.inputs {
            if matches!(input.state, State::Dir(..)) && input.script_condition() {
                probed.insert(target.join(&input.path));
            }
        }
    }
    timing.next("cleanup");
    if !inputs_hold || mismatch.is_some() {
        let (stage, fields) = match target_check {
            Err(input) => ("target_inputs", format!(" {input}")),
            Ok(()) => (
                "outputs",
                mismatch
                    .map(|failure| output_mismatch_fields(manifest, failure))
                    .unwrap_or_default(),
            ),
        };
        let line = format!(
            "in-place validation failed target_inputs_match={inputs_hold} output_hashed_bytes={hashed}{}{fields}",
            timing.fields
        );
        // Say which file of the target directory it was: the line above
        // names none, and this is what keeps one recorded build from
        // going on here. Another may still do so.
        if let Err(input) = &target_check
            && let Some(found) = input.input(manifest)
            && let Some(path) = job.roots.join(found.root, &found.path)
        {
            let named = if found.state.absent() {
                // Whose file it is and who looked for it decide what can
                // be done about it, and the path alone says neither.
                let whose = if manifest.output_at(found.root, &found.path).is_some() {
                    "the build later wrote it"
                } else {
                    "the build recorded no output there"
                };
                format!(
                    "one recorded build cannot go on in this target: {} was not there for it ({} looked for it and {whose})",
                    path.display(),
                    looked_for(manifest, &job.roots, input.position())
                )
            } else {
                format!(
                    "one recorded build cannot go on in this target: {} is not as it found it",
                    path.display()
                )
            };
            job.explain(&named);
            log(job.name(), named);
        }
        let decline = |reason| ContinuationMiss::new(reason, stage).with_fields(format!(" {line}"));
        if reuse == Reuse::LiveScript {
            job.explain(&line);
            log(job.name(), &line);
            store.end_read();
            return Err(decline("left_to_cargo_diverged"));
        }
        if !manifest.scripts.is_empty() && !manifest.target_outputs_avoid_symlinks(target) {
            store.end_read();
            return Err(decline("left_to_cargo_other"));
        }
        if elsewhere.is_none() {
            recheck_incomplete_scripts(job, store, manifest, target, None);
        }
        store.end_read();
        return Err(decline("left_to_cargo_diverged"));
    }
    let cost_ms = 0u64;
    store.end_read();
    // Unlink stale outputs inside TARGET (leaving rustc's `incremental/` dir
    // completely intact so edits compile incrementally at full speed) so Cargo
    // is guaranteed to recompile hidden inputs and rerun stale build scripts.
    let Ok(cleanup) = crate::target_cleanup::Target::open(target) else {
        return Err(ContinuationMiss::new("left_to_cargo_other", "cleanup_open"));
    };
    let mut preserved_programs = manifest.existing_borrowed_programs(&job.roots, other);
    preserved_programs.extend(live_tests);
    let script_inputs = manifest.script_rerun_inputs(&leave);
    let marks: HashSet<usize> = manifest.inner_marks().iter().map(|(at, _)| *at).collect();
    let mut emptied: BTreeSet<PathBuf> = BTreeSet::new();
    for (at, (output, left)) in manifest.outputs.iter().zip(&leave).enumerate() {
        if *left
            && !script_inputs.contains(&at)
            && !preserved_programs.contains(&at)
            && output.root == roots::TARGET
            && let Some(path) = job.roots.join(output.root, &output.path)
        {
            if probed.contains(&path)
                || crate::split_debug::unit_name(&output.path).is_some()
                || marks.contains(&at)
            {
                continue;
            }
            match cleanup.remove_file(&path) {
                Ok(()) => (),
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => {
                    return Err(ContinuationMiss::new(
                        "left_to_cargo_other",
                        "cleanup_remove",
                    ));
                }
            }
            cleanup.note_parents(&path, &mut emptied);
        }
    }
    // What a Cargo of a script's own keeps of a build script it ran, the
    // lines that script printed, it reads before it runs the script again
    // and then writes anew. Where the lines differ the file is no output
    // of the record: nothing says what the old ones were read for, and
    // it stayed where it was. It is what that script's run left all the
    // same, and the unit it is about goes with everything else the run
    // wrote. Found there once more it would be read and written anew,
    // and the next record would say the same of it, for as long as a
    // script prints what its compilers said in the order they finished.
    for script in &manifest.scripts {
        if !rerun.contains(&script.program) {
            continue;
        }
        for &index in &script.inputs {
            let input = &manifest.inputs[index as usize];
            if input.root == roots::TARGET
                && input.state == State::Replaced
                && input.link.is_none()
                && script_transcript(&input.path).is_some()
                && let Some(path) = job.roots.join(input.root, &input.path)
                && !probed.contains(&path)
            {
                match cleanup.remove_file(&path) {
                    Ok(()) => cleanup.note_parents(&path, &mut emptied),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                    Err(_) => {
                        return Err(ContinuationMiss::new(
                            "left_to_cargo_other",
                            "cleanup_remove",
                        ));
                    }
                }
            }
        }
    }
    for directory in emptied.iter().rev() {
        // A different Cargo selection may never request this compiler.
        // Removing its files forces the primary-package check, but taking
        // away an output directory it observed by absolute name would also
        // break its diagnostic plan. Keep just the existing directory.
        if other
            && manifest
                .origin_targets
                .get(directory)
                .is_some_and(|root| root == target)
        {
            continue;
        }
        if !probed.contains(directory) {
            let _ = cleanup.remove_dir(directory);
        }
    }
    #[cfg(target_os = "linux")]
    if !replaced.is_empty()
        && !differences.is_empty()
        && !inherited_fingerprints(manifest)
        && let Some(time) = _time
        && let Some(key) = manifest.verified_key
        && current_script_candidate(job, &job.recipe(), &key)
    {
        timing.next("alignment");
        let aligned = advance_products(job, store, manifest, &cleanup, &leave, &differences, time);
        if aligned > 0 {
            let line = format!("aligned verified dependency times outputs={aligned}");
            job.explain(&line);
            log(job.name(), line);
        }
    }
    let now = manifest.current_probes(&differences);
    timing.next("plans");
    store.count("build_continued", 1);
    #[cfg(target_os = "linux")]
    crate::diag::adopt_plans_after_whole_build_restore(job, store, manifest, Some(&leave));
    if !replanned.is_empty() {
        store.count("build_replanned", 1);
    }
    timing.next("done");
    let line = if reuse == Reuse::LiveScript
        && differences.is_empty()
        && !leave.iter().any(|skip| *skip)
    {
        format!(
            "verified the current build in {} ms, leaving its generated files for Cargo",
            begun.elapsed().as_millis()
        )
    } else {
        format!(
            "continuing in-place from recorded build in {} ms: {count} of its {} compilations to make again, outputs={} output_hashed_bytes={hashed}{}",
            begun.elapsed().as_millis(),
            manifest.parts.len(),
            manifest.outputs.len(),
            timing.fields,
        )
    };
    job.explain(&line);
    log(job.name(), line);
    if let Some(line) = causes.explain(manifest, count) {
        job.explain(&line);
        log(job.name(), line);
    }
    if other {
        owed.fill(false);
    }
    if let Some((index, current)) = active {
        // This starting point combines two records. It cannot authorize
        // a direct launch bound to the original record.
        manifest.verified_key = None;
        manifest.outputs[index] = current;
        log(
            job.name(),
            "verified the active Cargo compiler cache after an edit",
        );
    }
    Ok(Start {
        preserved_programs,
        placed: leave.iter().map(|left| !left).collect(),
        owed,
        other,
        prune_unused: other,
        manifest: std::mem::take(manifest),
        again,
        now,
        replanned,
        rerun,
        light,
        in_place: true,
        found_all: true,
        applied_paths,
        cost_ms,
    })
}

/// The time to give the files of a build that is put back: the latest
/// that anything written from now on is certain to be newer than. It is
/// taken before the sources are looked at, so that one edited while the
/// files are being written is newer than they are, and Cargo compiles it.
///
/// In a target directory that exists the filesystem is asked, by writing
/// there. Where there is none yet nothing is written beside the
/// workspace to ask: files get the time of the kernel's last clock tick,
/// and that clock can be read.
fn time_before(roots: &Roots) -> Option<libc::timespec> {
    let target = roots.path(roots::TARGET)?;
    if target.is_dir() {
        return crate::cas::just_before_now(&target.join("time"));
    }
    crate::cas::just_before_tick()
}

/// The name of the file in a target directory in which Jato notes the
/// whole builds it recorded or put back there, the latest last: each by
/// its command and its record.
const BUILDS: &str = if cfg!(target_arch = "aarch64") {
    concat!(".jato-builds-", whole_build_version!(), "-arm64")
} else {
    concat!(".jato-builds-", whole_build_version!())
};

const RECENT_BUILDS: usize = 16;
const BUILD_LINE_BYTES: usize = 64 + 1 + 64 + 1;

/// The target's last matching build can be older than several builds
/// pinned to other checkouts. Try its record first, keeping all the other
/// candidates in their original order. The hint never supplies a record.
fn prefer_local_build(
    store: &Store,
    roots: &Roots,
    recipe: &Digest,
    candidates: &mut [crate::cas::Candidate],
) {
    if candidates.len() < 2 {
        return;
    }
    for (command, key) in builds_here(roots).into_iter().rev() {
        if &command == recipe
            && let Some(index) = candidates.iter().position(|c| c.key == key)
        {
            candidates[..=index].rotate_right(1);
            return;
        }
    }
    // The target may have been cleaned or its short history displaced.
    // Keep a result pinned here in the bounded partial-restore window
    // even when several other checkouts have since built this command.
    if let Some(index) = candidates
        .iter()
        .position(|c| store.pin_matches(&c.key, roots) == Some(true))
    {
        candidates[..=index].rotate_right(1);
    }
}

/// The builds noted in this target directory.
fn builds_here(roots: &Roots) -> Vec<(Digest, Digest)> {
    let Some(target) = roots.path(roots::TARGET) else {
        return Vec::new();
    };
    parse_builds(&read_build_history(target, roots))
}

fn history_identity(roots: &Roots) -> Option<Digest> {
    let links = roots.link_identity();
    let Some(key) = current_declared_env() else {
        return links;
    };
    let mut hash = blake3::Hasher::new_derive_key("jato declared build history v1");
    hash.update(&declared_build_key(key, roots));
    if let Some(links) = links {
        hash.update(&links);
    }
    Some(*hash.finalize().as_bytes())
}

fn read_build_history(target: &Path, roots: &Roots) -> String {
    // A target can be supplied by another command. Read at most our
    // own fixed-size list of hexadecimal pairs, never a device or pipe.
    use std::os::unix::fs::OpenOptionsExt;
    const MAX_BYTES: usize = RECENT_BUILDS * BUILD_LINE_BYTES + 66;
    let Ok(file) = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(target.join(BUILDS))
    else {
        return String::new();
    };
    let mut text = String::new();
    if !file.metadata().is_ok_and(|info| info.is_file())
        || file
            .take(MAX_BYTES as u64 + 1)
            .read_to_string(&mut text)
            .is_err()
        || text.len() > MAX_BYTES
    {
        return String::new();
    }
    // Cross-command reuse takes a recipe straight from this target, so
    // it must verify the same link resolution as ordinary lookup.
    if let Some(identity) = history_identity(roots) {
        let first = format!("@{}\n", blake3::Hash::from(identity).to_hex());
        if !text.starts_with(&first) {
            return String::new();
        }
        text.drain(..first.len());
    } else if text.starts_with('@') {
        return String::new();
    }
    if text.len() > RECENT_BUILDS * BUILD_LINE_BYTES {
        return String::new();
    }
    text
}

fn parse_builds(text: &str) -> Vec<(Digest, Digest)> {
    let digest = |hex: &str| {
        blake3::Hash::from_hex(hex)
            .ok()
            .map(|hash| *hash.as_bytes())
    };
    text.lines()
        .filter_map(|line| {
            let (recipe, key) = line.split_once(' ')?;
            Some((digest(recipe)?, digest(key)?))
        })
        .collect()
}

/// Note that the files of a whole build are in this target directory.
pub fn note_build(roots: &Roots, recipe: &Digest, key: &Digest) {
    let Some(target) = roots.path(roots::TARGET) else {
        return;
    };
    let previous = read_build_history(target, roots);
    let mut builds = parse_builds(&previous);
    builds.retain(|known| known != &(*recipe, *key));
    builds.push((*recipe, *key));
    let from = builds.len().saturating_sub(RECENT_BUILDS);
    let mut text = Vec::with_capacity((builds.len() - from) * BUILD_LINE_BYTES);
    for (command, result) in &builds[from..] {
        text.extend_from_slice(blake3::Hash::from(*command).to_hex().as_bytes());
        text.push(b' ');
        text.extend_from_slice(blake3::Hash::from(*result).to_hex().as_bytes());
        text.push(b'\n');
    }
    // An identical hit is already last. Still repair malformed history
    // and promote a result coming back after a different selection.
    if text == previous.as_bytes() {
        return;
    }
    if let Some(identity) = history_identity(roots) {
        let mut with_root = format!("@{}\n", blake3::Hash::from(identity).to_hex()).into_bytes();
        with_root.extend_from_slice(&text);
        text = with_root;
    }
    // Only write a name we created. An abandoned file at a predictable
    // name can belong to another command in this target.
    use std::os::unix::fs::PermissionsExt;
    if let Ok(mut staging) = tempfile::Builder::new()
        .prefix(BUILDS)
        .permissions(fs::Permissions::from_mode(0o666))
        .tempfile_in(target)
        && staging.write_all(&text).is_ok()
    {
        let _ = staging.persist(target.join(BUILDS));
    }
}

/// Normalized identity of a compiled crate artifact inside `TARGET`, matching
/// across Cargo metadata-hash changes and across legacy (`<profile>/deps/`)
/// and modern (`<profile>/build/<pkg>/<hash>/out/`) target layouts while
/// keeping metadata-only `.rmeta` artifacts distinct from linked `.rlib`s and
/// executable binaries (and excluding `.d` depfiles and `.dwo` companions).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CompiledOutputKey {
    prefix: PathBuf,
    stem: String,
    ext: &'static str,
}

fn is_hex16(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn strip_cargo_hash(stem: &str) -> (&str, bool) {
    if let Some((base, suffix)) = stem.rsplit_once('-')
        && !base.is_empty()
        && is_hex16(suffix)
    {
        return (base, true);
    }
    (stem, false)
}

fn compiled_output_key(output: &Output) -> Option<CompiledOutputKey> {
    if output.root != roots::TARGET {
        return None;
    }
    let file_name = output.path.file_name()?.to_str()?;
    let (raw_stem, ext) = match output.path.extension().and_then(OsStr::to_str) {
        Some("rlib") => (file_name.strip_suffix(".rlib")?, "rlib"),
        Some("rmeta") => (file_name.strip_suffix(".rmeta")?, "rmeta"),
        Some("so") => (file_name.strip_suffix(".so")?, "so"),
        Some("dylib") => (file_name.strip_suffix(".dylib")?, "dylib"),
        Some("a") => (file_name.strip_suffix(".a")?, "a"),
        Some("dll") => (file_name.strip_suffix(".dll")?, "dll"),
        Some("exe") => (file_name.strip_suffix(".exe")?, "exe"),
        None => {
            if (output.mode & 0o111) == 0 {
                return None;
            }
            let (_, hashed) = strip_cargo_hash(file_name);
            if !hashed {
                return None;
            }
            (file_name, "")
        }
        Some(_) => return None,
    };
    let (stem, _) = strip_cargo_hash(raw_stem);
    if stem.is_empty() {
        return None;
    }
    let comps: Vec<&OsStr> = output
        .path
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s),
            _ => None,
        })
        .collect();
    let len = comps.len();
    let prefix = if len >= 2 && comps[len - 2] == OsStr::new("deps") {
        comps[..len - 2].iter().collect()
    } else if len >= 5
        && comps[len - 5] == OsStr::new("build")
        && comps[len - 3].to_str().is_some_and(is_hex16)
        && comps[len - 2] == OsStr::new("out")
    {
        comps[..len - 5].iter().collect()
    } else if len >= 3 && comps[len - 3] == OsStr::new("build") {
        let mut p: PathBuf = comps[..len - 2].iter().collect();
        if let Some(dir) = comps[len - 2].to_str() {
            let (pkg, _) = strip_cargo_hash(dir);
            p.push(pkg);
        } else {
            p.push(comps[len - 2]);
        }
        p
    } else {
        output.path.parent().unwrap_or(Path::new("")).to_path_buf()
    };
    Some(CompiledOutputKey {
        prefix,
        stem: stem.to_owned(),
        ext,
    })
}

/// Cargo can put the disambiguating hash in the parent directory
/// and name a build script just build_script_build. Count the actual
/// program we saw run, and require the very same path in both builds.
fn retained_output_key(manifest: &Manifest, index: usize) -> Option<CompiledOutputKey> {
    let output = &manifest.outputs[index];
    compiled_output_key(output).or_else(|| {
        if output.root != roots::TARGET
            || output.mode & 0o111 == 0
            || !manifest.scripts.iter().any(|s| s.program as usize == index)
        {
            return None;
        }
        Some(CompiledOutputKey {
            prefix: output.path.parent()?.to_path_buf(),
            stem: output.path.file_name()?.to_str()?.to_owned(),
            ext: "script",
        })
    })
}

/// Number of recent distinct recipes inspected in `.jato-builds` when looking
/// for an up-to-date build already on disk in this target directory.
const REST_ON_RECIPES: usize = 8;

/// A target can remember several results of one command. Only a missing
/// index entry lets an older result take its place. Resolve the recipe
/// before checking the record so a failed verification never retries it.
fn other_build_candidates<T>(
    recent: Vec<(Digest, Digest)>,
    other_than: Option<&Digest>,
    mut lookup: impl FnMut(&Digest) -> Result<Option<T>>,
) -> Vec<(Digest, Digest, T)> {
    let mut eligible = HashSet::new();
    let mut resolved = HashSet::new();
    let mut candidates = Vec::new();
    for (theirs, key) in recent.into_iter().rev().take(RECENT_BUILDS) {
        if Some(&theirs) == other_than || resolved.contains(&theirs) {
            continue;
        }
        // Older keys of the first eight recipes can follow a ninth.
        if eligible.len() >= REST_ON_RECIPES && !eligible.contains(&theirs) {
            continue;
        }
        eligible.insert(theirs);
        match lookup(&key) {
            Ok(None) => continue,
            Ok(Some(entry)) => candidates.push((theirs, key, entry)),
            Err(_) => {}
        }
        resolved.insert(theirs);
    }
    candidates
}

/// Compare with what Cargo can retain in this target. A previous
/// script run may have created or replaced a path it inspected. Use
/// the same live proof for both choices of a starting build. Keep
/// the original conditions when carrying any observations forward.
fn matching_local_inputs(
    job: &Job,
    store: &mut Store,
    manifest: &mut Manifest,
    here: &mut Here<'_>,
    nested: Option<&crate::target_lock::NestedProfiles>,
) -> Option<Vec<(usize, State)>> {
    let mut existing = existing_script_paths(job, store, manifest, nested, None);
    if let Some(profiles) = nested {
        existing_nested_roots(job, store, manifest, profiles, &mut existing);
    }
    let holds = manifest.holds(here, store).is_ok();
    for (i, original) in &existing {
        manifest.inputs[*i].state = original.clone();
    }
    holds.then_some(existing)
}

/// The locks of the Cargo a script of this build started in a directory
/// the script made in the target. Another command may rest on the build
/// where the directory is that script's doing: known as in the live
/// check by what its Cargo compiled below it, under these locks, which
/// the caller holds until it has seen every file of the build in place.
/// A record that took a fingerprint from the target is never one.
fn script_made_locks(job: &Job, manifest: &Manifest) -> Option<crate::target_lock::NestedProfiles> {
    if inherited_fingerprints(manifest) {
        return None;
    }
    let nested = nested_script_locks(job, manifest, Reuse::LiveScript)
        .ok()
        .flatten()?;
    // Where the directory is itself that Cargo's target directory and the
    // Cargo builds for a machine it was told, what it builds for this one
    // is in a profile directly below the directory. Nobody else holds
    // that profile here, so it is held with the others.
    let hosts = host_profiles_below_made_directories(manifest);
    if hosts.is_empty() {
        return Some(nested);
    }
    nested.with(job.roots.path(roots::TARGET)?, hosts).ok()
}

/// The profiles directly below a directory in the target that one build
/// script looked for, did not find and made, in which a Cargo kept
/// freshness records: where the script's own Cargo, with that directory
/// for its target directory, builds what is to run on this machine.
fn host_profiles_below_made_directories(manifest: &Manifest) -> BTreeSet<PathBuf> {
    let mut hosts = BTreeSet::new();
    for output in &manifest.outputs {
        if output.root == roots::TARGET
            && let Some((dir, _)) = cargo_dep_unit(&output.path)
            && crate::target_lock::profile(&output.path) == Some(dir)
            && !hosts.contains(dir)
            && let Some(made) = dir.parent().filter(|made| !made.as_os_str().is_empty())
            && let Ok(at) = manifest
                .inputs
                .binary_search_by(|i| (i.root, i.path.as_path()).cmp(&(roots::TARGET, made)))
            && manifest.inputs[at].state == State::RequiresAbsence
            && manifest.inputs[at].link.is_none()
            && manifest
                .scripts
                .iter()
                .any(|script| script.inputs.binary_search(&(at as u32)).is_ok())
        {
            if hosts.len() == 32 {
                break;
            }
            hosts.insert(dir.to_owned());
        }
    }
    hosts
}

/// What a start from another command's build is weighed against.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Instead {
    /// Going on from the command's own record where its files are.
    InPlace,
    /// Putting that record's files back, after Cargo planned the build
    /// again or not.
    PutBack { replanned: bool },
}

/// Which compilations of a record its command asks Cargo for where
/// they are missing. A build or a test asks for all the code the record
/// holds, whoever made it. A check or Clippy asks for what its own
/// compilations read, directly, through one another and through the
/// build scripts whose files they read: the descriptions another command
/// made first, the macros, the libraries those are linked with. It does
/// not ask for another command's code that none of them reads: the
/// archives of a build, the programs of a test. A record with no
/// compilation of its own says nothing of that, and all of it counts.
fn asked_of_cargo(manifest: &Manifest, coded: bool, keys: &[Vec<CompiledOutputKey>]) -> Vec<bool> {
    let all = || keys.iter().map(|keys| !keys.is_empty()).collect();
    if coded {
        return all();
    }
    let mut asked: Vec<bool> = (0..manifest.parts.len())
        .map(|at| manifest.theirs.binary_search(&(at as u32)).is_err())
        .collect();
    if !(asked.iter().zip(keys)).any(|(own, keys)| *own && !keys.is_empty()) {
        return all();
    }
    const NOBODY: u32 = u32::MAX;
    let mut writer = vec![NOBODY; manifest.outputs.len()];
    for (at, part) in manifest.parts.iter().enumerate() {
        for &output in &part.outputs {
            if let Some(writer) = writer.get_mut(output as usize) {
                *writer = at as u32;
            }
        }
    }
    let mut program = vec![NOBODY; manifest.outputs.len()];
    for script in &manifest.scripts {
        for &output in &script.outputs {
            if let Some(program) = program.get_mut(output as usize) {
                *program = script.program;
            }
        }
    }
    let mut todo: Vec<usize> = (0..asked.len()).filter(|at| asked[*at]).collect();
    while let Some(at) = todo.pop() {
        for &read in &manifest.parts[at].reads {
            let mut read = read as usize;
            if writer.get(read) == Some(&NOBODY) && program[read] != NOBODY {
                read = program[read] as usize;
            }
            if let Some(&by) = writer.get(read)
                && by != NOBODY
                && !asked[by as usize]
            {
                asked[by as usize] = true;
                todo.push(by as usize);
            }
        }
    }
    asked
}

/// Check whether this target directory already holds another command's
/// verified, up-to-date build that covers compiled crates marked stale in
/// `stale_manifest` (so restoring `stale_manifest` would overwrite Cargo
/// fingerprints and force recompiling fresh work already on disk).
///
/// A compiled part of `stale_manifest` counts as covered only when *every*
/// compiled artifact of that part (e.g. both `.rmeta` and `.rlib` for a
/// library, or the executable binary for a bin/test target) is already
/// verified on disk in the candidate build — so a metadata-only `check` never
/// preempts a `build_near` restore for `build` / `test`.
///
/// Cargo is told that whatever the build it rests on does not answer for
/// is missing, and makes it again. So a candidate is weighed by the
/// compilations of `stale_manifest` that stand, that this command asks
/// Cargo for and that the candidate does not hold: see `asked_of_cargo`.
/// A compilation is the candidate's as well where it wrote the very same
/// files. A name without its hash is shared by a crate's description for
/// a check and the one beside its archive, and by what Clippy and a
/// check make of one crate, which are different compilations: names
/// decide only where Cargo planned the build again and may have given a
/// compilation another hash.
#[allow(clippy::too_many_arguments)]
fn rest_on_over_stale(
    job: &Job,
    store: &mut Store,
    recipe: &Digest,
    stale_manifest: &Manifest,
    again: &[bool],
    here: &mut Here<'_>,
    begun: Instant,
    instead: Instead,
) -> Option<Start> {
    if job.declares_env() {
        return None;
    }
    let recent = builds_here(&job.roots);
    if recent.is_empty() {
        return None;
    }
    // A build or a test asks Cargo for no description alone. What its
    // earlier build holds of another command's checks is nothing it
    // would make again, and no reason to start from that command.
    let coded = job.chosen().is_some_and(|chosen| chosen.coded);
    let part_keys = part_keys(stale_manifest, coded);
    let part_files: Vec<Vec<(u8, &Path)>> = (stale_manifest.parts.iter().zip(&part_keys))
        .map(|(part, keys)| {
            let compiled = |at: &&u32| retained_output_key(stale_manifest, **at as usize).is_some();
            let place = |at: &u32| {
                let output = &stale_manifest.outputs[*at as usize];
                (output.root, output.path.as_path())
            };
            if keys.is_empty() {
                Vec::new()
            } else {
                part.outputs.iter().filter(compiled).map(place).collect()
            }
        })
        .collect();
    let asked = asked_of_cargo(stale_manifest, coded, &part_keys);
    let by_files = instead != Instead::PutBack { replanned: true };
    let has_stale_compiled = part_keys
        .iter()
        .zip(again)
        .any(|(keys, is_again)| *is_again && !keys.is_empty());
    if !has_stale_compiled {
        return None;
    }

    struct Choice {
        clobbered_stale: usize,
        covered_total: usize,
        there: usize,
        manifest: Manifest,
        placed: Vec<bool>,
        untold: bool,
    }

    let mut best: Option<Choice> = None;
    for (theirs, key, entry) in other_build_candidates(recent, Some(recipe), |key| store.entry(key))
    {
        let stored = store.record(&entry).unwrap_or_default();
        let mut manifest = match Manifest::decode_verified(&stored, &theirs, &key) {
            Ok(manifest) => manifest,
            Err(_) => continue,
        };
        if manifest.parts.is_empty() {
            continue;
        }
        // A build with compilers that saw the package selection is one
        // to go on from, with every check that makes, and only where it
        // covers more than it costs. Those this command tells the same
        // stay as they are.
        let told = told_alike(job, &manifest);
        let reselect = manifest.parts.iter().any(|part| part.selection);
        let untold = (manifest.parts.iter().zip(&told)).any(|(p, told)| p.selection && !told);
        if ((reselect || job.verify_target_units()) && inherited_fingerprints(&manifest))
            || (reselect && env::var_os("JATO_RECORD_EDITS").is_some_and(|v| v == "0"))
        {
            continue;
        }
        if matching_local_inputs(job, store, &mut manifest, here, None).is_none() {
            continue;
        }
        let placed: Vec<bool> = manifest
            .outputs
            .iter()
            .map(|output| {
                job.roots
                    .join(output.root, &output.path)
                    .is_some_and(|path| store.holds(output, &path, &job.roots))
            })
            .collect();
        let there = placed.iter().filter(|p| **p).count();
        if there * 2 < placed.len()
            || ((reselect || job.verify_target_units()) && there != placed.len())
        {
            continue;
        }
        // Cargo may select different primary packages this time. Score
        // only the files a continuation would leave in place after
        // dropping the readers of that marker that are not known to be
        // told the same, and their consumers.
        let excluded = if reselect {
            let Ok(stale) = manifest.stale_told(&[], false, true, false, &told) else {
                continue;
            };
            if stale.scripts.contains(&true) || !stale.replanned.is_empty() {
                continue;
            }
            Some(omissions(&manifest, &stale.again, &stale.scripts, false, &[]).leave)
        } else {
            None
        };
        let b_keys: HashSet<CompiledOutputKey> = placed
            .iter()
            .enumerate()
            .filter(|(i, ok)| **ok && excluded.as_ref().is_none_or(|leave| !leave[*i]))
            .filter_map(|(index, _)| retained_output_key(&manifest, index))
            .collect();
        let b_files: HashSet<(u8, &Path)> = (placed.iter().enumerate())
            .filter(|(i, ok)| **ok && excluded.as_ref().is_none_or(|leave| !leave[*i]))
            .filter(|(index, _)| retained_output_key(&manifest, *index).is_some())
            .map(|(index, _)| {
                let output = &manifest.outputs[index];
                (output.root, output.path.as_path())
            })
            .collect();
        let mut clobbered_stale = 0usize;
        let mut c_needs_from_cache = 0usize;
        let mut covered_total = 0usize;
        for (p_idx, keys) in part_keys.iter().enumerate() {
            if keys.is_empty() {
                continue;
            }
            let covered = if by_files {
                part_files[p_idx].iter().all(|file| b_files.contains(file))
            } else {
                keys.iter().all(|k| b_keys.contains(k))
            };
            if covered {
                covered_total += 1;
                if again[p_idx] {
                    clobbered_stale += 1;
                }
            } else if !again[p_idx] && asked[p_idx] {
                c_needs_from_cache += 1;
            }
        }
        // Where the record would go on in place nothing may be lost:
        // nothing is put back there, and Cargo alone is asked for no
        // more than the edit made stale. Against putting an older build
        // back, which takes what the candidate made since away, a
        // little may be.
        let lost = match instead {
            Instead::InPlace => c_needs_from_cache != 0,
            Instead::PutBack { .. } => {
                clobbered_stale * 8 < c_needs_from_cache
                    || (reselect && clobbered_stale <= c_needs_from_cache)
            }
        };
        if clobbered_stale == 0 || lost {
            continue;
        }
        let rank = (clobbered_stale, covered_total, there);
        if best
            .as_ref()
            .is_none_or(|cur| rank > (cur.clobbered_stale, cur.covered_total, cur.there))
        {
            best = Some(Choice {
                clobbered_stale,
                covered_total,
                there,
                manifest,
                placed,
                untold,
            });
        }
    }
    let best = best?;
    if best.untold {
        return continue_in_target(job, store, best.manifest, None, Reuse::Other).ok();
    }
    log(
        job.name(),
        format_args!(
            "keeping {} of {} verified files from another command's up-to-date build in this target directory instead of restoring an older build ({} fresh compilations would have been clobbered), looked over in {} ms",
            best.there,
            best.placed.len(),
            best.clobbered_stale,
            begun.elapsed().as_millis()
        ),
    );
    Some(Start {
        preserved_programs: best.manifest.existing_borrowed_programs(&job.roots, true),
        again: vec![false; best.manifest.parts.len()],
        owed: vec![false; best.placed.len()],
        other: true,
        prune_unused: false,
        placed: best.placed,
        manifest: best.manifest,
        now: HashMap::new(),
        replanned: Vec::new(),
        rerun: Vec::new(),
        light: Vec::new(),
        in_place: false,
        found_all: true,
        applied_paths: None,
        cost_ms: 0,
    })
}

/// What a command line says of the packages Cargo makes primary.
pub(crate) struct Chosen {
    /// The kind of command with a digest of the workspace, the working
    /// directory and the arguments Cargo plans with.
    pub said: (u8, Digest),
    /// It names a package or a manifest.
    pub named: bool,
    /// It asks for code of everything it compiles, as `build` and `test`
    /// do, and for no description alone.
    pub coded: bool,
}

/// Whether nothing Cargo is configured with could give `clippy` another
/// meaning than Clippy's, which hands the arguments before `--` to
/// `cargo check`. A mention of an alias or of another file to take in
/// counts wherever it stands, and so does anything that cannot be read.
fn clippy_unaliased(request: &Request, args: &[OsString]) -> bool {
    let told = |arg: &OsString| {
        let arg = arg.as_bytes();
        arg == b"--fix" || arg.starts_with(b"--config")
    };
    if args.iter().any(told)
        || request
            .env
            .keys()
            .any(|name| name.as_bytes().starts_with(b"CARGO_ALIAS_"))
    {
        return false;
    }
    let env = |name: &str| request.env.get(OsStr::new(name)).map(PathBuf::from);
    let Some(home) = env("CARGO_HOME").or_else(|| Some(env("HOME")?.join(".cargo"))) else {
        return false;
    };
    let above = request.cwd.ancestors().map(|dir| dir.join(".cargo"));
    for dir in above.chain([home]) {
        for name in ["config.toml", "config"] {
            match fs::read(dir.join(name)) {
                Ok(text) => {
                    if memchr::memchr(b'\\', &text).is_some()
                        || memchr::memmem::find(&text, b"alias").is_some()
                        || memchr::memmem::find(&text, b"include").is_some()
                    {
                        return false;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) if e.raw_os_error() == Some(libc::ENOTDIR) => (),
                Err(_) => return false,
            }
        }
    }
    true
}

/// Whether the workspace at `work` has every member below it, as far as
/// the manifests on the way from `cwd` say: no member named by a way up
/// or from the top of the filesystem, and no workspace named somewhere
/// else. Cargo takes for members the package at the top, what the list
/// names, and what a member depends on by a path inside the directory.
fn members_below(work: &Path, cwd: &Path) -> bool {
    use std::path::Component;
    let mut top = None;
    for dir in cwd.ancestors() {
        if !dir.starts_with(work) {
            break;
        }
        match fs::read_to_string(dir.join("Cargo.toml")) {
            Ok(text) => {
                let Ok(manifest) = text.parse::<toml::Table>() else {
                    return false;
                };
                let package = manifest.get("package").and_then(toml::Value::as_table);
                if package.is_some_and(|package| package.contains_key("workspace")) {
                    return false;
                }
                if dir == work {
                    top = Some(manifest);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(_) => return false,
        }
    }
    let Some(top) = top else {
        return false;
    };
    let Some(workspace) = top.get("workspace") else {
        return true;
    };
    let below = |member: &toml::Value| {
        member.as_str().is_some_and(|member| {
            Path::new(member)
                .components()
                .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
        })
    };
    match workspace.get("members") {
        None => workspace.is_table(),
        Some(members) => members
            .as_array()
            .is_some_and(|list| list.iter().all(below)),
    }
}

/// Whether the manifest of the package kept at `dir` names no workspace
/// it belongs to. A package kept outside a workspace's directory is a
/// member of it where its own manifest says so and a member depends on
/// it by its path: nothing in the workspace's directory shows that.
fn names_no_workspace(dir: &Path) -> bool {
    let Ok(text) = fs::read_to_string(dir.join("Cargo.toml")) else {
        return false;
    };
    if !text.contains("workspace") {
        return true;
    }
    text.parse::<toml::Table>().is_ok_and(|manifest| {
        !(manifest.get("package"))
            .and_then(toml::Value::as_table)
            .is_some_and(|package| package.contains_key("workspace"))
    })
}

/// Which compilers of another command's build this command is known to
/// tell the same of the package selection as they were told, so that
/// each stands as it is. Every reason holds only while Cargo plans with
/// the files it planned with, which is for whoever uses the answer to
/// see: a build that Cargo planned again keeps no such compiler and no
/// account of what a command told a package.
///
/// A command that says the same of what Cargo makes primary as this one,
/// in the same workspace and in a kind of command that asks for the same
/// targets, told a compiler of the same package what this compiler was
/// told. Cargo makes the same packages primary for both, and tells every
/// compiler of a package the same.
///
/// Or a test that says the same told the package that it is primary, as
/// this compiler was told, and this command builds. The package is one
/// it selects, and wherever it asks for a library, a program or a build
/// script of a package it selects, it asks for that package's library
/// or program by name too.
///
/// Or the compiler ran for a package kept outside the workspace, was not
/// told that it is primary, and this command names no package. It makes
/// primary only members of its workspace, all of which are below the
/// workspace's directory, and the package is not: its source, which is
/// below its own directory, is no file of this workspace.
///
/// Or the compiler was asked for a description and no code, and this
/// command builds or tests: Cargo asks it for no such compilation.
fn told_alike(job: &Job, manifest: &Manifest) -> Vec<bool> {
    use crate::manifest::{CHOSEN_BUILT, CHOSEN_TESTED};
    let mut alike = vec![false; manifest.parts.len()];
    if manifest.told.is_empty() || env::var_os("JATO_SAME_SELECTION").is_some_and(|v| v == "0") {
        return alike;
    }
    let Some(Chosen {
        said: (kind, said),
        named,
        coded,
    }) = job.chosen()
    else {
        return alike;
    };
    // What a command that says the same told a package, by its kind.
    let teller = |kind: u8| manifest.tellers.iter().position(|t| *t == (kind, said));
    let (this, test) = (teller(kind), teller(CHOSEN_TESTED));
    let was_told = |package: u64, teller: Option<usize>| -> Option<bool> {
        let teller = teller? as u32;
        let at = manifest
            .packages
            .binary_search_by_key(&(package, teller), |&(package, teller, _)| {
                (package, teller)
            })
            .ok()?;
        Some(manifest.packages[at].2)
    };
    let mut members = None;
    let mut members = || {
        *members.get_or_insert_with(|| {
            !named
                && job
                    .roots
                    .path(roots::WORK)
                    .is_some_and(|work| members_below(work, &job.request.cwd))
        })
    };
    for told in &manifest.told {
        let part = &manifest.parts[told.part as usize];
        let known = match was_told(told.package, this) {
            Some(primary) => primary == told.primary,
            None => {
                (told.primary && kind == CHOSEN_BUILT && was_told(told.package, test) == Some(true))
                    || (told.outside && !told.primary && members())
            }
        };
        // Nothing the compiler examined by a name from the top of the
        // filesystem is a file of this workspace.
        alike[told.part as usize] = (known || (told.described && coded))
            && part.selection
            && part.inputs.iter().all(|&at| {
                let input = &manifest.inputs[at as usize];
                input.root != roots::ABSOLUTE || job.roots.split(&input.path).0 == roots::ABSOLUTE
            });
    }
    alike
}

/// A whole build of another command whose files are in this target
/// directory, and whose every input is as it was. Cargo will use some of
/// what that build made, the build scripts for one, without making it
/// again. This build is then recorded as resting on that one: with its
/// files, and under what it depended on. Where this build is put back,
/// those files are put back with it, whether or not the other command was
/// ever run there.
pub fn rest_on(job: &Job, store: &mut Store, recipe: &Digest) -> Option<Start> {
    rest_on_target(job, store, Some(recipe))
}

/// A different selection can be Cargo's first chance to accept a
/// generated file in place. Hold the profile locks from the first
/// probe through the check of every output and the run markers.
/// This is never a reason to skip Cargo on the change of selection.
fn borrowed_script_locks(job: &Job, manifest: &Manifest) -> Option<crate::target_lock::CargoLocks> {
    if job.mixed_target.is_some()
        || manifest.scripts.is_empty()
        || !manifest
            .inputs
            .iter()
            .any(|input| input.root == roots::TARGET && input.state == State::RequiresAbsence)
        || inherited_fingerprints(manifest)
        || manifest.placed(&job.roots).is_err()
    {
        return None;
    }
    let target = job.roots.path(roots::TARGET)?;
    crate::target_lock::Profiles::manifest(manifest)
        .lock_existing(target)
        .ok()
}

/// Cargo must run even for the same selection when a diagnostic is
/// missing a plan. Keep a fully verified build or an in-place edit
/// whose remaining inputs and outputs all verified. Never trust a
/// partial set of files left behind in a populated target.
pub(crate) fn diagnostic_start(job: &Job, store: &mut Store) -> Option<Start> {
    rest_on_target(job, store, None)
}

/// What the compilers of a build wrote, by the names Cargo gives it
/// whatever the unit, for each compilation. A build or a test asks
/// Cargo for no description alone: for one of those a compilation that
/// wrote nothing else has no names.
fn part_keys(manifest: &Manifest, coded: bool) -> Vec<Vec<CompiledOutputKey>> {
    manifest
        .parts
        .iter()
        .map(|part| {
            let keys: Vec<_> = part
                .outputs
                .iter()
                .filter_map(|&idx| retained_output_key(manifest, idx as usize))
                .collect();
            if coded && keys.iter().all(|key| key.ext == "rmeta") {
                Vec::new()
            } else {
                keys
            }
        })
        .collect()
}

/// What this command had Cargo make or keep when it last ran in this
/// target directory: what it is likely to ask for now.
fn asked_here(
    job: &Job,
    store: &mut Store,
    recipe: &Digest,
) -> Option<Vec<Vec<CompiledOutputKey>>> {
    let (_, key) =
        (builds_here(&job.roots).into_iter().rev()).find(|(theirs, _)| theirs == recipe)?;
    let entry = store.entry(&key).ok()??;
    let stored = store.record(&entry).unwrap_or_default();
    let manifest = Manifest::decode_verified(&stored, recipe, &key).ok()?;
    let coded = job.chosen().is_some_and(|chosen| chosen.coded);
    let mut asked = part_keys(&manifest, coded);
    asked.retain(|keys| !keys.is_empty());
    (!asked.is_empty()).then_some(asked)
}

/// How many of those compilations a start from `manifest` leaves in
/// place, with the outputs marked in `leave` left out.
fn asked_and_kept(
    job: &Job,
    store: &mut Store,
    asked: &[Vec<CompiledOutputKey>],
    manifest: &Manifest,
    leave: Option<&[bool]>,
) -> usize {
    let kept: HashSet<CompiledOutputKey> = (manifest.outputs.iter().enumerate())
        .filter(|(at, output)| {
            leave.is_none_or(|leave| !leave[*at])
                && job
                    .roots
                    .join(output.root, &output.path)
                    .is_some_and(|path| store.holds(output, &path, &job.roots))
        })
        .filter_map(|(at, _)| retained_output_key(manifest, at))
        .collect();
    (asked.iter())
        .filter(|keys| keys.iter().all(|key| kept.contains(key)))
        .count()
}

/// The same for a build some of whose inputs differ, or whose compilers
/// have to be told of the package selection again: what would stay once
/// those compilers and whoever read what they wrote are left out, as
/// `continue_checked` leaves them out. None where it would not go on.
fn asked_and_kept_after(
    job: &Job,
    store: &mut Store,
    here: &mut Here<'_>,
    asked: &[Vec<CompiledOutputKey>],
    manifest: &mut Manifest,
) -> Option<usize> {
    if manifest.parts.is_empty() || manifest.placed(&job.roots).is_err() {
        return None;
    }
    let told = told_alike(job, manifest);
    // What a build script left here stands for its own probe, as where
    // the build goes on. The record is not carried anywhere from here.
    existing_script_paths(job, store, manifest, None, None);
    store.begin_read();
    let differences = manifest.differences_with_seen(here, store, MOST, false);
    store.end_read();
    let stale = (manifest.stale_told(&differences.ok()?, false, true, false, &told)).ok()?;
    if !stale.replanned.is_empty() || stale.scripts.contains(&true) {
        return None;
    }
    let leave = omissions(manifest, &stale.again, &stale.scripts, false, &stale.light).leave;
    Some(asked_and_kept(job, store, asked, manifest, Some(&leave)))
}

fn rest_on_target(job: &Job, store: &mut Store, other_than: Option<&Digest>) -> Option<Start> {
    let require_complete = other_than.is_none() || job.verify_target_units();
    if env::var_os("JATO_NEAR").is_some_and(|v| v == "0") {
        return None;
    }
    let begun = Instant::now();
    if job.declares_env() {
        return None;
    }
    let recent = builds_here(&job.roots);
    if recent.is_empty() {
        return None;
    }
    let mut here = Here::new(
        &job.roots,
        &job.request.env,
        &job.path,
        job.facts.width,
        job.facts.ansi,
    );
    struct Local {
        there: usize,
        asked: usize,
        manifest: Manifest,
        placed: Vec<bool>,
        applied_paths: Option<ScriptConfirmation>,
    }
    let mut best: Option<Local> = None;
    let mut edited = Vec::new();
    let record_edits =
        edit_window() == 0 && env::var_os("JATO_RECORD_EDITS").is_none_or(|v| v != "0");
    // After an edit the newest build in the target need not be the one
    // that leaves this command the least to make: a check that followed
    // the edit holds none of the code a test asks for, and a build from
    // before it nearly all. Weigh them by what this command asked for
    // when it last ran here.
    let asked = (other_than
        .filter(|_| record_edits && env::var_os("JATO_SAME_SELECTION").is_none_or(|v| v != "0")))
    .and_then(|recipe| asked_here(job, store, recipe));
    // A build whose every input is as it was, with compilers that must
    // be told of the package selection again: how many of its files a
    // start from it would leave in place.
    let mut partly: Option<(usize, usize)> = None;
    for (theirs, key, entry) in other_build_candidates(recent, other_than, |key| store.entry(key)) {
        let stored = store.record(&entry).unwrap_or_default();
        let mut manifest = match Manifest::decode_verified(&stored, &theirs, &key) {
            Ok(manifest) => manifest,
            Err(_) => continue,
        };
        if manifest.parts.is_empty() {
            continue;
        }
        if require_complete && inherited_fingerprints(&manifest) {
            continue;
        }
        // A directory its script made for a Cargo of its own is there
        // now. It counts as that script's doing only with every file of
        // the build in its place, looked at under that Cargo's locks.
        let made = script_made_locks(job, &manifest);
        let told = told_alike(job, &manifest);
        let reselect = (manifest.parts.iter().zip(&told)).any(|(p, told)| p.selection && !told);
        let locks = if other_than.is_some() && made.is_none() && !reselect {
            borrowed_script_locks(job, &manifest)
        } else {
            None
        };
        let existing = matching_local_inputs(job, store, &mut manifest, &mut here, made.as_ref());
        let existing = existing.filter(|_| {
            if !reselect {
                return true;
            }
            // Count what stays once those compilers and whoever read
            // what they wrote are left out. An edited build has no count.
            if other_than.is_some()
                && edited.len() < 4
                && let Ok(stale) = manifest.stale_told(&[], false, true, false, &told)
                && stale.replanned.is_empty()
                && !stale.scripts.contains(&true)
            {
                let leave = omissions(&manifest, &stale.again, &stale.scripts, false, &[]).leave;
                let kept = (manifest.outputs.iter().zip(&leave))
                    .filter(|(output, leave)| {
                        !**leave
                            && job
                                .roots
                                .join(output.root, &output.path)
                                .is_some_and(|path| store.holds(output, &path, &job.roots))
                    })
                    .count();
                if partly.is_none_or(|(most, _)| kept > most) {
                    partly = Some((kept, edited.len()));
                }
            }
            false
        });
        let Some(existing) = existing else {
            if (other_than.is_some() || (!job.verify_target_units() && !job.clippy_no_deps()))
                && edited.len() < 4
            {
                edited.push((theirs, entry));
            }
            continue;
        };
        // What is still there of it as it was made.
        let placed: Vec<bool> = manifest
            .outputs
            .iter()
            .map(|output| {
                job.roots
                    .join(output.root, &output.path)
                    .is_some_and(|path| store.holds(output, &path, &job.roots))
            })
            .collect();
        let whole = require_complete || made.is_some();
        drop(made);
        let there = placed.iter().filter(|placed| **placed).count();
        if there * 2 < placed.len() || (whole && there != placed.len()) {
            continue;
        }
        // Prefer the up-to-date build in this target directory that covers the
        // most verified files (ties keep the more recent entry), so an
        // intermediate smaller command such as `jato run -p server` never
        // hides a complete test build already sitting in the same target.
        let kept = (asked.as_deref()).map_or(0, |asked| {
            asked_and_kept(job, store, asked, &manifest, None)
        });
        if (best.as_ref()).is_none_or(|b| (kept, there) > (b.asked, b.there)) {
            let applied_paths = locks.and_then(|_locks| {
                if there != placed.len() {
                    return None;
                }
                let stamp = script_paths_stamp(&job.roots, &manifest, &existing)?;
                check_live_files(job, &manifest)?;
                let target = job.roots.path(roots::TARGET)?;
                let paths = run_markers_to_check(&manifest, &existing, target)?;
                Some(ScriptConfirmation::ReadMarkers(stamp, paths))
            });
            best = Some(Local {
                there,
                asked: kept,
                manifest,
                placed,
                applied_paths,
            });
        }
    }
    // A build that has to be gone on from, for an edit or for compilers
    // to tell again, where it leaves more of that in place than the best
    // one to rest on.
    if let Some(asked) = asked.as_deref() {
        let mut most: Option<(usize, usize)> = None;
        for (at, (theirs, entry)) in edited.iter().enumerate() {
            if let Some(mut manifest) = build_manifest(store, theirs, entry, None)
                && let Some(kept) =
                    asked_and_kept_after(job, store, &mut here, asked, &mut manifest)
                && most.is_none_or(|(most, _)| kept > most)
            {
                most = Some((kept, at));
            }
        }
        if let Some((kept, at)) = most
            && best.as_ref().is_none_or(|best| kept > best.asked)
        {
            let (theirs, entry) = edited.remove(at);
            if let Some(manifest) = build_manifest(store, &theirs, &entry, None)
                && let Ok(start) = continue_in_target(job, store, manifest, None, Reuse::Other)
            {
                return Some(start);
            }
        }
        partly = None;
    }
    // Where a build that has compilers to tell again leaves more in place
    // than the best one that has none, start from that one.
    if record_edits
        && let Some((kept, at)) = partly
        && best.as_ref().is_none_or(|best| kept > best.there)
    {
        let (theirs, entry) = edited.remove(at);
        if let Some(manifest) = build_manifest(store, &theirs, &entry, None)
            && let Ok(start) = continue_in_target(job, store, manifest, None, Reuse::Other)
        {
            return Some(start);
        }
    }
    if let Some(Local {
        there,
        manifest,
        placed,
        applied_paths,
        ..
    }) = best
    {
        if there != placed.len()
            && manifest
                .scripts
                .iter()
                .any(|s| s.outputs.iter().any(|&i| !placed[i as usize]))
            && let Some(target) = job.roots.path(roots::TARGET)
            && let Ok(_locks) = crate::target_lock::Profiles::manifest(&manifest).lock(target)
            && recheck_incomplete_scripts(job, store, &manifest, target, Some(&placed))
        {
            return None;
        }
        log(
            job.name(),
            format_args!(
                "resting on another command's build in this target directory, {there} of its {} files, looked over in {} ms",
                placed.len(),
                begun.elapsed().as_millis()
            ),
        );
        return Some(Start {
            preserved_programs: manifest.existing_borrowed_programs(&job.roots, true),
            again: vec![false; manifest.parts.len()],
            owed: vec![false; placed.len()],
            other: true,
            prune_unused: false,
            placed,
            manifest,
            now: HashMap::new(),
            replanned: Vec::new(),
            rerun: Vec::new(),
            light: Vec::new(),
            in_place: false,
            found_all: true,
            applied_paths,
            cost_ms: 0,
        });
    }
    if record_edits {
        for (theirs, entry) in edited {
            if let Some(manifest) = build_manifest(store, &theirs, &entry, None)
                && let Ok(start) = continue_in_target(job, store, manifest, None, Reuse::Other)
            {
                return Some(start);
            }
        }
    }
    None
}

/// Identifies the toolchain/profile/target/rustflags compatibility bucket
/// of a whole Cargo build, together with a coarse command kind:
/// 0 = check, 1 = clippy, 2 = build/run, 3 = test/bench.
fn build_profile_tag(job: &Job) -> (Digest, u8) {
    let mut hash = blake3::Hasher::new_derive_key("jato build profile v1");
    field(&mut hash, EPOCH.as_bytes());
    if let Some(key) = declared_env_key(&job.request.env) {
        field(&mut hash, &declared_build_key(key, &job.roots));
    }
    if let Some(identity) = job.roots.link_identity() {
        field(&mut hash, &identity);
    }
    field(&mut hash, &job.roots.mark_os(&job.request.program));
    let end = job
        .request
        .args
        .iter()
        .position(|a| a == "--")
        .unwrap_or(job.request.args.len());
    let args = &job.request.args[..end];
    let mut kind: u8 = 2;
    let mut profile: Option<OsString> = None;
    let mut targets: Vec<OsString> = Vec::new();
    let mut toolchain: Option<OsString> = None;
    let mut extras: Vec<OsString> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].to_str();
        match a {
            Some(s) if s.starts_with('+') && toolchain.is_none() => {
                toolchain = Some(args[i].clone());
            }
            Some("check" | "c") => kind = 0,
            Some("clippy") => kind = 1,
            Some("build" | "b" | "run" | "r") => kind = 2,
            Some("test" | "t" | "bench") => kind = 3,
            Some("--release" | "-r") => profile = Some("release".into()),
            Some("--profile") if i + 1 < args.len() => {
                profile = Some(args[i + 1].clone());
                i += 1;
            }
            Some(s) if s.starts_with("--profile=") => {
                profile = Some(OsString::from(&s["--profile=".len()..]));
            }
            Some("--target") if i + 1 < args.len() => {
                targets.push(args[i + 1].clone());
                i += 1;
            }
            Some(s) if s.starts_with("--target=") => {
                targets.push(OsString::from(&s["--target=".len()..]));
            }
            Some("--config" | "-Z" | "-j" | "--jobs") if i + 1 < args.len() => {
                extras.push(args[i].clone());
                extras.push(args[i + 1].clone());
                i += 1;
            }
            Some(s)
                if s.starts_with("--config=")
                    || s.starts_with("-Z")
                    || s.starts_with("-j")
                    || s.starts_with("--jobs=") =>
            {
                extras.push(args[i].clone());
            }
            _ => (),
        }
        i += 1;
    }
    field(
        &mut hash,
        profile.as_deref().unwrap_or(OsStr::new("dev")).as_bytes(),
    );
    field(
        &mut hash,
        toolchain.as_deref().unwrap_or(OsStr::new("")).as_bytes(),
    );
    targets.sort();
    for target in &targets {
        field(&mut hash, target.as_bytes());
    }
    for extra in &extras {
        field(&mut hash, &job.roots.mark_os(extra));
    }
    for (name, value) in &job.request.env {
        let bytes = name.as_bytes();
        let affects = matches!(
            bytes,
            b"RUSTUP_TOOLCHAIN"
                | b"JATO_REMAP"
                | b"JATO_RELOCATE"
                | b"RUSTC"
                | b"RUSTFLAGS"
                | b"CARGO_ENCODED_RUSTFLAGS"
                | b"CARGO_BUILD_RUSTFLAGS"
                | b"CARGO_BUILD_TARGET"
                | b"CARGO_BUILD_JOBS"
                | b"CARGO_INCREMENTAL"
                | b"CI"
                | b"RUSTC_WORKSPACE_WRAPPER"
        ) || bytes.starts_with(b"CARGO_PROFILE_");
        if affects {
            field(&mut hash, bytes);
            field(&mut hash, &job.roots.mark_os(value));
        }
    }
    (*hash.finalize().as_bytes(), kind)
}

/// Whether the target directory does not yet exist or holds nothing beyond
/// Jato/Cargo marker files.
pub(crate) fn target_is_empty(roots: &Roots) -> bool {
    roots.path(roots::TARGET).is_some_and(target_dir_is_empty)
}

pub(crate) fn target_dir_is_empty(target: &Path) -> bool {
    let entries = match fs::read_dir(target) {
        Ok(entries) => entries,
        Err(error) => return error.kind() == io::ErrorKind::NotFound,
    };
    for entry in entries {
        let Ok(entry) = entry else { return false };
        let name = entry.file_name();
        let bytes = name.as_bytes();
        if bytes == TARGET_TAG.as_bytes()
            || bytes == b".rustc_info.json"
            || bytes.starts_with(b".jato-")
            || bytes.starts_with(b".cargo-lock")
        {
            continue;
        }
        return false;
    }
    true
}

/// Primary files actually written by the earlier build of the requested
/// command. These are selection hints only. Cargo and the complete manifest
/// checks still decide which units and fingerprints can be reused.
#[derive(Default)]
struct SeedCoverage<'a> {
    /// Representative output and observed bytes, one entry per compiler unit.
    wanted: HashMap<&'a Path, u64>,
    kept: (usize, u64),
}

impl<'a> SeedCoverage<'a> {
    fn primary(manifest: &Manifest, part: &Part) -> Option<usize> {
        part.outputs
            .iter()
            .map(|i| *i as usize)
            .filter(|&i| {
                let o = &manifest.outputs[i];
                o.root == roots::TARGET
                    && o.size > 0
                    && (o.mode & 0o111 != 0
                        || matches!(
                            o.path.extension().and_then(OsStr::to_str),
                            Some("rlib" | "rmeta" | "so" | "a")
                        ))
            })
            .max_by_key(|&i| manifest.outputs[i].size)
    }

    fn from_near(manifest: &'a Manifest, again: &[bool]) -> Self {
        let wanted = manifest
            .parts
            .iter()
            .filter_map(|p| {
                let o = &manifest.outputs[Self::primary(manifest, p)?];
                Some((o.path.as_path(), o.size))
            })
            .collect();
        let mut value = Self {
            wanted,
            kept: (0, 0),
        };
        value.kept = value.coverage(manifest, again);
        value
    }

    fn coverage(&self, manifest: &Manifest, again: &[bool]) -> (usize, u64) {
        let mut present = HashSet::new();
        let mut bytes = 0_u64;
        for (part, stale) in manifest.parts.iter().zip(again) {
            if *stale {
                continue;
            }
            for index in &part.outputs {
                let output = &manifest.outputs[*index as usize];
                let path = output.path.as_path();
                if output.root == roots::TARGET
                    && let Some(size) = self.wanted.get(path)
                    && present.insert(path)
                {
                    bytes = bytes.saturating_add(*size);
                }
            }
        }
        (present.len(), bytes)
    }
}

/// Seed an empty target directory from another compatible recorded whole
/// build of this workspace (for example, seeding `test -p foo`, `clippy`,
/// or `build` from an earlier `check --workspace` or `build --workspace`).
/// Unused parts are pruned after Cargo finishes so the resulting target
/// directory and recorded manifest match a build from nothing.
pub fn seed_from(job: &Job, store: &mut Store, recipe: &Digest) -> Option<Start> {
    if env::var_os("JATO_NEAR").is_some_and(|v| v == "0")
        || env::var_os("JATO_SEED").is_some_and(|v| v == "0")
        || !target_is_empty(&job.roots)
    {
        return None;
    }
    let begun = Instant::now();
    let mut here = Here::new(
        &job.roots,
        &job.request.env,
        &job.path,
        job.facts.width,
        job.facts.ansi,
    );
    store.begin_read();
    let seeded = seed_from_in_read(job, store, recipe, None, &mut here, begun);
    store.end_read();
    seeded
}

/// Shared implementation for standalone seeding (`beat == None`) and empty-target
/// comparison against a stale same-recipe `near` build (`beat == Some((near_far, near_kept))`).
/// Caller owns `store.begin_read()` / `store.end_read()`.
fn seed_from_in_read(
    job: &Job,
    store: &mut Store,
    recipe: &Digest,
    beat: Option<(usize, usize, Option<&SeedCoverage<'_>>)>,
    here: &mut Here<'_>,
    begun: Instant,
) -> Option<Start> {
    if job.declares_env() {
        return None;
    }
    let (env_tag, my_kind) = build_profile_tag(job);
    let candidates = store.whole_builds(&env_tag, recipe).unwrap_or_default();
    if candidates.is_empty() {
        return None;
    }
    let is_same_class = |kind: u8| (kind <= 1) == (my_kind <= 1);
    // Build a small, deduplicated shortlist combining the top 6 candidates by
    // (same_class, coverage, recency) AND the top 6 by (same_class, recency)
    // so a freshly landed workspace build (e.g. `check --locked --message-format=short`)
    // is always considered even when an older build had slightly more files.
    let mut by_coverage: Vec<usize> = (0..candidates.len())
        .filter(|&i| beat.is_none() || is_same_class(candidates[i].2))
        .collect();
    if by_coverage.is_empty() {
        return None;
    }
    by_coverage.sort_by_key(|&i| {
        let (_, ref cand, kind, outputs) = candidates[i];
        (
            std::cmp::Reverse(is_same_class(kind)),
            std::cmp::Reverse(outputs),
            std::cmp::Reverse(cand.used),
        )
    });
    let mut by_recent: Vec<usize> = by_coverage.clone();
    by_recent.sort_by_key(|&i| {
        let (_, ref cand, kind, outputs) = candidates[i];
        (
            std::cmp::Reverse(is_same_class(kind)),
            std::cmp::Reverse(cand.used),
            std::cmp::Reverse(outputs),
        )
    });
    let mut shortlist: Vec<usize> = Vec::with_capacity(12);
    for idx in by_coverage
        .into_iter()
        .take(6)
        .chain(by_recent.into_iter().take(6))
    {
        if !shortlist.contains(&idx) {
            shortlist.push(idx);
        }
    }
    struct Seed {
        coverage: (usize, u64),
        at: usize,
        same_class: bool,
        kept: usize,
        far: usize,
        count: usize,
        manifest: Manifest,
        again: Vec<bool>,
        differences: Vec<Difference>,
        replanned: Vec<u32>,
        scripts: Vec<bool>,
    }
    let mut best: Option<Seed> = None;
    let time = time_before(&job.roots);
    for (pos, &at) in shortlist.iter().enumerate() {
        let (ref cand_recipe, ref candidate, kind, _) = candidates[at];
        let same_class = is_same_class(kind);
        let stored = store.record(candidate).unwrap_or_default();
        let manifest = match Manifest::decode_verified(&stored, cand_recipe, &candidate.key) {
            Ok(manifest) => manifest,
            Err(_) => continue,
        };
        if manifest.parts.is_empty() {
            continue;
        }
        // Quick workspace-identity filter: require at least one recorded
        // workspace file to exist at the same relative path here.
        let mut probes = manifest
            .inputs
            .iter()
            .filter(|i| i.root == roots::WORK && i.state.is_file())
            .take(4)
            .peekable();
        if probes.peek().is_some()
            && !probes.any(|i| job.roots.join(i.root, &i.path).is_some_and(|p| p.exists()))
        {
            continue;
        }
        let elsewhere = manifest.placed(&job.roots).err();
        if elsewhere.is_some() && manifest.pinned.is_empty() {
            continue;
        }
        let save_seen = pos + 1 < shortlist.len();
        let Ok(differences) = manifest.differences_with_seen(here, store, MOST, save_seen) else {
            continue;
        };
        let Ok(Stale {
            causes: _,
            again,
            scripts,
            replanned,
            ..
        }) = manifest.restore_parts(&differences, elsewhere.is_some(), true)
        else {
            continue;
        };
        let count = again.iter().filter(|a| **a).count();
        // Only seed when at least half of the recorded build's parts hold.
        if count * 2 > manifest.parts.len() {
            continue;
        }
        let kept = manifest.parts.len().saturating_sub(count);
        let far = count + 8 * replanned.len();
        let mut coverage = (0, 0);
        if let Some((near_far, near_kept, wanted)) = beat {
            if let Some(wanted) = wanted.filter(|w| !w.wanted.is_empty()) {
                coverage = wanted.coverage(&manifest, &again);
                // Reuse more of *this command's* work. An unrelated workspace
                // build can contain many more units while covering fewer here.
                if coverage <= wanted.kept {
                    continue;
                }
            } else if !(kept > near_kept && far < near_far) {
                continue;
            }
        }
        let better = best.as_ref().is_none_or(|b| {
            (same_class, coverage, kept, std::cmp::Reverse(far))
                > (b.same_class, b.coverage, b.kept, std::cmp::Reverse(b.far))
        });
        if better {
            best = Some(Seed {
                coverage,
                at,
                same_class,
                kept,
                far,
                count,
                manifest,
                again,
                differences,
                replanned,
                scripts,
            });
        }
    }
    let Seed {
        at,
        count,
        mut manifest,
        again,
        differences,
        replanned,
        scripts,
        ..
    } = best?;
    let candidate = &candidates[at].1;
    let mut leave = vec![false; manifest.outputs.len()];
    let mut kept = script_outputs(&manifest);
    let mut gone: HashSet<Digest> = HashSet::new();
    for (part, again) in manifest.parts.iter().zip(&again) {
        for &output in &part.outputs {
            if *again {
                leave[output as usize] = true;
                gone.insert(manifest.outputs[output as usize].digest);
            } else {
                kept.insert(output);
            }
        }
    }
    for (at, output) in manifest.outputs.iter().enumerate() {
        // Never write files outside the target directory when seeding.
        if output.root != roots::TARGET {
            leave[at] = true;
            continue;
        }
        if output.size > 0 && !kept.contains(&(at as u32)) && gone.contains(&output.digest) {
            leave[at] = true;
        }
    }
    let mut rerun: Vec<u32> = Vec::new();
    for (script, again) in manifest.scripts.iter().zip(&scripts) {
        if *again || leave[script.program as usize] {
            rerun.push(script.program);
            for &output in &script.outputs {
                leave[output as usize] = true;
            }
        }
    }
    let mut damaged = false;
    let how = crate::cas::Placing {
        build_tail: None,
        tree: true,
        leave: Some(&mut leave),
        time,
    };
    let restored = store.restore(candidate, &mut manifest, &job.roots, how, &mut damaged);
    let restored = match restored {
        Ok(Some(restored)) => restored,
        Ok(None) => {
            if damaged {
                store.forget(candidate.rejected(Some(manifest.detail)));
            }
            return None;
        }
        Err(e) => {
            log(job.name(), format_args!("could not seed target: {e:#}"));
            return None;
        }
    };
    let now = manifest.current_probes(&differences);
    store.count("build_seeded", 1);
    store.count("restored_bytes", restored.bytes);
    job.explain(&format!(
        "partial restore from another recipe {}",
        restored.phases(manifest.outputs.len())
    ));
    #[cfg(target_os = "linux")]
    crate::diag::adopt_plans_after_whole_build_restore(job, store, &manifest, Some(&leave));
    let reason = format!(
        "seeding empty target from another command's build in {} ms: {} of {} files placed, {} of {} compilations left out",
        begun.elapsed().as_millis(),
        restored.files,
        manifest.outputs.len(),
        count,
        manifest.parts.len(),
    );
    job.explain(&reason);
    log(job.name(), reason);
    let placed: Vec<bool> = leave.iter().map(|left| !left).collect();
    let owed = vec![false; manifest.outputs.len()];
    Some(Start {
        preserved_programs: restored.preserved_programs,
        placed,
        owed,
        other: true,
        prune_unused: true,
        manifest,
        again,
        now,
        replanned,
        rerun,
        light: Vec::new(),
        in_place: false,
        found_all: restored.files == 0,
        applied_paths: None,
        cost_ms: restored.cost_ms,
    })
}

/// Pre-seed an empty target directory (such as `rust-analyzer`'s shared
/// `cargo.targetDir`) from the best compatible recorded whole build of
/// `workspace_root` in `cache_dir`.
///
/// Constructs the `TARGET` root directly from `target_dir` (never climbing to
/// an ancestor `CACHEDIR.TAG`), rejects any output path containing `..` or
/// absolute components, only writes files inside `target_dir`, skips
/// non-blockingly when another process holds the target OFD lock, requires no
/// manifest/target replanning (`replanned.is_empty()`), leaves out stale or
/// path-pinned parts and build scripts whose inputs changed, and aborts early
/// if `cancelled` is set.
///
/// Returns the number of restored files (`0` if `target_dir` is already
/// populated, busy, cancelled, or no compatible build exists).
#[cfg(target_os = "linux")]
pub fn seed_target_for_workspace(
    cache_dir: &Path,
    workspace_root: &Path,
    target_dir: &Path,
    rustup_toolchain: Option<&str>,
    extra_env: &BTreeMap<OsString, OsString>,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Result<usize> {
    use std::path::Component;
    use std::sync::atomic::Ordering;

    if cancelled.load(Ordering::Acquire)
        || env::var_os("JATO_DISABLE").is_some_and(|v| v == "1")
        || env::var_os("JATO_WHOLE_BUILDS").is_some_and(|v| v == "0")
        || env::var_os("JATO_NEAR").is_some_and(|v| v == "0")
        || env::var_os("JATO_SEED").is_some_and(|v| v == "0")
        || env::var_os("JATO_RELOCATE").is_some_and(|v| v == "0")
    {
        return Ok(0);
    }

    let canon_ws =
        fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let resolved_target = if target_dir.is_absolute() {
        target_dir.to_path_buf()
    } else {
        canon_ws.join(target_dir)
    };
    let canon_target = roots::canonical_target(&resolved_target);
    let (Some(work_root), Some(target_root)) =
        (roots::Root::new(&canon_ws), roots::Root::new(&canon_target))
    else {
        return Ok(0);
    };
    let roots = Roots {
        work: Some(work_root),
        target: Some(target_root),
    };
    if !target_is_empty(&roots) {
        return Ok(0);
    }

    // Serialize non-blockingly with any concurrent `jato check`/`build`
    // targeting `canon_target`: pre-seeding is an optimization and must never
    // stall `rust-analyzer` startup or daemon shutdown.
    let _target_lock = match crate::ofd_lock::OfdLock::try_lock(
        cache_dir,
        "targets",
        crate::ofd_lock::key_offset("jato target lock v1", canon_target.as_os_str().as_bytes()),
    )
    .context("locking target dir for seeding")?
    {
        Some(lock) => lock,
        None => {
            log("ra-seed", "target dir is busy; skipping optional pre-seed");
            return Ok(0);
        }
    };

    // Re-check under the lock in case another process populated it first.
    if cancelled.load(Ordering::Acquire) || !target_is_empty(&roots) {
        return Ok(0);
    }

    let begun = Instant::now();
    let mut store = Store::open_at(cache_dir.to_path_buf())?;

    let mut env_map: BTreeMap<OsString, OsString> = env::vars_os().collect();
    // Never bleed the daemon's startup RUSTUP_TOOLCHAIN into a client that did not set one.
    match rustup_toolchain {
        Some(tc) => {
            env_map.insert(OsString::from("RUSTUP_TOOLCHAIN"), OsString::from(tc));
        }
        None => {
            env_map.remove(OsStr::new("RUSTUP_TOOLCHAIN"));
        }
    }
    env_map.remove(OsStr::new("RUSTC"));
    for (k, v) in extra_env {
        env_map.insert(k.clone(), v.clone());
    }
    let cargo_prog = crate::cargo_program()
        .map(|(p, _)| p)
        .unwrap_or_else(|_| OsString::from("cargo"));
    let request = Request {
        program: cargo_prog,
        args: vec![OsString::from("check")],
        cwd: canon_ws,
        env: env_map,
        spare: false,
    };
    let job = Job::build(request, "ra-seed", roots, Vec::new());
    let (env_tag, _) = build_profile_tag(&job);

    store.begin_read();
    let zero_recipe = [0u8; 32];
    let mut candidates = store
        .whole_builds(&env_tag, &zero_recipe)
        .unwrap_or_default();
    if candidates.is_empty() {
        log(
            "ra-seed",
            "no recorded whole builds match this toolchain/profile",
        );
        store.end_read();
        return Ok(0);
    }
    // Prefer check/clippy builds (`kind <= 1`) to restore `.rmeta`, build
    // scripts, and proc-macros without copying huge debug binaries; fall back
    // to build/test builds if no check/clippy build is cached.
    candidates.sort_by_key(|(_, cand, kind, outputs)| {
        let is_check_like = *kind <= 1;
        (
            std::cmp::Reverse(is_check_like),
            std::cmp::Reverse(*outputs),
            std::cmp::Reverse(cand.used),
        )
    });

    let mut here = Here::new(
        &job.roots,
        &job.request.env,
        &job.path,
        job.facts.width,
        job.facts.ansi,
    );
    struct SeedPick {
        at: usize,
        count: usize,
        manifest: Manifest,
        again: Vec<bool>,
        scripts: Vec<bool>,
    }
    let mut best: Option<SeedPick> = None;
    let time = time_before(&job.roots);
    for (at, (cand_recipe, candidate, _, _)) in candidates.iter().enumerate().take(8) {
        if cancelled.load(Ordering::Acquire) {
            store.end_read();
            return Ok(0);
        }
        let stored = store.record(candidate).unwrap_or_default();
        let manifest = match Manifest::decode_verified(&stored, cand_recipe, &candidate.key) {
            Ok(manifest) => manifest,
            Err(e) => {
                log(
                    "ra-seed",
                    format_args!("candidate {at}: decode failed: {e:#}"),
                );
                continue;
            }
        };
        if manifest.parts.is_empty() {
            log("ra-seed", format_args!("candidate {at}: no parts"));
            continue;
        }
        let mut probes = manifest
            .inputs
            .iter()
            .filter(|i| i.root == roots::WORK && i.state.is_file())
            .take(4)
            .peekable();
        if probes.peek().is_some()
            && !probes.any(|i| job.roots.join(i.root, &i.path).is_some_and(|p| p.exists()))
        {
            log(
                "ra-seed",
                format_args!("candidate {at}: workspace probe mismatch"),
            );
            continue;
        }
        let elsewhere = manifest.placed(&job.roots).err();
        if elsewhere.is_some() && manifest.pinned.is_empty() {
            log(
                "ra-seed",
                format_args!("candidate {at}: pinned without part map"),
            );
            continue;
        }
        let differences = match manifest.differences(&mut here, &mut store, MOST) {
            Ok(d) => d,
            Err(e) => {
                log(
                    "ra-seed",
                    format_args!("candidate {at}: differences exceeded: {e:?}"),
                );
                continue;
            }
        };
        let Stale {
            causes: _,
            again,
            scripts,
            replanned,
            ..
        } = match manifest.restore_parts(&differences, elsewhere.is_some(), true) {
            Ok(s) => s,
            Err(e) => {
                log(
                    "ra-seed",
                    format_args!("candidate {at}: stale_parts rejected: {e:?}"),
                );
                continue;
            }
        };
        // Standalone pre-seeding has no post-Cargo prune pass, so skip
        // candidates whose manifests/targets/lockfile changed (`replanned`).
        if !replanned.is_empty() {
            log(
                "ra-seed",
                format_args!(
                    "candidate {at}: skipped because manifests/targets changed ({} replanned)",
                    replanned.len()
                ),
            );
            continue;
        }
        let count = again.iter().filter(|a| **a).count();
        if count * 2 > manifest.parts.len() {
            log(
                "ra-seed",
                format_args!(
                    "candidate {at}: too many stale parts ({count}/{})",
                    manifest.parts.len()
                ),
            );
            continue;
        }
        best = Some(SeedPick {
            at,
            count,
            manifest,
            again,
            scripts,
        });
        break;
    }

    let Some(SeedPick {
        at,
        count,
        mut manifest,
        again,
        scripts,
    }) = best
    else {
        store.end_read();
        return Ok(0);
    };

    let candidate = &candidates[at].1;
    let mut leave = vec![false; manifest.outputs.len()];
    let mut kept = script_outputs(&manifest);
    let mut gone: HashSet<Digest> = HashSet::new();
    for (part, again) in manifest.parts.iter().zip(&again) {
        for &output in &part.outputs {
            if *again {
                leave[output as usize] = true;
                gone.insert(manifest.outputs[output as usize].digest);
            } else {
                kept.insert(output);
            }
        }
    }
    let is_safe_target_rel = |p: &Path| {
        !p.as_os_str().is_empty()
            && p.components()
                .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
    };
    for (idx, output) in manifest.outputs.iter().enumerate() {
        if output.root != roots::TARGET || !is_safe_target_rel(&output.path) {
            leave[idx] = true;
            continue;
        }
        if output.size > 0 && !kept.contains(&(idx as u32)) && gone.contains(&output.digest) {
            leave[idx] = true;
        }
    }
    for (script, again) in manifest.scripts.iter().zip(&scripts) {
        if *again || leave[script.program as usize] {
            leave[script.program as usize] = true;
            for &output in &script.outputs {
                leave[output as usize] = true;
            }
        }
    }

    if cancelled.load(Ordering::Acquire) || !target_is_empty(&job.roots) {
        store.end_read();
        return Ok(0);
    }

    let mut damaged = false;
    let how = crate::cas::Placing {
        build_tail: None,
        tree: true,
        leave: Some(&mut leave),
        time,
    };
    let restored = store.restore(candidate, &mut manifest, &job.roots, how, &mut damaged);
    store.end_read();
    let restored = match restored {
        Ok(Some(restored)) => restored,
        Ok(None) => {
            if damaged {
                store.forget(candidate.rejected(Some(manifest.detail)));
            }
            return Ok(0);
        }
        Err(e) => {
            log("ra-seed", format_args!("could not seed target: {e:#}"));
            return Ok(0);
        }
    };
    store.count("ra_seeded", 1);
    store.count("restored_bytes", restored.bytes);
    log(
        "ra-seed",
        format_args!(
            "pre-seeded rust-analyzer target in {} ms: {} of {} files placed, {} of {} compilations left out",
            begun.elapsed().as_millis(),
            restored.files,
            manifest.outputs.len(),
            count,
            manifest.parts.len(),
        ),
    );
    Ok(restored.files)
}

/// Preserve Path ordering, including the order of a directory's
/// descendants relative to siblings like `src-old`. Repeated comparisons
/// of absolute names otherwise walk the same parents many times.
fn sort_observations<T>(paths: &mut [(&PathBuf, T)]) {
    use std::path::Component;

    // Keep the temporary keys and their index bounded. Fall back for a
    // NUL in a path, since the keys use it to terminate normal components.
    let mut room = 4usize << 20;
    let fits = (128..=65_536).contains(&paths.len())
        && paths.iter().all(|(path, _)| {
            let name = path.as_os_str().as_bytes();
            let Some(left) = room.checked_sub(name.len()) else {
                return false;
            };
            room = left;
            !name.contains(&0)
        });
    if !fits {
        paths.sort_by_key(|(path, _)| *path);
        return;
    }

    paths.sort_by_cached_key(|(path, _)| {
        let mut key = Vec::with_capacity(1 + path.as_os_str().len() * 2);
        for part in path.components() {
            match part {
                Component::Prefix(_) => unreachable!("Unix paths have no prefix"),
                Component::RootDir => key.push(1),
                Component::CurDir => key.push(2),
                Component::ParentDir => key.push(3),
                Component::Normal(name) => {
                    key.push(4);
                    key.extend_from_slice(name.as_bytes());
                    key.push(0);
                }
            }
        }
        key
    });
}

/// Only names one to three components below an ancestor can be
/// part of a search. For an absolute workspace the last ancestor
/// is the root, so above[i] has exactly above.len() - i components.
/// Keep checking the actual prefix and suffix at every candidate.
fn short_search_levels(path: &Path, above: &[&Path]) -> std::ops::Range<usize> {
    let levels = above.len();
    if !above.last().is_some_and(|root| root.is_absolute()) {
        return 0..levels;
    }
    let depth = path.components().count();
    let first = (levels + 1).saturating_sub(depth).min(levels);
    let end = (levels + 4).saturating_sub(depth).min(levels);
    first..end
}

/// The directories in which git keeps the repositories a command looked
/// at: those named `.git`, those a file of that name leads to, as it does
/// in a worktree, and the one a worktree shares with the others.
fn git_directories(report: &Report) -> Vec<PathBuf> {
    let mut found: BTreeSet<PathBuf> = BTreeSet::new();
    let mut pointers = 0;
    let git = memchr::memmem::Finder::new(b".git");
    for (path, access) in &report.paths {
        // Only a literal .git component can supply a repository or
        // a pointer file. Avoid building prefixes for unrelated paths.
        if git.find(path.as_os_str().as_bytes()).is_none() {
            continue;
        }
        // The path as far as the name, whatever it leads to.
        let mut own = PathBuf::new();
        for part in path.components() {
            own.push(part);
            if part.as_os_str() == ".git" {
                found.insert(own);
                break;
            }
        }
        let pointer = access.kind == Kind::File
            && path.file_name() == Some(OsStr::new(".git"))
            && fs::metadata(path).is_ok_and(|meta| meta.len() <= 4096);
        if !pointer || pointers == 64 {
            continue;
        }
        pointers += 1;
        let Ok(text) = fs::read_to_string(path) else {
            continue;
        };
        let Some(named) = text.strip_prefix("gitdir:") else {
            continue;
        };
        let directory = path.parent().unwrap_or(path).join(named.trim());
        let shared = fs::read_to_string(directory.join("commondir"))
            .map(|common| directory.join(common.trim()));
        for place in [Some(directory), shared.ok()].into_iter().flatten() {
            // By the name a program was given and by where that leads.
            found.extend(fs::canonicalize(&place));
            found.insert(place);
        }
    }
    found.into_iter().collect()
}

/// Whether Cargo goes by the names in a directory it listed: where it
/// looks for the programs, tests and examples of a package, and where a
/// workspace finds its packages by a pattern. There it reads the manifest
/// of every directory it finds, and fails for one that has none. It lists
/// other directories too, to compare the times of a package's files with
/// what it built, and takes nothing from their names. In those it asks of
/// each directory whether a manifest is there, without reading it.
fn goes_by_names(directory: &Path, names: &[observe::ListedEntry], report: &Report) -> bool {
    fn name(path: &Path) -> Option<&str> {
        path.file_name().and_then(OsStr::to_str)
    }
    let looked_in = |path: &Path| match name(path) {
        Some("examples" | "tests" | "benches") => true,
        Some("bin") => path.parent().and_then(name) == Some("src"),
        _ => false,
    };
    if looked_in(directory) || directory.parent().is_some_and(looked_in) {
        return true;
    }
    let mut packages = 0;
    for entry in names {
        if !matches!(entry.kind, libc::DT_DIR | libc::DT_LNK) {
            continue;
        }
        let inside = directory.join(&entry.name);
        if entry.kind == libc::DT_DIR || inside.is_dir() {
            let manifest = report.paths.get(&inside.join("Cargo.toml"));
            if !manifest.is_some_and(|manifest| manifest.read && manifest.kind == Kind::File) {
                return false;
            }
            packages += 1;
        }
    }
    packages > 0
}

/// Whether `path` is inside a git repository's own directory, or asks
/// whether there is one.
fn of_git(path: &Path, repositories: &[PathBuf]) -> bool {
    repositories.iter().any(|dir| path.starts_with(dir))
}

/// Whether `path` is a directory on the way to one of `places`.
fn leads_to(path: &Path, places: &[PathBuf]) -> bool {
    places
        .iter()
        .any(|place| place != path && place.starts_with(path))
}

/// Consecutive wall times within a recording, including a final phase
/// when verification or staging declined to publish. Normally only whole
/// builds need the breakdown. A private trace includes individual units.
pub(crate) struct RecordMetrics {
    /// For successful native commands that could not be cached. Record
    /// the cause where it was observed, without inspecting diagnostic text.
    tool_decline: crate::stamps::Counter,
    phase: &'static str,
    since: Instant,
    fields: String,
    enabled: bool,
}

impl RecordMetrics {
    pub(crate) fn new(phase: &'static str, since: Instant, enabled: bool) -> Self {
        Self {
            tool_decline: crate::stamps::Counter::tool_declined_other,
            phase,
            since,
            fields: String::new(),
            enabled,
        }
    }

    pub(crate) fn finish(&mut self, kind: &str, begun: Instant) -> String {
        self.next("done");
        format!(
            "{kind} recording record_ms={}{}",
            begun.elapsed().as_millis(),
            self.fields
        )
    }

    pub(crate) fn next(&mut self, phase: &'static str) {
        if !self.enabled {
            return;
        }
        use std::fmt::Write;
        let now = Instant::now();
        let _ = write!(
            self.fields,
            " {}_ms={}",
            self.phase,
            now.duration_since(self.since).as_millis()
        );
        self.since = now;
        self.phase = phase;
    }
}

/// Check only a bounded prefix of the observed input, on the
/// very inode the compiler saw. A truncated character is inconclusive.
fn non_text_input(path: &Path, stamp: Option<Stamp>) -> bool {
    use std::os::unix::fs::OpenOptionsExt;
    let mut buf = [0; 4096];
    let Ok(mut file) = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    else {
        return false;
    };
    let Ok(count) = file.read(&mut buf) else {
        return false;
    };
    std::str::from_utf8(&buf[..count]).is_err_and(|e| e.error_len().is_some())
        && file.metadata().is_ok_and(|m| Some(Stamp::of(&m)) == stamp)
}

/// A linked compiler has already answered Cargo. Once its files are
/// staged, a worker can process another result while this one waits.
#[cfg(target_os = "linux")]
pub(crate) trait Recorder {
    fn staged(&mut self);
    fn resume(&mut self);
}

/// Keep large sets of private files within the normal worker limit.
/// At most one batch of 16 smaller units (128 MiB) can wait separately.
#[cfg(target_os = "linux")]
fn small_linked_unit(outputs: &[Output]) -> bool {
    outputs.len() <= 32
        && outputs
            .iter()
            .try_fold(8u64 << 20, |room, f| room.checked_sub(f.size))
            .is_some()
}

/// A whole build brings its constituent commands. A compiler or tool
/// may instead own a queue of peers waiting for this specific result.
pub enum Recording<'a> {
    Build(&'a Parts),
    Unit(&'a mut Option<crate::ofd_lock::OfdLock>),
    #[cfg(target_os = "linux")]
    Linked(
        &'a mut Option<crate::ofd_lock::OfdLock>,
        &'a mut dyn Recorder,
    ),
    /// Let Cargo proceed once the compiler's complete metadata and
    /// diagnostic plans have been captured, before waiting for the writer.
    #[cfg(target_os = "linux")]
    Metadata(
        &'a mut Option<crate::ofd_lock::OfdLock>,
        &'a mut dyn FnMut(),
    ),
}

/// A Cargo run started by a script can read before replacing a file.
/// Preserve the script's input even when both versions are identical.
/// The leading Cargo's special treatment of its own metadata cannot
/// apply here. Any path can be an input to another Cargo invocation.
struct TargetRewrites<'a> {
    report: &'a Report,
    // A compiler output and its public hard link can have different
    // change times. Cargo removes the former before examining the latter.
    removed: HashMap<(u64, u64), (&'a Path, &'a observe::Access)>,
    remaining: u64,
}

impl<'a> TargetRewrites<'a> {
    fn new(report: &'a Report) -> Self {
        let removed = report
            .cargo_links
            .iter()
            .filter_map(|path| {
                let a = report.paths.get(path)?;
                let stamp = a.stamp?;
                (a.nested_cargo && a.links == 2 && a.removed && !a.written && a.appeared)
                    .then_some(((stamp.dev, stamp.ino), (path.as_path(), a)))
            })
            .collect();
        Self {
            report,
            removed,
            remaining: crate::cas::Predecessors::REPLACED_BY_CARGO as u64,
        }
    }

    /// Describe only the observed refusal. A nested Cargo can read any
    /// filename as configuration, including its own compiler cache.
    fn read_detail(
        &self,
        job: &Job,
        rel: &Path,
        a: &observe::Access,
        proof: &'static str,
    ) -> String {
        let owner =
            match a.replacement_owner(job.scope == Scope::Build, job.tool, &self.report.programs) {
                "unknown" if a.stray => "stray",
                owner => owner,
            };
        let class = if rel.ends_with(".rustc_info.json") {
            "rustc_info"
        } else if Manifest::is_build_script_out_path(rel) {
            "script_out"
        } else if in_fingerprint_dir(rel) {
            "fingerprint"
        } else {
            "target_other"
        };
        format!(
            " (owner={owner} path_class={class} read={} probe={} update={} removal={} capture={} proof={proof})",
            u8::from(a.read),
            u8::from(a.probed),
            u8::from(a.updated),
            u8::from(a.tried_removal),
            a.capture_outcome(),
        )
    }

    /// The two names must be accounted for both before and after. Do
    /// not infer identity from a matching filename or an mtime.
    fn paired(&self, path: &Path, a: &observe::Access, now: Stamp, digest: Digest) -> bool {
        if !a.tried_removal || !self.report.cargo_links.contains(path) {
            return false;
        }
        let Some(old) = a.stamp else { return false };
        let Some(&(other, peer)) = self.removed.get(&(old.dev, old.ino)) else {
            return false;
        };
        other != path
            && peer.first < a.first
            && peer.mode == a.mode
            && peer.by == a.by
            && peer.stamp.is_some_and(|s| {
                s.same_contents(&old) && self.report.predecessors.get(&s) == Some(&digest)
            })
            && fs::symlink_metadata(other).is_ok_and(|m| Stamp::of(&m) == now)
    }

    /// Reuse a verified digest for a settled stamp, or re-read through
    /// a descriptor without following links. Count both misses and failed
    /// attempts against the build's verification budget.
    fn matches(
        &mut self,
        store: &Store,
        path: &Path,
        now: Stamp,
        before: Digest,
    ) -> Result<(), &'static str> {
        let stamps = store.stamps();
        let digest = if let Some(digest) = stamps.get(&now) {
            digest
        } else {
            let Some(left) = self.remaining.checked_sub(now.size.max(4096)) else {
                return Err("verify_failed_or_budgeted");
            };
            self.remaining = left;
            let Some(digest) = crate::cas::after_update(stamps, path, now) else {
                return Err("verify_failed_or_budgeted");
            };
            stamps.put(&now, digest);
            digest
        };
        if digest != before {
            return Err("changed_bytes");
        }
        if !fs::symlink_metadata(path).is_ok_and(|m| Stamp::of(&m) == now) {
            return Err("verify_failed_or_budgeted");
        }
        Ok(())
    }

    /// A replacement by Cargo, a file Cargo removed and a compiler
    /// recreated, or a generated file a tool read before replacing it.
    fn condition(
        &mut self,
        store: &Store,
        path: &Path,
        rel: &Path,
        a: &observe::Access,
        meta: &fs::Metadata,
    ) -> Result<State, &'static str> {
        use std::os::unix::fs::MetadataExt;
        // A linker can unlink its old output and an archiver can
        // rename over it after reading. Require one script, one name and
        // identical contents and permissions. Remember the old file
        // as an input even though the script wrote that name.
        let generated = !a.nested_cargo
            && a.written
            && a.kind == Kind::File
            && a.read
            && (a.tried_removal || a.read_then_replaced_by_one_script())
            && !a.executed
            && Manifest::is_build_script_out_path(rel);
        if a.link.is_some()
            || (!a.nested_cargo && a.kind == Kind::File && (a.links != 1 || meta.nlink() != 1))
        {
            return Err("links");
        }
        if !(a.nested_cargo || generated)
            || a.origin.is_some()
            || a.updated
            || a.exclusive_create
            || a.stray
            || a.own_read
            || a.own_wrote
            || a.by.len() != 1
        {
            return Err("ownership_or_order");
        }
        if observe::file_mode(meta) != a.mode {
            return Err("size_or_mode");
        }
        if a.written {
            if a.removed || a.appeared || !a.created || a.first >= a.made || a.by[0] != a.wrote {
                return Err("ownership_or_order");
            }
            if a.kind == Kind::Dir
                && meta.is_dir()
                && a.tried_removal
                && !a.executed
                && a.listing.is_some()
            {
                return Ok(State::observed_directory(a));
            }
        } else if !a.removed
            || !a.appeared
            || !a.tried_removal
            || a.read
            || (a.executed && (a.links != 1 || meta.nlink() != 1))
        {
            return Err("ownership_or_order");
        }
        if a.kind != Kind::File || !meta.is_file() {
            return Err("ownership_or_order");
        }
        let old = a.stamp.ok_or("no_predecessor")?;
        if old.size != meta.len() {
            return Err("size_or_mode");
        }
        let &digest = self.report.predecessors.get(&old).ok_or("no_predecessor")?;
        let now = Stamp::of(meta);
        let state = match (a.links, meta.nlink()) {
            // Cargo removed the old compiler output. An observed unit
            // supplied the replacement and Cargo ran it. An execution
            // before removal would have set read on the old file.
            (1, 1) if !a.written && a.executed && crate::manifest::executable(path) => {
                State::Program(digest, a.mode, 1)
            }
            (1, 1)
                if !a.executed
                    && (generated || !(a.read && a.tried_removal))
                    && crate::manifest::updatable(path) =>
            {
                State::Update(digest, a.mode, 1)
            }
            (2, 2) if !a.written && self.report.cargo_links.contains(path) => {
                State::File(digest, a.mode, 2)
            }
            (1, 2) if self.paired(path, a, now, digest) => {
                if a.executed {
                    State::Program(digest, a.mode, 2)
                } else {
                    State::File(digest, a.mode, 2)
                }
            }
            (1, 1) => return Err("ownership_or_order"),
            _ => return Err("links"),
        };
        self.matches(store, path, now, digest)?;
        Ok(state)
    }
}

/// Turn what was observed into a cache entry. An error says why this run
/// cannot be reused.
fn record(
    job: &Job,
    store: &mut Store,
    recipe: &Digest,
    ran: &Ran,
    report: &Report,
    recording: Recording<'_>,
    timing: &mut RecordMetrics,
) -> Result<Manifest, String> {
    let mut no_queue = None;
    #[cfg(target_os = "linux")]
    let mut staged_reply = None;
    #[cfg(target_os = "linux")]
    let mut linked = None;
    let (parts, queue) = match recording {
        Recording::Build(parts) => (Some(parts), &mut no_queue),
        Recording::Unit(queue) => (None, queue),
        #[cfg(target_os = "linux")]
        Recording::Linked(queue, recorder) => {
            linked = Some(recorder);
            (None, queue)
        }
        #[cfg(target_os = "linux")]
        Recording::Metadata(queue, reply) => {
            staged_reply = Some(reply);
            (None, queue)
        }
    };
    if let Some(why) = &report.incomplete {
        timing.tool_decline = crate::stamps::Counter::tool_declined_incomplete;
        return Err(why.clone());
    }
    if let Some(why) = parts.and_then(|p| p.unusable.as_ref()) {
        return Err(why.clone());
    }
    let mut temporary = HashMap::new();
    if let Some(parts) = parts {
        for (place, disagreement) in &parts.differing {
            let made_by_build = parts.outputs.contains_key(place)
                || job.roots.join(place.0, &place.1).is_some_and(|path| {
                    report.paths.get(&path).is_some_and(|access| {
                        access.written && (access.created || place.0 == roots::TARGET)
                    })
                });
            if made_by_build {
                continue;
            }
            if temporary.len() < 16
                && let Some((at, pair)) = parts.temporary_supplier(place, report, &job.roots)
            {
                temporary.insert(at, pair);
                continue;
            }
            let path = job.roots.join(place.0, &place.1).unwrap_or_default();
            return Err(parts.disagreement(place, disagreement, &path));
        }
    }
    if report.network {
        return Err("it used the network".into());
    }
    if let Some((socket, caller)) = report.sockets.iter().find(|(s, _)| !harmless_socket(s)) {
        return Err(format!(
            "{} talked to a service at {}",
            named(Some(caller)),
            socket.display()
        ));
    }
    let (Some(stdout), Some(stderr)) = (&ran.stdout, &ran.stderr) else {
        return Err("it printed more than can be kept".into());
    };
    let roots = &job.roots;
    let mut manifest = Manifest::default();
    let mut bound_input = false;
    let mut outputs: Vec<(u8, PathBuf, PathBuf)> = Vec::new();
    // A compiler and its linker rewrite their outputs completely. Some
    // do so in the file an earlier build left, or after moving it aside.
    // What that file held does not change what they write.
    let artifacts = if job.facts.compiles() {
        reported_artifacts(
            stderr,
            &job.request.cwd,
            roots.path(roots::TARGET),
            job.mounted(),
        )
    } else {
        Vec::new()
    };
    // What this command made itself, here or in one of its parts, cannot
    // also be something it depended on.
    let mut made: HashSet<Place> = parts
        .map(|parts| parts.outputs.keys().cloned().collect())
        .unwrap_or_default();
    // So is what an earlier build made that this one started from: the
    // two are one build, of which this run made only what had changed.
    let start = parts.and_then(|parts| parts.start.as_ref());
    let mut carried: HashMap<Place, &Output> = HashMap::new();
    // What of the earlier build is none of this one's. Where Cargo
    // planned the build again: what a compilation wrote that Cargo no
    // longer asked about, with any copy of it under another name that it
    // did not ask about either, what a build script wrote whose program
    // went that way, and what Cargo kept for itself in a directory it had
    // nothing to do with this time. And wherever a build script ran
    // again: what it had written before and did not write now. Keep the
    // record separate from what may stay in an already populated target.
    let (dropped, fresh_selection) = start
        .zip(parts)
        .map_or_else(Default::default, |(start, parts)| {
            start.dropped(roots, report, parts)
        });
    if let Some(start) = start
        && start.replanned.is_empty()
        && !start.prune_unused
        && !start.rerun.is_empty()
    {
        let unasked = dropped.iter().filter(|dropped| **dropped).count();
        if unasked != 0 {
            let line = format!(
                "{unasked} compilations of another command are no part of this build: a build script had to run again, and Cargo did not ask about them"
            );
            job.explain(&line);
            log(job.name(), line);
        }
    }
    let mut gone: HashSet<Place> = HashSet::new();
    let replaced = parts.map(Parts::replaced_companions).unwrap_or_default();
    if let (Some(start), Some(parts)) = (start, parts) {
        gone.extend(
            replaced
                .iter()
                .map(|&i| start.place(i))
                .filter(|place| !parts.outputs.contains_key(place)),
        );
    }
    let mut superseded_scripts = Vec::new();
    if let Some(start) = start {
        let base = &start.manifest;
        let mut theirs = script_outputs(base);
        let mut bytes: HashSet<Digest> = HashSet::new();
        for (part, dropped) in base.parts.iter().zip(&dropped) {
            theirs.extend(&part.outputs);
            if *dropped {
                for &output in &part.outputs {
                    gone.insert(start.place(output));
                    bytes.insert(base.outputs[output as usize].digest);
                }
            }
        }
        // A changed script can make the new record smaller. It need
        // not remove another command's unchanged files from the target
        // that already held them. Nothing replaced or retimed qualifies.
        let narrowing = !start.other
            && start.replanned.is_empty()
            && !start.rerun.is_empty()
            && !base.theirs.is_empty()
            && dropped.contains(&true);
        let mut unused = HashSet::new();
        let mut unused_copies = HashSet::new();
        if fresh_selection || narrowing {
            // The workspace may also have published a dependency at
            // the top of its profile. Exclude the second name only if
            // this command never used it. A dependency can supply the
            // original to this build without needing that public copy.
            let mut products = HashMap::new();
            for (i, part) in base.parts.iter().enumerate() {
                if !fresh_selection && base.theirs.binary_search(&(i as u32)).is_err() {
                    continue;
                }
                let intact = narrowing
                    && start.found_all
                    && !start.again[i]
                    && part.outputs.iter().all(|&at| start.placed[at as usize]);
                if intact && dropped[i] {
                    unused.extend(&part.outputs);
                }
                for &at in &part.outputs {
                    if let Some(item) = ProfileProduct::source(&base.outputs[at as usize]) {
                        products
                            .entry(item)
                            .and_modify(|ok| *ok &= intact)
                            .or_insert(intact);
                    }
                }
            }
            let read: HashSet<_> = base
                .parts
                .iter()
                .flat_map(|p| p.reads.iter().copied())
                .collect();
            for &at in &base.ours {
                let file = &base.outputs[at as usize];
                if !theirs.contains(&at)
                    && !read.contains(&at)
                    && let Some(copy) = ProfileProduct::published(file)
                    && let Some(&intact) = products.get(&copy)
                    && let Some(path) = roots.join(file.root, &file.path)
                    && !report.paths.contains_key(&path)
                {
                    gone.insert(start.place(at));
                    if intact && start.placed[at as usize] {
                        unused.insert(at);
                        unused_copies.insert(path);
                    }
                }
            }
        }
        for (at, output) in base.outputs.iter().enumerate() {
            let copy = output.size > 0
                && bytes.contains(&output.digest)
                && !theirs.contains(&(at as u32))
                && output.root == roots::TARGET;
            if copy
                && let Some(path) = roots.join(output.root, &output.path)
                && !report.paths.contains_key(&path)
            {
                gone.insert((output.root, output.path.clone()));
            }
        }
        if !start.replanned.is_empty()
            || start.prune_unused
            || dropped.contains(&true)
            || (fresh_selection && !gone.is_empty())
        {
            let touched: HashSet<&Path> = report
                .paths
                .keys()
                .filter_map(|path| path.parent())
                .collect();
            // Cargo writes a Make depfile beside each final artifact. A
            // shared profile directory can survive the removal of one bin.
            // Match the recorded Cargo output and the target in its rule
            // before dropping it. A freshly written depfile belongs here.
            let mut dep_targets: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
            for (root, artifact) in &gone {
                if *root == roots::TARGET
                    && artifact.extension() != Some(OsStr::new("d"))
                    && let Some(path) = roots.join(*root, artifact)
                {
                    dep_targets
                        .entry(artifact.with_extension("d"))
                        .or_default()
                        .push(path);
                }
            }
            for &at in &base.ours {
                let output = &base.outputs[at as usize];
                if output.root == roots::TARGET
                    && let Some(path) = roots.join(output.root, &output.path)
                {
                    let target = dep_targets
                        .get(&output.path)
                        .filter(|_| {
                            !report.paths.contains_key(&path)
                                && !parts.is_some_and(|p| {
                                    p.outputs.contains_key(&(output.root, output.path.clone()))
                                })
                        })
                        .and_then(|artifacts| cargo_depfile_target(&path, artifacts));
                    if target.is_some() || path.parent().is_some_and(|dir| !touched.contains(dir)) {
                        gone.insert((output.root, output.path.clone()));
                    }
                    if target.is_some_and(|file| unused_copies.contains(file)) {
                        unused.insert(at);
                    }
                }
            }
        }
        let ran: HashSet<Place> = report
            .programs
            .iter()
            .map(|program| {
                let (root, rel) = roots.split(program);
                (root, rel.to_owned())
            })
            .collect();
        let written_now = |place: &Place| {
            parts.is_some_and(|parts| parts.outputs.contains_key(place))
                || roots.join(place.0, &place.1).is_some_and(|path| {
                    report.paths.get(&path).is_some_and(|access| access.written)
                })
        };
        // What a script that ran again found in the target directory as
        // its earlier run had left it, and looked at without writing it:
        // a file it only writes where there is none. This run went by
        // it, so it is the build's still. Taken away, the record would
        // name a file as it was found that is no longer there, and hold
        // nowhere, not even where it was made. A script that was answered
        // from its record opened nothing: there the record says what it
        // went by, and so for a compiler the script started.
        let found_now = |place: &Place| {
            place.0 == roots::TARGET
                && roots.join(place.0, &place.1).is_some_and(|path| {
                    let found = match report.paths.get(&path) {
                        Some(access) => {
                            access.kind == Kind::File
                                && access.link.is_none()
                                && !access.removed
                                && !access.written
                                && !access.stray
                        }
                        None => parts.is_some_and(|parts| {
                            !parts.removed.contains(place)
                                && matches!(parts.inputs.get(place), Some((None, State::File(..))))
                        }),
                    };
                    found && fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file())
                })
        };
        for (index, script) in base.scripts.iter().enumerate() {
            let program = start.place(script.program);
            let outputs = script.outputs.iter().map(|at| start.place(*at));
            let dropped = gone.contains(&program);
            let reran = ran.contains(&program);
            superseded_scripts.push(dropped || reran);
            if dropped {
                gone.extend(outputs);
            } else if reran {
                // What a light script's Cargo held in its profiles was
                // left there for it, and is the build's for as long as
                // it is there.
                let light = start.light.binary_search(&(index as u32)).is_ok();
                // Not so where a build script of that Cargo's own ran
                // again, as Cargo's new transcript of it says: what its
                // earlier run left in the unit's directory, and this one
                // neither wrote nor looked at, goes as it does for a
                // script of the build's own.
                let mut ran_again: Vec<&Path> = Vec::new();
                if light {
                    for &at in &script.outputs {
                        let file = &base.outputs[at as usize];
                        if file.root == roots::TARGET
                            && let Some(unit) = script_unit_dir(&file.path)
                            && !ran_again.contains(&unit)
                            && written_now(&start.place(at))
                        {
                            ran_again.push(unit);
                        }
                    }
                }
                let kept = |at: u32| {
                    light
                        && start.placed[at as usize]
                        && !ran_again
                            .iter()
                            .any(|unit| base.outputs[at as usize].path.starts_with(unit))
                        && roots
                            .join(start.place(at).0, &start.place(at).1)
                            .is_some_and(|path| {
                                !report.paths.get(&path).is_some_and(|a| a.removed)
                                    && fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file())
                            })
                };
                gone.extend(
                    script
                        .outputs
                        .iter()
                        .filter(|at| !kept(**at))
                        .map(|at| start.place(*at))
                        .filter(|place| !written_now(place) && !found_now(place)),
                );
            }
        }
        // What Cargo keeps of a unit is carried only where someone answers
        // for the unit: Cargo, which looked into the unit's directory in
        // this run, or a compiler or build script of the earlier build
        // whose files are kept, and with them what it examined. A record
        // nobody answers for would be put back with a new time after a
        // change no compiler has seen, for the command whose unit it is
        // to take for up to date.
        {
            let looked: HashSet<&Path> = report
                .paths
                .keys()
                .filter_map(|path| path.parent())
                .collect();
            let stays = |at: u32| start.placed[at as usize] && !gone.contains(&start.place(at));
            // The units someone of the earlier build wrote for, and those
            // of them whose files stay.
            let mut known: HashSet<(&Path, &[u8])> = HashSet::new();
            let mut kept: HashSet<(&Path, &[u8])> = HashSet::new();
            let mut note = |at: u32, stays: bool| {
                let file = &base.outputs[at as usize];
                if file.root == roots::TARGET {
                    units_named(&file.path, |unit| {
                        known.insert(unit);
                        if stays {
                            kept.insert(unit);
                        }
                    });
                }
            };
            for part in &base.parts {
                for &output in &part.outputs {
                    note(output, stays(output));
                }
            }
            // A build script that wrote nothing names no unit. What
            // Cargo keeps of such a one is told from nobody's only while
            // every script of the earlier build is still there or ran.
            let mut every_script = true;
            for (script, superseded) in base.scripts.iter().zip(&superseded_scripts) {
                let there = !superseded && stays(script.program);
                every_script &= there || ran.contains(&start.place(script.program));
                for &output in &script.outputs {
                    note(output, there && stays(output));
                }
            }
            let mut nobodys = Vec::new();
            for &at in &base.ours {
                let file = &base.outputs[at as usize];
                if file.root == roots::TARGET
                    && start.placed[at as usize]
                    && let Some(unit) = cargo_unit(&file.path)
                    && !kept.contains(&unit)
                    && (known.contains(&unit) || !every_script)
                    && let Some(path) = roots.join(file.root, &file.path)
                    && path.parent().is_some_and(|dir| !looked.contains(dir))
                {
                    nobodys.push((file.root, file.path.clone()));
                }
            }
            gone.extend(nobodys);
        }
        if fresh_selection && !gone.is_empty() {
            log(
                job.name(),
                format_args!(
                    "Cargo found the selection fresh. Leaving {} files out of this record and in the target, including {} unused compilations",
                    gone.len(),
                    dropped.iter().filter(|dropped| **dropped).count(),
                ),
            );
        } else if !gone.is_empty() {
            log(
                job.name(),
                format_args!(
                    "excluding {} files of the earlier build that are no part of this one: of {} compilations Cargo did not ask about, and what build scripts wrote that have gone or ran again",
                    gone.len(),
                    dropped.iter().filter(|dropped| **dropped).count(),
                ),
            );
        }
        start.keep_companions(&mut unused, &ran);
        // The directories that leaves empty go with it, the deepest
        // first.
        let cleanup = roots
            .path(roots::TARGET)
            .filter(|_| !gone.is_empty())
            .and_then(|target| crate::target_cleanup::Target::open(target).ok());
        let mut emptied: BTreeSet<PathBuf> = BTreeSet::new();
        for (at, (output, placed)) in base.outputs.iter().zip(&start.placed).enumerate() {
            if *placed
                && !start.preserved_programs.contains(&at)
                && !unused.contains(&(at as u32))
                && (!start.other || (start.prune_unused && !start.in_place))
                && output.root == roots::TARGET
                && gone.contains(&(output.root, output.path.clone()))
                && crate::split_debug::unit_name(&output.path).is_none()
                && let Some(path) = roots.join(output.root, &output.path)
                && let Some(cleanup) = &cleanup
                && cleanup.remove_file(&path).is_ok()
            {
                cleanup.note_parents(&path, &mut emptied);
            }
        }
        if let Some(cleanup) = cleanup {
            for directory in emptied.iter().rev() {
                let _ = cleanup.remove_dir(directory);
            }
        }
    }
    if let Some(start) = start {
        for (output, placed) in start.manifest.outputs.iter().zip(&start.placed) {
            if *placed && !gone.contains(&(output.root, output.path.clone())) {
                // And the directories it made to put its files in, which
                // were there for this run to find.
                for directory in output.path.ancestors().skip(1) {
                    if directory.as_os_str().is_empty()
                        || !made.insert((output.root, directory.to_owned()))
                    {
                        break;
                    }
                }
                let place = (output.root, output.path.clone());
                made.insert(place.clone());
                carried.insert(place, output);
            }
        }
    }
    // What the earlier build's light scripts' Cargos held in their
    // profiles and found there again: this build's own, whether such a
    // Cargo only read a file of it or read it and then wrote it anew, as
    // it does with what it remembers of a unit it makes again.
    let mut kept_for_cargo: HashSet<Place> = HashSet::new();
    // The profiles such a Cargo keeps them in.
    let mut kept_profiles: HashSet<&Path> = HashSet::new();
    if let Some(start) = start {
        for &script in &start.light {
            for at in start.manifest.kept_with_cargo(script as usize) {
                let place = start.place(at);
                if start.placed[at as usize] && carried.contains_key(&place) {
                    let output = &start.manifest.outputs[at as usize];
                    if let Some((profile, _)) = cargo_dep_unit(&output.path) {
                        kept_profiles.insert(profile);
                    }
                    kept_for_cargo.insert(place);
                }
            }
        }
    }
    // Who examined each input, for a build that will start from this one.
    // The inputs something other than a compiler of Cargo's examined, and
    // among them the files Cargo itself only asked about.
    let mut conditional_outputs = parts
        .map(|p| p.conditional_outputs.clone())
        .unwrap_or_default();
    let mut rewritten = HashSet::new();
    let mut own: HashSet<Place> = HashSet::new();
    let mut asked: HashSet<Place> = HashSet::new();
    // Among the build's own inputs, those only its own program examined;
    // and every place that program or what it started examined this time.
    let mut cargos: HashSet<Place> = HashSet::new();
    let mut examined_now: HashSet<Place> = HashSet::new();
    // Files a build script replaced after it had examined them, which
    // have it run again wherever a build starts from this record: how
    // many, and what there is to say about the first.
    let mut rerun_note: (usize, Option<String>) = (0, None);
    // Those its own program read or listed, those a program examined
    // that nobody can have run again, and for each build script, by its
    // number less one, the places it examined and wrote to.
    let mut read_own: HashSet<Place> = HashSet::new();
    let mut strayed: HashSet<Place> = HashSet::new();
    let mut scripts_did: Vec<(Vec<Place>, Vec<Place>)> =
        vec![Default::default(); report.programs.len()];
    // What the command's own program wrote, and everything written this
    // time by it or by what it started.
    let mut ours: HashSet<Place> = HashSet::new();
    let mut made_now: HashSet<Place> = HashSet::new();
    // Only a tool's own completed writes discharge a script's probes.
    // Build the index once rather than searching all tools for every
    // temporary object in a native library.
    let program = |number: u16| {
        report
            .programs
            .get(usize::from(number).wrapping_sub(1))
            .map(PathBuf::as_path)
            .unwrap_or(Path::new("build script"))
    };
    let mut rewrites = TargetRewrites::new(report);
    let mut script_outputs = HashMap::new();
    if let Some(parts) = parts {
        for child in &parts.scripted {
            for place in &child.wrote {
                let first = script_outputs.entry(place).or_insert(child);
                if child.window.after < first.window.after {
                    *first = child;
                }
            }
        }
    }
    // Programs this run started from inside the target directory.
    let mut started: Vec<(Place, PathBuf)> = Vec::new();
    // What ran as a program from the target directory under a build
    // script, with the scripts it ran under.
    let mut ran_by: Vec<(Place, Vec<u16>)> = Vec::new();
    // The names found in each listed directory. Those that turn out to be
    // this command's own outputs are taken out before they are recorded.
    let mut listings: HashMap<Place, Vec<observe::ListedEntry>> = HashMap::new();
    let mut recreated_dirs = Vec::new();
    let mut repopulated = HashMap::new();
    let mut watched: BTreeSet<Vec<u8>> = BTreeSet::new();
    let repositories = match job.scope {
        Scope::Build => git_directories(report),
        Scope::Unit => Vec::new(),
    };
    let homes: Vec<PathBuf> = [roots::WORK, roots::TARGET]
        .iter()
        .filter_map(|root| job.roots.path(*root).map(Path::to_owned))
        // realpath walks to our own executable as well. Its ancestors
        // must not turn into workspace-relative prerequisites.
        .chain(crate::roots::own_jato_paths().iter().cloned())
        .collect();
    let cargo_searched = match job.scope {
        Scope::Unit => job.cargo_searched(),
        Scope::Build => Vec::new(),
    };
    // A proc macro runs in the compiler and can ask readlink about a
    // file which rustc also opened normally. Include transitive macros,
    // whose names do not occur in this compiler's command line.
    let plugins = job.scope == Scope::Unit
        && report.paths.iter().any(|(path, a)| {
            a.kind == Kind::File
                && a.read
                && !a.created
                && shared_library(path)
                && (matches!(roots.split(path).0, roots::WORK | roots::TARGET)
                    || job.facts.externs.contains(path))
        });
    // Classify each path once. The pre-scan and the parallel readers
    // must use the same spelling and exclusions as the ordered pass.
    let mut paths: Vec<_> = report
        .paths
        .iter()
        .filter_map(|(path, access)| {
            let (root, rel) = job.recorded_path(path)?;
            Some((path, (access, root, rel)))
        })
        .collect();
    sort_observations(&mut paths);
    // For whole builds with tens of thousands of observed paths, parallelize
    // symlink_metadata / metadata / lock-free stamp lookup / digest / Cargo
    // dep-info reads across worker threads before the exact deterministic
    // sequential classification pass.
    struct PathPrep {
        now: io::Result<fs::Metadata>,
        file_digest: Option<Result<Digest, String>>,
        watched: Vec<Vec<u8>>,
        dep_error: Option<String>,
    }
    let parallel = job.scope == Scope::Build && report.paths.len() >= 512 && !paths.is_empty();
    let mut prepped: Vec<Option<PathPrep>> = if parallel {
        let mut prelim_made = made.clone();
        for &(_, (access, root, rel)) in &paths {
            if access.written {
                prelim_made.insert((root, rel.to_owned()));
            }
        }
        let stamps = store.stamps();
        let shared_stamps = store.shared_stamps().map(|s| s.as_ref());
        let most = std::thread::available_parallelism().map_or(8, |n| n.get());
        let threads = most.clamp(2, 16);
        let each = paths.len().div_ceil(threads);
        type PrepLane = (Vec<Option<PathPrep>>, u64);
        let lanes: Vec<PrepLane> = std::thread::scope(|scope| {
            let handles: Vec<_> = paths
                .chunks(each)
                .map(|chunk| {
                    let prelim_made = &prelim_made;
                    let repositories = &repositories;
                    let homes = &homes;
                    scope.spawn(move || {
                        let mut out = Vec::with_capacity(chunk.len());
                        let mut hashed = 0u64;
                        for &(path, (access, root, rel)) in chunk {
                            let examined = !(access.written || access.removed || access.executed);
                            let listing = access.listing.as_ref().filter(|names| {
                                access.listed_by_others || goes_by_names(path, names, report)
                            });
                            let passed = examined
                                && access.kind == Kind::Dir
                                && listing.is_none()
                                && access.link.is_none();
                            let git_cargo = examined
                                && (of_git(path, repositories)
                                    || (passed && leads_to(path, repositories)));
                            if (git_cargo && !access.others) || (passed && leads_to(path, homes)) {
                                out.push(None);
                                continue;
                            }
                            let now = fs::symlink_metadata(path);
                            let mut file_digest = None;
                            let mut watched_local = Vec::new();
                            let mut dep_error = None;
                            if !access.written
                                && !access.removed
                                && !access.created
                                && access.kind == Kind::File
                                && !prelim_made.contains(&(root, rel.to_owned()))
                            {
                                if root == roots::TARGET {
                                    let name = path
                                        .file_name()
                                        .and_then(OsStr::to_str)
                                        .unwrap_or_default();
                                    if name.starts_with("dep-") {
                                        match fs::read(path).ok().and_then(|b| cargo_env_deps(&b)) {
                                            Some(names) => watched_local.extend(names),
                                            None => {
                                                dep_error = Some(format!(
                                                    "{} does not say which variables Cargo watches",
                                                    path.display()
                                                ));
                                            }
                                        }
                                    } else if matches!(name, "stdout" | "output")
                                        && let Ok(printed) = fs::read(path)
                                    {
                                        watched_local.extend(script_env_deps(&printed));
                                    }
                                }
                                if dep_error.is_none()
                                    && !access.executed
                                    && *path != Path::new("/etc/ld.so.cache")
                                    && !(root == roots::TARGET
                                        && rel == Path::new(".rustc_info.json"))
                                {
                                    let first = access.stamp.unwrap();
                                    file_digest = Some(match fs::metadata(path) {
                                        Err(_) => Err(format!(
                                            "{} went away while it ran",
                                            path.display()
                                        )),
                                        Ok(meta) => {
                                            let stamp = Stamp::of(&meta);
                                            let renamed = first.same_contents(&stamp)
                                                && (std::os::unix::fs::MetadataExt::nlink(&meta)
                                                    != access.links
                                                    || (root == roots::TARGET
                                                        && stamp.ctime >= first.ctime
                                                        && matches!(
                                                            path.extension()
                                                                .and_then(OsStr::to_str),
                                                            Some("rmeta" | "rlib" | "so")
                                                        )));
                                            if stamp != first
                                                && (!renamed
                                                    || crate::observe::file_mode(&meta)
                                                        != access.mode)
                                            {
                                                Err(format!(
                                                    "{} changed while it ran",
                                                    path.display()
                                                ))
                                            } else {
                                                match crate::cas::digest_for_check(
                                                    path,
                                                    stamp,
                                                    root == roots::TARGET,
                                                    roots,
                                                    stamps,
                                                    shared_stamps,
                                                ) {
                                                    Ok((d, _learned, h)) => {
                                                        hashed += h;
                                                        Ok(d)
                                                    }
                                                    Err(e) => {
                                                        Err(format!("{}: {e}", path.display()))
                                                    }
                                                }
                                            }
                                        }
                                    });
                                }
                            }
                            out.push(Some(PathPrep {
                                now,
                                file_digest,
                                watched: watched_local,
                                dep_error,
                            }));
                        }
                        (out, hashed)
                    })
                })
                .collect();
            crate::parallel::join_all(handles)
        })
        .ok_or("an input recording worker failed")?;
        let mut all = Vec::with_capacity(paths.len());
        let mut hashed_bytes = 0u64;
        for (p, h) in lanes {
            all.extend(p);
            hashed_bytes += h;
        }
        if hashed_bytes > 0 {
            store.count("hashed_bytes", hashed_bytes);
        }
        all
    } else {
        Vec::new()
    };
    for (idx, (path, (access, root, rel))) in paths.into_iter().enumerate() {
        // Cargo asks git which files a package has, in order to compare
        // their times with what it built. That is all it takes from a
        // repository, whose own files differ from one checkout to the next
        // and after every commit. What any other program read there is an
        // input like anything else.
        let examined = !(access.written || access.removed || access.executed);
        // What a listing of the directory told whoever listed it. Cargo
        // itself goes by the names in few of the directories it lists.
        let listing = access.listing.as_ref().filter(|names| {
            job.scope != Scope::Build
                || access.listed_by_others
                || goes_by_names(path, names, report)
        });
        // That a directory is there, and is no link to another, is all
        // that a look at it says unless it was listed.
        let passed =
            examined && access.kind == Kind::Dir && listing.is_none() && access.link.is_none();
        let git_cargo = job.scope == Scope::Build
            && examined
            && (of_git(path, &repositories) || (passed && leads_to(path, &repositories)));
        if git_cargo && !access.others {
            continue;
        }
        // The directories a workspace or a target directory is inside were
        // there for the command to be started in it. That they still are,
        // where the command ran, says nothing about a workspace somewhere
        // else, or about this one once those are gone.
        if passed && leads_to(path, &homes) {
            continue;
        }
        if passed
            && job.scope == Scope::Unit
            && cargo_searched
                .binary_search_by(|dir| dir.as_path().cmp(path))
                .is_ok()
        {
            continue;
        }
        // A search directory can hold a native archive rustc bundled,
        // source it included or a file a procedural macro read. None
        // need be named by --extern. Check each observed file.
        //
        // A generated file can use the current checkout's absolute
        // name, while a literal in source can keep using the old one.
        // Verify the original path too whenever it takes the same
        // form as the relative input. Pin other uses to their root.
        let anchored = access.absolute_input(root, job.scope == Scope::Build, !plugins);
        // An absolute file can supply file!() or a constant folded
        // from it. A clean rustc in a copy would no longer remap the
        // original path. Equal file contents cannot prove equal outputs.
        // For a tool's observed main input, require its exact path to
        // move with the invocation as well as checking both files.
        let tool_path = anchored
            && job.tool
            && access.kind == Kind::File
            && access.link.is_none()
            && !access.written
            && !access.removed
            && job.request.args.iter().any(|a| a == path.as_os_str());
        // The same path may be an absolute source included in the
        // crate. A binary dependency whose bytes we observed and which
        // cannot be Rust text needs both content checks, but cannot
        // contribute a file!() expansion through an included source.
        let binary_dependency = anchored
            && root == roots::TARGET
            && access.kind == Kind::File
            && access.can_check_both(root, path, roots)
            && (job.facts.externs.contains(path) || path.extension() == Some(OsStr::new("so")))
            && non_text_input(path, access.stamp);
        let both = anchored
            && (tool_path
                || (plugins
                    && access.absolute_link
                    && !access.absolute_lookup
                    && access.can_check_both(root, path, roots))
                || binary_dependency
                || (access.can_check_both(root, path, roots)
                    && (job.scope == Scope::Build || access.kind != Kind::File)));
        if anchored
            && !both
            && let Some(base) = roots.path(root)
        {
            if !manifest.pins.iter().any(|(id, _)| *id == root) {
                let which = if root == roots::WORK {
                    "workspace"
                } else {
                    "target"
                };
                log(job.name(), format_args!("observed absolute {which} input"));
                manifest.pins.push((root, base.to_owned()));
            }
            bound_input |= access.by.is_empty() || access.stray;
        }
        let prep = prepped.get_mut(idx).and_then(Option::take);
        let (now, prep_digest, prep_watched, prep_dep_err) = match prep {
            Some(p) => (p.now, p.file_digest, Some(p.watched), p.dep_error),
            None => (fs::symlink_metadata(path), None, None, None),
        };
        if access.executed && root == roots::TARGET && start.is_some() {
            started.push(((root, rel.to_owned()), path.clone()));
        }
        if access.executed && root == roots::TARGET && !access.by.is_empty() {
            ran_by.push(((root, rel.to_owned()), access.by.clone()));
        }
        let own_metadata = job.scope == Scope::Build
            && root == roots::TARGET
            && !access.stray
            && ((!access.others && access.by.is_empty())
                // Cargo 1.89 compares and replaces its build script's
                // hard link, then executes the new file. Its script has
                // only seen the replacement. A child that saw the old
                // executable, or replaced it itself, is not exempt.
                || (access.replaced_alone
                    && access.own_wrote
                    && access.wrote == 0
                    && access.kind == Kind::File
                    && access.link.is_none()
                    && access.executed
                    && rel.ends_with("build-script-build")
                    && access.by.iter().all(|id| {
                        report.programs.get(usize::from(*id).wrapping_sub(1)) == Some(path)
                    })));
        let temporary = access.wrote != 0
            && root == roots::TARGET
            && access.temporary_output(&now)
            && Manifest::is_build_script_out_path(rel);
        let conditional = (access.tried_removal
            || access.exclusive_create
            || temporary
            || (access.probed_before_creation() && now.is_err())
            // A tool records its own calls outside the enclosing script's
            // scope, so it can have no script id even when it probed a
            // surviving output before replacing it.
            || (job.tool && access.probed && access.first < access.made))
            && !own_metadata
            && !artifacts.contains(access.origin.as_ref().unwrap_or(path));
        let tool = if !access.by.is_empty() && !script_outputs.is_empty() {
            script_outputs.get(&(root, rel.to_owned())).copied()
        } else {
            None
        };
        if root == roots::TARGET
            && job.scope == Scope::Build
            && !access.stray
            && let Some(child) = tool
            && child.under != 0
            && access.by.as_slice() == [child.under]
            && let Some(parent) = path.parent().and_then(|p| report.paths.get(p))
            && child.window.repopulates(access, parent)
            && let Some(parts) = parts
            && let place = (root, rel.to_owned())
            && let Some(out) = parts.outputs.get(&place)
            && out.encoding == Encoding::Raw
            && !parts.differing.contains_key(&place)
            && !parts.removed.contains(&place)
            && now
                .as_ref()
                .is_ok_and(|m| m.is_file() && std::os::unix::fs::MetadataExt::nlink(m) == 1)
            && let Some(did) = scripts_did.get_mut(usize::from(child.under) - 1)
            && let Some(state) = State::before_replacement(store, report, root, rel, access)
        {
            did.0.push(place.clone());
            conditional_outputs.insert(place.clone());
            repopulated.insert(place.clone(), out);
            own.insert(place);
            manifest.inputs.push(Input {
                root,
                path: rel.to_owned(),
                link: None,
                state,
            });
            continue;
        }
        // The first nested writer can cover a readlink from an earlier
        // unsuccessful probe. Its exact original file remains in
        // conditional_outputs and is merged into the script's inputs below.
        if root == roots::TARGET
            && !access.stray
            && !access.own_read
            && !access.own_wrote
            && let Some(child) = tool
            && child.under != 0
            && access.by.as_slice() == [child.under]
            && child.window.earlier_link_probe(access)
            && let Some(parts) = parts
            && let place = (root, rel.to_owned())
            && conditional_outputs.contains(&place)
            && !parts.differing.contains_key(&place)
            && !parts.removed.contains(&place)
            && let Some((None, State::File(_, mode, 1))) = parts.inputs.get(&place)
            && *mode == access.mode
            && let Some(first) = parts.script_reads.get(&place)
            && first.under == child.under
            && first.read.window.before == child.window.before
            && first.read.window.after == child.window.after
        {
            continue;
        }
        let mut prior_absence = match tool {
            Some(child) => child
                .window
                .prior_absence(access, path, program(child.under))?,
            None => false,
        };
        if access.written
            && !access.by.is_empty()
            && let Some(parts) = parts
            && !parts.script_reads.is_empty()
            && let place = (root, rel.to_owned())
            && let Some(first) = parts.script_reads.get(&place)
        {
            let input = parts.inputs.get(&place);
            let missing = input.is_some_and(|(link, state)| link.is_none() && state.absent());
            prior_absence |= first.read.before_write(
                access,
                missing,
                input.map(|(_, state)| state),
                path,
                program(first.under),
            )?;
        }
        if prior_absence {
            let place = (root, rel.to_owned());
            conditional_outputs.insert(place.clone());
            own.insert(place.clone());
            for script in &access.by {
                if let Some(did) = scripts_did.get_mut(usize::from(*script).wrapping_sub(1)) {
                    did.0.push(place.clone());
                }
            }
            manifest.inputs.push(Input {
                root,
                path: rel.to_owned(),
                link: None,
                state: State::RequiresAbsence,
            });
            if !access.written {
                continue;
            }
        }
        let update = if access.written
            && !access.stray
            && access.wrote != 0
            && job.scope == Scope::Build
            && root != roots::TARGET
            && !prior_absence
            && tool.is_none()
            && !made.contains(&(root, rel.to_owned()))
        {
            State::unchanged_update(UpdateScope::Whole, report, access, path, &now, store)
        } else {
            Err("ownership_or_order")
        };
        let own_again = access.written
            && root == roots::TARGET
            && job.scope == Scope::Build
            && tool.is_none()
            && !prior_absence
            && access.nested_cargo
            && !access.stray
            && !kept_for_cargo.is_empty()
            && kept_for_cargo.contains(&(root, rel.to_owned()));
        if access.written
            && let Err(proof) = update
        {
            let replaced_output = access.read_then_replaced_by_one_script()
                && Manifest::is_build_script_out_path(rel);
            let eligible = !prior_absence
                && job.scope == Scope::Build
                && root == roots::TARGET
                && tool.is_none()
                && (access.nested_cargo || access.tried_removal || replaced_output);
            let rewrite = if eligible {
                now.as_ref()
                    .map_err(|_| "verify_failed_or_budgeted")
                    .and_then(|m| {
                        if !access.nested_cargo
                            && access.kind == Kind::Dir
                            && listing.is_some()
                            && !access.stray
                            && !access.own_wrote
                            && !access.own_read
                            && access.wrote != 0
                            && access.by.as_slice() == [access.wrote]
                        {
                            let state = State::recreated_directory(rel, access, m)
                                .ok_or("ownership_or_order")?;
                            recreated_dirs.push(rel.to_owned());
                            Ok(state)
                        } else {
                            rewrites.condition(store, path, rel, access, m)
                        }
                    })
            } else {
                Err("ownership_or_order")
            };
            // The probe branch consumes the result. A read without a
            // preceding probe must still report the actual failed check.
            // A second name that the Cargo of a script gave a file of
            // this build, where another file had the name before and
            // nothing says its bytes were the same. That Cargo took the
            // old file away unread, and what the name holds now is the
            // file it was given to whatever was there: the build is the
            // one that finds nothing, and the name is the script's.
            let relinked = rewrite.is_err()
                && eligible
                && !own_again
                && access.linked_anew_by_nested_cargo_at(&now)
                && report.cargo_links.contains(path)
                && !parts.is_some_and(|p| p.outputs.contains_key(&(root, rel.to_owned())));
            if relinked {
                let place = (root, rel.to_owned());
                conditional_outputs.insert(place.clone());
                own.insert(place.clone());
                if let Some(did) = scripts_did.get_mut(usize::from(access.wrote).wrapping_sub(1)) {
                    did.0.push(place);
                }
                manifest.inputs.push(Input {
                    root,
                    path: rel.to_owned(),
                    link: None,
                    state: State::Absent,
                });
            }
            let rewrite_failure = if own_again || relinked {
                None
            } else {
                rewrite.as_ref().err().copied()
            };
            if !own_again
                && !relinked
                && !prior_absence
                && !(root == roots::TARGET
                    && !access.stray
                    && !access.own_read
                    && !access.own_wrote
                    && Manifest::is_build_script_out_path(rel)
                    && tool.is_some_and(|child| {
                        access.wrote == child.under
                            && access.by.as_slice() == [child.under]
                            && child.window.supplied_probe(access)
                    }))
                && (rewrite_failure.is_none()
                    || conditional
                    || (access.wrote != 0
                        && access.probed
                        && access.first < access.made
                        && now.as_ref().is_ok_and(|m| m.is_file())))
            {
                let place = (root, rel.to_owned());
                let result = rewrite.or_else(|why| {
                    if job.tool && access.probed_before_creation() && access.link.is_none() {
                        return Ok(State::RequiresAbsence);
                    }
                    // A pure metadata probe needs the initial bytes as a
                    // condition. A read needs the actual rewrite comparison.
                    State::replacement_result(store, report, root, rel, access).map_err(|probe| {
                        if why == "ownership_or_order" {
                            probe
                        } else {
                            why
                        }
                    })
                });
                let state = match result {
                    Ok(state) => state,
                    Err(proof) => {
                        // Keep the observations for the other units. Cargo has
                        // to run this script again, with the file it finds there.
                        // What a build script alone examined in a directory
                        // for its own output and then replaced is no condition
                        // this record could state, whichever command built.
                        let script_out = job.scope == Scope::Build
                            && root == roots::TARGET
                            && access.kind == Kind::File
                            && access.link.is_none()
                            && !access.own_read
                            && !access.own_wrote
                            && !access.stray
                            && access.by.as_slice() == [access.wrote]
                            && Manifest::is_build_script_out_path(rel)
                            // A probe can precede a read. Keep a changed
                            // file out of the record only if the script
                            // was the sole reader of the two versions.
                            && !(access.read
                                && parts.is_some_and(|p| p.inputs.contains_key(&place)))
                            // A second name would still hold the old file.
                            && (job.test_build() || access.links == 1);
                        // A Cargo that one build script started asked about
                        // a file of its own before it wrote it anew with
                        // other bytes: what it remembers of a compilation or
                        // of a script, when it made either again. The rule
                        // is the one for a file it only read, further down.
                        let nested = matches!(proof, "size_or_mode" | "changed_bytes")
                            && eligible
                            && access.rewritten_whole_by_nested_cargo()
                            // Cargo can unlink saved diagnostics without
                            // reading them. A compiler observed separately
                            // must not have depended on that name either.
                            && !(access.tried_removal
                                && parts.is_some_and(|parts| parts.inputs.contains_key(&place)))
                            && now.as_ref().is_ok_and(|m| {
                                m.is_file() && std::os::unix::fs::MetadataExt::nlink(m) == 1
                            });
                        let owner = access.replacement_owner(
                            job.scope == Scope::Build,
                            job.tool,
                            &report.programs,
                        );
                        let old_bytes = access
                            .stamp
                            .map_or_else(|| "?".to_owned(), |s| s.size.to_string());
                        let links = now.as_ref().map_or_else(
                            |_| "?".to_owned(),
                            |m| std::os::unix::fs::MetadataExt::nlink(m).to_string(),
                        );
                        let examined = format!(
                            "{} examined {} before writing it (owner={owner} probe={} read={} unlink_attempt={} old_bytes={old_bytes} links={}->{links} capture={} proof={proof})",
                            named(access.writer.as_deref()),
                            path.display(),
                            u8::from(access.probed),
                            u8::from(access.read),
                            u8::from(access.tried_removal),
                            access.links,
                            access.capture_outcome(),
                        );
                        if (script_out || nested)
                            && !parts.is_some_and(|parts| parts.outputs.contains_key(&place))
                            && let Some(did) =
                                scripts_did.get_mut(usize::from(access.wrote).wrapping_sub(1))
                        {
                            own.insert(place.clone());
                            did.0.push(place);
                            manifest.inputs.push(Input {
                                root,
                                path: rel.to_owned(),
                                link: None,
                                state: State::Replaced,
                            });
                            rerun_note.0 += 1;
                            rerun_note.1.get_or_insert(examined);
                            continue;
                        }
                        timing.tool_decline = crate::stamps::Counter::tool_declined_probe;
                        return Err(examined);
                    }
                };
                if matches!(state, State::Dir(..))
                    && let Some(names) = listing
                {
                    listings.insert(place.clone(), names.clone());
                }
                // A single script may have read an archive before
                // renaming over it, or unlinked a previous object first.
                // Only an exact, independently checked replacement can
                // count as a file supplied for a later listing.
                if !access.nested_cargo && matches!(state, State::Update(_, _, 1)) {
                    rewritten.insert(path.as_path());
                }
                conditional_outputs.insert(place.clone());
                own.insert(place.clone());
                if root == roots::ABSOLUTE
                    && state == State::RequiresAbsence
                    && access.kind == Kind::Absent
                    && access.exclusive_create
                    && now.as_ref().is_ok_and(|m| m.is_dir())
                {
                    // Each mkdir can have observed a different outcome.
                    // Invalidate every caller if the directory changes.
                    for &number in &access.by {
                        if let Some(did) = scripts_did.get_mut(usize::from(number).wrapping_sub(1))
                        {
                            did.0.push(place.clone());
                        } else {
                            strayed.insert(place.clone());
                        }
                    }
                } else if let Some(did) =
                    scripts_did.get_mut(usize::from(access.wrote).wrapping_sub(1))
                {
                    did.0.push(place);
                }
                manifest.inputs.push(Input {
                    root,
                    path: rel.to_owned(),
                    link: None,
                    state,
                });
            }
            // Cargo compares its own metadata before replacing it. That
            // exemption does not extend to a script or another tool just
            // because it opened a file under the target directory. An
            // open for reading or updating needs no preceding stat.
            let cargo_metadata = own_metadata && access.own_wrote;
            let stale =
                cargo_metadata || artifacts.contains(access.origin.as_ref().unwrap_or(path));
            let writer = named(access.writer.as_deref());
            let update_detail = |reason| {
                let scope = match (job.scope, job.tool) {
                    (Scope::Build, _) => "whole",
                    (_, true) => "tool",
                    _ => "compiler",
                };
                access.update_detail(root, scope, reason)
            };
            if access.wrote != 0
                && !report.cargo_links.contains(path)
                && now
                    .as_ref()
                    .is_ok_and(|m| m.is_file() && std::os::unix::fs::MetadataExt::nlink(m) > 1)
            {
                let writer = named(
                    access
                        .writer
                        .as_deref()
                        .or_else(|| program(access.wrote).to_str()),
                );
                return Err(format!(
                    "{writer} left multiple hard links to {}{}",
                    path.display(),
                    update_detail("links")
                ));
            }
            if access.read
                && !stale
                && let Some(reason) = rewrite_failure
            {
                // A Cargo that one build script started read a file in the
                // target directory and then wrote it anew with other bytes:
                // its saved compiler answers, when the compiler or the wrapper
                // in front of it is another file than last time. Nothing
                // observed says what the old bytes were read for, so they are
                // no condition this record could state. Keep the rest of the
                // build, leave the file where it is, and have Cargo run that
                // script again wherever a build starts from this record.
                let place = (root, rel.to_owned());
                let one_link = now
                    .as_ref()
                    .is_ok_and(|m| m.is_file() && std::os::unix::fs::MetadataExt::nlink(m) == 1);
                let nested = matches!(reason, "size_or_mode" | "changed_bytes")
                    && eligible
                    && access.rewritten_whole_by_nested_cargo();
                // What one build script and nothing else read outside the
                // workspace and the target directory, and then changed or
                // opened to change with nothing left to say it did not: a
                // compiler's cache of its own, an index a tool keeps. That
                // script is the command that changed something it had read.
                // It runs again wherever a build starts from this record,
                // and the rest of the build is kept.
                let outside = job.scope == Scope::Build
                    && root == roots::ABSOLUTE
                    && tool.is_none()
                    && !prior_absence
                    && access.changed_outside_by_one_script()
                    && !parts.is_some_and(|parts| parts.inputs.contains_key(&place));
                // Only the script consumed the old bytes. A changed
                // archive stays in place and forces that script to run
                // again. Leave reads by other commands out of this case.
                let changed_output = eligible
                    && replaced_output
                    && matches!(reason, "size_or_mode" | "changed_bytes")
                    && !parts.is_some_and(|parts| parts.inputs.contains_key(&place));
                if (nested || outside || changed_output)
                    && one_link
                    && !parts.is_some_and(|parts| parts.outputs.contains_key(&place))
                    && let Some(did) =
                        scripts_did.get_mut(usize::from(access.wrote).wrapping_sub(1))
                {
                    own.insert(place.clone());
                    did.0.push(place);
                    manifest.inputs.push(Input {
                        root,
                        path: rel.to_owned(),
                        link: None,
                        state: State::Replaced,
                    });
                    rerun_note.0 += 1;
                    rerun_note.1.get_or_insert_with(|| {
                        let detail = if root == roots::TARGET {
                            rewrites.read_detail(job, rel, access, reason)
                        } else {
                            update_detail(proof)
                        };
                        access.read_write_decline(&writer, path, &now, report, detail)
                    });
                    continue;
                }
                timing.tool_decline = crate::stamps::Counter::tool_declined_read;
                let detail = if root == roots::TARGET {
                    let reason = if !eligible {
                        "ineligible"
                    } else if now.is_err() {
                        "no_metadata"
                    } else {
                        reason
                    };
                    rewrites.read_detail(job, rel, access, reason)
                } else {
                    update_detail(proof)
                };
                return Err(access.read_write_decline(&writer, path, &now, report, detail));
            }
            if access.updated && !stale && now.as_ref().is_ok_and(|m| !m.is_dir()) {
                timing.tool_decline = crate::stamps::Counter::tool_declined_update;
                return Err(format!(
                    "{writer} wrote into {} as it found it",
                    path.display()
                ));
            }
            made.insert((root, rel.to_owned()));
            made_now.insert((root, rel.to_owned()));
            if let Some(did) = scripts_did.get_mut((access.wrote as usize).wrapping_sub(1)) {
                did.1.push((root, rel.to_owned()));
            } else if access.own_wrote {
                ours.insert((root, rel.to_owned()));
            }
            match &now {
                Ok(meta) if meta.is_file() => outputs.push((root, rel.to_owned(), path.clone())),
                Ok(meta) if meta.is_dir() => (),
                Ok(_) => return Err(format!("it created {}, not a file", path.display())),
                // A temporary file.
                Err(_) => (),
            }
            continue;
        }
        if access.removed && (access.kind != Kind::Absent || access.link.is_some()) {
            if carried.contains_key(&(root, rel.to_owned())) {
                continue;
            }
            // Why a file that a script's own Cargo removed, and a compiler
            // of it wrote again, is no condition this record could state.
            let mut unproven = None;
            if access.nested_cargo
                && root == roots::TARGET
                && job.scope == Scope::Build
                && let [script] = access.by.as_slice()
                && let Some(did) = scripts_did.get_mut(usize::from(*script).wrapping_sub(1))
                && let place = (root, rel.to_owned())
                && parts.is_some_and(|p| p.outputs.contains_key(&place))
                && let Ok(meta) = &now
            {
                match rewrites.condition(store, path, rel, access, meta) {
                    Ok(state) => {
                        did.0.push(place.clone());
                        conditional_outputs.insert(place.clone());
                        own.insert(place);
                        manifest.inputs.push(Input {
                            root,
                            path: rel.to_owned(),
                            link: None,
                            state,
                        });
                        continue;
                    }
                    // Other bytes than before, as wherever the crate has
                    // really changed. Nobody read the old file: that Cargo
                    // asked whether it was there and took it away, as it
                    // does with a library's archive before the compiler
                    // writes the next. The build is the one that finds
                    // none there, and the file is the compiler's alone.
                    Err("changed_bytes" | "size_or_mode")
                        if access.taken_away_unread(meta, report.cargo_links.contains(path)) =>
                    {
                        did.0.push(place.clone());
                        conditional_outputs.insert(place.clone());
                        own.insert(place);
                        manifest.inputs.push(Input {
                            root,
                            path: rel.to_owned(),
                            link: None,
                            state: State::Absent,
                        });
                        continue;
                    }
                    Err(why) => unproven = Some(why),
                }
            }
            // A script can make a private directory, ask a compiler to
            // write there and then remove the entire probe. Keep the
            // directory's initial absence as a condition. The script's
            // first touch of this file must follow its compiler's reply.
            if root == roots::TARGET
                && Manifest::is_build_script_out_path(rel)
                && now
                    .as_ref()
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                && access.kind == Kind::File
                && access.link.is_none()
                && !access.read
                && !access.executed
                && !access.stray
                && !access.own_read
                && !access.own_wrote
                && let [script] = access.by.as_slice()
                && let Some(parent) = rel.parent().map(|p| (root, p.to_owned()))
                && made_now.contains(&parent)
                && conditional_outputs.contains(&parent)
                && let Some(dir) = path.parent().and_then(|p| report.paths.get(p))
                && dir.wrote == *script
                && dir.by == access.by
                && let Some(child) = tool
                && child.under == *script
                && child.window.in_scratch_dir(dir)
                && child.window.after < access.first
            {
                continue;
            }
            if conditional || access.read || root == roots::ABSOLUTE {
                timing.tool_decline = crate::stamps::Counter::tool_declined_removed;
                return Err(format!(
                    "{} removed {}{}",
                    named(access.writer.as_deref()),
                    path.display(),
                    unproven.map_or_else(String::new, |why| rewrites
                        .read_detail(job, rel, access, why))
                ));
            }
            if now.is_err() {
                manifest.removed.push((root, rel.to_owned()));
            }
            continue;
        }
        // What was there before and has been replaced by a part of this
        // command is state the command brought up to date, like a file it
        // rewrote itself. Inside the target directory, also match paths
        // traversed via `..` (such as `include/internal/../jemalloc.h`).
        let made_here = made.contains(&(root, rel.to_owned()))
            || (root == roots::TARGET
                && rel
                    .components()
                    .any(|c| c == std::path::Component::ParentDir)
                && fs::canonicalize(path).is_ok_and(|canon| {
                    let (cr, crel) = roots.split(&canon);
                    cr == roots::TARGET && made.contains(&(cr, crel.to_owned()))
                }));
        let existing_dir = !access.created
            && access.kind == Kind::Dir
            && root == roots::TARGET
            && !access.by.is_empty()
            && Manifest::is_build_script_out_path(rel);
        if existing_dir {
            conditional_outputs.insert((root, rel.to_owned()));
        } else if access.created || made_here {
            continue;
        }
        // Cargo creates the target root before it starts a compiler
        // or script. A realpath traversal of that root cannot make it a
        // prerequisite of the enclosing build.
        if passed && root == roots::TARGET && rel.as_os_str().is_empty() {
            continue;
        }
        if job.scope == Scope::Build && root == roots::TARGET {
            // A script can still depend on the existence of an empty
            // directory inside it, even if nobody lists that directory.
            if passed && !access.others {
                continue;
            }
            // Nor does the Cargo of a script that runs again for that
            // Cargo's compilations alone depend on a directory it keeps
            // in a profile of its own, however far down: the directory a
            // build script of its own writes to, which may hold nothing.
            // It found there what the earlier build had made, and makes
            // each where it is missing. A build from nothing says nothing
            // of them.
            if passed
                && access.nested_cargo
                && !access.stray
                && !access.own_read
                && !access.own_wrote
                && access.by.len() == 1
                && rel
                    .ancestors()
                    .skip(1)
                    .any(|profile| kept_profiles.contains(profile))
            {
                continue;
            }
            // A Cargo from before units had directories of their own
            // keeps a profile's libraries in one directory and tells every
            // compiler to look there. Where it builds for a machine it
            // was told, the one of the profile for this machine may hold
            // nothing: a compiler finds nothing in it, as it finds nothing
            // where it is not there, and that Cargo makes it again.
            if examined
                && access.kind == Kind::Dir
                && access.link.is_none()
                && listing.is_none_or(Vec::is_empty)
                && !access.stray
                && !access.own_read
                && !access.own_wrote
                && access.by.len() == 1
                && rel.file_name() == Some(OsStr::new("deps"))
                && rel
                    .parent()
                    .is_some_and(|profile| kept_profiles.contains(profile))
            {
                continue;
            }
            // When git walks an unignored target on Cargo's behalf, it
            // lists even the empty examples directory of another profile.
            // It cannot be a package's examples list unless Cargo read a
            // manifest there. Restoring files need not recreate empty dirs.
            if !access.others
                && access.link.is_none()
                && listing.is_some_and(Vec::is_empty)
                && rel.ends_with("examples")
                && crate::target_lock::profile(rel) == rel.parent()
                && let Some(profile) = path.parent()
                && !report
                    .paths
                    .get(&profile.join("Cargo.toml"))
                    .is_some_and(|m| m.read)
            {
                continue;
            }
            // Only Cargo verifies its saved compiler answers on reuse.
            if !access.others && rel == Path::new(".rustc_info.json") {
                continue;
            }
        }
        // Cargo decides whether a crate or a build script is up to date
        // partly from environment variables, which it reads unseen. The
        // files that say which ones are among those it opened.
        if job.scope == Scope::Build && root == roots::TARGET && access.kind == Kind::File {
            if let Some(err) = prep_dep_err {
                return Err(err);
            }
            if let Some(names) = prep_watched {
                watched.extend(names);
            } else {
                let name = path.file_name().and_then(OsStr::to_str).unwrap_or_default();
                if name.starts_with("dep-") {
                    let names = fs::read(path).ok().and_then(|b| cargo_env_deps(&b));
                    let Some(names) = names else {
                        return Err(format!(
                            "{} does not say which variables Cargo watches",
                            path.display()
                        ));
                    };
                    watched.extend(names);
                } else if matches!(name, "stdout" | "output")
                    && let Ok(printed) = fs::read(path)
                {
                    watched.extend(script_env_deps(&printed));
                }
            }
        }
        let state = match access.kind {
            // Something that came to be there during the run and was then
            // read is only accounted for if a part of this command made it.
            // And what was not there when the command looked has to be
            // missing still: a program that says what it is about to ask
            // has asked a moment later, and the answer may have changed in
            // between.
            Kind::Absent | Kind::Failed(_)
                if access.appeared
                    || (!report.absent_verified && !access.same_miss(path, &now)) =>
            {
                return Err(format!("{} appeared while it ran", path.display()));
            }
            Kind::Absent => State::Absent,
            Kind::Failed(cause) => State::Failed(cause),
            Kind::Dir => {
                if let Some(names) = listing {
                    listings.insert((root, rel.to_owned()), names.clone());
                }
                State::observed_directory(access)
            }
            Kind::File => {
                // The dynamic loader's index of installed libraries. The
                // libraries it leads to are opened, and recorded.
                if path == Path::new("/etc/ld.so.cache") {
                    continue;
                }
                if let Ok(checked) = update {
                    checked
                } else if let Some(ready) = prep_digest {
                    State::File(ready?, access.mode, access.links)
                } else {
                    let first = access.stamp.unwrap();
                    let Ok(meta) = fs::metadata(path) else {
                        return Err(format!("{} went away while it ran", path.display()));
                    };
                    let stamp = Stamp::of(&meta);
                    // rustc and Cargo give a finished file a second name, which
                    // moves its change time and nothing else. During pipelined
                    // builds, Cargo can also hardlink + unlink a `.rmeta`/`.rlib`
                    // artifact so `ctime` advances while `(dev, ino, size, mtime)`
                    // stay identical and `nlink` returns to its starting value.
                    let renamed = first.same_contents(&stamp)
                        && (std::os::unix::fs::MetadataExt::nlink(&meta) != access.links
                            || (root == roots::TARGET
                                && stamp.ctime >= first.ctime
                                && matches!(
                                    path.extension().and_then(OsStr::to_str),
                                    Some("rmeta" | "rlib" | "so")
                                )));
                    if stamp != first
                        && (!renamed || crate::observe::file_mode(&meta) != access.mode)
                    {
                        return Err(format!("{} changed while it ran", path.display()));
                    }
                    State::observed_file(store, path, stamp, roots, root, access)
                        .map_err(|e| format!("{}: {e}", path.display()))?
                }
            }
            Kind::Other if access.read => {
                return Err(format!("it read {}, not a file", path.display()));
            }
            Kind::Other => continue,
        };
        // Cargo asks whether a source file is there and when it changed,
        // and does so again every time it runs. Whoever opens the file is
        // the one its contents matter to.
        let only_asked = job.scope == Scope::Build
            && matches!(state, State::File(..))
            && !(access.others || access.read || access.executed);
        // A file kept under the name it was opened by as well is the
        // same file to whoever examined it: a change there has the same
        // build scripts run again, and is as much Cargo's to plan with.
        let original = both.then(|| (roots::ORIGINAL, path.to_owned()));
        for place in std::iter::once((root, rel.to_owned())).chain(original) {
            examined_now.insert(place.clone());
            if only_asked {
                asked.insert(place);
                continue;
            }
            own.insert(place.clone());
            if job.scope == Scope::Build && !access.others {
                cargos.insert(place.clone());
            }
            // What Cargo itself reads in `.git` is never an input to Cargo;
            // only other programs (such as build scripts) that examined it
            // depend on it.
            if access.own_read && !git_cargo {
                read_own.insert(place.clone());
            }
            if access.stray {
                strayed.insert(place.clone());
            }
            for program in &access.by {
                match scripts_did.get_mut((*program as usize).wrapping_sub(1)) {
                    Some(did) => did.0.push(place.clone()),
                    None => drop(strayed.insert(place.clone())),
                }
            }
        }
        if both {
            let mut original = state.clone();
            if root == roots::TARGET
                && let State::File(digest, _, _) = &mut original
            {
                // TARGET text is checked with marks for the roots.
                // The original name must still hold the original bytes.
                *digest = store
                    .digest_seen(path, access.stamp.unwrap())
                    .map_err(|e| format!("could not check {}: {e}", path.display()))?;
            }
            manifest.inputs.push(Input {
                root: roots::ORIGINAL,
                path: path.to_owned(),
                link: None,
                state: original,
            });
        }
        manifest.inputs.push(Input {
            root,
            path: rel.to_owned(),
            link: access
                .link
                .as_ref()
                .map(|target| roots.mark_os(target.as_os_str()).into_owned()),
            state,
        });
    }
    // A path leads where the links along it point. Each directory on the
    // way to an input that is a link is an input too.
    let mut walked: HashSet<PathBuf> = HashSet::new();
    let mut links = Vec::new();
    let mut path_buf = PathBuf::with_capacity(256);
    for input in &manifest.inputs {
        if !roots.join_into(input.root, &input.path, &mut path_buf) {
            continue;
        }
        for dir in path_buf.ancestors().skip(1) {
            if dir.parent().is_none() || walked.contains(dir) {
                break;
            }
            walked.insert(dir.to_owned());
            if fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_symlink())
                && let Ok(target) = fs::read_link(dir)
            {
                links.push((dir.to_owned(), target));
            }
        }
    }
    for (dir, target) in links {
        let (root, rel) = roots.split(&dir);
        let place = (root, rel.to_owned());
        if !examined_now.insert(place.clone()) {
            continue;
        }
        own.insert(place);
        manifest.inputs.push(Input {
            root,
            path: rel.to_owned(),
            link: Some(roots.mark_os(target.as_os_str()).into_owned()),
            state: State::directory_link(&dir),
        });
    }
    // A name looked up on PATH can be found somewhere else under another
    // PATH, even while everything recorded above stays as it is.
    let path_set: HashSet<&Path> = job.path.iter().map(PathBuf::as_path).collect();
    let mut names = BTreeSet::new();
    for path in report.paths.keys() {
        if let (Some(dir), Some(name)) = (path.parent(), path.file_name())
            && path_set.contains(dir)
        {
            names.insert(name.to_owned());
        }
    }
    for name in names {
        let found = which(&name, &job.path).map(|p| {
            let (root, rel) = roots.split(&p);
            (root, rel.to_owned())
        });
        manifest.which.push((name.as_bytes().to_vec(), found));
    }
    if let Some(missing) = artifacts
        .iter()
        .find(|artifact| !outputs.iter().any(|(_, _, path)| path == *artifact))
    {
        return Err(format!(
            "it reported writing {}, which was not seen",
            missing.display()
        ));
    }
    let seen = job.seen_env();
    let hide = job.hide();
    // Whether the compiler was shown its workspace at a place of Jato's
    // own as well, and whether it can have gone by where: an argument of
    // its own named the place.
    let hidden_work = hide.and_then(|hide| hide.work);
    let mut shown_work = hidden_work.is_some_and(|(work, at)| {
        let ours = work_remap(work);
        // Clippy reads the variable that names the package's directory
        // without saying so.
        is_clippy_program(Path::new(&job.request.program))
            || job.argv().iter().skip(1).any(|arg| {
                *arg != ours
                    && crate::mount::replace_root(
                        arg.as_bytes(),
                        work.as_os_str().as_bytes(),
                        at.as_os_str().as_bytes(),
                    )
                    .is_some()
            })
    });
    // Whether the compiler can have gone by where it was shown its target
    // directory.
    let mut shown = false;
    if job.scope == Scope::Unit {
        for (_, _, path) in &outputs {
            if path.extension() == Some(OsStr::new("d")) {
                let names = env_deps(path).map_err(|e| {
                    format!(
                        "{} wrote dep-info at {} whose environment could not be checked: {e}",
                        job.name(),
                        path.display()
                    )
                })?;
                for name in names {
                    let real = job.request.env.get(OsStr::from_bytes(&name));
                    let value = real.map(|v| roots.mark_os(v).into_owned());
                    if value.as_deref().is_some_and(|marked| {
                        roots::marks_root(marked, roots::TARGET)
                            || (job.shown.is_some() && roots::marks_root(marked, roots::WORK))
                    }) {
                        job.signs.store(true, HIDDEN_ORDER);
                    }
                    // The compiler was given this variable otherwise than
                    // Cargo set it: with a name for the target directory
                    // that is the same wherever the directory is, and
                    // nothing it wrote holds that name. The result names
                    // the variable as Cargo set it, like any other, and
                    // says besides where the compiler was shown the
                    // directory.
                    if let (Some(hide), Some(real)) = (&hide, real)
                        && given(OsStr::from_bytes(&name), real, hide, &job.request.cwd).is_some()
                    {
                        shown = true;
                        shown_work |= hidden_work.is_some();
                    }
                    // Marking an observed compiler variable makes its path
                    // look portable, even if rustc folded the value into a
                    // number. A list can contain both the checkout and the
                    // target, and either can change independently.
                    if let Some(marked) = &value {
                        for id in [roots::WORK, roots::TARGET] {
                            // Where the target directory is, a compiler
                            // that was not told cannot have gone by.
                            if roots::marks_root(marked, id)
                                && !(id == roots::TARGET && hide.is_some())
                                && !(id == roots::WORK && hidden_work.is_some())
                                && let Some(root) = roots.path(id)
                                && !manifest.pins.iter().any(|(p, _)| *p == id)
                            {
                                log(
                                    job.name(),
                                    format_args!(
                                        "its dep-info records {} under {}, so this result is only reused there",
                                        String::from_utf8_lossy(&name),
                                        root.display()
                                    ),
                                );
                                manifest.pins.push((id, root.to_owned()));
                            }
                        }
                    }
                    manifest.env.push((name, value));
                }
            }
        }
        // Where the loader looked for the libraries of the compiler and
        // of what it started. That is no part of which command this is:
        // what was found there is among the inputs. The directories are
        // kept, to tell at another time whether the same would be found.
        let name = crate::manifest::LIBRARY_PATH;
        if !manifest.env.iter().any(|(known, _)| known == name) {
            let value = job.request.env.get(OsStr::from_bytes(name));
            let value = value.map(|v| roots.mark_os(v).into_owned());
            manifest.loader_only = true;
            manifest.env.push((name.to_vec(), value));
        }
        let rendered = if job.facts.json {
            memchr::memmem::find(stderr, b"\"rendered\":\"").is_some()
        } else {
            !stderr.is_empty()
        };
        // Whether the compiler coloured what it said is part of what it
        // printed. How wide it was told the terminal is, is not: Cargo
        // shows a crate's diagnostics again later as they were laid out
        // when the crate was compiled, in a window of any width.
        if rendered {
            manifest.ansi = Some(job.facts.ansi);
        }
    }
    if plugins && job.facts.compiles() {
        // A procedural macro runs inside rustc. It can branch on the
        // compiler's cwd or Cargo's environment without opening a file,
        // leaving neither a dep-info entry nor a path in any output.
        //
        // Where the target directory is, it cannot have learned from a
        // compiler that was not told: every variable naming it gave the
        // name of the mountpoint, and nothing the compiler wrote holds
        // that. The directory it ran in it knows all the same.
        job.signs.store(true, HIDDEN_ORDER);
        let hidden = job.hidden();
        shown |= hidden;
        shown_work |= hidden_work.is_some();
        log(
            job.name(),
            if shown_work {
                "compiler read a shared library from the build, and was told neither where its workspace nor where its target directory is"
            } else if hidden {
                "compiler read a shared library from the build, keeping its workspace location"
            } else {
                "compiler read a shared library from the build, keeping its workspace and target locations"
            },
        );
        for id in [roots::WORK, roots::TARGET] {
            if let Some(path) = roots.path(id)
                && !(hidden && id == roots::TARGET)
                && !(hidden_work.is_some() && id == roots::WORK)
                && !manifest.pins.iter().any(|(known, _)| *known == id)
            {
                manifest.pins.push((id, path.to_owned()));
            }
        }
        // The caller can spell the same target several ways, or provide
        // --target-dir without exporting the corresponding variable.
        // Cargo also sets a primary marker only for the requested
        // packages. A macro can read it without rustc ever reporting it.
        for name in [
            b"CARGO_TARGET_DIR".as_slice(),
            b"CARGO_BUILD_TARGET_DIR",
            b"CARGO_PRIMARY_PACKAGE",
        ] {
            if !manifest.env.iter().any(|(known, _)| known == name) {
                let value = seen
                    .get(OsStr::from_bytes(name))
                    .map(|v| roots.mark_os(v).into_owned());
                manifest.env.push((name.to_vec(), value));
            }
        }
    }
    let at = crate::manifest::MOUNT_AT;
    if shown && !manifest.env.iter().any(|(known, _)| known == at) {
        // Kept like any other variable, so that it is compared like one.
        // A mountpoint inside the checkout is another in every checkout.
        let value = seen
            .get(OsStr::from_bytes(at))
            .map(|v| roots.mark_os(v).into_owned());
        log(
            job.name(),
            "its compiler was not told where the target directory is",
        );
        for id in [roots::WORK, roots::TARGET] {
            if value.as_deref().is_some_and(|v| roots::marks_root(v, id))
                && let Some(root) = roots.path(id)
                && !manifest.pins.iter().any(|(known, _)| *known == id)
            {
                manifest.pins.push((id, root.to_owned()));
            }
        }
        manifest.env.push((at.to_vec(), value));
    }
    let alike = crate::manifest::SAID_ALIKE;
    if shown_work && job.either_way() && !manifest.env.iter().any(|(known, _)| known == alike) {
        // The compiler another checkout's was measured against was told
        // where its target directory is with `CARGO_TARGET_DIR` set where
        // this one's was not, or the reverse, and both made the same.
        log(
            job.name(),
            "its compiler made the same as one for which CARGO_TARGET_DIR was set otherwise: the result is one for either",
        );
        manifest
            .env
            .push((alike.to_vec(), Some(b"either".to_vec())));
    }
    let at = crate::manifest::WORK_AT;
    if shown_work && !manifest.env.iter().any(|(known, _)| known == at) {
        // As for the target directory: the result holds wherever a
        // compiler is shown its workspace at the same place, and an
        // earlier Jato, which shows no compiler its workspace anywhere,
        // finds a variable it was not given.
        let value = seen
            .get(OsStr::from_bytes(at))
            .map(|v| roots.mark_os(v).into_owned());
        log(
            job.name(),
            "its compiler was not told where the workspace is",
        );
        for id in [roots::WORK, roots::TARGET] {
            if value.as_deref().is_some_and(|v| roots::marks_root(v, id))
                && let Some(root) = roots.path(id)
                && !manifest.pins.iter().any(|(known, _)| *known == id)
            {
                manifest.pins.push((id, root.to_owned()));
            }
        }
        manifest.env.push((at.to_vec(), value));
    }
    drop(seen);
    job.review_real(store, recipe);
    // rustc may have copied a reused split codegen unit under a fresh
    // session name. Preserve the companion its actual DWARF identifies on
    // both the running filesystem and an eventual empty-target cache hit.
    if job.scope == Scope::Unit && job.facts.compiles() {
        let mut companions = BTreeSet::new();
        for (root, rel, path) in &outputs {
            if *root == roots::TARGET
                && let Some((krate, _)) = crate::split_debug::unit_name(rel)
            {
                if !job.facts.unpacked_debug
                    || job.facts.incremental.is_none()
                    || crate::split_debug::crate_stem(krate) != job.name()
                    || path.parent() != job.facts.hint.as_deref()
                {
                    return Err(format!(
                        "unidentified split debug output {}",
                        path.display()
                    ));
                }
                let target = roots.path(roots::TARGET).ok_or("missing target root")?;
                if !path
                    .parent()
                    .and_then(|p| p.canonicalize().ok())
                    .zip(target.canonicalize().ok())
                    .is_some_and(|(dir, target)| dir.starts_with(target))
                {
                    return Err(format!(
                        "split debug output outside target: {}",
                        path.display()
                    ));
                }
                if let Some(old) = crate::split_debug::companion(path, rel)
                    .map_err(|e| format!("{}: {e:#}", path.display()))?
                {
                    let (root, rel) = roots.split(&old);
                    if !made.contains(&(root, rel.to_owned())) {
                        companions.insert((root, rel.to_owned(), old));
                    }
                }
            }
        }
        outputs.extend(companions);
    }
    // Everything the parts wrote is this command's output too, and what
    // they depended on from outside is its input.
    let mut known: HashMap<Digest, &Output> = HashMap::new();
    // Compilers of the build this one started from that were not run again,
    // and directories that build recorded the entries of.
    let mut kept: Vec<(&Part, bool, bool, Option<Told>)> = Vec::new();
    // Output that names where the build is, by what it holds, among what
    // the build's own programs wrote; and whether any of it, or any such
    // output of a build this one started from, is no compiler's of
    // Cargo's that could be run again alone.
    let mut named_here: Vec<Digest> = Vec::new();
    // A path used by a build script or stray child need not occur
    // anywhere in the output bytes. Do not start from this build
    // elsewhere by merely omitting the outputs that name a root.
    let mut unplaced = bound_input;
    let mut listed_earlier: HashSet<Place> = HashSet::new();
    // What the build this one started from says a directory held beside
    // its own files, where a compiler of this build listed it again.
    let mut earlier_listings: HashMap<Place, State> = HashMap::new();
    let nothing_found = observe::listing_digest(Vec::new());
    let mut listed_after_creation = HashSet::new();
    let mut directory_writers = Vec::new();
    let mut compiler_listings = HashMap::new();
    let mut carried_meta: HashMap<Place, fs::Metadata> = HashMap::new();
    let mut replacements = HashMap::new();
    if let Some(parts) = parts {
        let mut listed: HashSet<Place> = outputs
            .iter()
            .map(|(root, rel, _)| (*root, rel.clone()))
            .collect();
        // A directory Cargo just created can already be in made while
        // its parent came from a previous command. Only stop when we
        // have actually walked the remaining ancestors.
        let mut parents = HashSet::new();
        for (place, output) in &parts.outputs {
            if place.0 == roots::TARGET {
                for directory in place.1.ancestors().skip(1) {
                    if directory.as_os_str().is_empty() || !parents.insert(directory) {
                        break;
                    }
                    made.insert((place.0, directory.to_owned()));
                }
            }
            made.insert(place.clone());
            known.insert(output.digest, output);
            if !listed.contains(place)
                && let Some(path) = roots.join(place.0, &place.1)
                && path.is_file()
            {
                listed.insert(place.clone());
                outputs.push((place.0, place.1.clone(), path));
            }
        }
        let was_made = |place: &Place| -> bool {
            made.contains(place)
                || (place.0 == roots::TARGET
                    && place
                        .1
                        .components()
                        .any(|c| c == std::path::Component::ParentDir)
                    && roots
                        .join(place.0, &place.1)
                        .and_then(|p| fs::canonicalize(p).ok())
                        .is_some_and(|canon| {
                            let (cr, crel) = roots.split(&canon);
                            cr == roots::TARGET && made.contains(&(cr, crel.to_owned()))
                        }))
        };
        manifest.inputs.retain(|i| {
            let p = (i.root, i.path.clone());
            conditional_outputs.contains(&p) || !was_made(&p)
        });
        let mut have: HashMap<Place, usize> = manifest
            .inputs
            .iter()
            .enumerate()
            .map(|(index, i)| ((i.root, i.path.clone()), index))
            .collect();
        // A small edit can carry thousands of observed paths into
        // this record. Avoid repeatedly hashing their components as
        // the tables grow from the few inputs seen by Cargo this time.
        if let Some(start) = start {
            let base = &start.manifest;
            let extra = base.inputs.len().saturating_sub(have.len());
            have.reserve(extra);
            manifest.inputs.reserve(extra);
            own.reserve(base.own.len().saturating_sub(own.len()));
        }
        // A stat by Cargo cannot replace a readdir by a compiler, build
        // script, or retained part of the build this one started from.
        let mut merge = |inputs: &mut Vec<Input>, input: Input| -> Result<(), String> {
            let place = (input.root, input.path.clone());
            use std::collections::hash_map::Entry;
            match have.entry(place) {
                Entry::Occupied(at) => {
                    let earlier = &mut inputs[*at.get()];
                    if (matches!(
                        input.state,
                        State::Dir(Some(_), _)
                            | State::RequiresAbsence
                            | State::SuppliedDirectory(_)
                    ) || carried.contains_key(at.key()))
                        && (earlier.link != input.link || !earlier.state.merge(&input.state))
                    {
                        return Err(format!(
                            "inconsistent observations of {}",
                            input.path.display()
                        ));
                    }
                }
                Entry::Vacant(at) => {
                    at.insert(inputs.len());
                    inputs.push(input);
                }
            }
            Ok(())
        };
        if !repopulated.is_empty() {
            for writer in &parts.scripted {
                for place in &writer.wrote {
                    if repopulated.contains_key(place) {
                        let path = roots.join(place.0, &place.1).ok_or("missing tool output")?;
                        if !report.paths.get(&path).is_some_and(|access| {
                            access.by.as_slice() == [writer.under]
                                && path
                                    .parent()
                                    .and_then(|p| report.paths.get(p))
                                    .is_some_and(|parent| writer.window.repopulates(access, parent))
                        }) {
                            return Err(format!(
                                "a compiler rewrote {} after it was examined",
                                path.display()
                            ));
                        }
                    }
                }
            }
        }
        for (place, (link, state)) in &parts.inputs {
            if repopulated.contains_key(place) {
                if link.is_none()
                    && state.absent()
                    && let Some(writer) = script_outputs.get(place)
                    && let Some(first) = parts.script_reads.get(place)
                    && first.under == writer.under
                    && first.read.window.before == writer.window.before
                    && first.read.window.after == writer.window.after
                {
                    continue;
                }
                return Err(format!(
                    "a compiler observed a different input at {}",
                    place.1.display()
                ));
            }
            // A tool can search for a header that a later tool writes.
            // Do not treat that search as a read of a generated file.
            let mut prior_absence = false;
            if let Some(writer) = script_outputs.get(place)
                && let Some(first) = parts.script_reads.get(place)
                && !first.read.window.after_tool(writer.window)
            {
                let missing = state.absent() && link.is_none();
                let differing = parts.differing.contains_key(place);
                if missing && !differing {
                    prior_absence = true;
                } else if !conditional_outputs.contains(place) || differing {
                    return Err(format!(
                        "`{}` replaced a nested compiler input at {} {}",
                        program(first.under).display(),
                        roots
                            .join(place.0, &place.1)
                            .as_deref()
                            .unwrap_or(&place.1)
                            .display(),
                        first.refusal(
                            writer,
                            state,
                            missing,
                            conditional_outputs.contains(place),
                            differing
                        )
                    ));
                }
            }
            // A script can inspect an old archive, remove it and make
            // another at the same path. Keep the original condition for
            // the script. A later compiler depends on the output, whose
            // contents we check against its read after staging below.
            if !prior_absence
                && conditional_outputs.contains(place)
                && made_now.contains(place)
                && link.is_none()
                && let State::File(digest, mode, 1) = state
                && let Some(&number) = parts.numbers.get(place)
                && let Some(&before) = parts.compiler_reads.get(&number)
                && !parts.loose.contains(&number)
                && !parts.differing.contains_key(place)
                && !parts.outputs.contains_key(place)
                && !parts.removed.contains(place)
                && let Some(path) = roots.join(place.0, &place.1)
                && let Some(access) = report.paths.get(&path)
                && access.wrote != 0
                && access.by.as_slice() == [access.wrote]
                && !access.own_wrote
                && !access.own_read
                && !access.stray
                && !access.nested_cargo
                && access.created
                && access.made != 0
                && access.made < before
                && !report.cargo_links.contains(&path)
            {
                replacements.insert(number, (place, *digest, *mode));
                continue;
            }
            // Keep the script's initial condition until all output
            // names are known and the later listing can be checked.
            if !prior_absence
                && place.0 == roots::TARGET
                && link.is_none()
                && matches!(state, State::Dir(Some(_), _))
                && made_now.contains(place)
                && conditional_outputs.contains(place)
                && Manifest::is_build_script_out_path(&place.1)
            {
                listed_after_creation.insert(place.clone());
                continue;
            }
            // Creating an output's parents does not supply the names
            // a later compiler saw there. Preserve the check and prove
            // the listing once all retained outputs are known.
            if place.0 == roots::TARGET
                && let State::Dir(Some(digest), dir) = state
                && !conditional_outputs.contains(place)
                && was_made(place)
                && let Some(&number) = parts.numbers.get(place)
                && parts.directory_readers.contains_key(&number)
            {
                if link.is_some()
                    || parts.other_listings.contains(&number)
                    || parts.differing.contains_key(place)
                    || u32::from(dir.mode) != 0o777 & !umask()
                {
                    return Err(format!(
                        "a compiler listed an uncertain output directory: {}",
                        place.1.display()
                    ));
                }
                compiler_listings.insert(place, (number, *digest));
                merge(
                    &mut manifest.inputs,
                    Input {
                        root: place.0,
                        path: place.1.clone(),
                        link: None,
                        state: State::output_listing(dir.mode),
                    },
                )?;
                continue;
            }
            if prior_absence || conditional_outputs.contains(place) || !was_made(place) {
                if place.0 == roots::ORIGINAL
                    && matches!(state, State::Dir(None, _))
                    && let Some(target) = parts.directory_targets.get(&place.1)
                {
                    manifest
                        .origin_targets
                        .insert(place.1.clone(), target.clone());
                }
                merge(
                    &mut manifest.inputs,
                    Input {
                        root: place.0,
                        path: place.1.clone(),
                        link: link.clone(),
                        state: if prior_absence
                            || (!temporary.is_empty()
                                && parts
                                    .numbers
                                    .get(place)
                                    .is_some_and(|n| temporary.contains_key(n)))
                        {
                            State::RequiresAbsence
                        } else {
                            state.clone()
                        },
                    },
                )?;
            }
        }
        // The build this one started from is the rest of this build. What
        // it examined itself, a build of these sources from nothing would
        // have examined: all of that is as it was, or this one could not
        // have started there. Its compilers that were not run again are
        // this build's as they were.
        if let Some(start) = start {
            let base = &start.manifest;
            let replanned_set: HashSet<u32> = start.replanned.iter().copied().collect();
            let mut carry = |position: u32,
                             manifest: &mut Manifest,
                             probe_only: bool,
                             kept: bool|
             -> Result<Place, String> {
                let input = &base.inputs[position as usize];
                let place = (input.root, input.path.clone());
                // What Cargo planned this build with again is recorded as
                // this build found it, or not at all if it was not looked
                // at this time.
                let planned = replanned_set.contains(&position);
                let own_jato = if input.root == roots::ABSOLUTE {
                    crate::roots::is_own_jato_path(&input.path)
                } else {
                    input.root == roots::WORK
                        && input.path.starts_with("..")
                        && roots
                            .join(input.root, &input.path)
                            .is_some_and(|p| crate::roots::is_own_jato_path(&p))
                };
                // A retained output can also be an input of the earlier
                // run. Putting back the new file cannot satisfy a condition
                // on what the script found there before replacing it.
                // What a compiler found beside the build's own files in a
                // directory it listed is no less a condition where the
                // build's files are put back.
                let found_beside = input.root == roots::TARGET
                    && input
                        .state
                        .observed_listing()
                        .is_some_and(|found| *found != nothing_found);
                if !planned
                    && !own_jato
                    && (!made.contains(&place)
                        || input.script_condition()
                        || input.state.is_output_listing()
                        || found_beside
                        || carried.contains_key(&place))
                {
                    let mut input = input.clone();
                    let changed = start.now.get(&position);
                    if let Some(state) = changed {
                        input.state = state.clone();
                    }
                    // A compiler of this build listed the directory, and
                    // this build says what it found there. An earlier
                    // observation that still held has to say the same.
                    if input.root == roots::TARGET
                        && input.link.is_none()
                        && input.state.observed_listing().is_some()
                        && parts
                            .numbers
                            .get(&place)
                            .is_some_and(|number| parts.directory_readers.contains_key(number))
                    {
                        if changed.is_none() {
                            // Only a compiler that is kept still goes by
                            // the names the build had there.
                            if kept {
                                listed_earlier.insert(place.clone());
                            }
                            earlier_listings.insert(place.clone(), input.state.clone());
                        }
                        return Ok(place);
                    }
                    if let State::Dir(Some(_), dir) = &input.state {
                        if probe_only {
                            // The script supplied the listing. Cargo only
                            // asked about the directory itself.
                            input.state = State::directory(None, dir.mode);
                        } else {
                            listed_earlier.insert(place.clone());
                        }
                    }
                    if input.root == roots::ORIGINAL
                        && matches!(input.state, State::Dir(None, _))
                        && let Some(target) = base.origin_targets.get(&input.path)
                    {
                        manifest
                            .origin_targets
                            .entry(input.path.clone())
                            .or_insert_with(|| target.clone());
                    }
                    merge(&mut manifest.inputs, input)?;
                }
                Ok(place)
            };
            const F_OWN: u8 = 1 << 0;
            const F_ASKED: u8 = 1 << 1;
            const F_CARGOS: u8 = 1 << 2;
            const F_READ: u8 = 1 << 3;
            const F_STRAYS: u8 = 1 << 4;
            const F_PART: u8 = 1 << 5;
            const F_KEPT: u8 = 1 << 6;
            let mut flags = vec![0u8; base.inputs.len()];
            for (at, (part, again)) in base.parts.iter().zip(&start.again).enumerate() {
                let made_again = |output: &&u32| {
                    replaced.contains(*output) || parts.outputs.contains_key(&start.place(**output))
                };
                let remade = part.outputs.iter().filter(made_again).count();
                for &position in &part.inputs {
                    flags[position as usize] |= F_PART;
                }
                if remade == part.outputs.len() {
                    continue;
                }
                // Another command's, out of date and left out: this
                // command had no use for it.
                let theirs = start.other || base.theirs.binary_search(&(at as u32)).is_ok();
                if *again && theirs && remade == 0 {
                    continue;
                }
                // No part of the build as Cargo planned it this time.
                if dropped[at] && remade == 0 {
                    continue;
                }
                if *again || remade > 0 {
                    let missing = part.outputs.iter().find(|output| !made_again(output));
                    let missing = missing.map(|output| start.place(*output).1);
                    return Err(format!(
                        "{} was not made again",
                        missing.unwrap_or_default().display()
                    ));
                }
                // Several retained compilers can share an input. Merge
                // its old observation once, the first time a retained
                // part needs it. A dropped part makes no such request.
                for &position in &part.inputs {
                    let flag = &mut flags[position as usize];
                    if *flag & F_KEPT == 0 {
                        carry(position, &mut manifest, false, true)?;
                        *flag |= F_KEPT;
                    }
                }
                kept.push((
                    part,
                    theirs,
                    base.pinned.binary_search(&(at as u32)).is_ok(),
                    base.told_of(at),
                ));
            }
            for &position in &base.asked {
                // The earlier Cargo also asked about source files on
                // behalf of compilers this selection never needed. Keep a
                // probe if anyone here asked about the file, or even one
                // retained compiler used it.
                let input = &base.inputs[position as usize];
                if fresh_selection
                    && input.root == roots::WORK
                    && flags[position as usize] & (F_PART | F_KEPT) == F_PART
                    && !examined_now.contains(&(input.root, input.path.clone()))
                {
                    continue;
                }
                asked.insert(carry(position, &mut manifest, false, false)?);
            }
            // A script that ran this time supplies its current observations,
            // including any new directory entries. Carry the earlier input
            // only where another retained reader still depends on it.
            // A script that ran again for its own Cargo's compilations
            // alone found what it had made where there was nothing: that
            // is its own to make still, as its earlier run says, unless
            // this run says something of the place itself.
            let mut superseded_inputs = HashSet::<u32>::new();
            for (index, (script, &superseded)) in
                base.scripts.iter().zip(&superseded_scripts).enumerate()
            {
                if superseded {
                    let light = start.light.binary_search(&(index as u32)).is_ok();
                    superseded_inputs.extend(script.inputs.iter().filter(|&&at| {
                        let input = &base.inputs[at as usize];
                        !(light
                            && input.root == roots::TARGET
                            && input.state == State::RequiresAbsence
                            && !examined_now.contains(&(input.root, input.path.clone())))
                    }));
                }
            }
            if !superseded_inputs.is_empty() {
                for (script, &superseded) in base.scripts.iter().zip(&superseded_scripts) {
                    if !superseded {
                        for at in &script.inputs {
                            superseded_inputs.remove(at);
                        }
                    }
                }
            }
            for &p in &base.own {
                flags[p as usize] |= F_OWN;
            }
            for &p in &base.asked {
                flags[p as usize] |= F_ASKED;
            }
            for &p in &base.cargos {
                flags[p as usize] |= F_CARGOS;
            }
            for &p in &base.read {
                flags[p as usize] |= F_READ;
            }
            for &p in &base.strays {
                flags[p as usize] |= F_STRAYS;
            }
            for (pos_usize, &f) in flags.iter().enumerate() {
                let position = pos_usize as u32;
                let listed = f & F_OWN != 0;
                let nowhere = f & (F_PART | F_ASKED) == 0;
                if listed || nowhere {
                    // A replayed script may share a directory with a
                    // Cargo stat. Retained compilers carried their own
                    // observations above. Keep Cargo's probe, without
                    // retaining a listing that only a replaced script saw.
                    let probe_only =
                        superseded_inputs.contains(&position) && f & (F_READ | F_STRAYS) == 0;
                    if probe_only && f & F_CARGOS == 0 {
                        continue;
                    }
                    let place = carry(position, &mut manifest, probe_only, false)?;
                    // Who examined it then still stands, unless it was
                    // examined this time.
                    if !examined_now.contains(&place) {
                        if f & F_CARGOS != 0 {
                            cargos.insert(place.clone());
                        }
                        if f & F_READ != 0 {
                            read_own.insert(place.clone());
                        }
                        if f & F_STRAYS != 0 {
                            strayed.insert(place.clone());
                        }
                    }
                    own.insert(place);
                }
            }
            manifest.replans = base.replans + u32::from(!start.replanned.is_empty());
            manifest.env.extend(base.env.iter().cloned());
            manifest.which.extend(base.which.iter().cloned());
            // What the earlier build wrote that names where it was made
            // is here only if this is that place: anywhere else it was
            // left out, to be made again.
            let here = |(root, path): &&(u8, PathBuf)| roots.path(*root) == Some(path.as_path());
            manifest.pins.extend(base.pins.iter().filter(here).cloned());
            unplaced |= base.pinned.is_empty() && base.pins.iter().any(|pin| here(&pin));
            if !start.prune_unused {
                manifest.removed.extend(base.removed.iter().cloned());
            }
            let mut carried_check: Vec<(u8, PathBuf, PathBuf)> = Vec::new();
            for (place, output) in &carried {
                known.insert(output.digest, output);
                if !listed.contains(place)
                    && let Some(path) = roots.join(place.0, &place.1)
                {
                    listed.insert(place.clone());
                    carried_check.push((place.0, place.1.clone(), path));
                }
            }
            let checked: Vec<Option<fs::Metadata>> = if carried_check.len() >= 256 {
                let most = std::thread::available_parallelism().map_or(8, |n| n.get());
                let threads = most.clamp(2, 16);
                let each = carried_check.len().div_ceil(threads);
                std::thread::scope(|scope| {
                    let handles: Vec<_> = carried_check
                        .chunks(each)
                        .map(|chunk| {
                            scope.spawn(move || {
                                chunk
                                    .iter()
                                    .map(|(_, _, p)| fs::metadata(p).ok().filter(|m| m.is_file()))
                                    .collect::<Vec<_>>()
                            })
                        })
                        .collect();
                    crate::parallel::join_chunks(handles)
                })
                .ok_or("a carried output worker failed")?
            } else {
                carried_check
                    .iter()
                    .map(|(_, _, p)| fs::metadata(p).ok().filter(|m| m.is_file()))
                    .collect()
            };
            carried_meta.reserve(carried_check.len());
            for ((root, rel, path), meta) in carried_check.into_iter().zip(checked) {
                if let Some(meta) = meta {
                    carried_meta.insert((root, rel.clone()), meta);
                    outputs.push((root, rel, path));
                }
            }
            // A build script that was built again ran in a clean output
            // directory if all of its earlier outputs were left out before
            // Cargo ran; otherwise it ran where the earlier version had
            // written, and the build is not one to put back somewhere else.
            // A program a build script made and started, as its own Cargo
            // does, is one of that script's outputs and goes by the same.
            // Where a compiler of that Cargo wrote the program, it is the
            // script's by the unit that Cargo keeps a freshness record of.
            let mut units = None;
            for (place, path) in &started {
                let was = base
                    .outputs
                    .binary_search_by(|o| (o.root, &o.path).cmp(&(place.0, &place.1)))
                    .ok()
                    .map(|at| (at as u32, &base.outputs[at]));
                let same = match (was, fs::metadata(path)) {
                    (Some((prog_at, was)), Ok(meta)) => {
                        let unchanged = !was.encoding.is_marked()
                            && store
                                .digest_known(path, Stamp::of(&meta))
                                .is_ok_and(|digest| digest == was.digest);
                        let left_out = |s: &crate::manifest::Script| {
                            s.outputs.iter().all(|&out| !start.placed[out as usize])
                        };
                        let cleared = match base.scripts.iter().find(|s| s.program == prog_at) {
                            Some(script) => left_out(script),
                            None => {
                                let mut made =
                                    base.scripts.iter().filter(|s| s.outputs.contains(&prog_at));
                                match made.next() {
                                    Some(first) => left_out(first) && made.all(left_out),
                                    None => {
                                        let units =
                                            units.get_or_insert_with(|| base.script_units());
                                        let mut owners: Vec<usize> = Vec::new();
                                        units_at_any_depth(&was.path, |profile, hash| {
                                            if let Some(scripts) = units.get(&(profile, hash)) {
                                                owners.extend(scripts);
                                            }
                                        });
                                        !owners.is_empty()
                                            && owners
                                                .iter()
                                                .all(|&script| left_out(&base.scripts[script]))
                                    }
                                }
                            }
                        };
                        unchanged || cleared
                    }
                    // One the earlier build never had ran where none had.
                    (None, _) => true,
                    _ => false,
                };
                if !same {
                    return Err(format!(
                        "{} was built again and ran where the one before it had",
                        path.display()
                    ));
                }
            }
        }
        // A variable a compiler read with the value this command was
        // started with is this command's to depend on. Keep it even if
        // Cargo supplied a different value to another compiler. When
        // the caller supplied nothing, Cargo may have filled in a
        // default from [env]. An override on the next invocation must
        // reach Cargo even if no compiler saw the variable unset. PATH is
        // special: we offer Cargo the stand-ins, then remove them before
        // starting rustc. A crate reading the path depends on both.
        // A compiler that was kept from its target directory was given
        // the directory's name for `CARGO_TARGET_DIR` where this command
        // was started with the end of that name, and its result says the
        // name: the variable is this command's to depend on as it was
        // when the result said the end.
        let whole = roots
            .path(roots::TARGET)
            .map(|dir| roots.mark_os(dir.as_os_str()).into_owned());
        for (name, values) in &parts.env {
            let ours = job.request.env.get(OsStr::from_bytes(name));
            let said_alike = name == TARGET_DIR.as_bytes()
                && whole.is_some()
                && values.contains(&whole)
                && ours.is_some_and(|said| {
                    roots
                        .path(roots::TARGET)
                        .is_some_and(|dir| roots::ends_as(dir, said.as_bytes()))
                });
            let ours = ours.map(|v| roots.mark_os(v).into_owned());
            if ours.is_none() || values.contains(&ours) || name == b"PATH" || said_alike {
                manifest.env.push((name.clone(), ours));
            }
        }
        // A part may have looked along a PATH of its own: rustc puts its
        // own tools first for the linker it starts. What it found is among
        // the inputs. What this command's PATH finds for the name is what
        // must not change.
        for name in parts.which.keys() {
            if !manifest.which.iter().any(|(n, _)| n == name) {
                let found = which(OsStr::from_bytes(name), &job.path).map(|path| {
                    let (root, rel) = roots.split(&path);
                    (root, rel.to_owned())
                });
                manifest.which.push((name.clone(), found));
            }
        }
        manifest.pins.extend(parts.pins.iter().cloned());
        manifest.removed.extend(parts.removed.iter().cloned());
    }
    let mut input_twins: Vec<(Place, Place)> = Vec::new();
    if let Some(work) = roots.path(roots::WORK) {
        let around = Surroundings::of(work, &job.request.env);
        let (walks, again) = {
            let outside: Vec<&Input> = manifest
                .inputs
                .iter()
                .filter(|input| input.root == roots::ABSOLUTE)
                .collect();
            // A name looked for in one directory above the workspace
            // after another, or in the workspace and above it, was looked
            // for from the workspace. Such names are short, and a path may
            // be one in more than one way: the settings in Cargo's home
            // directory are `config.toml` there and `.cargo/config.toml`
            // in the directory above.
            let above: Vec<&Path> = work.ancestors().skip(1).collect();
            let inside: HashSet<&Path> = manifest
                .inputs
                .iter()
                .filter(|input| input.root == roots::WORK)
                .map(|input| input.path.as_path())
                .collect();
            let mut levels: BTreeMap<&Path, BTreeMap<usize, &Input>> = BTreeMap::new();
            for input in &outside {
                for up in short_search_levels(&input.path, &above) {
                    if let Ok(name) = input.path.strip_prefix(above[up])
                        && (1..=3).contains(&name.components().count())
                    {
                        levels.entry(name).or_default().insert(up + 1, input);
                    }
                }
            }
            // A search passes through every directory on its way up, so
            // the places it looked in follow one another from the
            // workspace. A name seen in the workspace and again far above
            // it, as a directory `lib` is in `/lib`, was not searched for.
            let walks: Vec<(Walk, usize)> = levels
                .iter()
                .filter_map(|(name, at)| {
                    let last = (1..).take_while(|level| at.contains_key(level)).last()?;
                    let places = last + usize::from(inside.contains(*name));
                    (places > 1).then_some(())?;
                    let walk = Walk {
                        name: name.to_path_buf(),
                        top: above.get(last - 1)?.to_path_buf(),
                        found: at
                            .range(1..=last)
                            .map(|(_, input)| *input)
                            .filter(|input| !input.state.absent() && !around.named(&input.path))
                            .map(|input| input.path.clone())
                            .collect(),
                    };
                    Some((walk, last))
                })
                .collect();
            // Anything else near the workspace may have been reached from
            // it, as a crate named by `../shared` is, or by a name of its
            // own. It is recorded a second time by the way from the
            // workspace, and has to be as it was both ways.
            let walked = |path: &Path| {
                walks.iter().any(|(walk, last)| {
                    walk.found.iter().any(|found| path.starts_with(found))
                        || above
                            .iter()
                            .take(*last)
                            .any(|dir| path.strip_prefix(dir) == Ok(walk.name.as_path()))
                })
            };
            let again: Vec<(Place, Input)> = outside
                .iter()
                .filter(|input| {
                    around.beside(&input.path)
                        && !input.reached_by_name(&around)
                        && !around.kept(&input.path)
                        && !walked(&input.path)
                })
                .map(|input| {
                    (
                        (roots::ABSOLUTE, input.path.clone()),
                        input.workspace_twin(work, &around),
                    )
                })
                .collect();
            let walks = walks.into_iter().map(|(walk, _)| walk).collect();
            (walks, again)
        };
        manifest.walks = walks;
        for (orig, input) in again {
            let twin = (input.root, input.path.clone());
            if own.contains(&orig) {
                own.insert(twin.clone());
            }
            if asked.contains(&orig) {
                asked.insert(twin.clone());
            }
            if cargos.contains(&orig) {
                cargos.insert(twin.clone());
            }
            if read_own.contains(&orig) {
                read_own.insert(twin.clone());
            }
            if strayed.contains(&orig) {
                strayed.insert(twin.clone());
            }
            for (examined, _) in &mut scripts_did {
                if examined.contains(&orig) {
                    examined.push(twin.clone());
                }
            }
            input_twins.push((orig, twin));
            manifest.inputs.push(input);
        }
        // What was written there was written beside this workspace, and
        // would be again nowhere else.
        let pin = (roots::WORK, work.to_owned());
        if let Some((_, _, path)) = outputs.iter().find(|(root, _, path)| {
            *root == roots::ABSOLUTE
                && around.beside(path)
                && !around.named(path)
                && !around.kept(path)
        }) && !manifest.pins.contains(&pin)
        {
            log(
                job.name(),
                format_args!(
                    "it wrote {} beside the workspace, so this result is only reused there",
                    path.display()
                ),
            );
            manifest.pins.push(pin);
            unplaced = true;
        }
    }
    if job.scope == Scope::Build {
        // Cargo marks a target directory when it creates one, and this
        // build may have found its own already made. A target directory
        // filled in from this record has to carry the mark too: backup
        // tools skip what has it, and it is how the directory is told from
        // any other.
        if let Some(tag) = roots.path(roots::TARGET).map(|t| t.join(TARGET_TAG))
            && tag.is_file()
            && !outputs.iter().any(|(_, _, path)| *path == tag)
        {
            outputs.push((roots::TARGET, PathBuf::from(TARGET_TAG), tag));
        }
        // A Cargo marks every directory it makes for itself in the same
        // way: the one it builds in for a machine it was told, and the
        // target directory of a Cargo that a build script started. A
        // compiler such a Cargo starts is told by the nearest mark which
        // directory its files are named from. Without the mark it would
        // name them from the directory above, write other bytes, and be
        // looked up as another command.
        if let Some(target) = roots.path(roots::TARGET) {
            let mut marks: BTreeSet<PathBuf> = BTreeSet::new();
            let made = outputs
                .iter()
                .map(|(root, rel, _)| (*root, rel.as_path()))
                .chain(carried.keys().map(|(root, rel)| (*root, rel.as_path())));
            for (root, rel) in made {
                if root == roots::TARGET {
                    units_at_any_depth(rel, |profile, _| {
                        marks.extend(marked_above(profile).map(|dir| dir.join(TARGET_TAG)));
                    });
                }
            }
            for rel in marks {
                let tag = target.join(&rel);
                if fs::symlink_metadata(&tag).is_ok_and(|meta| meta.is_file())
                    && !outputs.iter().any(|(_, _, path)| *path == tag)
                {
                    outputs.push((roots::TARGET, rel, tag));
                }
            }
        }
        for (root, rel, path) in &outputs {
            if *root == roots::TARGET
                && matches!(
                    rel.file_name().and_then(OsStr::to_str),
                    Some("stdout" | "output")
                )
            {
                let place = (*root, rel.clone());
                if carried.contains_key(&place) && !made_now.contains(&place) {
                    continue;
                }
                if let Ok(printed) = fs::read(path) {
                    watched.extend(script_env_deps(&printed));
                }
            }
        }
        // Cargo prefixes LD_LIBRARY_PATH before starting compilers.
        // The literal value they saw need not match our caller's. The
        // recipe already checks it, but a seed or target history entry
        // can come from a different recipe. Check it there too.
        watched.insert(crate::manifest::LIBRARY_PATH.to_vec());
        // On a script-free build, target variables watched only by
        // compiler parts already have a precise location dependency.
        // Do not turn that into an unassigned pin of the entire build.
        let placed_targets = parts.is_some_and(|p| {
            p.scripted.is_empty() && p.units.iter().any(|u| u.names && u.selection)
        }) && report.programs.is_empty()
            && start.is_none()
            && !watched.contains(b"CARGO_TARGET_DIR".as_slice())
            && !watched.contains(b"CARGO_BUILD_TARGET_DIR".as_slice());
        for name in watched {
            if !manifest.env.iter().any(|(n, _)| *n == name) {
                let value = job.request.env.get(OsStr::from_bytes(&name));
                let value = value.map(|v| roots.mark_os(v).into_owned());
                manifest.env.push((name, value));
            }
        }
        unplaced |= manifest.pin_build_env(roots, placed_targets);
    }
    if let Some(target) = roots.path(roots::TARGET)
        && let Err(rel) = crate::target_cleanup::check_parents(
            Some(target),
            outputs
                .iter()
                .filter(|(root, _, _)| *root == roots::TARGET)
                .map(|(_, rel, _)| rel.as_path()),
        )
    {
        return Err(format!(
            "an output goes through a link or a parent directory below the target: {}",
            target.join(rel).display()
        ));
    }
    // Pre-index output directories once so listing filtering and checking are
    // O(1) instead of scanning all 14k outputs per listed directory.
    let mut dir_own: HashMap<(u8, &Path), HashSet<&OsStr>> = HashMap::new();
    let mut direct_out_parents: HashSet<(u8, &Path)> = HashSet::new();
    for (root, rel, _) in &outputs {
        if let Some(p) = rel.parent() {
            direct_out_parents.insert((*root, p));
        }
        let mut cur = rel.as_path();
        while let Some(parent) = cur.parent() {
            if let Some(name) = cur.file_name()
                && !dir_own.entry((*root, parent)).or_default().insert(name)
            {
                break;
            }
            if parent.as_os_str().is_empty() {
                break;
            }
            cur = parent;
        }
    }
    manifest.check_recreated_directories(roots, report, &recreated_dirs, &repopulated, &dir_own)?;
    // A directory the build did not make, in which a script that ran
    // again wrote where it had written before, is explained in the same
    // way wherever the script alone does not account for the listing.
    let mut listed_in_place: HashSet<Place> = HashSet::new();
    if let Some(parts) = parts {
        for input in &manifest.inputs {
            let place = (input.root, input.path.clone());
            if input.root == roots::TARGET
                && input.link.is_none()
                && let Some(digest) = input.state.observed_listing()
                && (!listed_earlier.contains(&place) || earlier_listings.contains_key(&place))
                && !listed_after_creation.contains(&place)
                && !listings.contains_key(&place)
                && direct_out_parents.contains(&(place.0, place.1.as_path()))
                && let Some((at, (None, state))) = parts.inputs.get_key_value(&place)
                && state == &input.state
                && !compiler_listings.contains_key(at)
                && let Some(&number) = parts.numbers.get(&place)
                && parts.directory_readers.contains_key(&number)
                && !parts.other_listings.contains(&number)
                && !parts.differing.contains_key(&place)
                && !parts.removed.contains(&place)
                && let Some(names) = dir_own.get(&(place.0, place.1.as_path()))
                && !parts.script_listing_holds(&place, names)
                && parts
                    .supplied_listing(roots, report, &place, names, Kind::Dir, &rewritten)
                    .is_none()
                && roots
                    .join(place.0, &place.1)
                    .and_then(|path| report.paths.get(&path))
                    .is_none_or(|a| {
                        a.kind == Kind::Dir
                            && !a.created
                            && !a.removed
                            && !a.appeared
                            && a.link.is_none()
                            && a.origin.is_none()
                    })
            {
                compiler_listings.insert(at, (number, *digest));
                listed_in_place.insert(place);
            }
        }
    }
    let listed = if let Some(parts) = parts {
        // The files in a listed directory that the build examined as it
        // found them, and did not write.
        let mut found = crate::manifest::OutputNames::new();
        let listed_here: HashSet<&Path> = compiler_listings
            .keys()
            .filter(|place| place.0 == roots::TARGET)
            .map(|place| place.1.as_path())
            .collect();
        for input in &manifest.inputs {
            if input.root == roots::TARGET
                && input.link.is_none()
                && matches!(
                    input.state,
                    State::File(..) | State::Program(..) | State::Update(..)
                )
                && let Some(dir) = input.path.parent()
                && let Some(name) = input.path.file_name()
                && listed_here.contains(dir)
            {
                found.entry((input.root, dir)).or_default().insert(name);
            }
        }
        parts.listing_dependencies(roots, report, compiler_listings, &dir_own, &carried, &found)?
    } else {
        ListedDirectories::default()
    };
    let ListedDirectories {
        dependencies: mut listing_dependencies,
        found: found_listings,
    } = listed;
    let mut prior_names = None;
    let mut directory_producers = None;
    let target_root = roots.path(roots::TARGET);
    for input in &mut manifest.inputs {
        let place = (input.root, input.path.clone());
        // What a compiler listed where the build did not write every
        // name: the record asks for the directory with the names it
        // found, each of which it asks for as a file besides.
        let explained = listed_in_place.contains(&place) || found_listings.contains_key(&place);
        if explained && let State::Dir(Some(_), dir) = &input.state {
            let found = found_listings.get(&place).copied().unwrap_or(nothing_found);
            if let Some(State::Dir(earlier, was)) = earlier_listings.remove(&place)
                && (earlier != Some(found) || was.mode != dir.mode)
            {
                return Err(format!(
                    "inconsistent observations of {}",
                    input.path.display()
                ));
            }
            input.state = State::directory(Some(found), dir.mode);
        }
        // What an earlier build found beside its own files in a directory
        // one of its compilers listed still says what that compiler saw
        // only while the build's own names there are the same.
        if place.0 == roots::TARGET
            && let Some(found) = input.state.observed_listing()
            && *found != nothing_found
            && (explained || listed_earlier.contains(&place))
            && !listings.contains_key(&place)
        {
            if listed_earlier.contains(&place)
                && let Some(start) = start
            {
                let old = prior_names.get_or_insert_with(|| start.manifest.index_dir_own());
                let dir = (place.0, place.1.as_path());
                if old.get(&dir).is_some() && old.get(&dir) != dir_own.get(&dir) {
                    return Err(format!(
                        "outputs changed under an earlier compiler listing: {}",
                        place.1.display()
                    ));
                }
            }
            continue;
        }
        if explained && matches!(input.state, State::Dir(Some(_), _)) {
            if listings.contains_key(&place) {
                return Err(format!("a second command listed {}", place.1.display()));
            }
            continue;
        }
        if listed_after_creation.remove(&place) {
            let Some((number, mode, output)) = parts.and_then(|parts| {
                (input.state == State::RequiresAbsence && input.link.is_none()).then_some(())?;
                parts.supplied_listing(
                    roots,
                    report,
                    &place,
                    dir_own.get(&(place.0, place.1.as_path()))?,
                    Kind::Absent,
                    &rewritten,
                )
            }) else {
                return Err(format!(
                    "a compiler listed {}, where the build writes",
                    input.path.display()
                ));
            };
            input.state = State::SuppliedDirectory(mode);
            directory_writers.push((number, output));
        }
        match (&input.state, listings.remove(&place)) {
            (state, None) if state.is_output_listing() => {
                // A later command can add a library beside one whose
                // reader we kept. Its new name was never part of the
                // listing. Never exclude it from a retained check.
                if listed_earlier.contains(&place)
                    && let Some(start) = start
                {
                    let old = prior_names.get_or_insert_with(|| start.manifest.index_dir_own());
                    let dir = (place.0, place.1.as_path());
                    if old.get(&dir) != dir_own.get(&dir) {
                        return Err(format!(
                            "outputs changed under an earlier compiler listing: {}",
                            place.1.display()
                        ));
                    }
                }
                continue;
            }
            (state, Some(_)) if state.is_output_listing() => {
                return Err(format!("a second command listed {}", place.1.display()));
            }
            (State::Dir(previous, dir), Some(mut names)) => {
                // The same names are left out when the listing is compared
                // with the directory later.
                let own_direct = dir_own.get(&(place.0, place.1.as_path()));
                if let Some(previous) = previous
                    && place.0 == roots::TARGET
                    && let Some(parts) = parts
                    && !listed_earlier.contains(&place)
                    && let Some(ours) = own_direct
                    && ours.len() == names.len()
                    && names
                        .iter()
                        .map(|e| e.name.as_os_str())
                        .collect::<HashSet<_>>()
                        == *ours
                    && let Some(path) = roots.join(place.0, &place.1)
                    && let Some(parent) = report.paths.get(&path)
                    && parent.nested_cargo
                    && let Some(&Some(writer)) = directory_producers
                        .get_or_insert_with(|| parts.directory_producers())
                        .get(place.1.as_path())
                    && let Some(edge) =
                        parts.nested_listing(&place, parent, &names, previous, writer)
                {
                    directory_writers.push(edge);
                    input.state =
                        State::directory(Some(observe::listing_digest(Vec::new())), dir.mode);
                    continue;
                }
                let own_target = roots
                    .join(place.0, &place.1)
                    .and_then(|path| target_root?.strip_prefix(&path).ok())
                    .and_then(|rest| rest.components().next())
                    .map(|c| c.as_os_str());
                names.retain(|entry| {
                    let s = entry.name.as_os_str();
                    !own_direct.is_some_and(|set| set.contains(s)) && own_target != Some(s)
                });
                let digest = observe::listing_digest(names);
                if previous.is_some_and(|earlier| earlier != digest) {
                    return Err(format!(
                        "directory entries changed during build: {}",
                        input.path.display()
                    ));
                }
                input.state = State::directory(Some(digest), dir.mode);
            }
            // A part listed this directory and left out its own outputs.
            // With other parts writing here, nothing says what it saw.
            (State::Dir(Some(_), _), None)
                if !listed_earlier.contains(&place)
                    && direct_out_parents.contains(&(place.0, place.1.as_path()))
                    && !parts.is_some_and(|parts| {
                        dir_own
                            .get(&(place.0, place.1.as_path()))
                            .is_some_and(|names| parts.script_listing_holds(&place, names))
                    }) =>
            {
                // The directory must still exist. Each file is either
                // new or a verified replacement with its own input
                // condition. Require the remaining listing to be empty.
                if place.0 == roots::TARGET
                    && input.link.is_none()
                    && let Some(parts) = parts
                    && let Some((None, state)) = parts.inputs.get(&place)
                    && state == &input.state
                    && let Some(names) = dir_own.get(&(place.0, place.1.as_path()))
                    && let Some((number, mode, output)) =
                        parts.supplied_listing(roots, report, &place, names, Kind::Dir, &rewritten)
                {
                    input.state = State::directory(Some(observe::listing_digest(Vec::new())), mode);
                    directory_writers.push((number, output));
                    continue;
                }
                return Err(format!(
                    "a compiler listed {}, where the build writes",
                    roots.join(place.0, &place.1).unwrap_or_default().display()
                ));
            }
            _ => (),
        }
    }
    if !listed_after_creation.is_empty() {
        return Err("a compiler listing lost its script's directory condition".into());
    }
    if let Some(place) = earlier_listings.keys().next() {
        return Err(format!(
            "inconsistent observations of {}",
            place.1.display()
        ));
    }
    let restored_files = match parts {
        Some(parts) => parts.restored_files(roots, report)?,
        None => Vec::new(),
    };
    timing.next("output_lookup");
    let mut staged: Vec<Staged> = Vec::with_capacity(outputs.len());
    let spellings: Vec<u8> = roots.spellings().iter().map(|(id, _)| *id).collect();
    // What becomes of each file: known from one of the parts, the same
    // file as one met before under another name, or read now.
    enum From<'a> {
        Part(&'a Output, u32),
        Script(Digest, u64, u32),
        Twin(usize),
        Read(usize),
    }
    // A file under two names, as a program is that Cargo links to where
    // people look for it, is read once: by the first name met, and then
    // known by where it is kept.
    let mut twins: HashMap<(u64, u64), usize> = HashMap::new();
    let mut to_read: Vec<&Path> = Vec::new();
    let mut from: Vec<From<'_>> = Vec::with_capacity(outputs.len());
    let mut metas: Vec<Option<fs::Metadata>> = Vec::with_capacity(outputs.len());
    let mut need_meta: Vec<usize> = Vec::new();
    for (idx, (root, rel, _)) in outputs.iter().enumerate() {
        if let Some(m) = carried_meta.remove(&(*root, rel.clone())) {
            metas.push(Some(m));
        } else {
            metas.push(None);
            need_meta.push(idx);
        }
    }
    if need_meta.len() >= 256 {
        let most = std::thread::available_parallelism().map_or(8, |n| n.get());
        let threads = most.clamp(2, 16);
        let each = need_meta.len().div_ceil(threads);
        let outputs_ref = &outputs;
        let fetched: Vec<(usize, Option<fs::Metadata>)> = std::thread::scope(|scope| {
            let handles: Vec<_> = need_meta
                .chunks(each)
                .map(|chunk| {
                    scope.spawn(move || {
                        chunk
                            .iter()
                            .map(|&idx| (idx, fs::metadata(&outputs_ref[idx].2).ok()))
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            crate::parallel::join_chunks(handles)
        })
        .ok_or("an output metadata worker failed")?;
        for (idx, meta) in fetched {
            metas[idx] = meta;
        }
    } else {
        for idx in need_meta {
            metas[idx] = fs::metadata(&outputs[idx].2).ok();
        }
    }
    let mut script_objects = 0;
    for (at, ((root, _, path), meta)) in outputs.iter().zip(&metas).enumerate() {
        // A changed ctime may be Cargo linking a finished artifact.
        // Check the bytes before assigning it a part's old digest.
        if let Some(meta) = meta
            && let Some(digest) = store.recall(&Stamp::of(meta))
        {
            let mode = std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o777;
            if let Some(output) = known.get(&digest).filter(|o| !o.encoding.is_marked()) {
                from.push(From::Part(output, mode));
                continue;
            }
            // The whole build has independently identified this output.
            // Only reuse bytes still matching its live stamp. The normal
            // missing-object recovery applies if the script was evicted.
            if *root == roots::TARGET && parts.is_some_and(|p| p.script_objects.contains(&digest)) {
                from.push(From::Script(digest, meta.len(), mode));
                script_objects += 1;
                continue;
            }
        }
        let kept = meta.as_ref().and_then(|meta| {
            use std::os::unix::fs::MetadataExt;
            (meta.nlink() > 1).then(|| (meta.dev(), meta.ino()))
        });
        if let Some(first) = kept.and_then(|kept| twins.get(&kept)) {
            from.push(From::Twin(*first));
            continue;
        }
        if let Some(kept) = kept {
            twins.insert(kept, at);
        }
        from.push(From::Read(to_read.len()));
        to_read.push(path);
    }
    timing.next("stage");
    let mut read: Vec<Option<Staged>> = Vec::with_capacity(to_read.len());
    for output in store.stage_many_with(&to_read, roots, job.scope == Scope::Unit) {
        read.push(Some(output.map_err(|e| format!("{e:#}"))?));
    }
    timing.next("prepare");
    if timing.enabled {
        use std::fmt::Write;
        let temps = read.iter().flatten().filter(|s| s.has_temp()).count();
        let _ = write!(
            timing.fields,
            " outputs={} read={} temps={temps} script_objects={script_objects}",
            outputs.len(),
            read.len()
        );
    }
    for ((root, rel, path), from) in outputs.iter().zip(&from) {
        let output = match from {
            From::Part(output, mode) => {
                manifest.outputs.push(Output {
                    root: *root,
                    path: rel.clone(),
                    mode: *mode,
                    ..(*output).clone()
                });
                continue;
            }
            // Every file has an entry at its own place, in order.
            From::Twin(first) => {
                let twin = Output {
                    root: *root,
                    path: rel.clone(),
                    ..manifest.outputs[*first].clone()
                };
                manifest.outputs.push(twin);
                continue;
            }
            From::Script(digest, size, mode) => {
                manifest.outputs.push(Output {
                    root: *root,
                    path: rel.clone(),
                    digest: *digest,
                    size: *size,
                    mode: *mode,
                    encoding: Encoding::Raw,
                });
                continue;
            }
            From::Read(at) => read[*at].take().expect("each is taken once"),
        };
        for (id, named) in spellings.iter().zip(&output.names) {
            let pin = (*id, roots.path(*id).unwrap().to_owned());
            if *named && !manifest.pins.contains(&pin) {
                log(
                    job.name(),
                    format_args!(
                        "{} names {}, so this result is only reused there",
                        path.display(),
                        pin.1.display()
                    ),
                );
                manifest.pins.push(pin);
            }
        }
        if output.names.contains(&true) {
            named_here.push(output.digest);
        }
        manifest.outputs.push(Output {
            root: *root,
            path: rel.clone(),
            digest: output.digest,
            size: output.size,
            mode: output.mode,
            encoding: output.encoding,
        });
        staged.push(output);
    }
    // A compiler can give an output a second name in private state.
    // Preserve this observation even when the state itself is too small
    // to keep. Never infer the link from equal bytes or a file suffix.
    for ((out, meta), (_, _, path)) in manifest.outputs.iter_mut().zip(&metas).zip(&outputs) {
        use std::os::unix::fs::MetadataExt;
        let Some(profile) = out.metadata_profile() else {
            continue;
        };
        let compiler_write = job.scope == Scope::Unit
            && !job.tool
            && report.paths.get(path).is_some_and(|a| a.created);
        if compiler_write && let Some(root) = roots.path(roots::TARGET) {
            let _ = crate::cas::drop_metadata_link(root, profile, &out.path);
        }
        if !meta.as_ref().is_some_and(|m| m.nlink() == 2) {
            continue;
        }
        let inherited = || {
            let place = (out.root, out.path.clone());
            parts
                .and_then(|p| p.outputs.get(&place))
                .or_else(|| carried.get(&place).copied())
                .is_some_and(|prior| prior.has_state_link() && prior.digest == out.digest)
        };
        if (compiler_write && report.paths.get(path).is_some_and(|a| a.linked_to_state))
            || (job.scope == Scope::Build && inherited())
        {
            out.mark_state_link();
        }
    }
    fn demount<'a>(bytes: &'a [u8], mounted: Option<(&Path, &Path)>) -> std::borrow::Cow<'a, [u8]> {
        if let Some((real, mp)) = mounted
            && let Some(replaced) = crate::roots::replace_path(
                bytes,
                mp.as_os_str().as_bytes(),
                real.as_os_str().as_bytes(),
            )
        {
            return std::borrow::Cow::Owned(replaced);
        }
        std::borrow::Cow::Borrowed(bytes)
    }
    let mounted = job.mounted();
    let detail = encode_detail(
        0,
        &roots.mark(&demount(stdout, mounted)),
        &roots.mark(&demount(stderr, mounted)),
    );
    manifest.detail = *blake3::hash(&detail).as_bytes();
    manifest.supplied_in_target(roots, &made);
    manifest.normalize();
    manifest.check_repopulated_files(roots, report, &repopulated)?;
    if job.scope == Scope::Build
        && let Some(parts) = parts
    {
        // Who examined what, by where each input and output now stands.
        let input_index: HashMap<(u8, &Path), u32> = manifest
            .inputs
            .iter()
            .enumerate()
            .map(|(at, i)| ((i.root, i.path.as_path()), at as u32))
            .collect();
        let output_index: HashMap<(u8, &Path), u32> = manifest
            .outputs
            .iter()
            .enumerate()
            .map(|(at, o)| ((o.root, o.path.as_path()), at as u32))
            .collect();
        let input_at = |place: &Place| input_index.get(&(place.0, place.1.as_path())).copied();
        let output_at = |place: &Place| output_index.get(&(place.0, place.1.as_path())).copied();
        let ordered = |mut list: Vec<u32>| {
            list.sort_unstable();
            list.dedup();
            list
        };
        let mut position: Vec<Vec<u32>> = vec![Vec::new(); parts.numbers.len()];
        let mut twins_by_orig: HashMap<&Place, Vec<&Place>> = HashMap::new();
        for (orig, twin) in &input_twins {
            twins_by_orig.entry(orig).or_default().push(twin);
        }
        let add_input = |slot: &mut Vec<u32>, place: &Place| {
            if let Some(at) = input_at(place) {
                slot.push(at);
            }
            if let Some(twins) = twins_by_orig.get(place) {
                for twin in twins {
                    if let Some(at) = input_at(twin) {
                        slot.push(at);
                    }
                }
            }
        };
        for (place, number) in &parts.numbers {
            // For a live replacement the script already has its own
            // input. A script hit still needs its original input slot.
            if !replacements.is_empty() && replacements.contains_key(number) {
                continue;
            }
            let slot = &mut position[*number as usize];
            add_input(slot, place);
        }
        // Keep the predecessor for the script. Check the file across
        // staging and verify the staged bytes against the compiler's
        // read below, just as for a live replacement.
        for RestoredFile {
            number,
            place,
            path,
            stamp,
        } in restored_files
        {
            let output = &parts.outputs[place];
            if !input_at(place).is_some_and(|i| {
                let input = &manifest.inputs[i as usize];
                input.link.is_none() && input.state == parts.inputs[place].1
            }) || restored_file_stamp(&path, output) != Some(stamp)
            {
                return Err(format!(
                    "a restored script replacement changed at {}",
                    path.display()
                ));
            }
            replacements.insert(
                number,
                (place, output.digest, (output.mode & 0o7777) as u16),
            );
        }
        // Unit inputs include intermediate artifacts that are deliberately
        // absent from the whole build's external input list. Keep their
        // output positions before translating the rest to external inputs.
        let mut produced = vec![None; parts.numbers.len()];
        for (place, number) in &parts.numbers {
            produced[*number as usize] = output_at(place).or_else(|| {
                if place.0 != roots::TARGET
                    || !place
                        .1
                        .components()
                        .any(|c| c == std::path::Component::ParentDir)
                {
                    return None;
                }
                let path = roots.join(place.0, &place.1)?.canonicalize().ok()?;
                output_index.get(&roots.split(&path)).copied()
            });
        }
        for (number, file) in directory_writers {
            let slot = number as usize;
            if position[slot].is_empty() || produced[slot].is_some() {
                return Err("a compiler listing lost its directory condition".into());
            }
            produced[slot] = Some(output_at(&file).ok_or("a compiler listing lost its writer")?);
        }
        // The directory has no surviving output index. Use a surviving
        // output of its creator as the invalidation edge instead. Keep
        // both compilers bound to the external absence condition.
        let mut scratch_dependencies = Vec::with_capacity(temporary.len());
        for (at, (writer, reader)) in temporary {
            let slot = at as usize;
            if position[slot].is_empty() || produced[slot].is_some() {
                return Err("a compiler scratch directory lost its absence check".into());
            }
            let output = parts.units[writer]
                .wrote
                .iter()
                .find_map(output_at)
                .ok_or("a compiler scratch directory lost its producer")?;
            scratch_dependencies.push((reader, output));
        }
        let mut apart: Vec<Part> = Vec::with_capacity(parts.units.len() + kept.len());
        let mut theirs: Vec<u32> = parts
            .loose
            .iter()
            .flat_map(|number| position[*number as usize].iter().copied())
            .collect();
        let mut pinned: Vec<u32> = Vec::new();
        // What the compilers that saw the package selection were told,
        // and what this command and earlier ones told each package. An
        // earlier build's account stands while Cargo plans as it planned.
        let mut tellers: Vec<(u8, Digest)> = Vec::new();
        let mut told: Vec<Told> = Vec::new();
        let mut packages: BTreeMap<(u64, u32), Option<bool>> = BTreeMap::new();
        let mut tells =
            |tellers: &mut Vec<(u8, Digest)>, said: (u8, Digest), of: u64, how: bool| {
                let at = tellers.iter().position(|known| *known == said);
                let at = at.unwrap_or_else(|| {
                    tellers.push(said);
                    tellers.len() - 1
                });
                // Two accounts that differ leave nothing known.
                packages
                    .entry((of, at as u32))
                    .and_modify(|known| *known = known.filter(|known| *known == how))
                    .or_insert(Some(how));
            };
        if let Some(start) = start
            && start.replanned.is_empty()
        {
            let base = &start.manifest;
            for &(package, teller, primary) in &base.packages {
                tells(
                    &mut tellers,
                    base.tellers[teller as usize],
                    package,
                    primary,
                );
            }
        }
        let chosen = job.chosen().map(|chosen| chosen.said);
        unplaced |= parts.unplaced;
        for (
            index,
            RecordedCompiler {
                window: _,
                examined,
                wrote,
                names,
                selection,
                told: was_told,
            },
        ) in parts.units.iter().enumerate()
        {
            let inputs = examined
                .iter()
                .filter(|n| replacements.is_empty() || !replacements.contains_key(*n))
                .flat_map(|n| position[*n as usize].iter().copied());
            let inputs = ordered(inputs.collect());
            let outputs = ordered(wrote.iter().filter_map(output_at).collect());
            // With nothing left of what it wrote there is nothing Cargo
            // could find missing.
            if outputs.is_empty() {
                theirs.extend(inputs);
                unplaced |= *names;
            } else {
                if *names {
                    pinned.push(apart.len() as u32);
                }
                let mut dependencies = Vec::new();
                if let Some(files) = listing_dependencies.remove(&index) {
                    for file in files {
                        dependencies.push(
                            output_at(&file).ok_or("a compiler listing lost its dependency")?,
                        );
                    }
                }
                let reads =
                    ordered(
                        examined
                            .iter()
                            .filter_map(|n| produced[*n as usize])
                            .chain(dependencies)
                            .chain(scratch_dependencies.iter().filter_map(|&(reader, output)| {
                                (reader == index).then_some(output)
                            }))
                            .collect(),
                    );
                if *selection {
                    if let Some(chosen) = chosen
                        && was_told.package != 0
                    {
                        tells(&mut tellers, chosen, was_told.package, was_told.primary);
                    }
                    told.push(Told {
                        part: apart.len() as u32,
                        ..*was_told
                    });
                }
                apart.push(Part {
                    selection: *selection,
                    inputs,
                    reads,
                    outputs,
                });
            }
        }
        let mut borrowed = Vec::new();
        if let Some(start) = start {
            let base = &start.manifest;
            // Resolve each old input position and any additional names
            // for it once. Each reader still gets every new position.
            let mut remapped = HashMap::<u32, Vec<u32>>::new();
            for (part, another, names, was_told) in &kept {
                let mut inputs = Vec::with_capacity(part.inputs.len());
                for &at in &part.inputs {
                    let mapped = remapped.entry(at).or_insert_with(|| {
                        let input = &base.inputs[at as usize];
                        let mut slot = Vec::new();
                        add_input(&mut slot, &(input.root, input.path.clone()));
                        slot
                    });
                    inputs.extend_from_slice(mapped);
                }
                let outputs = part.outputs.iter().map(|at| start.place(*at));
                let outputs = ordered(outputs.filter_map(|place| output_at(&place)).collect());
                let inputs = ordered(inputs);
                if outputs.is_empty() {
                    theirs.extend(inputs);
                    unplaced |= *names;
                } else {
                    if *another {
                        borrowed.push(apart.len() as u32);
                    }
                    if *names {
                        pinned.push(apart.len() as u32);
                    }
                    let mut reads = Vec::with_capacity(part.reads.len());
                    for &at in &part.reads {
                        let prior = &base.outputs[at as usize];
                        let Some(now) = output_at(&start.place(at)) else {
                            return Err(format!(
                                "a retained compiler read a missing output: {}",
                                prior.path.display()
                            ));
                        };
                        if manifest.outputs[now as usize].digest != prior.digest {
                            return Err(format!(
                                "a retained compiler read an output that changed: {}",
                                prior.path.display()
                            ));
                        }
                        reads.push(now);
                    }
                    if part.selection
                        && let Some(was) = was_told
                    {
                        told.push(Told {
                            part: apart.len() as u32,
                            ..*was
                        });
                    }
                    apart.push(Part {
                        selection: part.selection,
                        inputs,
                        reads: ordered(reads),
                        outputs,
                    });
                }
            }
        }
        manifest.theirs = borrowed;
        theirs.extend(own.iter().filter_map(input_at));
        let theirs = ordered(theirs);
        let mut in_theirs = vec![false; manifest.inputs.len()];
        for &at in &theirs {
            in_theirs[at as usize] = true;
        }
        let asked = ordered(asked.iter().filter_map(input_at).collect());
        manifest.asked = asked
            .into_iter()
            .filter(|&at| !in_theirs[at as usize])
            .collect();
        let own_at = |place: &Place| input_at(place).filter(|&at| in_theirs[at as usize]);
        manifest.cargos = ordered(cargos.iter().filter_map(own_at).collect());
        manifest.read = ordered(read_own.iter().filter_map(own_at).collect());
        // The build scripts, each by its program among the outputs, with
        // what it and the compilers it started examined and wrote. One
        // whose program is no output of the build cannot be had to run
        // again, and what it examined is as good as anybody's.
        let mut strays: Vec<u32> = strayed.iter().filter_map(own_at).collect();
        let of_own = |at: &u32| in_theirs[*at as usize];
        strays.extend(
            parts
                .strayed
                .iter()
                .flat_map(|number| position[*number as usize].iter().copied())
                .filter(of_own),
        );
        // By its program: what it examined, wrote and started.
        #[derive(Default)]
        struct Did {
            inputs: Vec<u32>,
            outputs: Vec<u32>,
            started: Vec<u32>,
        }
        let mut scripts: BTreeMap<u32, Did> = BTreeMap::new();
        let mut ran_now: HashSet<Place> = HashSet::new();
        for (number, program) in report.programs.iter().enumerate() {
            let number = number as u16 + 1;
            let (root, rel) = roots.split(program);
            let place = (root, rel.to_owned());
            let (examined, wrote) = &scripts_did[number as usize - 1];
            let mut inputs: Vec<u32> = examined.iter().filter_map(own_at).collect();
            let mut outputs: Vec<u32> = wrote.iter().filter_map(output_at).collect();
            for Scripted {
                under,
                numbers,
                wrote,
                ..
            } in &parts.scripted
            {
                if *under == number {
                    let at = numbers
                        .iter()
                        .flat_map(|n| position[*n as usize].iter().copied());
                    inputs.extend(at.filter(of_own));
                    outputs.extend(wrote.iter().filter_map(output_at));
                }
            }
            match output_at(&place) {
                Some(program) => {
                    let script = scripts.entry(program).or_default();
                    script.inputs.extend(inputs);
                    script.outputs.extend(outputs);
                    script.started.extend(
                        ran_by
                            .iter()
                            .filter(|(_, by)| by.contains(&number))
                            .filter_map(|(ran, _)| output_at(ran))
                            .filter(|ran| *ran != program),
                    );
                }
                None => {
                    strays.extend(inputs);
                    unplaced = true;
                }
            }
            ran_now.insert(place);
        }
        // A compiler said to be some script's whose number nobody has.
        for Scripted {
            under,
            numbers,
            names,
            ..
        } in &parts.scripted
        {
            if *under as usize > report.programs.len() {
                let at = numbers
                    .iter()
                    .flat_map(|n| position[*n as usize].iter().copied());
                strays.extend(at.filter(of_own));
                unplaced |= *names;
            }
        }
        // The scripts of the build this one started from that did not run
        // this time, with what they did then.
        if let Some(start) = start {
            let base = &start.manifest;
            for (index, script) in base.scripts.iter().enumerate() {
                let place = start.place(script.program);
                // A light script ran for its Cargo's compilations alone.
                // What that Cargo kept of the earlier run rests on what
                // the script's doing examined then.
                let light = start.light.binary_search(&(index as u32)).is_ok();
                let Some(program) =
                    output_at(&place).filter(|_| light || !ran_now.contains(&place))
                else {
                    continue;
                };
                let inputs = script.inputs.iter().map(|at| {
                    let input = &base.inputs[*at as usize];
                    (input.root, input.path.clone())
                });
                let outputs = script.outputs.iter().map(|at| start.place(*at));
                let ran = script.started.iter().map(|at| start.place(*at));
                let script = scripts.entry(program).or_default();
                script
                    .inputs
                    .extend(inputs.filter_map(|place| own_at(&place)));
                script
                    .outputs
                    .extend(outputs.filter_map(|place| output_at(&place)));
                script
                    .started
                    .extend(ran.filter_map(|place| output_at(&place)));
            }
        }
        manifest.scripts = scripts
            .into_iter()
            .map(|(program, did)| Script {
                program,
                inputs: ordered(did.inputs),
                outputs: ordered(did.outputs),
                started: ordered(did.started),
            })
            .collect();
        // Cargo exposes the physical directories to each script. A script
        // may emit only a derived value, leaving no path bytes to find.
        if !manifest.scripts.is_empty() || !report.programs.is_empty() {
            for id in [roots::WORK, roots::TARGET] {
                if let Some(path) = roots.path(id)
                    && !manifest.pins.iter().any(|(root, _)| *root == id)
                {
                    manifest.pins.push((id, path.to_owned()));
                }
            }
        }
        // A copy of such output under another name, as Cargo makes of a
        // program, is left out with the compiler's own. An output written
        // by a build script that names the place is left out with the
        // compiler that made that script's program (so Cargo runs the
        // script again in another checkout). Anything else that names the
        // place nobody could be had to write again.
        let mut theirs_to_write: HashSet<Digest> = pinned
            .iter()
            .flat_map(|at| &apart[*at as usize].outputs)
            .map(|at| manifest.outputs[*at as usize].digest)
            .collect();
        let mut output_to_part: HashMap<u32, u32> = HashMap::new();
        let mut digest_to_part: HashMap<Digest, u32> = HashMap::new();
        for (idx, part) in apart.iter().enumerate() {
            let idx = idx as u32;
            for &at in &part.outputs {
                output_to_part.entry(at).or_insert(idx);
                let out = &manifest.outputs[at as usize];
                if out.size > 0 {
                    digest_to_part.entry(out.digest).or_insert(idx);
                }
            }
        }
        let script_part = |program: u32| -> Option<u32> {
            let prog = &manifest.outputs[program as usize];
            match (
                output_to_part.get(&program).copied(),
                (prog.size > 0)
                    .then(|| digest_to_part.get(&prog.digest).copied())
                    .flatten(),
            ) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            }
        };
        for script in &manifest.scripts {
            // The script itself must run again in a new location,
            // even when none of its outputs embed the old names.
            match script_part(script.program) {
                Some(part_idx) => {
                    pinned.push(part_idx);
                    for &at in &script.outputs {
                        theirs_to_write.insert(manifest.outputs[at as usize].digest);
                    }
                }
                None => unplaced = true,
            }
        }
        let pinned = ordered(pinned);
        unplaced |= named_here
            .iter()
            .any(|digest| !theirs_to_write.contains(digest));
        manifest.pinned = if unplaced { Vec::new() } else { pinned };
        manifest.strays = ordered(strays);
        // What Cargo kept for itself, this time or before.
        if let Some(start) = start {
            let base = &start.manifest;
            for &at in &base.ours {
                let place = start.place(at);
                if start.placed[at as usize] && !gone.contains(&place) && !made_now.contains(&place)
                {
                    ours.insert(place);
                }
            }
        }
        manifest.ours = ordered(ours.iter().filter_map(output_at).collect());
        manifest.own = theirs;
        manifest.parts = apart;
        manifest.packages = packages
            .into_iter()
            .filter_map(|((package, teller), primary)| Some((package, teller, primary?)))
            .collect();
        manifest.tellers = tellers;
        manifest.told = told;
        check_script_readers(
            &manifest,
            roots,
            report,
            &parts.scripted,
            &produced,
            program,
        )?;
        // A script can produce independent, byte-identical files. Preserve
        // their identity even if the program itself could not be placed
        // in this manifest. Cargo also gives some of its outputs a
        // second name when invoked by a script.
        let generated: Vec<_> = scripts_did
            .iter()
            .flat_map(|(_, wrote)| wrote)
            .chain(script_outputs.keys().copied())
            .filter(|(root, rel)| {
                report.cargo_links.is_empty()
                    || !roots
                        .join(*root, rel)
                        .is_some_and(|path| report.cargo_links.contains(&path))
            })
            .chain(carried.iter().filter_map(|(place, old)| {
                (old.needs_single_link() && !made_now.contains(place)).then_some(place)
            }))
            .filter_map(output_at)
            .collect();
        for at in generated {
            manifest.outputs[at as usize].require_single_link();
        }
        for (number, (place, digest, mode)) in replacements {
            if !produced[number as usize].is_some_and(|at| {
                replacement_matches(&manifest.outputs[at as usize], &digest, mode)
            }) {
                return Err(format!(
                    "a compiler read a different replacement at {}",
                    place.1.display()
                ));
            }
        }
    }
    if !manifest.scripts.is_empty() {
        record_created_directories(&mut manifest, report);
    }
    if let (count, Some(first)) = rerun_note {
        // The record is one to start from and is never put back whole.
        let more = match count - 1 {
            0 => String::new(),
            n => format!(", and {n} more"),
        };
        let line = format!(
            "a build script runs again wherever a build starts from this one: {first}{more}"
        );
        job.explain(&line);
        log(job.name(), line);
    }
    let carried_cost = start.map_or(0, |start| {
        if start.prune_unused {
            let total = start.manifest.parts.len().max(1) as u64;
            start.cost_ms.saturating_mul(kept.len() as u64) / total
        } else {
            start.cost_ms
        }
    });
    let cost = ran.millis + carried_cost;
    let producer = job.producer();
    // Prepare outside the writer, after observing the complete unit. The
    // same plans can accompany a retry because re-staging verifies each
    // output against this manifest before publishing anything.
    #[cfg(target_os = "linux")]
    let unit_plans = (job.scope == Scope::Unit && job.selected_by_caller)
        .then(|| prepare_unit_plans(job, store, &manifest, Some(report), recipe));
    #[cfg(target_os = "linux")]
    let plans = unit_plans
        .as_ref()
        .map_or(&[][..], |plans| plans.as_slice());
    #[cfg(not(target_os = "linux"))]
    let plans = &[];
    let (selected, exec);
    let requirements = (job.scope == Scope::Build).then(|| BuildRequirements::new(&manifest));
    let secondary = if let Some(requirements) = &requirements {
        let (env_tag, kind) = build_profile_tag(job);
        selected = if job.verify_target_units() {
            roots
                .path(roots::TARGET)
                .and_then(|target| selected_markers(&manifest, target, report, recipe))
        } else {
            None
        };
        // Never transfer a confirmation across a script run. Recheck
        // the complete script records after mapping the new outputs.
        let applied_paths = parts
            .filter(|p| p.scripted.is_empty() && report.programs.is_empty())
            .and_then(|p| {
                let start = p.start.as_ref()?;
                match start.applied_paths.as_ref()? {
                    ScriptConfirmation::Unchanged(stamp) if p.units.is_empty() => Some(*stamp),
                    ScriptConfirmation::ReadMarkers(stamp, paths)
                        if !p.units.is_empty()
                            && cargo_kept_runs(report, paths)
                            && same_script_runs(&start.manifest, &manifest) =>
                    {
                        log(
                            job.name(),
                            if start.other {
                                "Cargo kept the same build script outputs from another command"
                            } else {
                                "Cargo kept the same build script outputs during the edit"
                            },
                        );
                        Some(*stamp)
                    }
                    ScriptConfirmation::FromPreviousBuild(stamp)
                        if same_script_runs(&start.manifest, &manifest) =>
                    {
                        Some(*stamp)
                    }
                    _ => None,
                }
            });
        exec =
            crate::direct_exec::prepare(parts.and_then(|p| p.ready_exec.as_ref()), applied_paths);
        RecordIndex::Build {
            env_tag,
            kind,
            selected: selected.as_ref(),
            exec: exec.as_deref(),
            only_there: requirements.only_there.as_deref(),
        }
    } else {
        RecordIndex::Plans(plans)
    };
    // Cargo can replace the .rmeta as soon as we answer. The files,
    // inputs, plan guards and diagnostics are fixed now. An eviction
    // retry must still match the recorded digest and encoding.
    #[cfg(target_os = "linux")]
    if let Some(reply) = staged_reply
        && manifest.removed.is_empty()
        && manifest
            .outputs
            .iter()
            .any(|o| o.path.extension().is_some_and(|e| e == "rmeta"))
        && manifest.outputs.iter().all(|o| {
            o.root == roots::TARGET
                && matches!(
                    o.path.extension().and_then(OsStr::to_str),
                    Some("rmeta" | "d")
                )
        })
    {
        reply();
    }
    #[cfg(target_os = "linux")]
    if let Some(recorder) = &mut linked
        && small_linked_unit(&manifest.outputs)
    {
        recorder.staged();
        log(
            job.name(),
            "linked outputs captured before index publication",
        );
    }
    timing.next("publish");
    let mut stored = Err("an output was evicted while it was being recorded".into());
    for attempt in 0..3 {
        match store.commit_queued(
            producer,
            recipe,
            &manifest,
            &detail,
            cost,
            &mut staged,
            secondary,
            queue,
        ) {
            Ok(crate::cas::CommitOutcome::Stored(key)) => {
                stored = Ok(Some(key));
                break;
            }
            Ok(crate::cas::CommitOutcome::TooLarge) => {
                stored = Ok(None);
                break;
            }
            Ok(crate::cas::CommitOutcome::Missing(missing)) if attempt < 2 => {
                #[cfg(target_os = "linux")]
                if let Some(recorder) = &mut linked {
                    recorder.resume();
                }
                if !restage_evicted(store, roots, &manifest.outputs, &missing, &mut staged) {
                    break;
                }
                log(
                    job.name(),
                    format_args!(
                        "re-staged {} concurrently evicted object(s) from disk",
                        missing.len()
                    ),
                );
            }
            Ok(crate::cas::CommitOutcome::Missing(_)) => {
                stored = Err("an output was evicted while it was being recorded".into());
                break;
            }
            Err(e) => {
                stored = Err(format!("{e:#}"));
                break;
            }
        }
    }
    timing.next("cleanup");
    match stored {
        Ok(Some(key)) => {
            if !manifest.pins.is_empty() {
                store.count("pinned", 1);
            }
            if let Some(requirements) = requirements {
                note_build(roots, recipe, &key);
                requirements.explain(job, &manifest);
            }
            #[cfg(target_os = "linux")]
            if job.test_build()
                && let Some(start) = start
                && !start.other
                && !start.replanned.is_empty()
            {
                crate::diag::refresh_replanned_tests(
                    job,
                    store,
                    &start.manifest,
                    &manifest,
                    kept.iter()
                        .filter(|(_, borrowed, ..)| !borrowed)
                        .flat_map(|(part, ..)| part.outputs.iter().copied()),
                );
            }
            Ok(manifest)
        }
        Ok(None) => {
            let gib = |bytes: u64| bytes as f64 / (1u64 << 30) as f64;
            let files: u64 = manifest.outputs.iter().map(|output| output.size).sum();
            let msg = match store.budget() {
                Ok(budget) => format!(
                    "it is larger than half the cache: its files take {:.1} GiB and the budget is {:.1} GiB, which `jato limit` sets",
                    gib(files),
                    gib(budget)
                ),
                Err(_) => "it is larger than half the cache".into(),
            };
            if job.scope == Scope::Build {
                eprintln!("jato: build not recorded: {msg}");
            }
            Err(msg)
        }
        Err(msg) => Err(msg),
    }
}

/// A concurrent eviction can drop thousands of objects shared with an
/// earlier build. For a large batch scan each list once. For a few missing
/// objects, direct comparisons cost less than hashing the entire build.
/// Both paths take the first output and first non-private staging slot.
fn eviction_sources<'a>(
    outputs: &'a [Output],
    missing: &[Digest],
    staged: &[Staged],
) -> Option<Vec<(&'a Output, Option<usize>)>> {
    if missing.len() < 64 {
        return missing
            .iter()
            .map(|d| {
                let out = outputs.iter().find(|o| o.digest == *d)?;
                let slot = staged.iter().position(|s| s.digest == *d && !s.has_temp());
                Some((out, slot))
            })
            .collect();
    }
    let mut wanted: HashMap<_, _> = missing.iter().map(|d| (d, None)).collect();
    for (i, file) in staged.iter().enumerate() {
        if !file.has_temp()
            && let Some(slot) = wanted.get_mut(&file.digest)
        {
            slot.get_or_insert(i);
        }
    }
    let mut sources = Vec::with_capacity(wanted.len());
    for out in outputs {
        if let Some(slot) = wanted.remove(&out.digest) {
            sources.push((out, slot));
            if wanted.is_empty() {
                break;
            }
        }
    }
    wanted.is_empty().then_some(sources)
}

/// Re-read only missing objects. If bytes or encoding changed between
/// recording and recovery, abandon the retry.
fn restage_evicted(
    store: &mut Store,
    roots: &Roots,
    outputs: &[Output],
    missing: &[Digest],
    staged: &mut Vec<Staged>,
) -> bool {
    let Some(sources) = eviction_sources(outputs, missing, staged) else {
        return false;
    };
    let Some(paths) = sources
        .iter()
        .map(|(out, _)| roots.join(out.root, &out.path))
        .collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    let refs: Vec<_> = paths.iter().map(PathBuf::as_path).collect();
    let recovered = store.restage_many(&refs, roots);
    if recovered.len() != sources.len() {
        return false;
    }
    for ((out, slot), result) in sources.into_iter().zip(recovered) {
        let Ok(file) = result else { return false };
        if file.digest != out.digest || file.encoding != out.encoding {
            return false;
        }
        if let Some(i) = slot {
            staged[i] = file;
        } else {
            staged.push(file);
        }
    }
    true
}

/// Whether the compiler's saved state is kept with results and handed to
/// compilations that have none.
fn saved_state_wanted() -> bool {
    env::var_os("JATO_SAVED_STATE").is_none_or(|v| v != "0")
}

/// Identifies where a workspace and its target directory really are.
fn whereabouts(roots: &Roots) -> Digest {
    let mut hash = blake3::Hasher::new_derive_key("jato workspace and target location v1");
    for root in [roots::WORK, roots::TARGET] {
        field(
            &mut hash,
            roots
                .path(root)
                .map_or(&[][..], |p| p.as_os_str().as_bytes()),
        );
    }
    *hash.finalize().as_bytes()
}

/// The newest session rustc finished in a crate's state directory.
pub(crate) fn finished_session(crate_dir: &Path) -> Option<PathBuf> {
    fs::read_dir(crate_dir)
        .ok()?
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with("s-")
                && !name.ends_with("-working")
                && entry.file_type().is_ok_and(|t| t.is_dir())
                && fs::symlink_metadata(entry.path().join("dep-graph.bin"))
                    .is_ok_and(|m| m.is_file())
        })
        .map(|entry| entry.path())
        // The names begin with the time, in digits of a fixed width.
        .max()
}

/// Identifies the saved state of a command for one output directory.
pub(crate) fn state_recipe(job: &Job, recipe: &Digest) -> Digest {
    let mut hash = blake3::Hasher::new_derive_key("jato saved state v1");
    hash.update(recipe);
    hash.update(&job.out_dir_given());
    *hash.finalize().as_bytes()
}

/// How long kept state stays before a newer lot may take its place.
const KEEP_FOR: u64 = 600;

// Claim a session before looking for an earlier one. The default policy
// retains one session per recipe for the whole interval. Accelerated builds
// retain separate observations. Explicit immediate renewal still saves each
// unranked compilation, even when another checkout is recording one.
fn state_publisher(
    dir: &Path,
    recipe: &Digest,
    record: &Manifest,
    lasts: u64,
) -> anyhow::Result<Option<crate::ofd_lock::OfdLock>> {
    if lasts == 0 && record.inputs.is_empty() {
        return Ok(None);
    }
    let offset = crate::ofd_lock::key_offset("jato state publisher v1", &record.key(recipe));
    let lock = crate::ofd_lock::OfdLock::try_lock(dir, "recipes", offset)?
        .ok_or_else(|| anyhow::anyhow!("another publisher is saving this session"))?;
    Ok(Some(lock))
}

/// Says which of rustc's sessions a compilation that just ended left.
pub enum Left<'a> {
    /// The compilation was watched: these are the names it used directly
    /// inside the directory rustc keeps state in.
    Seen(&'a std::collections::BTreeSet<OsString>, &'a Manifest),
    /// It was not: the session is the one finished since this moment.
    Since(std::time::SystemTime),
}

/// Keep what rustc saved for compiling this crate again, for compilations
fn state_min_ms() -> u64 {
    const DEFAULT_STATE_MIN_MS: u64 = 500;
    env::var("JATO_STATE_MIN_MS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(DEFAULT_STATE_MIN_MS)
}

/// Whether `job` is compiling an immutable third-party dependency out of
/// `CARGO_HOME` (`registry/src/` or `git/checkouts/`) rather than a workspace
/// crate. Third-party registry/git crates are never edited locally, so saving
/// their multi-megabyte incremental query/dep-graph state wastes cache space.
fn is_external_cargo_crate(job: &Job) -> bool {
    let Some(source) = job.facts.source.as_deref() else {
        return false;
    };
    if let Some(work) = job.roots.path(roots::WORK)
        && source.starts_with(work)
    {
        return false;
    }
    in_cargo_sources(source, &job.request.env)
}

/// Registry sources and Git checkouts downloaded by Cargo. Used only
/// to avoid optional work. Script and compiler inputs are always read
/// and verified in the usual way.
pub(crate) fn in_cargo_sources(source: &Path, caller: &Env) -> bool {
    let cargo_home = caller
        .get(OsStr::new("CARGO_HOME"))
        .map(PathBuf::from)
        .or_else(|| env::var_os("CARGO_HOME").map(PathBuf::from))
        .or_else(|| {
            caller
                .get(OsStr::new("HOME"))
                .map(|h| PathBuf::from(h).join(".cargo"))
        })
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".cargo")));
    if let Some(home) = cargo_home {
        for sub in ["registry/src", "git/checkouts"] {
            let prefix = home.join(sub);
            if source.starts_with(&prefix) {
                return true;
            }
            if let Ok(canon) = fs::canonicalize(&prefix)
                && source.starts_with(&canon)
            {
                return true;
            }
        }
    }
    // Fallback component check when `CARGO_HOME` is symlinked or overridden.
    let comps: Vec<&OsStr> = source.components().map(|c| c.as_os_str()).collect();
    comps.windows(3).any(|w| {
        (w[0] == OsStr::new(".cargo")
            && w[1] == OsStr::new("registry")
            && w[2] == OsStr::new("src"))
            || (w[0] == OsStr::new(".cargo")
                && w[1] == OsStr::new("git")
                && w[2] == OsStr::new("checkouts"))
    })
}

// An expired session still gives rustc a starting point. On a busy
// machine, allow a contested writer one more interval (at most ten
// minutes) before insisting on a renewal. Never postpone the first
// save, ranked evidence, or explicit immediate replacement.
fn renewal_may_wait(age: u64, lasts: u64) -> bool {
    age >= lasts && age - lasts < lasts.min(KEEP_FOR)
}

fn defer_renewal(store: &mut Store, name: &str) -> bool {
    if !store.writer_busy() {
        return false;
    }
    store.count("state_renewal_deferred", 1);
    log(
        name,
        "index writer busy, keeping the previous compiler session",
    );
    true
}

/// What a compiler just left in its incremental directory, kept for builds
/// elsewhere that have nothing to start from: the files of the session it
/// just finished. Nothing is kept if some is kept already, if that session
/// cannot be told from another's, or if it is not what this expects.
pub fn keep_state(
    job: &Job,
    store: &mut Store,
    recipe: &Digest,
    left: Left<'_>,
    cost_ms: Option<u64>,
) {
    const MOST_FILES: usize = 20_000;
    const DEFAULT_MOST_BYTES: u64 = 6 << 30;
    let most_bytes = env::var("JATO_STATE_MAX_BYTES")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_MOST_BYTES);
    // State made for an output directory named as it is only suits that
    // one place, which has its own.
    if job.scope != Scope::Unit || !saved_state_wanted() || !job.state_travels() {
        return;
    }
    if is_external_cargo_crate(job) {
        log(
            job.name(),
            "skipping saved state for external Cargo dependency",
        );
        return;
    }
    let min_ms = state_min_ms();
    if min_ms > 0 && cost_ms.is_some_and(|ms| ms < min_ms) {
        log(
            job.name(),
            format_args!(
                "skipping saved state for fast crate ({}ms < {min_ms}ms)",
                cost_ms.unwrap_or(0)
            ),
        );
        return;
    }
    let Some(directory) = job.facts.incremental.as_ref() else {
        return;
    };
    let begun = Instant::now();
    let mut timing = RecordMetrics::new("lookup", begun, env::var_os("JATO_LOG").is_some());
    let base = state_recipe(job, recipe);
    let evidence = match &left {
        Left::Seen(_, unit) if crate::accelerated() => crate::incremental::inputs(unit),
        _ => Vec::new(),
    };
    let ranked = !evidence.is_empty();
    let kept = if ranked {
        crate::incremental::recipe(&base)
    } else {
        base
    };
    let mut record = Manifest {
        inputs: evidence,
        ..Manifest::default()
    };
    // State is of most use next to the sources it was saved for, and those
    // move on. What is kept is replaced once it has been there a while.
    let lasts = env::var("JATO_KEEP_FOR")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(KEEP_FOR);
    let _publisher = match state_publisher(&store.dir, &kept, &record, lasts) {
        Ok(lock) => lock,
        Err(e) => {
            log(job.name(), format_args!("skipping saved state: {e:#}"));
            return;
        }
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let earlier = store.candidates(&kept).unwrap_or_default();
    let mut may_wait = false;
    for candidate in &earlier {
        let stored = store.record(candidate).unwrap_or_default();
        let Ok(m) = Manifest::decode_verified(&stored, &kept, &candidate.key) else {
            continue;
        };
        if ranked {
            if m.inputs == record.inputs {
                return;
            }
        } else {
            let age = now.saturating_sub(m.saved_at);
            if age < lasts {
                return;
            }
            may_wait |= !m.saved.is_empty() && renewal_may_wait(age, lasts);
        }
    }
    let optional = may_wait && busy();
    if optional && defer_renewal(store, job.name()) {
        return;
    }
    timing.next("scan");
    let kept: Result<bool, String> = (|| {
        // The one crate directory of this name that fits.
        let prefix = format!("{}-", job.name());
        let named = |name: &OsStr| name.to_string_lossy().starts_with(&prefix);
        let mut sessions: Vec<PathBuf> = match left {
            Left::Seen(names, _) => names
                .iter()
                .filter(|name| named(name))
                .filter_map(|name| finished_session(&directory.join(name)))
                .collect(),
            Left::Since(since) => fs::read_dir(directory)
                .map_err(|e| format!("read_dir incremental: {e}"))?
                .flatten()
                .filter(|entry| named(&entry.file_name()))
                .filter_map(|entry| finished_session(&entry.path()))
                .filter(|session| {
                    fs::metadata(session.join("dep-graph.bin"))
                        .and_then(|m| m.modified())
                        .is_ok_and(|at| at >= since)
                })
                .collect(),
        };
        let Some(session) = sessions.pop() else {
            return Err("no finished session found".into());
        };
        if sessions.pop().is_some() {
            return Err("multiple finished sessions found".into());
        }
        let mut files = Vec::new();
        let mut bytes = 0;
        for entry in fs::read_dir(&session).map_err(|e| format!("read_dir session: {e}"))? {
            let entry = entry.map_err(|e| format!("entry: {e}"))?;
            let meta = entry.metadata().map_err(|e| format!("meta: {e}"))?;
            if !meta.is_file() {
                return Err(format!("non-file in session: {}", entry.path().display()));
            }
            bytes += meta.len();
            files.push((entry.path(), Stamp::of(&meta)));
        }
        if files.is_empty() || files.len() > MOST_FILES || bytes > most_bytes {
            return Err(format!(
                "session limits: {} files, {} bytes",
                files.len(),
                bytes
            ));
        }
        files.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        // The session enumeration already read each regular file's stamp.
        // An exact match can share storage regardless of the link count.
        let mut to_stage_paths: Vec<PathBuf> = Vec::with_capacity(files.len());
        let mut adopted: Vec<(PathBuf, Digest, u64)> = Vec::new();
        let digests = store.indexed_stamps(files.iter().map(|(_, stamp)| stamp));
        for ((path, stamp), digest) in files.into_iter().zip(digests) {
            if let Some(digest) = digest {
                adopted.push((path, digest, stamp.size));
            } else {
                to_stage_paths.push(path);
            }
        }
        // Split highly-compressible incremental state metadata tables
        // (`dep-graph.bin`, `query-cache.bin`) from work-product object files:
        // always zstd-compress `.bin` tables even on cloning filesystems so
        // incremental state does not dominate cache writes.
        let mut bin_paths: Vec<PathBuf> = Vec::new();
        let mut other_paths: Vec<PathBuf> = Vec::with_capacity(to_stage_paths.len());
        for path in to_stage_paths {
            if path.extension() == Some(OsStr::new("bin")) {
                bin_paths.push(path);
            } else {
                other_paths.push(path);
            }
        }
        let bin_refs: Vec<&Path> = bin_paths.iter().map(PathBuf::as_path).collect();
        let other_refs: Vec<&Path> = other_paths.iter().map(PathBuf::as_path).collect();
        // As it is, whatever it holds: no root is looked for in it. Cap
        // threads so concurrent background `keep_state` workers never starve
        // active `rustc` compilations on the machine.
        timing.next("tables");
        let bin_staged = if bin_refs.is_empty() {
            Vec::new()
        } else {
            store.stage_many_packed(&bin_refs, &Roots::default(), 4)
        };
        timing.next("work_products");
        let other_staged = if other_refs.is_empty() {
            Vec::new()
        } else {
            store.stage_many_capped(&other_refs, &Roots::default(), true, 4)
        };
        timing.next("prepare");
        let mut staged = Vec::with_capacity(bin_paths.len() + other_paths.len());
        for (path, digest, size) in adopted {
            let (root, rel) = job.roots.split(&path);
            record.saved.push(Output {
                root,
                path: rel.to_owned(),
                digest,
                size,
                mode: 0o644,
                encoding: Encoding::Raw,
            });
        }
        for (path, res) in bin_paths
            .into_iter()
            .zip(bin_staged)
            .chain(other_paths.into_iter().zip(other_staged))
        {
            let file = res.map_err(|e| format!("stage {}: {e:#}", path.display()))?;
            let (root, rel) = job.roots.split(&path);
            record.saved.push(Output {
                root,
                path: rel.to_owned(),
                digest: file.digest,
                size: file.size,
                mode: 0o644,
                encoding: Encoding::Raw,
            });
            staged.push(file);
        }
        record
            .saved
            .sort_by(|a, b| (a.root, &a.path).cmp(&(b.root, &b.path)));
        if record
            .saved
            .iter()
            .any(|o| o.path.extension() == Some(OsStr::new("dwo")))
        {
            // The files inside rustc's session remain opaque. Obtain every
            // external name from a compilation we actually observed.
            let Left::Seen(_, unit) = left else {
                return Ok(false);
            };
            let Some(pairs) = crate::split_debug::pairs(job, &record.saved, &unit.outputs) else {
                return Ok(false);
            };
            record.outputs = pairs.into_iter().map(|(_, out)| out.clone()).collect();
        }
        record.saved_in = whereabouts(&job.roots);
        record.saved_for = job.out_dir_given();
        record.saved_at = now;
        let detail = encode_detail(0, b"", b"");
        record.detail = *blake3::hash(&detail).as_bytes();
        let secondary = RecordIndex::State {
            replace: if ranked { &[] } else { &earlier },
            origin: (ranked && store.supports_clones()).then_some(session.as_path()),
        };
        if timing.enabled {
            use std::fmt::Write;
            let temps = staged.iter().filter(|s| s.has_temp()).count();
            let _ = write!(
                timing.fields,
                " files={} bytes={bytes} read={} temps={temps}",
                record.saved.len(),
                staged.len()
            );
        }
        // Staging can outlast several writers. Check again before
        // preparing public object links. Once linked, always take the
        // lease to adopt the names or clean up our own files.
        if optional && defer_renewal(store, job.name()) {
            timing.next("cleanup");
            Staged::discard_state_temps(&mut staged);
            return Ok(false);
        }
        timing.next("publish");
        let outcome = store
            .commit_with_missing(
                if ranked {
                    crate::incremental::PRODUCER
                } else {
                    "saved state"
                },
                &kept,
                &record,
                &detail,
                // What state saves is not known before it is given. It is
                // kept or given up as worth half the compilation it is of.
                cost_ms.unwrap_or(0) / 2,
                &mut staged,
                secondary,
            )
            .map_err(|e| format!("commit: {e:#}"));
        timing.next("cleanup");
        Staged::discard_state_temps(&mut staged);
        match outcome? {
            crate::cas::CommitOutcome::Stored(_) => {}
            crate::cas::CommitOutcome::TooLarge => {
                return Err("exceeded half the cache budget".into());
            }
            crate::cas::CommitOutcome::Missing(_) => {
                return Err("an output was evicted while it was being recorded".into());
            }
        }
        Ok(true)
    })();
    if timing.enabled {
        timing.next("done");
        log(
            job.name(),
            format_args!(
                "state recording record_ms={}{}",
                begun.elapsed().as_millis(),
                timing.fields
            ),
        );
    }
    match kept {
        Ok(false) => (),
        Ok(true) => {
            if ranked {
                store.count("state_variant_saved", 1);
            }
            store.count("state_saved", 1);
            log(
                job.name(),
                "kept what the compiler saved, for other checkouts",
            );
        }
        Err(why) => log(job.name(), format_args!("did not keep saved state: {why}")),
    }
}

/// The start of a file of rustc's saved state: a mark, a format number
/// and the compiler's version, then eight bytes that stand for the options
/// the compiler was given. Returns the two parts.
pub(crate) fn state_header(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    if bytes.len() < 7 || &bytes[..4] != b"RSIC" {
        return None;
    }
    let header = 7 + bytes[6] as usize;
    Some((bytes.get(..header)?, bytes.get(header..header + 8)?))
}

/// Key for caching `options_mark` results on disk so repeated cross-checkout
/// builds reuse the probed option mark without re-spawning two rustc probes.
fn options_mark_key(job: &Job) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let probe_argv = job.probe(Path::new("/jato/probe.rs"), Path::new("/jato/probe"), false)?;
    let mut hash = blake3::Hasher::new_derive_key("jato options mark v1");
    let options = job
        .request
        .args
        .iter()
        .position(|a| a.as_bytes().starts_with(b"-"))
        .unwrap_or(0);
    for prog in std::iter::once(&job.request.program).chain(&job.request.args[..options]) {
        field(&mut hash, prog.as_bytes());
        if let Ok(meta) = fs::metadata(prog) {
            for number in [meta.dev(), meta.ino(), meta.size()] {
                hash.update(&number.to_le_bytes());
            }
            hash.update(&meta.mtime().to_le_bytes());
            hash.update(&meta.mtime_nsec().to_le_bytes());
        }
    }
    field(&mut hash, job.request.cwd.as_os_str().as_bytes());
    field(&mut hash, &(probe_argv.len() as u64).to_le_bytes());
    for arg in &probe_argv {
        field(&mut hash, arg.as_bytes());
    }
    field(&mut hash, b"env");
    for (k, v) in &job.request.env {
        let kb = k.as_bytes();
        if kb.starts_with(b"JATO_")
            || matches!(
                kb,
                b"LD_PRELOAD"
                    | b"CARGO_MAKEFLAGS"
                    | b"MAKEFLAGS"
                    | b"MFLAGS"
                    | b"SHLVL"
                    | b"_"
                    | b"PWD"
                    | b"OLDPWD"
            )
        {
            continue;
        }
        field(&mut hash, kb);
        field(&mut hash, v.as_bytes());
    }
    let hex = hash.finalize().to_hex();
    Some(hex.as_str()[..24].to_owned())
}

fn read_options_mark_cache(store: &Store, key: &str) -> Option<(Vec<u8>, [u8; 8])> {
    let (_, bytes) = store.get_aux(crate::index::AUX_KIND_MARK, key.as_bytes())?;
    decode_options_mark(&bytes)
}

/// The cached length and rustc's version length must agree before either
/// can be used as an offset for writing the options mark.
pub(crate) fn decode_options_mark(bytes: &[u8]) -> Option<(Vec<u8>, [u8; 8])> {
    let len = u16::from_le_bytes(*bytes.first_chunk()?) as usize;
    let (header, mark) = state_header(&bytes[2..])?;
    if len != header.len() || bytes.len() != 2 + len + mark.len() {
        return None;
    }
    Some((header.to_vec(), mark.try_into().ok()?))
}

fn write_options_mark_cache(store: &Store, key: &str, header: &[u8], mark: &[u8; 8]) {
    if header.len() > u16::MAX as usize {
        return;
    }
    let mut buf = Vec::with_capacity(2 + header.len() + 8);
    buf.extend_from_slice(&(header.len() as u16).to_le_bytes());
    buf.extend_from_slice(header);
    buf.extend_from_slice(mark);
    store.put_aux(crate::index::AUX_KIND_MARK, key.as_bytes(), &buf);
}

/// Prepare both commands before launching either. Wait for every started
/// compiler before examining its files or releasing the scratch directory,
/// including when the other spawn fails or one compiler rejects its options.
pub(crate) fn run_mark_probes(
    scratch: &Path,
    prepare: impl Fn(&Path, bool) -> Option<Command>,
) -> Option<[PathBuf; 2]> {
    let (dirs, [mut same, mut other]) = prepare_mark_probes(scratch, prepare)?;
    let mut same = same.spawn().ok()?;
    let other = other.spawn();
    let first = same.wait();
    let second = other.ok()?.wait();
    (first.ok()?.success() && second.ok()?.success()).then_some(dirs)
}

/// Build the same pair when a diagnostic wave will schedule the
/// individual compiler processes together with other probes.
pub(crate) fn prepare_mark_probes(
    scratch: &Path,
    prepare: impl Fn(&Path, bool) -> Option<Command>,
) -> Option<([PathBuf; 2], [Command; 2])> {
    let dirs = [scratch.join("same"), scratch.join("other")];
    let command = |dir: &Path, other| {
        fs::create_dir_all(dir.join("out")).ok()?;
        let mut cmd = prepare(dir, other)?;
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        Some(cmd)
    };
    let commands = [command(&dirs[0], false)?, command(&dirs[1], true)?];
    Some((dirs, commands))
}

/// What the compiler writes for this command's options at the start of its
/// saved state, learned by having it compile a crate of one line.
///
/// rustc refuses saved state made under other options, and the real
/// location of the workspace is among them, through `--remap-path-prefix`.
/// Everything else in the state names files by their aliases, so state
/// from another checkout is good here once it carries this checkout's
/// eight bytes: the compiler still checks every result in it against the
/// sources before using it. A second compilation with one more option
/// that changes nothing else confirms that those bytes are what this
/// takes them for; if they are not, the state is not used.
fn options_mark(job: &Job, cache_dir: &Path) -> Option<(Vec<u8>, [u8; 8])> {
    let scratch_dir = tempfile::Builder::new()
        .prefix("jato-mark-probe-")
        .tempdir()
        .or_else(|_| {
            tempfile::Builder::new()
                .prefix("jato-mark-probe-")
                .tempdir_in(cache_dir)
        })
        .ok()?;
    let scratch = scratch_dir.path();
    let source = scratch.join("probe.rs");
    fs::write(
        &source,
        "//! Compiled to learn about the compiler.\n#![allow(warnings)]\nfn main() {}\n",
    )
    .ok()?;
    let [same, other] = run_mark_probes(scratch, |dir, other| {
        let argv = job.probe(&source, dir, other)?;
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .current_dir(&job.request.cwd)
            .env_clear()
            .envs(&job.request.env);
        if let Some((real, mp)) = job.mounted() {
            let hide = job.hide();
            let shown = hide
                .and_then(|hide| hide.work)
                .map(|(real, mp)| crate::mount::Shown {
                    real,
                    mp,
                    cwd: &job.request.cwd,
                });
            crate::mount::attach_shown(&mut cmd, real, mp, shown).ok()?;
        }
        Some(cmd)
    })?;
    let read = |dir: PathBuf| {
        let crate_dir = fs::read_dir(dir.join("state")).ok()?.next()?.ok()?.path();
        let graph = finished_session(&crate_dir)?.join("dep-graph.bin");
        let mut start = vec![0u8; 7 + 255 + 8];
        let n = fs::File::open(graph).ok()?.read(&mut start).ok()?;
        start.truncate(n);
        Some(start)
    };
    let same = read(same)?;
    let other = read(other)?;
    let (header, mark) = state_header(&same)?;
    let (other_header, other_mark) = state_header(&other)?;
    (header == other_header && mark != other_mark)
        .then(|| (header.to_vec(), <[u8; 8]>::try_from(mark).unwrap()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SavedState {
    /// This exact crate-hash session directory already has local finished work.
    Own,
    /// Kept state from the cache was placed into this crate's session directory.
    Given,
    /// No usable kept state was found in the cache.
    None,
}

fn compiler_writing(crate_dir: &Path) -> bool {
    fs::read_dir(crate_dir).map_or(true, |mut entries| {
        entries.any(|e| {
            e.map_or(true, |entry| {
                entry.file_name().as_bytes().ends_with(b"-working")
            })
        })
    })
}

/// Hold the donor's own lock while publishing it. Cover flock and the
/// compiler's POSIX record lock without waiting for a current holder.
fn session_publication_lock(path: &Path) -> Option<crate::ofd_lock::OfdLock> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let opened = file.metadata().ok()?;
    if !opened.is_file() || opened.nlink() != 1 {
        return None;
    }
    #[cfg(target_os = "linux")]
    file.try_lock().ok()?;
    let guard = crate::ofd_lock::OfdLock::try_lock_open(file, 0).ok()??;
    let named = fs::symlink_metadata(path).ok()?;
    (opened.dev() == named.dev() && opened.ino() == named.ino()).then_some(guard)
}

/// Offer a verified session for the same command and output directory. With
/// a known local session, only a strictly closer, newer one can be offered
/// alongside it; rustc chooses between the two. The compiler then recompiles what differs
/// instead of everything. Checks the exact crate-hash session directory so a
/// lib target never hides a same-named bin target's missing state.
fn give_saved_state(job: &Job, store: &mut Store, recipe: &Digest) -> SavedState {
    let Some(directory) = &job.facts.incremental else {
        return SavedState::None;
    };
    if !job.state_travels() {
        return SavedState::None;
    }
    let kept = state_recipe(job, recipe);
    let here_where = whereabouts(&job.roots);
    let selection =
        crate::incremental::candidates(store, &kept, &job.roots, Some((directory, &here_where)));
    let lots = selection.records;
    let newest = lots
        .iter()
        .filter(|(_, m)| !m.inputs.is_empty())
        .map(|(c, m)| (m.saved_at, c.used))
        .max();
    for (candidate, manifest) in &lots {
        let Some(first) = manifest.saved.first() else {
            continue;
        };
        // One session directory, two levels into the directory rustc was
        // told to keep its state in, holds every file.
        let within = |file: &Output| {
            job.roots
                .join(file.root, &file.path)
                .and_then(|path| path.parent().map(Path::to_owned))
        };
        let Some(session) =
            within(first).filter(|s| s.parent().and_then(Path::parent) == Some(directory))
        else {
            continue;
        };
        if manifest
            .saved
            .iter()
            .any(|file| within(file).as_ref() != Some(&session))
        {
            continue;
        }
        let Some(parent) = session.parent() else {
            continue;
        };
        let existing = finished_session(parent);
        let eligible = |current: &Path| {
            selection.warm.as_ref().is_some_and(|(key, against)| {
                *key == candidate.key
                    && against == current
                    && session.file_name() > current.file_name()
            })
        };
        if let Some(ref current) = existing
            && (!eligible(current) || compiler_writing(parent))
        {
            return SavedState::Own;
        }
        let need_mark = manifest.saved_in != here_where;
        let Some(companions) = crate::split_debug::pairs(job, &manifest.saved, &manifest.outputs)
        else {
            continue;
        };
        if !companions.is_empty()
            && !job
                .facts
                .hint
                .as_ref()
                .and_then(|dir| dir.canonicalize().ok())
                .zip(
                    job.roots
                        .path(roots::TARGET)
                        .and_then(|p| p.canonicalize().ok()),
                )
                .is_some_and(|(dir, target)| dir.starts_with(target))
        {
            continue;
        }
        if fs::create_dir_all(parent).is_err() {
            continue;
        }
        let Some(staging) = crate::incremental::staging_directory(directory) else {
            continue;
        };
        let origin = if !manifest.inputs.is_empty() && store.supports_clones() {
            store
                .get_aux(crate::index::AUX_KIND_STATE_ORIGIN, &candidate.key)
                .and_then(|(_, b)| (b.len() < 4096).then(|| PathBuf::from(OsString::from_vec(b))))
                .filter(|p| p.is_absolute())
        } else {
            None
        };
        let stage = |store: &Store| {
            store.stage_saved(
                &manifest.saved,
                &job.roots,
                staging.path(),
                origin.as_deref(),
            )
        };
        let (placed, mark) = if need_mark {
            let key = options_mark_key(job);
            let cached = key
                .as_deref()
                .and_then(|k| read_options_mark_cache(store, k));
            if cached.is_some() {
                (stage(store), cached)
            } else {
                let (placed, computed) = std::thread::scope(|s| {
                    let cache_dir = store.dir.as_path();
                    let handle = s.spawn(move || options_mark(job, cache_dir));
                    let placed = stage(store);
                    let mark = handle.join().ok().flatten();
                    (placed, mark)
                });
                if let (Some(k), Some((header, mark))) = (key.as_deref(), computed.as_ref()) {
                    write_options_mark_cache(store, k, header, mark);
                }
                (placed, computed)
            }
        } else {
            (stage(store), None)
        };
        let Some(cloned_bytes) = placed else { continue };
        // rustc takes a session whose lock file it can lock.
        let name = session.file_name().unwrap_or_default().to_string_lossy();
        let lock = name
            .rsplit_once('-')
            .map(|(stem, _)| session.with_file_name(format!("{stem}.lock")));
        let ready = (|| {
            if !need_mark {
                return Some(());
            }
            use std::os::unix::fs::FileExt;
            let (header, mark) = mark?;
            let graph = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(staging.path().join("dep-graph.bin"))
                .ok()?;
            let mut start = vec![0u8; header.len() + 8];
            graph.read_exact_at(&mut start, 0).ok()?;
            if start[..header.len()] != header[..] {
                // Saved by another version of the compiler.
                return None;
            }
            graph.write_all_at(&mark, header.len() as u64).ok()
        })();
        if ready.is_none() {
            continue;
        }
        let Some(_publication) = lock.as_deref().and_then(session_publication_lock) else {
            continue;
        };
        // A native compiler may have begun or finished another session while
        // the donor was staged. Preserve any new or unrecognized local state.
        let now_local = finished_session(parent);
        if let Some(live) = now_local.as_deref() {
            if !eligible(live) || compiler_writing(parent) {
                return SavedState::Own;
            }
        } else if existing.is_some() && compiler_writing(parent) {
            return SavedState::None;
        }
        if !crate::split_debug::publish_saved(job, store, &companions, staging.path(), &session) {
            continue;
        }
        if cloned_bytes > 0 {
            store.count("state_clone_bytes", cloned_bytes);
        }
        store.touch(&candidate.key);
        if now_local.is_some() {
            store.count("state_warm_given", 1);
            log(
                job.name(),
                "offered a newer, closer session alongside the compiler's local state",
            );
        }
        store.count("state_given", 1);
        if !manifest.inputs.is_empty()
            && newest.is_some_and(|n| n > (manifest.saved_at, candidate.used))
        {
            store.count("state_older_given", 1);
            log(
                job.name(),
                "selected an older incremental session by matching observed inputs",
            );
        }
        log(
            job.name(),
            "given the compiler's saved state from an earlier compilation",
        );
        return SavedState::Given;
    }
    SavedState::None
}

/// Walk regular files under `dir` (skipping `.git`, `target`, `node_modules`
/// and symlinks), keeping only `.rs` files when `rs_only` is true. Returns
/// `None` if the walk exceeds `limit` files so coalescing gracefully skips
/// huge trees instead of stalling or risking false serialization.
fn collect_coalesce_files(
    dir: &Path,
    base: &Path,
    rs_only: bool,
    limit: usize,
    out: &mut Vec<(PathBuf, PathBuf)>,
) -> bool {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(entries) = fs::read_dir(&cur) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if matches!(
                name.as_os_str().as_bytes(),
                b".git" | b"target" | b"node_modules"
            ) {
                continue;
            }
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                if rs_only && path.extension() != Some(OsStr::new("rs")) {
                    continue;
                }
                if out.len() >= limit {
                    return false;
                }
                let rel = path.strip_prefix(base).unwrap_or(&path).to_path_buf();
                out.push((rel, path));
            }
        }
    }
    true
}

/// Build an input-aware coalescing key for `recipes.lock` so identical
/// concurrent compilations coalesce while divergent worktrees/branches (which
/// share the same command-line `recipe` and untouched `src/lib.rs`, but differ
/// in upstream `--extern` artifacts, submodule `.rs` files, `Cargo.toml`, or
/// `OUT_DIR` generated files) run in parallel instead of serializing single-file.
///
/// Purely a concurrency hint (cache soundness is still enforced by `reuse_unit()`
/// checking every observed input). Returns `None` to skip locking when
/// `JATO_COALESCE=0` or a workspace crate exceeds the fast-walk file cap.
fn coalesce_key(
    job: &Job,
    store: &mut Store,
    recipe: &Digest,
    checked: &UnitLookup,
) -> Option<Digest> {
    const MAX_COALESCE_RS_FILES: usize = 1024;
    const MAX_COALESCE_OUT_FILES: usize = 64;

    if env::var_os("JATO_COALESCE").is_some_and(|v| v == "0") {
        return None;
    }
    let mut h = blake3::Hasher::new_derive_key("jato recipe coalesce v2");
    h.update(recipe);
    if let Some(source_path) = job.facts.source.as_deref() {
        h.update(&[1]);
        if let Ok(meta) = fs::metadata(source_path)
            && let Ok(digest) = store.digest_known(source_path, Stamp::of(&meta))
        {
            h.update(&digest);
        } else {
            h.update(&[0]);
        }
    } else {
        h.update(&[0]);
    }
    if job.tool || !job.facts.compiles() {
        // A C compiler given the same arguments can have read a header
        // which differs between checkouts. If lookup already compared
        // its bytes, avoid waiting behind a different edit. Without an
        // earlier observation keep sharing the ordinary recipe queue.
        if let Some(digest) = checked.changed_input {
            h.update(&digest);
        }
        return Some(*h.finalize().as_bytes());
    }

    // Include every `--extern <name>=<path>` artifact's digest (O(1) mmap
    // stamp lookup; session-independent for incremental `.rlib`s) so branches
    // compiling downstream crates against different upstream builds never
    // serialize behind each other.
    let args = &job.request.args;
    let mut i = 0;
    while i < args.len() {
        let spec = if args[i] == OsStr::new("--extern") {
            let next = args.get(i + 1).map(OsString::as_os_str);
            i += 2;
            next
        } else if let Some(rest) = args[i].as_bytes().strip_prefix(b"--extern=") {
            i += 1;
            Some(OsStr::from_bytes(rest))
        } else {
            i += 1;
            continue;
        };
        let Some(spec_bytes) = spec.map(OsStr::as_bytes) else {
            continue;
        };
        let Some(eq) = spec_bytes.iter().position(|&b| b == b'=') else {
            continue;
        };
        let ename = &spec_bytes[..eq];
        let epath = Path::new(OsStr::from_bytes(&spec_bytes[eq + 1..]));
        let full = job.request.cwd.join(epath);
        h.update(&(ename.len() as u64).to_le_bytes());
        h.update(ename);
        if let Ok(meta) = fs::metadata(&full)
            && meta.is_file()
            && let Ok(digest) = store.digest_placed(&full, Stamp::of(&meta), &job.roots)
        {
            h.update(&[1]);
            h.update(&digest);
        } else {
            h.update(&[0]);
        }
    }

    // For workspace crates, also fingerprint sibling `.rs` files in the crate's
    // source directory (and `src/` + `Cargo.toml` + `OUT_DIR` generated files)
    // so concurrent lanes editing different submodules run in parallel.
    if !is_external_cargo_crate(job) {
        let manifest_dir = job
            .request
            .env
            .get(OsStr::new("CARGO_MANIFEST_DIR"))
            .map(PathBuf::from);
        let source_dir = job
            .facts
            .source
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf);
        let base_dir = manifest_dir
            .as_deref()
            .or(source_dir.as_deref())
            .unwrap_or(job.request.cwd.as_path());
        let mut rs_files: Vec<(PathBuf, PathBuf)> = Vec::new();
        if let Some(ref sdir) = source_dir
            && !collect_coalesce_files(sdir, base_dir, true, MAX_COALESCE_RS_FILES, &mut rs_files)
        {
            return None;
        }
        if let Some(ref mdir) = manifest_dir {
            let src_dir = mdir.join("src");
            if source_dir.as_deref() != Some(src_dir.as_path())
                && src_dir.is_dir()
                && !collect_coalesce_files(
                    &src_dir,
                    base_dir,
                    true,
                    MAX_COALESCE_RS_FILES,
                    &mut rs_files,
                )
            {
                return None;
            }
            let manifest_file = mdir.join("Cargo.toml");
            if manifest_file.is_file() {
                rs_files.push((PathBuf::from("Cargo.toml"), manifest_file));
            }
        }
        rs_files.sort_by(|a, b| a.0.cmp(&b.0));
        rs_files.dedup_by(|a, b| a.0 == b.0);
        h.update(&(rs_files.len() as u64).to_le_bytes());
        for (rel, full) in &rs_files {
            let rb = rel.as_os_str().as_bytes();
            h.update(&(rb.len() as u64).to_le_bytes());
            h.update(rb);
            if let Ok(meta) = fs::metadata(full)
                && meta.is_file()
                && let Ok(digest) = store.digest_known(full, Stamp::of(&meta))
            {
                h.update(&[1]);
                h.update(&digest);
            } else {
                h.update(&[0]);
            }
        }

        if let Some(out_dir) = job.request.env.get(OsStr::new("OUT_DIR")).map(Path::new)
            && out_dir.is_dir()
        {
            let mut out_files: Vec<(PathBuf, PathBuf)> = Vec::new();
            if !collect_coalesce_files(
                out_dir,
                out_dir,
                false,
                MAX_COALESCE_OUT_FILES,
                &mut out_files,
            ) {
                return None;
            }
            out_files.sort_by(|a, b| a.0.cmp(&b.0));
            h.update(&(out_files.len() as u64).to_le_bytes());
            for (rel, full) in &out_files {
                let rb = rel.as_os_str().as_bytes();
                h.update(&(rb.len() as u64).to_le_bytes());
                h.update(rb);
                if let Ok(meta) = fs::metadata(full)
                    && meta.is_file()
                    && let Ok(digest) = store.digest_placed(full, Stamp::of(&meta), &job.roots)
                {
                    h.update(&[1]);
                    h.update(&digest);
                } else {
                    h.update(&[0]);
                }
            }
        }
    }

    Some(*h.finalize().as_bytes())
}

/// Wait for another process that is running this same command on the same
/// inputs, so that its result can be reused. Uses a byte-range OFD lock in
/// `<cache>/locks/recipes.lock` so zero per-key lock files accumulate.
fn queue(
    job: &Job,
    store: &mut Store,
    recipe: &Digest,
    checked: &UnitLookup,
) -> Option<crate::ofd_lock::RecipeLock> {
    let key = coalesce_key(job, store, recipe, checked)?;
    let offset = crate::ofd_lock::key_offset("jato recipe coalesce v2", &key);
    log(job.name(), format_args!("recipes.lock byte={offset}"));
    let dir = store.dir.clone();
    crate::ofd_lock::RecipeLock::take(&dir, offset, || {
        log(
            job.name(),
            "waiting for another compilation of this command",
        );
        store.flush();
    })
    .ok()
}

/// The steps between finding no result and running the command: take this
/// command's place in line, and look again if someone else was ahead.
pub fn before_running(
    job: &Job,
    store: &mut Store,
    recipe: &Digest,
    mut checked: UnitLookup,
    mut pending: Option<&mut [crate::cas::PlanWrite; 2]>,
) -> (
    Option<crate::ofd_lock::OfdLock>,
    Option<(Outcome, Manifest)>,
) {
    let wait_start = Instant::now();
    let Some(ticket) = queue(job, store, recipe, &checked) else {
        return (None, None);
    };
    if ticket.waited {
        store.count("coalesce_waits", 1);
        store.count("coalesce_wait_ms", wait_start.elapsed().as_millis() as u64);
    }
    let retry = ticket.waited
        || store.candidates(recipe).is_ok_and(|now| {
            now.iter().any(|new| {
                !checked
                    .candidates
                    .iter()
                    .any(|old| old.key == new.key && old.id == new.id)
            })
        });
    let mut lookup = |store: &mut Store| {
        match reuse_unit(job, store, recipe, &mut checked, pending.as_deref_mut()) {
            Ok(Some(found)) => {
                store.count("coalesced", 1);
                return Some(found);
            }
            Ok(None) => (),
            Err(e) => log(job.name(), format_args!("lookup failed: {e:#}")),
        }
        None
    };
    if retry && let Some(found) = lookup(store) {
        return (None, Some(found));
    }
    // When another reader also misses, dropping our shared lock lets
    // it publish before we can run. A third lookup is only useful if
    // the index could have changed in that interval.
    let version = ticket.waited.then(|| store.data_version());
    let start = Instant::now();
    let Ok((writer, recheck)) = ticket.for_run() else {
        return (None, None);
    };
    if recheck {
        store.count("coalesce_wait_ms", start.elapsed().as_millis() as u64);
        if version.is_none_or(|v| v == 0 || v != store.data_version())
            && let Some(found) = lookup(store)
        {
            return (None, Some(found));
        }
    }
    (Some(writer), None)
}

/// Only an explicit request for native edit handling or an unsafe
/// target should bypass observation after an in-place miss. A changed
/// output may be from a plain Cargo invocation in the same directory.
pub(crate) fn leave_to_cargo(reason: &str) -> bool {
    edit_window() != 0
        || matches!(
            reason,
            "left_to_cargo_disabled" | "left_to_cargo_locked" | "left_to_cargo_other"
        )
}

/// How long after a compilation another of the same crate in the same
/// target directory counts as part of the same spell of editing.
fn edit_window() -> u64 {
    env::var("JATO_EDIT_WINDOW")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

/// How a compilation that has to run is run.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Run {
    /// Watched and recorded.
    Recorded,
    /// One of a run of edits, compiled from the state the compiler saved
    /// here or was handed: neither watched nor recorded.
    Continued,
    /// One of a run of edits with nothing saved to start from, here or in
    /// the cache. Neither watched nor recorded; what the compiler saves is
    /// kept for other checkouts.
    Seeding,
}

/// Decide how this compilation is run, and hand the compiler kept state
/// if it has none of its own.
///
/// A crate compiled again within minutes of its last compilation in the
/// same target directory is being edited. rustc compiles it from the state
/// it saved, another edit follows, and what the compilation produces is
/// replaced before anything else could use it. Watching it would cost a
/// good part of the time it takes on a busy machine, and keeping its
/// output would fill the cache with states nobody returns to. The first
/// compilation after a pause is recorded as usual, which is how a checkout
/// that is built for months keeps contributing results.
///
/// `building` is set inside a build that is being recorded as a whole,
/// where nothing is left unwatched. `note_edit` marks each compiled crate's
/// edit-window timestamp even while recording a whole in-place edit build, so
/// immediate follow-up edits enter the fast unwatched edit loop.
pub fn choose(
    job: &Job,
    store: &mut Store,
    recipe: &Digest,
    building: bool,
    note_edit: bool,
) -> Run {
    let Some(directory) = job.facts.incremental.as_ref() else {
        return Run::Recorded;
    };
    if job.scope != Scope::Unit {
        return Run::Recorded;
    }
    let has_state = if saved_state_wanted() {
        match give_saved_state(job, store, recipe) {
            SavedState::Own | SavedState::Given => true,
            SavedState::None => has_saved_work(directory, job.name()),
        }
    } else {
        has_saved_work(directory, job.name())
    };
    let window = edit_window();
    if window == 0 || (building && !note_edit) {
        return Run::Recorded;
    }
    let mut hash = blake3::Hasher::new_derive_key("jato compiled here v1");
    hash.update(recipe);
    hash.update(directory.as_os_str().as_bytes());
    let recent = store
        .since_noted(hash.finalize().as_bytes())
        .is_some_and(|seconds| seconds < window);
    // Watching a compiler costs it a turn at the processor for every file
    // it asks about. With processors to spare that is nothing. With every
    // one in use it can double the time of a short compilation, and
    // whoever edited is waiting. Asked to record every compilation, Jato
    // does.
    if building {
        return Run::Recorded;
    }
    let dear = !recent && busy();
    if recent || dear {
        let why = if recent {
            "not stored during the configured edit window"
        } else {
            "not stored at the configured busy threshold"
        };
        job.explain(why);
        store.remember_unit_reason(recipe, why);
    }
    if dear {
        log(job.name(), "every processor is in use");
    } else if recent {
        log(
            job.name(),
            "compiled here a moment ago: one of a run of edits",
        );
    }
    match (recent || dear, has_state) {
        (false, _) => Run::Recorded,
        (true, true) => Run::Continued,
        (true, false) => Run::Seeding,
    }
}

/// Whether the machine's processors have all been in use over the last
/// minute. `JATO_BUSY` sets the load from which that is so; 0 means never.
fn busy() -> bool {
    let limit = env::var("JATO_BUSY")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(0.0, |n| n.get() as f64));
    limit > 0.0
        && fs::read_to_string("/proc/loadavg")
            .ok()
            .and_then(|text| text.split_whitespace().next()?.parse::<f64>().ok())
            .is_some_and(|load| load >= limit)
}

/// Higher default threshold (`2.5 * cores`) for in-place whole-build recording
/// (`continue_from_cached`) when `JATO_BUSY` is unset, so multi-lane build
/// hosts running at healthy `1.0x–1.5x` load keep their whole-build chain alive
/// while still honoring explicit `JATO_BUSY` settings verbatim.
fn busy_for_whole_build() -> bool {
    let limit = env::var("JATO_BUSY")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or_else(|| {
            std::thread::available_parallelism().map_or(0.0, |n| (n.get() as f64) * 2.5)
        });
    limit > 0.0
        && fs::read_to_string("/proc/loadavg")
            .ok()
            .and_then(|text| text.split_whitespace().next()?.parse::<f64>().ok())
            .is_some_and(|load| load >= limit)
}

/// Whether rustc has finished a session for this crate in the directory it
/// keeps incremental state in. Cargo makes the directory itself, so its
/// being there says nothing.
fn has_saved_work(saved: &Path, name: &str) -> bool {
    let prefix = format!("{name}-");
    let Ok(crates) = fs::read_dir(saved) else {
        return false;
    };
    crates
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
        .any(|entry| {
            fs::read_dir(entry.path()).is_ok_and(|sessions| {
                sessions.flatten().any(|session| {
                    let name = session.file_name();
                    let name = name.to_string_lossy();
                    name.starts_with("s-")
                        && !name.ends_with("-working")
                        && !name.ends_with(".lock")
                })
            })
        })
}

/// Record a command that has run, and say what became of it.
pub fn finish(
    job: &Job,
    store: &mut Store,
    recipe: &Digest,
    ran: &Ran,
    report: &Report,
    recording: Recording<'_>,
) -> Result<Manifest, String> {
    if !ran.success {
        job.explain(&format!("failed with exit status {}", ran.code));
        return Err("it failed".into());
    }
    let begun = Instant::now();
    let mut timing = RecordMetrics::new(
        "inputs",
        begun,
        job.scope == Scope::Build || env::var_os("JATO_LOG").is_some(),
    );
    let recorded = record(job, store, recipe, ran, report, recording, &mut timing);
    if timing.enabled {
        let kind = if job.scope == Scope::Build {
            "whole-build"
        } else {
            "unit"
        };
        let line = timing.finish(kind, begun);
        if job.scope == Scope::Build {
            job.explain(&line);
        }
        log(job.name(), line);
    }
    // How the command was watched: what it told of itself and what the
    // kernel had to report.
    store.count("noted", report.noted);
    store.count("reported", report.reported.values().sum());
    match &recorded {
        Ok(manifest) => {
            job.explain(&format!("stored after {} ms", ran.millis));
            if job.wants_proof() && job.proof.get().is_some() {
                // Still not told at its end: what it made is what the
                // other checkout's compiler made.
                job.explain(
                    "what it made is what another checkout's compiler made: its result is every checkout's",
                );
                store.count("place_proved", 1);
            }
            store.count(job.counter("stored"), 1);
            log(
                job.name(),
                format_args!(
                    "stored: ran {} ms, then {} inputs and {} outputs recorded in {} ms{}",
                    ran.millis,
                    manifest.inputs.len(),
                    manifest.outputs.len(),
                    begun.elapsed().as_millis(),
                    match report.noted {
                        0 => String::new(),
                        noted => format!(
                            "; it told of {noted} of its file calls itself and the kernel of {}",
                            report.reported.values().sum::<u64>(),
                        ),
                    }
                ),
            );
            if job.scope == Scope::Build {
                // What a later build could start from this one by.
                let of_scripts = |pick: fn(&Script) -> usize| -> usize {
                    manifest.scripts.iter().map(pick).sum()
                };
                log(
                    job.name(),
                    format_args!(
                        "  of its inputs {} are the compilers', {} only Cargo examined, {} its {} build scripts examined and {} a program that cannot be run again; of its outputs {} are the compilers', {} the build scripts' and {} Cargo's own",
                        manifest.inputs.len() - manifest.own.len() - manifest.asked.len(),
                        manifest.cargos.len() + manifest.asked.len(),
                        of_scripts(|script| script.inputs.len()),
                        manifest.scripts.len(),
                        manifest.strays.len(),
                        manifest
                            .parts
                            .iter()
                            .map(|part| part.outputs.len())
                            .sum::<usize>(),
                        of_scripts(|script| script.outputs.len()),
                        manifest.ours.len(),
                    ),
                );
            }
        }
        Err(why) => {
            store.count(job.counter("uncacheable"), 1);
            if job.tool {
                store.stamps().add_counter(timing.tool_decline as usize, 1);
            }
            let reason = format!("not stored: {why}");
            job.explain(&reason);
            if job.scope == Scope::Build {
                store.remember_reason_with_note(recipe, &reason, Some(why));
            } else {
                store.remember_unit_reason(recipe, &reason);
            }
            log(job.name(), &reason);
        }
    }
    recorded
}

/// An exact replay must find any target files the build used but did not
/// supply. Its output can independently require the original root locations.
struct BuildRequirements {
    prerequisites: String,
    only_there: Option<String>,
}

impl BuildRequirements {
    fn new(manifest: &Manifest) -> Self {
        let mut files = manifest
            .inputs
            .iter()
            .filter(|input| input.root == roots::TARGET && input.state.is_file());
        let first = files.next();
        let count = usize::from(first.is_some()) + files.count();
        let example = first.map_or_else(String::new, |input| format!(" example={:?}", input.path));
        let only_there = first.map(|input| {
            format!(
                "Cargo needed pre-existing target data (files={count}), including {}",
                input.path.display()
            )
        });
        Self {
            prerequisites: format!("whole-build prerequisites target_files={count}{example}"),
            only_there,
        }
    }

    fn explain(self, job: &Job, manifest: &Manifest) {
        job.explain(&self.prerequisites);
        for (root, label) in [(roots::WORK, "workspace"), (roots::TARGET, "target")] {
            if let Some((_, path)) = manifest.pins.iter().find(|(id, _)| *id == root) {
                job.explain(&format!("whole-build location requires {label}={path:?}"));
            }
        }
        if let Some(why) = &self.only_there {
            log(job.name(), why);
        }
    }
}

/// Note a wait for a place among the running compilers, if there was one
/// worth the name.
pub fn waited(job: &Job, store: &mut Store, time: std::time::Duration) {
    let millis = time.as_millis() as u64;
    if millis >= 20 {
        store.count("queued", 1);
        store.count("queued_ms", millis);
        log(
            job.name(),
            format_args!("waited {millis} ms for other builds' compilers"),
        );
    }
}

/// A compiler command that only this process is watching.
fn wrap_alone(program: &OsStr, args: &[OsString]) -> Result<i32> {
    let job = Job::unit(Request::current(program, args)?, None);
    #[cfg(target_os = "linux")]
    let job = Job {
        selected_by_caller: crate::tests_cache::compiler_for_runner(),
        ..job
    };
    alone(job, program, args)
}

/// Look up, run and record a command that nothing else is watching.
fn alone(mut job: Job, program: &OsStr, args: &[OsString]) -> Result<i32> {
    let mut store = match Store::open() {
        Ok(store) => store,
        Err(e) => {
            log(job.name(), format_args!("no cache: {e:#}"));
            return passthrough(original(program, args));
        }
    };
    if !job.tool && matches!(args, [version] if version == "-vV") {
        store.standalone_version_probe();
    }
    job.enable_mount(&store.dir);
    let recipe = job.recipe();
    job.settle_hidden(&store, &recipe);
    let print = |outcome: Outcome| -> Result<i32> {
        io::stdout().write_all(&outcome.stdout)?;
        io::stderr().write_all(&outcome.stderr)?;
        Ok(outcome.code)
    };
    let mut checked = UnitLookup::default();
    match reuse_unit(&job, &mut store, &recipe, &mut checked, None) {
        Ok(Some((outcome, _))) => return print(outcome),
        Ok(None) => (),
        Err(e) => log(job.name(), format_args!("lookup failed: {e:#}")),
    }
    if store.skip_probe_recording() {
        log(
            job.name(),
            "index writer busy during compiler version query, running rustc directly",
        );
        store.count(job.counter("miss"), 1);
        store.count(job.counter("uncacheable"), 1);
        drop(store);
        return passthrough(original(program, args));
    }
    if !observe::available() {
        // Nothing can be recorded, but the command must still run as given.
        store.count("unobserved", 1);
        drop(store);
        return passthrough(original(program, args));
    }
    let proof = checked.take_proof();
    let mut lock = match before_running(&job, &mut store, &recipe, checked, None) {
        (_, Some((outcome, _))) => return print(outcome),
        (lock, None) => lock,
    };
    job.settle_proof(proof);
    let run = choose(&job, &mut store, &recipe, false, false);
    // The compiler will run. With other builds going on, wait for a
    // processor to run it on.
    let place = if job.tool || job.facts.compiles() {
        store.flush();
        let priority = if !job.tool && job.facts.metadata_only() {
            crate::jobs::Priority::FastMetadata
        } else if !job.tool && job.facts.heavy_link() {
            crate::jobs::Priority::HeavyLink
        } else {
            crate::jobs::Priority::Normal
        };
        let place = crate::jobs::take_with_priority(&store.dir, priority)?;
        waited(&job, &mut store, place.waited);
        Some(place)
    } else {
        None
    };
    let (run, argv, mut watch) = job.compiler_invocation(run);
    match run {
        Run::Continued => {
            log(job.name(), "left to rustc, unwatched and unrecorded");
            store.count("continued", 1);
            drop(lock);
            drop(store);
            let mut cmd = original(&argv[0], &argv[1..]);
            let setup = if let Some((real, mp)) = job.mounted() {
                match crate::mount::enter_for_exec(real, mp) {
                    Ok(()) => true,
                    Err(e) => {
                        log(job.name(), format_args!("target mount skipped: {e}"));
                        false
                    }
                }
            } else if let Some(dir) = job.held() {
                hold(&mut cmd, dir).is_ok()
            } else {
                true
            };
            if !setup {
                // Without the mount/descriptor only Cargo's own command line
                // means anything.
                cmd = original(program, args);
            }
            crate::jobs::Place::attach(place.as_ref(), &mut cmd);
            if setup && let Some(ref mut watch) = watch {
                let status = cmd.status().context("starting the compiler")?;
                drop(place);
                job.finish_dep_outputs(Some(watch), status.success());
                return Ok(exit_code(status));
            }
            return passthrough(cmd);
        }
        Run::Seeding => {
            log(
                job.name(),
                "left to rustc, unwatched and unrecorded; the state it saves is kept",
            );
            store.count("continued", 1);
            store.flush();
            let since = std::time::SystemTime::now();
            let mut cmd = original(&argv[0], &argv[1..]);
            let setup = if let Some((real, mp)) = job.mounted() {
                crate::mount::attach(&mut cmd, real, mp).is_ok()
            } else if let Some(dir) = job.held() {
                hold(&mut cmd, dir).is_ok()
            } else {
                true
            };
            if !setup {
                drop(lock);
                drop(store);
                let mut fallback = original(program, args);
                crate::jobs::Place::attach(place.as_ref(), &mut fallback);
                return passthrough(fallback);
            }
            crate::jobs::Place::attach(place.as_ref(), &mut cmd);
            let run_started = Instant::now();
            let status = match cmd.status() {
                Ok(status) => status,
                Err(e) if job.mounted().is_some() || job.held().is_some() => {
                    log(job.name(), format_args!("target mount skipped: {e}"));
                    drop(lock);
                    drop(store);
                    let mut fallback = original(program, args);
                    crate::jobs::Place::attach(place.as_ref(), &mut fallback);
                    return passthrough(fallback);
                }
                Err(e) => return Err(e).context("starting the compiler"),
            };
            let elapsed_ms = run_started.elapsed().as_millis() as u64;
            drop(place);
            job.finish_dep_outputs(watch.as_mut(), status.success());
            if status.success() {
                keep_state(
                    &job,
                    &mut store,
                    &recipe,
                    Left::Since(since),
                    Some(elapsed_ms),
                );
            }
            drop(lock);
            return Ok(exit_code(status));
        }
        Run::Recorded => (),
    }
    store.count(job.counter("miss"), 1);
    let (ran, mut report) = match run_recorded(&argv, &job, &store, &recipe, place.as_ref()) {
        Ok(ran) => ran,
        Err(e) => {
            // The command may not have started at all. Run it plainly so
            // its own failure, if any, is what Cargo sees.
            log(job.name(), format_args!("not observed: {e:#}"));
            drop(lock);
            drop(store);
            let mut fallback = original(program, args);
            crate::jobs::Place::attach(place.as_ref(), &mut fallback);
            return passthrough(fallback);
        }
    };
    drop(place);
    job.name_dep_outputs(&ran, &mut report);
    if let Ok(manifest) = finish(
        &job,
        &mut store,
        &recipe,
        &ran,
        &report,
        Recording::Unit(&mut lock),
    ) {
        keep_state(
            &job,
            &mut store,
            &recipe,
            Left::Seen(&report.state, &manifest),
            Some(ran.millis),
        );
    }
    drop(lock);
    Ok(ran.code)
}

pub fn wrap(program: &OsStr, args: &[OsString]) -> Result<i32> {
    started();
    if env::var_os("JATO_DISABLE").is_some_and(|v| v == "1") {
        return passthrough(original(program, args));
    }
    // Only a compiler reading its source from nothing can be answered
    // without knowing what it was sent.
    if args.iter().any(|a| a == "-")
        && fs::read_link("/proc/self/fd/0").ok().as_deref() != Some(Path::new("/dev/null"))
    {
        return passthrough(original(program, args));
    }
    if let Some(session) = env::var_os("JATO_SESSION")
        && let Some(code) = crate::session::ask(&session, program, args, false)?
    {
        return Ok(code);
    }
    wrap_alone(program, args)
}

/// Run the compiler or assembler `program`, found for the name this
/// process was started under, or put back what it made before. That is
/// for build scripts: inside a build Jato supervises the supervisor is
/// asked, and in any other this process watches the program itself.
/// Started by anything else, such as a program or a test Cargo runs, or
/// where it may be sent something to read, the program is simply run.
pub fn stand_in(program: &Path, args: &[OsString]) -> Result<i32> {
    started();
    let reads_nothing =
        fs::read_link("/proc/self/fd/0").ok().as_deref() == Some(Path::new("/dev/null"));
    let program = program.as_os_str();
    // What Cargo tells a build script and nothing else it starts.
    let script = ["OUT_DIR", "TARGET", "HOST", "OPT_LEVEL", "NUM_JOBS"]
        .iter()
        .all(|name| env::var_os(name).is_some());
    // rustc links through the C compiler, naming a directory of its own
    // that is new every time. That run is rustc's work, never the same
    // command twice.
    let parent = fs::read_to_string(format!(
        "/proc/{}/comm",
        std::os::unix::process::parent_id()
    ));
    let linking = parent.is_ok_and(|name| name.trim_end() == "rustc");
    // A C compiler is asked many small things: its version, what kind of
    // compiler it is, whether a file goes through the preprocessor, often
    // about a file with a name made up for the occasion. Those answers
    // take no time worth saving. What does is compiling a file.
    let name = Path::new(program).file_name().and_then(OsStr::to_str);
    let compiles = !name.is_some_and(crate::tools::c_family)
        || args.iter().any(|arg| arg == "-c" || arg == "-S");
    if name == Some("protoc")
        && (!crate::accelerated()
            || !env::current_dir()
                .ok()
                .zip(env::var_os("OUT_DIR"))
                .is_some_and(|(cwd, out)| {
                    crate::tools::descriptor_command(args, &cwd, Path::new(&out))
                }))
    {
        return passthrough(original(program, args));
    }
    let disabled = env::var_os("JATO_DISABLE").is_some_and(|v| v == "1");
    if !script || linking || !compiles || disabled {
        return passthrough(original(program, args));
    }
    if !reads_nothing {
        // Parallel Make gives most children a pipe for stdin. Leave that
        // descriptor with the compiler, including when it carries source.
        // Debug paths can still travel with the enclosing build script.
        let mut cmd = Command::new(program);
        const DEBUG_MAP: &str = "-fdebug-prefix-map=";
        if name.is_some_and(crate::tools::c_family)
            && !args
                .first()
                .is_some_and(|a| a.as_bytes().starts_with(b"-cc1"))
            && env::var_os("JATO_REMAP").is_none_or(|v| v != "0")
            && let Ok(request) = Request::current(program, args)
        {
            let target =
                env::var_os("JATO_SCRIPT_TARGET").or_else(|| env::var_os("CARGO_TARGET_DIR"));
            if let Some(target) = target.as_deref().map(Path::new)
                && target.is_absolute()
                && target.parent().is_some()
                && env::var_os("JATO_RELOCATE").is_none_or(|v| v != "0")
                && request
                    .env
                    .get(OsStr::new("OUT_DIR"))
                    .is_some_and(|out| Path::new(out).starts_with(target))
                && maps_prefixes(&request, DEBUG_MAP)
            {
                let mut mapping = OsString::from(DEBUG_MAP);
                mapping.push(target);
                mapping.push("=");
                mapping.push(TARGET_ALIAS);
                cmd.arg(mapping);
            }
        }
        cmd.args(args);
        return passthrough(cmd);
    }
    if let Some(session) = env::var_os("JATO_SESSION")
        && let Some(code) = crate::session::ask(&session, program, args, true)?
    {
        return Ok(code);
    }
    // Nothing supervises this build: Cargo is carrying out a few steps in
    // a target that is already built, or the build as a whole is not
    // being recorded.
    alone(
        Job::tool(Request::current(program, args)?, None),
        program,
        args,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_limits_both_streams_together_but_forwards_every_byte() {
        for extra in [0, 1] {
            let capture = Capture::default();
            let bigger = vec![5; CAPTURE_LIMIT + 512];
            let smaller = vec![7; CAPTURE_LIMIT - 512 + extra];
            let mut out = Vec::new();
            let (kept, sent) = capture.tee(&bigger[..], &mut out);
            sent.unwrap();
            assert!(kept.as_ref() == Some(&bigger));
            assert!(out == bigger);
            out.clear();
            let (kept, sent) = capture.tee(&smaller[..], &mut out);
            sent.unwrap();
            assert!(out == smaller);
            assert!(kept == (extra == 0).then_some(smaller));
        }
    }

    /// With a directory to each unit, a library's is told from a build
    /// script's by the `run` directory Cargo keeps beside that one.
    #[test]
    fn a_librarys_own_directory_is_told_from_a_build_scripts() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("debug");
        let library = profile.join("build/leaf/0123456789abcdef/out");
        let script = profile.join("build/leaf/fedcba9876543210/out");
        fs::create_dir_all(&library).unwrap();
        fs::create_dir_all(&script).unwrap();
        fs::create_dir_all(script.parent().unwrap().join("run")).unwrap();
        assert_eq!(library_unit_profile(&library), Some(profile.as_path()));
        assert_eq!(library_unit_profile(&script), None);
        for other in [
            "deps",
            "build/leaf-0123456789abcdef/out",
            "build/leaf/0123456789abcdef",
            "build/leaf/0123456789ABCDEF/out",
            "build/leaf/0123456789abcde/out",
            "other/leaf/0123456789abcdef/out",
        ] {
            assert_eq!(library_unit_profile(&profile.join(other)), None, "{other}");
        }
    }

    /// A script made `carried` and started a Cargo there that was told
    /// another machine. What that Cargo builds to run here it keeps in
    /// `carried/release`, which is found by its freshness records in
    /// either layout. A profile further down is no such profile, nor is
    /// one of the outer Cargo, nor one below a directory that no script
    /// looked for or that was there.
    #[test]
    fn the_host_profile_below_a_directory_a_script_made_is_found_by_its_freshness_records() {
        let output = |path: &str| Output {
            root: roots::TARGET,
            path: path.into(),
            digest: [1; 32],
            size: 1,
            mode: 0o644,
            encoding: Encoding::Raw,
        };
        let input = |path: &str, state| Input {
            root: roots::TARGET,
            path: path.into(),
            link: None,
            state,
        };
        let unit = "0123456789abcdef";
        let mut record = Manifest {
            inputs: vec![
                input("carried", State::RequiresAbsence),
                input("nobodys", State::RequiresAbsence),
                input("there", State::Absent),
            ],
            outputs: vec![
                output(&format!(
                    "carried/release/.fingerprint/inner-{unit}/dep-bin-inner"
                )),
                output(&format!(
                    "carried/release/build/inner/{unit}/fingerprint/dep-build-script-build-script-build"
                )),
                output(&format!(
                    "carried/triple/release/.fingerprint/inner-{unit}/dep-bin-inner"
                )),
                output(&format!("debug/.fingerprint/app-{unit}/dep-bin-app")),
                output(&format!(
                    "nobodys/release/.fingerprint/inner-{unit}/dep-bin-inner"
                )),
                output(&format!(
                    "there/release/.fingerprint/inner-{unit}/dep-bin-inner"
                )),
            ],
            scripts: vec![Script {
                program: 3,
                inputs: vec![0, 2],
                outputs: Vec::new(),
                started: Vec::new(),
            }],
            ..Manifest::default()
        };
        assert_eq!(
            host_profiles_below_made_directories(&record),
            BTreeSet::from([PathBuf::from("carried/release")])
        );
        record.inputs[0].link = Some(b"elsewhere".to_vec());
        assert!(host_profiles_below_made_directories(&record).is_empty());
    }

    #[test]
    fn a_removal_by_a_scripts_cargo_that_cannot_be_kept_says_why() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let at = Path::new("nested/release/deps/inner-0123456789abcdef");
        let file = target.join(at);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, b"new").unwrap();
        let now = fs::metadata(&file).unwrap();
        // The Cargo of one build script took a program away by the name a
        // compiler had given it, and that compiler wrote it again. Nobody
        // remembers what the old one held: there was no room left to read it.
        let mut a = observe::test_access(1, true);
        a.stamp = Some(Stamp {
            ino: 1,
            ..Stamp::of(&now)
        });
        a.mode = observe::file_mode(&now);
        a.links = 2;
        a.nested_cargo = true;
        a.others = true;
        a.by.push(1);
        a.removed = true;
        a.appeared = true;
        a.tried_removal = true;
        a.writer = Some("cargo build".into());
        let mut report = Report::default();
        report.programs.push(target.join("private-script"));
        report.cargo_links.insert(file.clone());
        report.paths.insert(file.clone(), a);
        let mut request = Request::current(OsStr::new("cargo"), &["build".into()]).unwrap();
        request.cwd = tmp.path().to_owned();
        let roots = Roots {
            work: Some(roots::Root::at(request.cwd.clone())),
            target: Some(roots::Root::at(target.clone())),
        };
        let job = Job::build(request, "cargo", roots, vec![]);
        let mut store = Store::at(tmp.path().join("cache")).unwrap();
        let ran = Ran {
            code: 0,
            success: true,
            stdout: Some(vec![]),
            stderr: Some(vec![]),
            millis: 0,
        };
        let mut parts = Parts::default();
        parts.outputs.insert(
            (roots::TARGET, at.to_owned()),
            Output {
                root: roots::TARGET,
                path: at.to_owned(),
                digest: *blake3::hash(b"new").as_bytes(),
                size: 3,
                mode: 0o755,
                encoding: Encoding::Raw,
            },
        );
        let reason = record(
            &job,
            &mut store,
            &[0; 32],
            &ran,
            &report,
            Recording::Build(&parts),
            &mut RecordMetrics::new("record", Instant::now(), false),
        )
        .unwrap_err();
        assert_eq!(
            reason,
            format!(
                "`cargo build` removed {} (owner=nested_cargo path_class=target_other read=0 probe=0 update=0 removal=1 capture=no_attempt proof=no_predecessor)",
                file.display()
            )
        );
    }

    #[test]
    fn target_read_refusals_keep_the_failed_rewrite_without_a_probe() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let file = target.join("nested/.rustc_info.json");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, b"old").unwrap();
        let old = fs::metadata(&file).unwrap();
        let stamp = Stamp::of(&old);
        let mut a = observe::test_access(1, true);
        a.read = true;
        a.stamp = Some(stamp);
        a.mode = observe::file_mode(&old);
        a.nested_cargo = true;
        a.others = true;
        a.by.push(1);
        a.written = true;
        a.created = true;
        a.made = 2;
        a.wrote = 1;
        a.writer = Some("cargo build".into());
        let mut report = Report::default();
        report.programs.push(target.join("private-script"));
        report.paths.insert(file.clone(), a);
        let mut request = Request::current(OsStr::new("cargo"), &["build".into()]).unwrap();
        request.cwd = tmp.path().to_owned();
        let roots = Roots {
            work: Some(roots::Root::at(request.cwd.clone())),
            target: Some(roots::Root::at(target.clone())),
        };
        let job = Job::build(request, "cargo", roots, vec![]);
        let mut store = Store::at(tmp.path().join("cache")).unwrap();
        let ran = Ran {
            code: 0,
            success: true,
            stdout: Some(vec![]),
            stderr: Some(vec![]),
            millis: 0,
        };
        let mut run = |report: &Report| {
            record(
                &job,
                &mut store,
                &[0; 32],
                &ran,
                report,
                Recording::Build(&Parts::default()),
                &mut RecordMetrics::new("record", Instant::now(), false),
            )
        };
        let refused = |reason: String, proof: &str| {
            assert_eq!(
                reason,
                format!(
                    "`cargo build` changed {}, which had been read (owner=nested_cargo path_class=rustc_info read=1 probe=0 update=0 removal=0 capture=no_attempt proof={proof})",
                    file.display()
                )
            );
        };
        fs::write(&file, b"new").unwrap();
        refused(run(&report).unwrap_err(), "no_predecessor");
        report
            .predecessors
            .insert(stamp, *blake3::hash(b"old").as_bytes());
        // One script's Cargo wrote other bytes over the file it had read.
        // The build is kept, the file is no output of it, and the script
        // has to run again wherever a build starts from the record.
        let at = Path::new("nested/.rustc_info.json");
        for bytes in [b"new".as_slice(), b"longer"] {
            fs::write(&file, bytes).unwrap();
            let manifest = run(&report).unwrap();
            assert!(manifest.inputs.iter().any(|input| {
                input.root == roots::TARGET && input.path == at && input.state == State::Replaced
            }));
            assert!(manifest.output_at(roots::TARGET, at).is_none());
        }
        // A second script at the same file leaves nobody to run again.
        report.programs.push(target.join("other-script"));
        report.paths.get_mut(&file).unwrap().by.push(2);
        let reason = run(&report).unwrap_err();
        report.paths.get_mut(&file).unwrap().by.pop();
        assert!(
            reason.contains("which had been read (owner=")
                && reason.ends_with(" proof=ownership_or_order)"),
            "{reason}"
        );
        fs::remove_file(&file).unwrap();
        refused(run(&report).unwrap_err(), "no_metadata");

        let mut script = report.paths[&file].clone();
        script.nested_cargo = false;
        script.updated = true;
        let rewrites = TargetRewrites::new(&report);
        for (rel, class) in [
            ("debug/build/pkg-abc/out/private", "script_out"),
            ("nested/debug/.fingerprint/pkg-abc/private", "fingerprint"),
            ("debug/build/pkg/abc/fingerprint/private", "fingerprint"),
            ("private", "target_other"),
        ] {
            assert_eq!(
                rewrites.read_detail(&job, Path::new(rel), &script, "ineligible"),
                format!(
                    " (owner=script path_class={class} read=1 probe=0 update=1 removal=0 capture=no_attempt proof=ineligible)"
                )
            );
        }
    }

    #[test]
    fn a_failed_rewrite_check_only_reports_changed_bytes_after_comparison() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::at(tmp.path().join("cache")).unwrap();
        let path = tmp.path().join("archive");
        fs::write(&path, b"new").unwrap();
        let now = Stamp::of(&fs::metadata(&path).unwrap());
        let old = *blake3::hash(b"old").as_bytes();
        let report = Report::default();
        let mut check = TargetRewrites::new(&report);
        check.remaining = 0;
        assert_eq!(
            check.matches(&store, &path, now, old),
            Err("verify_failed_or_budgeted")
        );
        check.remaining = 4096;
        assert_eq!(check.matches(&store, &path, now, old), Err("changed_bytes"));
        assert_eq!(check.remaining, 0);
    }

    /// The mark of a directory that a Cargo made for itself goes where the
    /// directory goes. It is put back with anything else below it, and
    /// left for that Cargo to make where nothing is.
    #[test]
    fn the_mark_of_a_directory_cargo_made_stays_with_what_is_below_it() {
        let output = |path: &str, digest: u8| Output {
            root: roots::TARGET,
            path: path.into(),
            digest: [digest; 32],
            size: 9,
            mode: 0o644,
            encoding: Encoding::Raw,
        };
        let manifest = Manifest {
            outputs: vec![
                output("CACHEDIR.TAG", 1),
                output("debug/build/app/1111111111111111/out/build_script_build", 2),
                output("inside/.rustc_info.json", 3),
                output("inside/CACHEDIR.TAG", 1),
                output(
                    "inside/debug/build/dep/aaaaaaaaaaaaaaaa/out/libdep-aaaaaaaaaaaaaaaa.rlib",
                    4,
                ),
                output(
                    "inside/debug/build/side/cccccccccccccccc/out/libside-cccccccccccccccc.rlib",
                    5,
                ),
                output("inside/triple/CACHEDIR.TAG", 1),
                output(
                    "inside/triple/debug/build/inner/bbbbbbbbbbbbbbbb/out/inner",
                    6,
                ),
            ],
            parts: vec![
                Part {
                    outputs: vec![1],
                    ..Part::default()
                },
                Part {
                    outputs: vec![4],
                    ..Part::default()
                },
                Part {
                    outputs: vec![5],
                    ..Part::default()
                },
                Part {
                    outputs: vec![7],
                    ..Part::default()
                },
            ],
            scripts: vec![Script {
                program: 1,
                inputs: vec![],
                outputs: vec![2],
                started: vec![],
            }],
            ..Manifest::default()
        };
        assert_eq!(
            manifest.inner_marks(),
            [(3, Path::new("inside")), (6, Path::new("inside/triple"))]
        );
        // A file of that name that a build script wrote is the script's.
        let mut written = manifest.clone();
        written.scripts[0].outputs.push(3);
        assert_eq!(written.inner_marks(), [(6, Path::new("inside/triple"))]);
        let theirs = omissions(&written, &[false; 4], &[true], false, &[]);
        assert!(theirs.leave[2] && theirs.leave[3] && !theirs.leave[4]);
        let left = |again: [bool; 4], script: bool| {
            let omitted = omissions(&manifest, &again, &[script], false, &[]);
            assert!(!omitted.owed[3] && !omitted.owed[6]);
            omitted.leave
        };
        // Nothing is made again: everything is put back.
        assert_eq!(left([false; 4], false), [false; 8]);
        // The program for the machine that was named is made again. Its
        // directory is that Cargo's to make, with its mark. The one above
        // holds an archive that is put back, and is marked with it.
        assert_eq!(
            left([false, false, false, true], false),
            [false, false, false, false, false, false, true, true]
        );
        // The script runs again and everything below its Cargo's
        // directory is made again: no mark is put where nothing else is,
        // and one mark is no reason to put another back.
        assert_eq!(
            left([true, true, true, true], true),
            [false, true, true, true, true, true, true, true]
        );
        // One archive stays: so does the mark above it, and only that one.
        assert_eq!(
            left([true, true, false, true], true),
            [false, true, true, false, true, false, true, true]
        );
        // The top of the target directory is the build's own, whatever
        // is made again.
        assert!(!left([true; 4], true)[0]);

        // The directories a Cargo marks, above a profile of its own.
        let above = |profile: &'static str| marked_above(Path::new(profile)).collect::<Vec<_>>();
        assert_eq!(above("debug"), Vec::<&Path>::new());
        assert_eq!(above("triple/debug"), [Path::new("triple")]);
        assert_eq!(above("inside/debug"), [Path::new("inside")]);
        assert_eq!(
            above("inside/triple/debug"),
            [Path::new("inside/triple"), Path::new("inside")]
        );
        assert_eq!(
            above("a/b/inside/triple/debug"),
            [Path::new("a/b/inside/triple"), Path::new("a/b/inside")]
        );
    }

    /// A Cargo that a build script starts keeps its profiles at whatever
    /// depth the script chose. What its compilers wrote names the unit by
    /// the profile above `build`, `deps` or `examples`, and the directory
    /// a build script of its own ran in is told by Cargo's transcript.
    #[test]
    fn a_unit_of_a_scripts_cargo_is_named_at_any_depth_below_the_target() {
        let named = |path: &'static str| {
            let mut found = Vec::new();
            units_at_any_depth(Path::new(path), |profile, hash| found.push((profile, hash)));
            found
        };
        let hash = &b"0123abcd4567ef89"[..];
        let inside = Path::new("carried/musl/x86_64-unknown-linux-musl/release");
        for file in [
            "carried/musl/x86_64-unknown-linux-musl/release/build/leaf/0123abcd4567ef89/out/libleaf-0123abcd4567ef89.rlib",
            "carried/musl/x86_64-unknown-linux-musl/release/build/leaf/0123abcd4567ef89/out/build_script_build",
            "carried/musl/x86_64-unknown-linux-musl/release/build/leaf/0123abcd4567ef89/fingerprint/dep-lib-leaf",
            "carried/musl/x86_64-unknown-linux-musl/release/build/leaf/0123abcd4567ef89/run/stdout",
            "carried/musl/x86_64-unknown-linux-musl/release/deps/libleaf-0123abcd4567ef89.rmeta",
            "carried/musl/x86_64-unknown-linux-musl/release/deps/leaf-0123abcd4567ef89.d",
            "carried/musl/x86_64-unknown-linux-musl/release/examples/show-0123abcd4567ef89",
            "carried/musl/x86_64-unknown-linux-musl/release/build/leaf-0123abcd4567ef89/out/made.rs",
        ] {
            let found = named(file);
            assert!(found.contains(&(inside, hash)), "{file}: {found:?}");
        }
        // Beside the units, and outside any profile: no unit.
        for file in [
            "carried/musl/x86_64-unknown-linux-musl/release/leaf",
            "carried/musl/x86_64-unknown-linux-musl/release/leaf.d",
            "carried/musl/.rustc_info.json",
            "carried/musl/x86_64-unknown-linux-musl/release/build/leaf/notes.txt",
            "carried/musl/x86_64-unknown-linux-musl/release/deps/libleaf.rlib",
        ] {
            assert_eq!(named(file), [], "{file}");
        }

        let ran = |path: &'static str| script_unit_dir(Path::new(path));
        assert_eq!(
            ran("inside/debug/build/leaf/0123abcd4567ef89/run/stdout"),
            Some(Path::new("inside/debug/build/leaf/0123abcd4567ef89"))
        );
        assert_eq!(
            ran("inside/debug/build/leaf-0123abcd4567ef89/output"),
            Some(Path::new("inside/debug/build/leaf-0123abcd4567ef89"))
        );
        for other in [
            "inside/debug/build/leaf/0123abcd4567ef89/out/stdout",
            "inside/debug/build/leaf/0123abcd4567ef89/fingerprint/dep-lib-leaf",
            "inside/debug/leaf",
        ] {
            assert_eq!(ran(other), None, "{other}");
        }
    }

    /// What Cargo keeps of a unit is told from what the unit's compiler
    /// wrote, and both name the same unit, in either layout.
    #[test]
    fn what_cargo_keeps_of_a_unit_names_the_unit_its_compiler_wrote_for() {
        let hash = b"0123abcd4567ef89";
        let unit = |path: &'static str| cargo_unit(Path::new(path));
        let named = |path: &'static str| {
            let mut found = Vec::new();
            units_named(Path::new(path), |unit| found.push(unit));
            found
        };
        let debug = Path::new("debug");
        let cross = Path::new("triple/release");
        for kept in [
            "debug/.fingerprint/leaf-0123abcd4567ef89/dep-lib-leaf",
            "debug/.fingerprint/leaf-0123abcd4567ef89/lib-leaf.json",
            "debug/.fingerprint/my-pkg-0123abcd4567ef89/invoked.timestamp",
            "debug/build/leaf/0123abcd4567ef89/fingerprint/dep-lib-leaf",
            "debug/build/my-pkg/0123abcd4567ef89/fingerprint/run-build-script-build-script-build",
            "debug/build/my-pkg/0123abcd4567ef89/run/stdout",
            "debug/build/my-pkg/0123abcd4567ef89/run/root-output",
            "debug/build/my-pkg-0123abcd4567ef89/output",
            "debug/build/my-pkg-0123abcd4567ef89/stderr",
        ] {
            assert_eq!(unit(kept), Some((debug, &hash[..])), "{kept}");
        }
        assert_eq!(
            unit("triple/release/.fingerprint/leaf-0123abcd4567ef89/dep-lib-leaf"),
            Some((cross, &hash[..]))
        );
        for other in [
            // What a compiler or a script wrote.
            "debug/deps/libleaf-0123abcd4567ef89.rmeta",
            "debug/build/leaf/0123abcd4567ef89/out/libleaf-0123abcd4567ef89.rmeta",
            "debug/build/my-pkg-0123abcd4567ef89/out/made.rs",
            "debug/build/my-pkg-0123abcd4567ef89/build-script-build",
            "debug/build/my-pkg/0123abcd4567ef89/run/made-by-the-script",
            // No unit of Cargo's.
            "debug/.fingerprint/leaf-0123abcd4567ef8/dep-lib-leaf",
            "debug/.fingerprint/leaf-0123abcd4567ef8z/dep-lib-leaf",
            "debug/other/0123abcd4567ef89/fingerprint/dep-lib-leaf",
            "debug/app",
            // A Cargo that a build script started, deeper in the target.
            "nested/a/triple/release/.fingerprint/inner-0123abcd4567ef89/dep-bin-inner",
            "nested/a/triple/release/build/inner/0123abcd4567ef89/fingerprint/dep-bin-inner",
        ] {
            assert_eq!(unit(other), None, "{other}");
        }

        assert_eq!(
            named("debug/deps/libleaf-0123abcd4567ef89.rmeta"),
            [(debug, &hash[..])]
        );
        assert_eq!(
            named("debug/deps/leaf-0123abcd4567ef89.leaf.2f8a1c3b9d4e5f60-cgu.0.rcgu.o"),
            [(debug, &hash[..])]
        );
        assert_eq!(
            named("triple/release/build/leaf/0123abcd4567ef89/out/libleaf-0123abcd4567ef89.rlib"),
            [(cross, &hash[..]), (cross, &hash[..])]
        );
        assert_eq!(
            named("debug/build/my-pkg-0123abcd4567ef89/out/made.rs"),
            [(debug, &hash[..])]
        );
        for none in [
            "debug/app",
            "debug/deps/libleaf.rlib",
            "debug/deps/libleaf-0123abcd4567ef8.rmeta",
            "debug/deps/libleaf0123abcd4567ef89.rmeta",
            "nested/a/triple/release/deps/inner-0123abcd4567ef89",
        ] {
            assert_eq!(named(none), [], "{none}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn product_package_only_groups_direct_outputs_in_a_locked_profile() {
        let file = Path::new("debug/build/lib/0123abcd4567ef89/out/libx.rlib");
        assert_eq!(
            product_package(file, "out"),
            Some(Path::new("debug/build/lib"))
        );
        assert_eq!(product_package(file, "run"), None);
        let stdout = Path::new("host/dev/build/lib/0123abcd4567ef89/run/stdout");
        assert_eq!(
            product_package(stdout, "run"),
            Some(Path::new("host/dev/build/lib"))
        );
        for path in [
            "build/lib/0123abcd4567ef89/out/f",
            "debug/build/lib/0123abcd4567ef89/out/deeper/f",
            "debug/build/lib/short/out/f",
            "debug/build/../0123abcd4567ef89/out/f",
            "debug/build/script/target/debug/build/lib/0123abcd4567ef89/out/f",
            "debug/build/lib-0123abcd4567ef89/out/f",
        ] {
            assert_eq!(product_package(Path::new(path), "out"), None, "{path}");
        }
    }

    #[test]
    fn script_transcripts_use_cargo_layouts_only() {
        for (base, stdout) in [
            ("debug/build/my-pkg-0123abcd4567ef89", "output"),
            (
                "child/triple/release/build/my-pkg/0123abcd4567ef89/run",
                "stdout",
            ),
        ] {
            let kind = |name| script_transcript(&Path::new(base).join(name));
            assert_eq!(kind(stdout), Some("script_stdout"));
            assert_eq!(kind("root-output"), Some("script_root"));
            assert_eq!(kind("stderr"), Some("script_stderr"));
            assert_eq!(kind("invoked.timestamp"), Some("script_timestamp"));
            assert_eq!(kind("custom"), None);
        }
        for path in [
            "debug/build/my-pkg/0123abcd4567ef89/out/stdout",
            "debug/build/my-pkg-0123abcd4567ef89/out/output",
            "debug/build/other/output",
            "debug/build/my-pkg/invalid/run/stdout",
            "debug/other/my-pkg/0123abcd4567ef89/run/stdout",
        ] {
            assert_eq!(script_transcript(Path::new(path)), None, "{path}");
        }
    }

    #[test]
    fn short_search_levels_keep_every_name_visible_from_above() {
        for work in [
            "/",
            "/x",
            "/x/dir/checkout",
            "//x/./dir//../copy",
            "../relative",
        ] {
            let work = Path::new(work);
            let above: Vec<_> = work.ancestors().skip(1).collect();
            for dir in work.ancestors().chain([Path::new("/sibling")]) {
                for suffix in [
                    "",
                    ".",
                    "..",
                    "x",
                    "./x",
                    "x//.",
                    "x/../y",
                    ".cargo/config.toml",
                    "src/./bin/app",
                    "a/b/c/d",
                    "a/b/c/d/e/f",
                    "many////slashes/",
                ] {
                    let path = dir.join(suffix);
                    let found = |&i: &usize| {
                        path.strip_prefix(above[i])
                            .is_ok_and(|name| (1..=3).contains(&name.components().count()))
                    };
                    assert_eq!(
                        short_search_levels(&path, &above)
                            .filter(found)
                            .collect::<Vec<_>>(),
                        (0..above.len()).filter(found).collect::<Vec<_>>(),
                        "{work:?}, {path:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn observed_paths_keep_component_order_and_equal_spellings_stable() {
        let mut names = Vec::new();
        for base in ["", "./", "../", "/", "/checkout/target/", "//alias/a//./"] {
            for dir in ["..", ".", "a", "a-old", "a.", "a_", ".git", "a/../b"] {
                for tail in ["", "/", "/.", "/a", "/a/b", "/z", "/./z", "//z"] {
                    names.push(PathBuf::from(format!("{base}{dir}{tail}")));
                }
            }
        }
        names.push(PathBuf::from(OsStr::from_bytes(b"/a/\xff")));
        let compare = |paths: &[PathBuf]| {
            let mut actual: Vec<_> = paths
                .iter()
                .enumerate()
                .rev()
                .map(|(i, p)| (p, i))
                .collect();
            let mut expected = actual.clone();
            expected.sort_by_key(|(path, _)| *path);
            sort_observations(&mut actual);
            assert_eq!(actual, expected);
        };
        compare(&names);
        compare(&names[..60]);
        names.push(PathBuf::from("x\0y"));
        compare(&names);
    }

    #[test]
    fn only_cargos_own_top_level_compiler_cache_can_switch() {
        let mut record = Manifest::default();
        record.outputs.push(Output {
            root: roots::TARGET,
            path: ".rustc_info.json".into(),
            size: 127,
            digest: [9; 32],
            mode: 0o644,
            encoding: Encoding::Raw,
        });
        assert!(compiler_cache(&record, 0).is_none());
        record.ours.push(0);
        assert_eq!(compiler_cache(&record, 0), record.outputs.first());
        record.outputs[0].path = "nested/.rustc_info.json".into();
        assert!(compiler_cache(&record, 0).is_none());
        record.outputs[0].path = ".rustc_info.json".into();
        record.parts.push(Part {
            reads: vec![0],
            ..Part::default()
        });
        assert!(compiler_cache(&record, 0).is_none());
        record.parts.clear();
        record.outputs.push(Output {
            path: "debug/build/program".into(),
            mode: 0o755,
            ..record.outputs[0].clone()
        });
        record.scripts.push(Script {
            outputs: vec![0],
            program: 1,
            ..Script::default()
        });
        assert!(compiler_cache(&record, 0).is_none());
        record.scripts.clear();
        record.inputs.push(Input {
            root: roots::TARGET,
            path: ".rustc_info.json".into(),
            link: None,
            state: State::Absent,
        });
        assert!(compiler_cache(&record, 0).is_none());
    }

    #[test]
    fn a_tool_can_cross_a_directory_before_a_compiler_lists_it() {
        let tmp = tempfile::tempdir().unwrap();
        let roots = Roots {
            work: Some(roots::Root::at(tmp.path().to_owned())),
            target: Some(roots::Root::at(tmp.path().join("target"))),
        };
        let mut parts = Parts::default();
        let add = |parts: &mut Parts, cargo, listing| {
            let mut command = Manifest::default();
            command.inputs.push(Input {
                root: roots::TARGET,
                path: "debug/build/leaf/tag/out".into(),
                link: None,
                state: State::directory(listing, 0o755),
            });
            if cargo {
                command.outputs.push(Output {
                    root: roots::TARGET,
                    path: "debug/app".into(),
                    digest: [2; 32],
                    size: 1,
                    mode: 0o755,
                    encoding: Encoding::Raw,
                });
            }
            parts.add(
                &command,
                &roots,
                &roots,
                Contributor {
                    child: None,
                    name: if cargo { "rustc" } else { "cc" },
                    cargo,
                    under: if cargo { 0 } else { 1 },
                    window: observe::ToolWindow {
                        before: 1,
                        after: 2,
                    },
                    outside: false,
                    described: false,
                    package: None,
                },
            );
        };
        add(&mut parts, false, None);
        add(&mut parts, true, Some([3; 32]));
        assert!(parts.loose.contains(&0));
        assert_eq!(parts.directory_readers[&0], [0]);
        assert!(parts.other_listings.is_empty());
        // Even the same digest can exclude different outputs.
        add(&mut parts, false, Some([3; 32]));
        assert!(parts.other_listings.contains(&0));
    }

    #[test]
    fn a_rebuilt_directory_needs_one_completed_compiler_and_the_same_listing() {
        let at = (
            roots::TARGET,
            PathBuf::from("inside/release/build/base/tag/out"),
        );
        let child = (at.0, at.1.join("file"));
        let listing = vec![observe::ListedEntry {
            name: "file".into(),
            kind: libc::DT_REG,
        }];
        let digest = observe::listing_digest(listing.clone());
        let mut parent = observe::test_access(1, true);
        parent.kind = Kind::Dir;
        parent.nested_cargo = true;
        parent.by.push(1);
        parent.wrote = 1;
        parent.created = true;
        parent.written = true;
        parent.tried_removal = true;
        parent.made = 2;
        parent.listing = Some(listing.clone());
        let mut parts = Parts::default();
        parts
            .inputs
            .insert(at.clone(), (None, State::directory(Some(digest), 0o755)));
        parts.numbers.insert(at.clone(), 0);
        parts.compiler_reads.insert(0, 5);
        let writer = || RecordedCompiler {
            window: observe::ToolWindow {
                before: 3,
                after: 4,
            },
            examined: vec![],
            wrote: vec![child.clone()],
            names: false,
            selection: false,
            told: Told::default(),
        };
        parts.units.push(writer());
        parts.outputs.insert(
            child.clone(),
            Output {
                root: child.0,
                path: child.1.clone(),
                digest: [1; 32],
                size: 1,
                mode: 0o644,
                encoding: Encoding::Raw,
            },
        );
        let supplied = |p: &Parts, a: &observe::Access, entries: &[observe::ListedEntry]| {
            let writer = p
                .directory_producers()
                .get(at.1.as_path())
                .copied()
                .flatten()?;
            p.nested_listing(&at, a, entries, &digest, writer)
        };
        assert_eq!(
            supplied(&parts, &parent, &listing),
            Some((0, child.clone()))
        );
        let mut other = listing.clone();
        other[0].kind = libc::DT_LNK;
        assert!(supplied(&parts, &parent, &other).is_none());
        other.push(listing[0].clone());
        assert!(supplied(&parts, &parent, &other).is_none());
        parts.compiler_reads.insert(0, 4);
        assert!(supplied(&parts, &parent, &listing).is_none());
        parts.compiler_reads.insert(0, 5);
        parent.made = 4;
        assert!(supplied(&parts, &parent, &listing).is_none());
        parent.made = 2;
        parent.by.push(2);
        assert!(supplied(&parts, &parent, &listing).is_none());
        parent.by.pop();
        parts.loose.insert(0);
        assert!(supplied(&parts, &parent, &listing).is_none());
        parts.loose.clear();
        assert!(supplied(&parts, &parent, &listing).is_some());
        parts.units.push(writer());
        assert!(supplied(&parts, &parent, &listing).is_none());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn the_whole_build_only_borrows_unmarked_script_objects_for_its_own_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let roots = Roots {
            work: Some(roots::Root::at(tmp.path().to_owned())),
            target: Some(roots::Root::at(tmp.path().join("target"))),
        };
        let other = Roots {
            work: None,
            ..roots.clone()
        };
        let mut parts = Parts::default();
        let mut record = Manifest::default();
        for (n, encoding) in [Encoding::Text, Encoding::CargoDep, Encoding::Raw]
            .into_iter()
            .enumerate()
        {
            record.outputs.push(Output {
                root: roots::TARGET,
                path: format!("item{n}").into(),
                size: 2,
                digest: [n as u8; 32],
                mode: 0o644,
                encoding,
            });
        }
        parts.remember_script_objects(&record, &other, &roots);
        assert!(parts.script_objects.is_empty());
        record.pins.push((roots::WORK, tmp.path().to_owned()));
        parts.remember_script_objects(&record, &roots, &roots);
        assert!(parts.script_objects.is_empty());
        record.pins.clear();
        parts.remember_script_objects(&record, &roots, &roots);
        assert_eq!(parts.script_objects, HashSet::from([[2; 32]]));
        assert!(parts.outputs.is_empty());
    }

    #[test]
    fn a_listing_needs_every_name_and_type_from_one_script_before_the_first_compiler() {
        let tmp = tempfile::tempdir().unwrap();
        let roots = Roots {
            work: Some(roots::Root::at(tmp.path().to_owned())),
            target: Some(roots::Root::at(tmp.path().join("target"))),
        };
        let at = (roots::TARGET, PathBuf::from("debug/build/app-1/out/search"));
        let path = roots.join(at.0, &at.1).unwrap();
        fs::create_dir_all(&path).unwrap();
        let mode = observe::file_mode(&fs::metadata(&path).unwrap());
        let names = HashSet::from([OsStr::new("one"), OsStr::new("two")]);
        let listing = |kind| {
            let digest = observe::listing_digest(vec![
                observe::ListedEntry {
                    name: "two".into(),
                    kind,
                },
                observe::ListedEntry {
                    name: "one".into(),
                    kind: libc::DT_REG,
                },
            ]);
            State::directory(Some(digest), mode)
        };
        let mut parts = Parts::default();
        parts
            .inputs
            .insert(at.clone(), (None, listing(libc::DT_REG)));
        parts.numbers.insert(at.clone(), 0);
        parts.compiler_reads.insert(0, 4);
        let mut report = Report::default();
        let mut made = |file: &Path, when, dir| {
            let mut a = observe::test_access(when, false);
            a.by.push(1);
            a.wrote = 1;
            a.created = true;
            a.written = true;
            a.made = when;
            a.exclusive_create = dir;
            report.paths.insert(file.to_owned(), a);
        };
        made(&path, 1, true);
        made(&path.join("one"), 2, false);
        let second = path.join("two");
        made(&second, 3, false);
        let supplied = |parts: &Parts, report: &Report| {
            parts.supplied_listing(&roots, report, &at, &names, Kind::Absent, &HashSet::new())
        };
        assert_eq!(
            supplied(&parts, &report),
            Some((0, mode, (at.0, at.1.join("one"))))
        );
        assert!(
            parts
                .supplied_listing(
                    &roots,
                    &report,
                    &at,
                    &HashSet::from([OsStr::new("one")]),
                    Kind::Absent,
                    &HashSet::new()
                )
                .is_none()
        );
        parts.compiler_reads.insert(0, 3);
        assert!(supplied(&parts, &report).is_none());
        parts.compiler_reads.insert(0, 4);
        parts
            .inputs
            .insert(at.clone(), (None, listing(libc::DT_DIR)));
        assert!(supplied(&parts, &report).is_none());
        parts
            .inputs
            .insert(at.clone(), (None, listing(libc::DT_REG)));
        report.paths.get_mut(&second).unwrap().by.push(2);
        assert!(supplied(&parts, &report).is_none());
        report.paths.get_mut(&second).unwrap().by.pop();
        report.paths.get_mut(&path).unwrap().exclusive_create = false;
        assert!(supplied(&parts, &report).is_none());
    }

    #[test]
    fn a_listed_directory_is_explained_name_by_name() {
        use observe::ToolWindow;

        let tmp = tempfile::tempdir().unwrap();
        let roots = Roots {
            work: Some(roots::Root::at(tmp.path().to_owned())),
            target: Some(roots::Root::at(tmp.path().join("target"))),
        };
        let at = (roots::TARGET, PathBuf::from("debug/build/app/1/out"));
        let path = roots.join(at.0, &at.1).unwrap();
        fs::create_dir_all(path.join("include")).unwrap();
        fs::write(path.join("found.c"), "int main(void) { return 0; }").unwrap();
        let place = |name: &str| (at.0, at.1.join(name));
        let output = |at: &Place| Output {
            root: at.0,
            path: at.1.clone(),
            digest: [1; 32],
            size: 1,
            mode: 0o644,
            encoding: Encoding::Raw,
        };
        let window = |before, after| ToolWindow { before, after };
        let mut parts = Parts::default();
        // The compiler that lists the directory, and what it wrote.
        let program = (roots::TARGET, PathBuf::from("debug/app"));
        parts.outputs.insert(program.clone(), output(&program));
        parts.units.push(RecordedCompiler {
            window: window(10, 12),
            examined: vec![0],
            wrote: vec![program],
            names: false,
            selection: false,
            told: Told::default(),
        });
        parts.numbers.insert(at.clone(), 0);
        parts.directory_readers.insert(0, vec![0]);
        // One object that the script's C compiler wrote three times.
        let check = place("flag_check");
        parts.outputs.insert(check.clone(), output(&check));
        let tool = |under, window| Scripted {
            under,
            numbers: vec![],
            wrote: vec![check.clone()],
            names: false,
            window,
            contributor: 0,
            role: "tool",
        };
        for at in [1, 3, 5] {
            parts.scripted.push(tool(1, window(at, at + 1)));
        }
        // A directory the script made, and a file it wrote there.
        let mut report = Report::default();
        report.programs.push(PathBuf::from("build-script-build"));
        report.programs.push(PathBuf::from("another-build-script"));
        let header = place("include/a.h");
        let made = |report: &mut Report, at: &Place, when| {
            let mut a = observe::test_access(when, false);
            a.by.push(1);
            a.wrote = 1;
            a.created = true;
            a.written = true;
            a.made = when;
            report.paths.insert(roots.join(at.0, &at.1).unwrap(), a);
        };
        made(&mut report, &place("include"), 7);
        made(&mut report, &header, 8);
        let outputs = [check.clone(), header.clone()];
        let mut names = crate::manifest::OutputNames::new();
        for (dir, name) in [
            (at.1.as_path(), "flag_check"),
            (at.1.as_path(), "include"),
            (header.1.parent().unwrap(), "a.h"),
        ] {
            names
                .entry((at.0, dir))
                .or_default()
                .insert(OsStr::new(name));
        }
        // And the source of the flag check, which was there already.
        let found = crate::manifest::OutputNames::from([(
            (at.0, at.1.as_path()),
            HashSet::from([OsStr::new("found.c")]),
        )]);
        let entry = |name: &str, kind| observe::ListedEntry {
            name: name.into(),
            kind,
        };
        let seen = |include| {
            observe::listing_digest(vec![
                entry("flag_check", libc::DT_REG),
                entry("found.c", libc::DT_REG),
                entry("include", include),
            ])
        };
        let explain = |parts: &Parts, report: &Report, digest| {
            parts.listing_dependencies(
                &roots,
                report,
                HashMap::from([(&at, (0, digest))]),
                &names,
                &HashMap::new(),
                &found,
            )
        };
        let listed = explain(&parts, &report, seen(libc::DT_DIR)).unwrap();
        let mut read = listed.dependencies[&0].clone();
        read.sort();
        assert_eq!(read, outputs);
        assert_eq!(
            listed.found[&at],
            observe::listing_digest(vec![entry("found.c", libc::DT_REG)])
        );
        let refused = |parts: &Parts, report: &Report, digest| match explain(parts, report, digest)
        {
            Ok(_) => panic!("explained"),
            Err(why) => why,
        };
        // A directory is no regular file.
        let why = refused(&parts, &report, seen(libc::DT_REG));
        assert!(why.contains("listed other entries"), "{why}");
        // A tool that was still running, and one of another script.
        parts.scripted.push(tool(1, window(9, 10)));
        let why = refused(&parts, &report, seen(libc::DT_DIR));
        assert!(
            why.contains("flag_check: a tool that wrote it had not finished"),
            "{why}"
        );
        parts.scripted.pop();
        parts.scripted.push(tool(2, window(7, 8)));
        let why = refused(&parts, &report, seen(libc::DT_DIR));
        assert!(
            why.contains("flag_check: more than one build script wrote it"),
            "{why}"
        );
        parts.scripted.pop();
        // Another script may have looked into the directory.
        let include = path.join("include");
        report.paths.get_mut(&include).unwrap().by.push(2);
        assert!(explain(&parts, &report, seen(libc::DT_DIR)).is_ok());
        report.paths.get_mut(&include).unwrap().removed = true;
        let why = refused(&parts, &report, seen(libc::DT_DIR));
        assert!(
            why.contains("include/: its build script removed it"),
            "{why}"
        );
        made(&mut report, &place("include"), 7);
        // The file below the directory has to have been there.
        made(&mut report, &header, 10);
        let why = refused(&parts, &report, seen(libc::DT_DIR));
        assert!(why.contains("include/: it was not finished"), "{why}");
        made(&mut report, &header, 8);
        // What the build found, it must not have changed.
        made(&mut report, &place("found.c"), 2);
        let why = refused(&parts, &report, seen(libc::DT_DIR));
        assert!(
            why.contains("found.c: a part of the build") || why.contains("found.c: it was there"),
            "{why}"
        );
        report.paths.remove(&path.join("found.c"));
        // A name nothing accounts for is named.
        fs::write(path.join("stray"), "").unwrap();
        let other = observe::listing_digest(vec![
            entry("flag_check", libc::DT_REG),
            entry("found.c", libc::DT_REG),
            entry("include", libc::DT_DIR),
            entry("stray", libc::DT_REG),
        ]);
        let why = refused(&parts, &report, other);
        assert!(
            why.contains("listed other entries") && why.contains("stray is there"),
            "{why}"
        );
        assert!(explain(&parts, &report, seen(libc::DT_DIR)).is_ok());
    }

    #[test]
    fn only_a_completed_script_hit_supplies_a_probed_file_to_a_cargo_compiler() {
        use observe::ToolWindow;

        let tmp = tempfile::tempdir().unwrap();
        let roots = Roots {
            work: Some(roots::Root::at(tmp.path().to_owned())),
            target: Some(roots::Root::at(tmp.path().join("target"))),
        };
        let at = (
            roots::TARGET,
            PathBuf::from("debug/build/leaf-42/out/generated.rs"),
        );
        let input = |state, link| Input {
            root: at.0,
            path: at.1.clone(),
            state,
            link,
        };
        let output = Output {
            root: at.0,
            path: at.1.clone(),
            size: 1,
            digest: [1; 32],
            mode: 0o644,
            encoding: Encoding::Raw,
        };
        let mut hit = Manifest::default();
        hit.inputs.push(input(State::RequiresAbsence, None));
        hit.outputs.push(output.clone());
        hit.outputs[0].require_single_link();
        let exact = State::File([1; 32], 0o644, 1);
        let joined = |script: &Manifest, before, state, link: Option<Vec<u8>>| {
            let mut parts = Parts::default();
            parts.add(
                script,
                &roots,
                &roots,
                Contributor {
                    child: None,
                    name: "script",
                    cargo: false,
                    under: 1,
                    window: ToolWindow {
                        before: 1,
                        after: 4,
                    },
                    outside: false,
                    described: false,
                    package: None,
                },
            );
            let mut unit = Manifest::default();
            unit.inputs.push(input(state, link));
            unit.outputs.push(Output {
                path: "debug/deps/libleaf.rlib".into(),
                ..output.clone()
            });
            parts.add(
                &unit,
                &roots,
                &roots,
                Contributor {
                    child: None,
                    name: "rustc",
                    cargo: true,
                    under: 0,
                    window: ToolWindow { before, after: 0 },
                    outside: false,
                    described: false,
                    package: None,
                },
            );
            parts
        };
        let mut supplied = joined(&hit, 5, exact.clone(), None);
        assert!(supplied.differing.is_empty());
        assert_eq!(supplied.inputs[&at].1, State::RequiresAbsence);
        assert!(supplied.conditional_outputs.contains(&at));
        assert_eq!(supplied.units[0].examined, vec![supplied.numbers[&at]]);
        let mut earlier = Manifest::default();
        earlier.inputs.push(input(exact.clone(), None));
        earlier.outputs.push(Output {
            path: "debug/deps/other.rlib".into(),
            ..output.clone()
        });
        // A late recorder can describe a compiler that started earlier
        // than the first one recorded. Keep the earliest boundary.
        for before in [3, 10, 0] {
            supplied.add(
                &earlier,
                &roots,
                &roots,
                Contributor {
                    child: None,
                    name: "rustc",
                    cargo: true,
                    under: 0,
                    window: ToolWindow { before, after: 0 },
                    outside: false,
                    described: false,
                    package: None,
                },
            );
            assert_eq!(
                supplied.compiler_reads[&supplied.numbers[&at]],
                before.min(3)
            );
        }
        let mut tool = hit.clone();
        tool.outputs[0] = output.clone();
        for mismatch in [
            joined(&hit, 0, exact.clone(), None),
            joined(&hit, 4, exact.clone(), None),
            joined(&hit, 5, State::File([2; 32], 0o644, 1), None),
            joined(&hit, 5, State::File([1; 32], 0o600, 1), None),
            joined(&hit, 5, State::File([1; 32], 0o644, 2), None),
            joined(&hit, 5, exact.clone(), Some(b"alias".to_vec())),
            joined(&tool, 5, exact.clone(), None),
        ] {
            assert!(mismatch.differing.contains_key(&at));
        }
        supplied.add(
            &hit,
            &roots,
            &roots,
            Contributor {
                child: None,
                name: "script",
                cargo: false,
                under: 2,
                window: ToolWindow {
                    before: 8,
                    after: 9,
                },
                outside: false,
                described: false,
                package: None,
            },
        );
        assert!(supplied.differing.contains_key(&at));

        // A script hit may replace a real file, too. Its original
        // input and the compiler's edge to the new output must coexist.
        let original = State::File([3; 32], 0o600, 1);
        hit.inputs[0].state = original.clone();
        let path = roots.join(at.0, &at.1).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"y").unwrap();
        fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
        let report = Report::default();
        let supplied = joined(&hit, 5, exact.clone(), None);
        let number = supplied.numbers[&at];
        assert_eq!(supplied.inputs[&at], (None, original.clone()));
        assert_eq!(supplied.units[0].examined, [number]);
        assert_eq!(supplied.scripted[0].numbers, [number]);
        assert_eq!(supplied.compiler_reads[&number], 5);
        assert!(supplied.differing.is_empty());
        assert_eq!(supplied.restored_files(&roots, &report).unwrap().len(), 1);

        let mut marked = hit.clone();
        marked.outputs[0].encoding = Encoding::Text;
        let mut alias = hit.clone();
        alias.inputs[0].link = Some(b"alias".to_vec());
        let mut links = hit.clone();
        links.inputs[0].state = State::File([3; 32], 0o600, 2);
        let mut unguarded = hit.clone();
        unguarded.outputs[0] = output.clone();
        for mismatch in [
            joined(&hit, 0, exact.clone(), None),
            joined(&hit, 3, exact.clone(), None),
            joined(&hit, 4, exact.clone(), None),
            joined(&hit, 5, original, None),
            joined(&hit, 5, State::File([2; 32], 0o644, 1), None),
            joined(&hit, 5, State::File([1; 32], 0o600, 1), None),
            joined(&hit, 5, State::File([1; 32], 0o644, 2), None),
            joined(&hit, 5, exact.clone(), Some(b"alias".to_vec())),
            joined(&marked, 5, exact.clone(), None),
            joined(&alias, 5, exact.clone(), None),
            joined(&links, 5, exact.clone(), None),
            joined(&unguarded, 5, exact.clone(), None),
        ] {
            assert!(mismatch.differing.contains_key(&at));
        }

        // The old input can already have been merged by a compiler
        // before we see the script. Equal bytes do not prove order.
        let mut late = Parts::default();
        earlier.inputs[0] = hit.inputs[0].clone();
        late.add(
            &earlier,
            &roots,
            &roots,
            Contributor {
                child: None,
                name: "rustc",
                cargo: true,
                under: 0,
                window: ToolWindow {
                    before: 2,
                    after: 3,
                },
                outside: false,
                described: false,
                package: None,
            },
        );
        late.add(
            &hit,
            &roots,
            &roots,
            Contributor {
                child: None,
                name: "script",
                cargo: false,
                under: 1,
                window: ToolWindow {
                    before: 1,
                    after: 4,
                },
                outside: false,
                described: false,
                package: None,
            },
        );
        assert!(late.differing.is_empty());
        assert!(late.restored_files(&roots, &report).is_err());

        // Even an identical second writer invalidates the proof.
        let tool = ChildReads {
            role: "tool",
            live: None,
        };
        for (name, cargo, under, child) in [
            ("script", false, 2, None),
            ("tool", false, 1, Some(&tool)),
            ("rustc", true, 0, None),
        ] {
            let mut parts = joined(&hit, 5, exact.clone(), None);
            let mut second = Manifest::default();
            second.outputs.push(hit.outputs[0].clone());
            parts.add(
                &second,
                &roots,
                &roots,
                Contributor {
                    child,
                    name,
                    cargo,
                    under,
                    window: ToolWindow {
                        before: 6,
                        after: 7,
                    },
                    outside: false,
                    described: false,
                    package: None,
                },
            );
            assert!(parts.differing.contains_key(&at));
            assert!(parts.restored_files(&roots, &report).is_err());
        }
    }

    #[test]
    fn restored_script_replacements_require_the_staged_bytes_mode_and_single_link() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("libstub.a");
        let other = tmp.path().join("other");
        fs::write(&path, b"abc").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let digest = *blake3::hash(b"abc").as_bytes();
        let mut out = Output {
            root: roots::TARGET,
            path: "debug/build/a/out/libstub.a".into(),
            digest,
            size: 3,
            mode: 0o644,
            encoding: Encoding::Raw,
        };
        out.require_single_link();
        let stamp = restored_file_stamp(&path, &out).unwrap();
        assert!(replacement_matches(&out, &digest, 0o644));
        assert!(!replacement_matches(&out, &digest, 0o600));
        fs::write(&other, b"def").unwrap();
        fs::set_permissions(&other, fs::Permissions::from_mode(0o644)).unwrap();
        fs::rename(&other, &path).unwrap();
        assert_ne!(restored_file_stamp(&path, &out), Some(stamp));
        out.digest = *blake3::hash(&fs::read(&path).unwrap()).as_bytes();
        assert!(!replacement_matches(&out, &digest, 0o644));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(restored_file_stamp(&path, &out).is_none());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        fs::hard_link(&path, &other).unwrap();
        assert!(restored_file_stamp(&path, &out).is_none());
        fs::remove_file(&path).unwrap();
        symlink(&other, &path).unwrap();
        assert!(restored_file_stamp(&path, &out).is_none());
    }

    #[test]
    fn nested_input_diagnostics_tell_identity_from_window_order() {
        use observe::ToolWindow;
        let window = ToolWindow {
            before: 3,
            after: 8,
        };
        let child = ChildReads {
            role: "tool",
            live: Some(vec![(2, "probe"), (4, "read")]),
        };
        let read = FirstRead {
            read: ChildRead::at(Some(&child), window, 2),
            under: 1,
            contributor: 3,
        };
        let mut writer = Scripted {
            window,
            under: 1,
            contributor: 3,
            role: "tool",
            numbers: Vec::new(),
            wrote: Vec::new(),
            names: false,
        };
        let detail = |w: &Scripted| read.refusal(w, &State::RequiresAbsence, true, true, true);
        assert_eq!(
            detail(&writer),
            "(reader=tool access=probe read_window=3..8 writer=tool write_window=3..8 relation=same_child order=within state=required_absence missing=1 conditional=1 differing=1)"
        );
        writer.contributor += 1;
        assert!(detail(&writer).contains("relation=other_child order=overlap"));
        writer.under += 1;
        writer.window = ToolWindow {
            before: 8,
            after: 13,
        };
        assert!(detail(&writer).contains("relation=other_script order=overlap"));
        writer.window.before = 9;
        assert!(detail(&writer).contains("order=prior"));
        writer.window.after = 0;
        assert!(detail(&writer).contains("order=unknown"));
        assert_eq!(child.kind(4), "read");
        assert_eq!(child.kind(3), "unknown");
        assert_eq!(ChildRead::at(None, window, 0).kind, "cached");
    }

    #[test]
    fn only_a_finished_tool_of_the_same_script_can_supply_a_replacement_probe() {
        use observe::ToolWindow;

        let tmp = tempfile::tempdir().unwrap();
        let roots = Roots {
            work: Some(roots::Root::at(tmp.path().to_owned())),
            target: Some(roots::Root::at(tmp.path().join("target"))),
        };
        let at = (
            roots::TARGET,
            PathBuf::from("debug/build/a-42/out/flag_check"),
        );
        let file = State::File([1; 32], 0o644, 1);
        let build = |second, before, state, link: Option<Vec<u8>>, initial| {
            let mut parts = Parts::default();
            let mut record = Manifest::default();
            record.outputs.push(Output {
                root: at.0,
                path: at.1.clone(),
                size: 1,
                digest: [1; 32],
                mode: 0o644,
                encoding: Encoding::Raw,
            });
            let input = |state, link| Input {
                root: at.0,
                path: at.1.clone(),
                state,
                link,
            };
            if initial {
                record.inputs.push(input(State::RequiresAbsence, None));
            }
            parts.add(
                &record,
                &roots,
                &roots,
                Contributor {
                    child: None,
                    name: "script",
                    cargo: false,
                    under: 1,
                    window: ToolWindow {
                        before: 1,
                        after: 4,
                    },
                    outside: false,
                    described: false,
                    package: None,
                },
            );
            record.inputs = vec![input(state, link)];
            record.outputs[0].digest = [2; 32];
            parts.add(
                &record,
                &roots,
                &roots,
                Contributor {
                    child: None,
                    name: "script",
                    cargo: false,
                    under: second,
                    window: ToolWindow { before, after: 8 },
                    outside: false,
                    described: false,
                    package: None,
                },
            );
            parts
        };
        let supplied = build(1, 5, file.clone(), None, false);
        assert!(supplied.inputs.is_empty());
        assert!(supplied.conditional_outputs.is_empty());
        let guarded = build(1, 5, file.clone(), None, true);
        assert_eq!(guarded.inputs[&at].1, State::RequiresAbsence);
        assert!(guarded.conditional_outputs.contains(&at));
        assert!(guarded.differing.is_empty());
        for unproven in [
            build(2, 5, file.clone(), None, false),
            build(1, 4, file.clone(), None, false),
            build(1, 5, file, Some(b"link".to_vec()), false),
            build(1, 5, State::File([2; 32], 0o644, 1), None, false),
            build(1, 5, State::File([1; 32], 0o600, 1), None, false),
            build(1, 5, State::File([1; 32], 0o644, 2), None, false),
            build(1, 5, State::Update([1; 32], 0o644, 1), None, false),
        ] {
            assert!(unproven.inputs.contains_key(&at));
            assert!(unproven.conditional_outputs.contains(&at));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn staging_linked_units_limits_both_file_count_and_bytes() {
        let file = |size| Output {
            root: roots::TARGET,
            path: "foo.rlib".into(),
            digest: [0; 32],
            size,
            mode: 0o644,
            encoding: Encoding::Raw,
        };
        assert!(small_linked_unit(&vec![file(256 << 10); 32]));
        assert!(!small_linked_unit(&vec![file(0); 33]));
        assert!(!small_linked_unit(&[file(8 << 20), file(1)]));
        assert!(!small_linked_unit(&[file(1), file(u64::MAX)]));
    }

    #[test]
    fn dep_info_changes_only_written_rule_heads() -> Result<()> {
        let from = Path::new("/cache here/mnt/target/out");
        let to = Path::new("requested/out");
        let name = OsStr::new("unit.d");
        let original = b"/cache here/mnt/target/out/unit.d: src/a\\ b.rs /cache here/mnt/target/out/a\n\n/cache here/mnt/target/out/libunit.rlib: src/a\\ b.rs\n\n/cache here/mnt/target/out/a:\nsrc/a\\ b.rs:\n\n# env-dep:FILE=/cache here/mnt/target/out/unit.d\n";
        let result = dep_output_names(original, name, from, to, true, |p| {
            p == name || p == "libunit.rlib"
        })?
        .unwrap();
        assert_eq!(result, b"requested/out/unit.d: src/a\\ b.rs /cache here/mnt/target/out/a\n\nrequested/out/libunit.rlib: src/a\\ b.rs\n\n/cache here/mnt/target/out/a:\nsrc/a\\ b.rs:\n\n# env-dep:FILE=/cache here/mnt/target/out/unit.d\n");
        assert!(dep_output_names(original, name, from, to, true, |_| false)?.is_none());
        assert!(
            dep_output_names(original, OsStr::new("different.d"), from, to, true, |_| {
                true
            })?
            .is_none()
        );
        let sibling = b"/cache here/mnt/target/out/unit.d: file\n\n/cache here/mnt/target/out/../another: file\n";
        assert_eq!(
            dep_output_names(sibling, name, from, to, true, |_| true)?.unwrap(),
            b"requested/out/unit.d: file\n\n/cache here/mnt/target/out/../another: file\n"
        );
        Ok(())
    }

    #[test]
    fn dep_info_for_a_failed_run_requires_the_same_prerequisites() -> Result<()> {
        let from = Path::new("/alias");
        let to = Path::new("out");
        let name = OsStr::new("toy.d");
        let input = b"/alias/toy.d: /alias/source.rs\n\n/alias/toy: /alias/source.rs\n\n/alias/unrelated: other\n\n/alias/source.rs:\n\n# env-dep:FILE=/alias/toy\n";
        let wrote = |p: &OsStr| p == name;
        assert_eq!(
            dep_output_names(input, name, from, to, false, wrote)?.unwrap(),
            b"out/toy.d: /alias/source.rs\n\nout/toy: /alias/source.rs\n\n/alias/unrelated: other\n\n/alias/source.rs:\n\n# env-dep:FILE=/alias/toy\n"
        );
        assert!(dep_output_names(input, name, from, to, false, |_| false)?.is_none());
        assert!(
            dep_output_names(input, name, from, to, true, wrote)?
                .unwrap()
                .starts_with(b"out/toy.d: /alias/source.rs\n\n/alias/toy: ")
        );
        Ok(())
    }

    #[test]
    fn dep_info_short_writes_restore_the_rules_and_timestamp() -> Result<()> {
        use std::os::unix::fs::FileExt;
        let original = b"/from/unit.d: src/lib.rs\n";
        let time = std::time::UNIX_EPOCH + Duration::from_secs(42);
        let mut file = tempfile::tempfile()?;
        file.write_all_at(original, 0)?;
        for written in [1, original.len() + 1] {
            file.write_all_at(&vec![b'a'; written], 0)?;
            assert!(finish_dep_write(&file, original, written + 1, written, time).is_err());
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            assert_eq!(bytes, original);
            assert_eq!(file.metadata()?.modified()?, time);
            std::io::Seek::rewind(&mut file)?;
        }
        Ok(())
    }

    #[test]
    fn dep_info_replacement_checks_links_and_keeps_the_original_time() -> Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("target");
        let out = target.join("debug");
        fs::create_dir_all(&out)?;
        let original = b"/from/unit.d: file\n\nfile:\n";
        let other = dir.path().join("unit.d");
        fs::write(&other, original)?;
        let path = out.join("unit.d");
        let fix = |file: &Path| {
            name_dep_file(
                &target,
                file,
                Path::new("/from"),
                Path::new("out"),
                true,
                None,
                |_| true,
            )
        };
        symlink(&other, &path)?;
        assert!(fix(&path).is_err());
        fs::remove_file(&path)?;
        fs::hard_link(&other, &path)?;
        assert!(fix(&path).is_err());
        fs::remove_file(&path)?;
        symlink(dir.path(), target.join("alias"))?;
        assert!(fix(&target.join("alias/unit.d")).is_err());
        assert_eq!(fs::read(&other)?, original);
        fs::write(&path, original)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640))?;
        fs::File::open(&path)?.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(42))?;
        let time = fs::metadata(&path)?.modified()?;
        fix(&path)?;
        assert_eq!(fs::read(&path)?, b"out/unit.d: file\n\nfile:\n");
        let meta = fs::metadata(&path)?;
        assert_eq!(meta.modified()?, time);
        assert_eq!(observe::file_mode(&meta), 0o640);
        Ok(())
    }

    #[test]
    fn dep_info_reads_bounded_comments_across_buffers_and_refuses_truncation() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("unit.d");
        let mut contents = vec![b'x'; (64 << 10) - 6];
        contents.extend_from_slice(b"\n# env-dep:A\\r\\n\\\\B=value\\ntext\n# env-dep:ABSENT");
        fs::write(&path, &contents).unwrap();
        assert_eq!(
            env_deps(&path).unwrap(),
            [b"A\r\n\\B".to_vec(), b"ABSENT".to_vec()]
        );

        for bad in [b"# env-dep:UNKNOWN\\z".as_slice(), b"# env-dep:END\\"] {
            fs::write(&path, bad).unwrap();
            assert!(env_deps(&path).is_err());
        }
        let mut huge = b"# env-dep:KEY=".to_vec();
        huge.resize(256 << 10, b'v');
        huge.extend_from_slice(b"\n# env-dep:LATER\n");
        fs::write(&path, &huge).unwrap();
        assert!(env_deps(&path).is_err());
        fs::File::create(&path)
            .unwrap()
            .set_len((64 << 20) + 1)
            .unwrap();
        assert!(env_deps(&path).is_err());
        assert!(env_deps(tmp.path()).is_err());
    }

    #[test]
    fn concurrent_eviction_reuses_only_missing_slots_and_checks_the_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::at(tmp.path().join("cache")).unwrap();
        let roots = Roots::default();
        let mut outputs = Vec::new();
        let mut staged = Vec::new();
        for (i, body) in ["kept", "first", "second", "first"].into_iter().enumerate() {
            let path = tmp.path().join(i.to_string());
            fs::write(&path, body).unwrap();
            let file = store.stage(&path, &roots).unwrap();
            outputs.push(Output {
                root: roots::ABSOLUTE,
                path,
                digest: file.digest,
                mode: file.mode,
                size: file.size,
                encoding: file.encoding,
            });
            staged.push(file);
        }
        let missing = [outputs[2].digest, outputs[1].digest];
        // One borrowed object has no staged slot. Two slots share
        // another digest. A private copy of the kept object stays put.
        staged.remove(2);
        Staged::discard_state_temps(&mut staged[1..]);
        fs::remove_file(&outputs[3].path).unwrap();
        assert!(restage_evicted(
            &mut store,
            &roots,
            &outputs,
            &missing,
            &mut staged
        ));
        assert_eq!(staged.len(), 4);
        assert!(staged[0].has_temp() && staged[1].has_temp() && staged[3].has_temp());
        assert!(!staged[2].has_temp());
        assert_eq!(staged[3].digest, missing[0]);
        assert_eq!(staged[1].digest, missing[1]);

        assert!(eviction_sources(&outputs[..2], &missing, &staged).is_none());
        let encoding = outputs[2].encoding;
        outputs[2].encoding = Encoding::CargoDep;
        assert!(!restage_evicted(
            &mut store,
            &roots,
            &outputs,
            &missing[..1],
            &mut staged
        ));
        outputs[2].encoding = encoding;
        fs::write(&outputs[2].path, "edited").unwrap();
        assert!(!restage_evicted(
            &mut store,
            &roots,
            &outputs,
            &missing[..1],
            &mut staged
        ));
    }

    #[test]
    fn large_evictions_recover_each_digest_once_in_output_order() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::at(tmp.path().join("cache")).unwrap();
        let roots = Roots::default();
        let mut outputs = Vec::new();
        let mut staged = Vec::new();
        for n in 0..128_u32 {
            let path = tmp.path().join(n.to_string());
            fs::write(&path, n.to_be_bytes()).unwrap();
            let file = store.stage(&path, &roots).unwrap();
            outputs.push(Output {
                root: roots::ABSOLUTE,
                path,
                digest: file.digest,
                mode: file.mode,
                size: file.size,
                encoding: file.encoding,
            });
            staged.push(file);
        }
        Staged::discard_state_temps(&mut staged);
        staged.reverse();
        // Repeated outputs, reverse request order and one borrowed file.
        let missing: Vec<_> = outputs.iter().rev().step_by(2).map(|o| o.digest).collect();
        staged.remove(0);
        let mut duplicate = outputs[1].clone();
        duplicate.path = tmp.path().join("duplicate");
        outputs.push(duplicate);
        assert!(eviction_sources(&outputs[..127], &missing, &staged).is_none());
        let sources = eviction_sources(&outputs, &missing, &staged).unwrap();
        assert_eq!(sources.len(), missing.len());
        assert_eq!(sources[0].0.path, outputs[1].path);
        assert_eq!(sources.last().unwrap().1, None);
        assert!(restage_evicted(
            &mut store,
            &roots,
            &outputs,
            &missing,
            &mut staged
        ));
        assert_eq!(staged.len(), 128);
        assert_eq!(staged.last().unwrap().digest, outputs[127].digest);
        for file in &staged {
            assert_eq!(file.has_temp(), missing.contains(&file.digest));
        }
    }

    #[test]
    fn probe_keys_follow_the_callers_working_directory_and_path() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let mut req = Request::current(OsStr::new("local-driver"), &[]).unwrap();
        req.cwd = tmp.path().to_path_buf();
        for dir in ["a", "b"] {
            fs::create_dir(req.cwd.join(dir)).unwrap();
            let file = req.cwd.join(dir).join("local-driver");
            fs::write(&file, "#!/bin/sh\nexit 0\n").unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let key = |r: &Request, name: &str| probe_key(r, "held", &[OsStr::new(name)], b"");
        req.env.insert("PATH".into(), "a:b".into());
        let first = key(&req, "local-driver").unwrap();
        let direct = key(&req, "./a/local-driver").unwrap();
        req.env.insert("PATH".into(), "b:a".into());
        assert_ne!(first, key(&req, "local-driver").unwrap());
        assert_eq!(direct, key(&req, "./a/local-driver").unwrap());
        req.cwd.push("a");
        assert!(key(&req, "./a/local-driver").is_none());
        assert!(key(&req, "local-driver").is_none());
    }

    #[test]
    fn clippy_distinguishes_primary_packages_from_dependencies() {
        let mut req = Request::current(OsStr::new("clippy-driver"), &[]).unwrap();
        let marker = OsStr::new("CARGO_PRIMARY_PACKAGE");
        req.env.remove(marker);
        let mut job = Job::unit(req, None);
        let dependency = job.recipe();
        job.request.env.insert(marker.to_owned(), "1".into());
        assert_ne!(job.recipe(), dependency);
        job.request.program = "rustc".into();
        let plain = job.recipe();
        job.request.env.remove(marker);
        assert_eq!(job.recipe(), plain);
    }

    #[test]
    fn compiler_mark_probes_reap_both_children_on_failure() {
        for failure in ["prepare", "spawn", "first", "second", "neither"] {
            let root = tempfile::tempdir().unwrap();
            let result = run_mark_probes(root.path(), |dir, other| {
                if other && failure == "prepare" {
                    return None;
                }
                if other && failure == "spawn" {
                    return Some(Command::new(dir.join("no-such-compiler")));
                }
                let mut cmd = Command::new("sh");
                let fail = failure == if other { "second" } else { "first" };
                cmd.current_dir(dir).args([
                    "-c",
                    "echo $$ > pid; exit \"$1\"",
                    "probe",
                    if fail { "1" } else { "0" },
                ]);
                Some(cmd)
            });
            assert_eq!(result.is_some(), failure == "neither");
            for name in ["same", "other"] {
                let path = root.path().join(name).join("pid");
                if failure == "prepare" || (failure == "spawn" && name == "other") {
                    assert!(!path.exists());
                    continue;
                }
                let pid = fs::read_to_string(path).unwrap().trim().parse().unwrap();
                // This exact child must already have been waited for, even
                // when it finished too quickly to see it still running.
                let rc = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
                assert_eq!(rc, -1, "{failure}, {name}");
                assert_eq!(
                    io::Error::last_os_error().raw_os_error(),
                    Some(libc::ECHILD)
                );
            }
        }
    }

    #[test]
    fn compiler_mark_cache_requires_the_exact_rustc_header_length() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open_at(root.path().join("cache")).unwrap();
        let mark = *b"12345678";
        let header = b"RSIC\x01\x00\x03abc";
        write_options_mark_cache(&store, "valid", header, &mark);
        assert_eq!(
            read_options_mark_cache(&store, "valid"),
            Some((header.to_vec(), mark))
        );
        for len in [2, 4] {
            let mut broken = *header;
            broken[6] = len;
            write_options_mark_cache(&store, "broken", &broken, &mark);
            assert!(read_options_mark_cache(&store, "broken").is_none());
        }
    }

    #[test]
    fn state_renewal_only_yields_for_a_bounded_interval() {
        assert!(!renewal_may_wait(0, 0));
        assert!(!renewal_may_wait(60, 0));
        assert!(!renewal_may_wait(29, 30));
        assert!(renewal_may_wait(30, 30));
        assert!(renewal_may_wait(59, 30));
        assert!(!renewal_may_wait(60, 30));
        assert!(renewal_may_wait(3600 + KEEP_FOR - 1, 3600));
        assert!(!renewal_may_wait(3600 + KEEP_FOR, 3600));
        assert!(renewal_may_wait(u64::MAX, u64::MAX));

        let root = tempfile::tempdir().unwrap();
        let mut store = Store::at(root.path().join("cache")).unwrap();
        assert!(!defer_renewal(&mut store, "a"));
        let lease = crate::ofd_lock::OfdLock::lock(&store.dir, "index-writer", 0).unwrap();
        assert!(defer_renewal(&mut store, "a"));
        drop(lease);
        assert!(!defer_renewal(&mut store, "a"));
    }

    #[test]
    fn only_one_checkout_prepares_the_same_retained_session() {
        let root = tempfile::tempdir().unwrap();
        let record = Manifest::default();
        let claim = |key, lasts| state_publisher(root.path(), &[key; 32], &record, lasts);
        let publisher = claim(1, KEEP_FOR).unwrap().unwrap();
        let busy = claim(1, KEEP_FOR).err().unwrap();
        assert!(busy.to_string().contains("another publisher"));
        assert!(claim(2, KEEP_FOR).unwrap().is_some());
        assert!(claim(1, 0).unwrap().is_none());
        drop(publisher);
        assert!(claim(1, KEEP_FOR).unwrap().is_some());
    }

    #[test]
    fn generated_file_recheck_is_scoped_to_the_observed_profile_and_unit() {
        let id = "0123456789abcdef";

        for profile in ["debug", "aarch64-unknown-linux-gnu/release"] {
            for (unit, fingerprint) in [
                (
                    format!("foo-bar-{id}"),
                    format!(".fingerprint/foo-bar-{id}"),
                ),
                (
                    format!("foo-bar/{id}"),
                    format!("build/foo-bar/{id}/fingerprint"),
                ),
            ] {
                let rel = format!("{profile}/build/{unit}/out/sub/file");
                assert_eq!(
                    script_run_dir(Path::new(&rel)),
                    Some(PathBuf::from(format!("{profile}/{fingerprint}")))
                );
            }
        }
        for rel in [
            "",
            "debug/build/pkg/out/file",
            "debug/build/pkg/0123456789abcdef/out",
            "/debug/build/pkg-0123456789abcdef/out/file",
            "debug/build/pkg-0123456789abcdef/out/../file",
            "debug/inner/target/debug/build/pkg-0123456789abcdef/out/file",
        ] {
            assert_eq!(script_run_dir(Path::new(rel)), None, "{rel}");
        }
    }

    #[test]
    fn a_declined_unit_must_replace_the_entire_group_and_leave_a_debug_file() {
        let scratch = tempfile::tempdir().unwrap();
        let target = scratch.path();
        let roots = Roots {
            target: crate::roots::Root::new(target),
            work: None,
        };
        let at = |name: &str| (roots::TARGET, PathBuf::from(name));
        let primary = at("libleaf.rlib");
        let meta = at("libleaf.rmeta");
        let old = at("leaf.x.1111111.rcgu.dwo");
        let new = at("leaf.y.2222222.rcgu.dwo");
        let mut base = Manifest::default();
        for (root, path) in [&primary, &meta, &old] {
            base.outputs.push(Output {
                path: path.to_owned(),
                root: *root,
                mode: 0o644,
                size: 1,
                encoding: Encoding::Raw,
                digest: [1; 32],
            });
        }
        base.parts.push(Part {
            outputs: vec![0, 1, 2],
            ..Part::default()
        });
        let mut parts = Parts::default();
        let one = |more: &Place| vec![primary.clone(), meta.clone(), more.clone()];
        parts.declined_units = vec![vec![primary.clone(), new.clone()], vec![meta.clone()]];
        assert!(parts.replacements_for(&base).is_empty());
        parts.declined_units = vec![vec![primary.clone(), new.clone()], one(&new)];
        assert!(parts.replacements_for(&base).is_empty());
        parts.declined_units.reverse();
        assert!(parts.replacements_for(&base).is_empty());
        for side in [
            "other.y.2222222.rcgu.dwo",
            "other/leaf.y.2222222.rcgu.dwo",
            "leaf.dwo",
        ] {
            parts.declined_units = vec![one(&at(side))];
            assert!(parts.replacements_for(&base).is_empty());
        }
        for present in [&primary, &meta] {
            fs::write(target.join(&present.1), b"x").unwrap();
        }
        parts.declined_units = vec![one(&new)];
        parts.verify_declined_outputs(&roots, false);
        assert!(parts.replacements_for(&base).is_empty());
        fs::write(target.join(&new.1), b"x").unwrap();
        parts.declined_units = vec![one(&new)];
        parts.verify_declined_outputs(&roots, false);
        assert_eq!(parts.replacements_for(&base), HashSet::from([2]));
        parts.verify_declined_outputs(&roots, true);
        assert!(parts.replacements_for(&base).is_empty());
        parts.declined_units = vec![one(&new)];
        fs::remove_file(target.join(&primary.1)).unwrap();
        parts.verify_declined_outputs(&roots, false);
        assert!(parts.replacements_for(&base).is_empty());
        parts.declined_units = vec![one(&new)];
        std::os::unix::fs::symlink(&meta.1, target.join(&primary.1)).unwrap();
        parts.verify_declined_outputs(&roots, false);
        assert!(parts.replacements_for(&base).is_empty());
    }

    #[test]
    fn a_live_replacement_must_be_the_scripts_own_input() {
        let input = Input {
            root: roots::TARGET,
            path: "debug/build/native/123456789abcdef0/out/old.a".into(),
            link: None,
            state: State::File([0; 32], 0o644, 1),
        };
        let mut m = Manifest {
            inputs: vec![input],
            scripts: vec![Script {
                program: 0,
                inputs: vec![0],
                outputs: vec![],
                started: Vec::new(),
            }],
            ..Manifest::default()
        };
        assert_eq!(script_readers(&m)[0], 1);
        m.asked.push(0);
        assert_eq!(script_readers(&m)[0], 0);
        m.asked.clear();
        m.parts.push(Part {
            selection: false,
            inputs: vec![0],
            reads: vec![],
            outputs: vec![],
        });
        assert_eq!(script_readers(&m)[0], 0);
        m.parts.clear();
        m.scripts.push(Script {
            program: 1,
            inputs: vec![0],
            outputs: vec![],
            started: Vec::new(),
        });
        assert_eq!(script_readers(&m)[0], 2);
    }

    #[test]
    fn script_directory_checks_are_bounded_and_reject_links() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().canonicalize().unwrap();
        let name = path.join("one");
        fs::write(&name, "1").unwrap();
        let mut checks = DirectoryChecks {
            directories: 2,
            entries: 1,
        };
        let (expected, _) = checks.witness(&path).unwrap();
        assert!(checks.witness(&path).is_none());
        assert_eq!((checks.directories, checks.entries), (0, 0));
        assert!(checks.witness(&path).is_none());
        let m = Manifest {
            inputs: vec![Input {
                root: roots::ABSOLUTE,
                path: path.clone(),
                link: None,
                state: State::CreatedDirectory(expected),
            }],
            ..Manifest::default()
        };
        let decoded = Manifest::decode(&m.encode().unwrap()).unwrap();
        assert_eq!(decoded.inputs, m.inputs);
        let other = path.join("two");
        fs::rename(&name, &other).unwrap();
        let mut checks = DirectoryChecks::new();
        assert_ne!(checks.witness(&path).unwrap().0, expected);
        std::os::unix::fs::symlink(&other, &name).unwrap();
        assert!(checks.witness(&path).is_none());
        assert!(checks.witness(&name).is_none());
    }

    #[test]
    fn a_fresh_selection_needs_one_observed_run_per_script() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path();
        for (out, transcript) in [
            (
                "debug/build/pkg-0123456789abcdef/out/file",
                "debug/build/pkg-0123456789abcdef/output",
            ),
            (
                "debug/build/pkg/0123456789abcdef/out/file",
                "debug/build/pkg/0123456789abcdef/run/stdout",
            ),
        ] {
            let product = Path::new(out);
            let marker = script_run_dir(product)
                .unwrap()
                .join("run-build-script-build-script-custom");
            let stdout = Path::new(transcript);
            assert_eq!(script_stdout(&marker).as_deref(), Some(stdout));
            let program = Path::new("debug/build/script");
            let mut outputs: Vec<_> = [product, &marker, stdout, program]
                .into_iter()
                .map(|path| Output {
                    root: roots::TARGET,
                    path: path.to_owned(),
                    digest: *blake3::hash(path.as_os_str().as_bytes()).as_bytes(),
                    size: 16,
                    mode: if path == program { 0o755 } else { 0o644 },
                    encoding: Encoding::Raw,
                })
                .collect();
            outputs.sort();
            let at = |p: &Path| outputs.iter().position(|o| o.path == p).unwrap() as u32;
            let mut base = Manifest {
                scripts: vec![Script {
                    program: at(program),
                    inputs: vec![],
                    outputs: vec![at(product)],
                    started: vec![],
                }],
                parts: vec![Part {
                    outputs: vec![at(program)],
                    ..Part::default()
                }],
                ours: vec![at(&marker), at(stdout)],
                outputs,
                ..Manifest::default()
            };
            base.ours.sort_unstable();
            let keep = |m: &Manifest, r: &Report| unused_scripts(m, target, r, &[false]);
            let omit = |r: &Report| unused_scripts(&base, target, r, &[true]);
            let mut report = Report::default();
            assert_eq!(omit(&report), Some(vec![true]));
            assert_eq!(keep(&base, &report), None);
            for path in [program, &marker, stdout] {
                let path = target.join(path);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(&path, b"0123456789abcdef").unwrap();
                let mut access = observe::test_access(1, true);
                access.stamp = Some(Stamp::of(&fs::metadata(&path).unwrap()));
                access.read = true;
                access.own_read = true;
                report.paths.insert(path, access);
                assert_eq!(omit(&report), None);
            }
            assert_eq!(keep(&base, &report), Some(vec![false]));
            for path in [program, &marker, stdout] {
                let path = target.join(path);
                let entry = report.paths.remove(&path).unwrap();
                assert_eq!(keep(&base, &report), None);
                let mut alone = Report::default();
                alone.paths.insert(path.clone(), entry.clone());
                assert_eq!(omit(&alone), None);
                report.paths.insert(path, entry);
            }
            for alter in [
                |m: &mut Manifest| m.ours.clear(),
                |m: &mut Manifest| m.scripts[0].outputs.clear(),
                |m: &mut Manifest| m.scripts[0].started.push(0),
                |m: &mut Manifest| m.parts[0].outputs.clear(),
                |m: &mut Manifest| m.parts[0].outputs.push(m.scripts[0].program),
                |m: &mut Manifest| {
                    m.outputs[m.scripts[0].outputs[0] as usize]
                        .path
                        .push("nested");
                },
            ] {
                let mut changed = base.clone();
                alter(&mut changed);
                assert_eq!(keep(&changed, &report), None);
            }
            let mut changed = base.clone();
            changed
                .outputs
                .iter_mut()
                .find(|o| o.path == marker)
                .unwrap()
                .size = 12;
            assert_eq!(keep(&changed, &report), None);
            report
                .paths
                .get_mut(&target.join(stdout))
                .unwrap()
                .by
                .push(1);
            assert_eq!(keep(&base, &report), None);
        }
    }

    #[test]
    fn first_marker_belongs_to_cargo_and_the_direct_script_product() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bytes = b"a123456789abcdef";
        let file = |path: PathBuf| Output {
            root: roots::TARGET,
            path,
            digest: *blake3::hash(bytes).as_bytes(),
            size: bytes.len() as u64,
            mode: 0o644,
            encoding: Encoding::Raw,
        };
        for rel in [
            "debug/build/pkg-0123456789abcdef/out",
            "debug/build/pkg/0123456789abcdef/out",
        ] {
            let product = Path::new(rel).join("probe");
            let marker = script_run_dir(&product)
                .unwrap()
                .join("run-build-script-build-script-main");
            let path = dir.path().join(&marker);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, bytes).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            let mut manifest = Manifest {
                inputs: vec![Input {
                    root: roots::TARGET,
                    path: product.clone(),
                    link: None,
                    state: State::Absent,
                }],
                outputs: vec![
                    file(marker),
                    file(product),
                    file("debug/build/script".into()),
                ],
                scripts: vec![Script {
                    program: 2,
                    inputs: vec![0],
                    outputs: vec![1],
                    started: vec![],
                }],
                ours: vec![0],
                ..Manifest::default()
            };
            let check =
                |m: &Manifest| run_markers_to_check(m, &[(0, State::RequiresAbsence)], dir.path());
            assert_eq!(
                check(&manifest),
                Some(vec![(
                    path.clone(),
                    Stamp::of(&fs::metadata(&path).unwrap())
                )])
            );
            for alter in [
                |m: &mut Manifest| m.ours.clear(),
                |m: &mut Manifest| m.scripts.push(m.scripts[0].clone()),
                |m: &mut Manifest| m.asked.push(0),
                |m: &mut Manifest| m.outputs[0].encoding = Encoding::Text,
                |m: &mut Manifest| m.outputs[0].size -= 1,
                |m: &mut Manifest| m.outputs[1].path.push("nested"),
                |m: &mut Manifest| {
                    m.outputs[1]
                        .path
                        .push("debug/build/pkg-0123456789abcdef/out/file");
                    m.inputs[0].path = m.outputs[1].path.clone();
                },
            ] {
                let mut changed = manifest.clone();
                alter(&mut changed);
                assert!(check(&changed).is_none());
            }
            fs::write(&path, b"b123456789abcdef").unwrap();
            assert!(check(&manifest).is_none());
            manifest.outputs[0].digest = *blake3::hash(b"b123456789abcdef").as_bytes();
            assert!(check(&manifest).is_some());
            fs::hard_link(&path, path.with_extension("other")).unwrap();
            assert!(check(&manifest).is_none());
        }
    }

    #[test]
    fn cargo_kept_runs_requires_each_marker_in_place_through_the_read() {
        let dir = tempfile::tempdir().unwrap();
        let mut report = Report::default();
        let mut markers = Vec::new();
        for name in ["first", "second"] {
            let path = dir.path().join(name);
            fs::write(&path, "0123456789abcdef").unwrap();
            let stamp = Stamp::of(&fs::metadata(&path).unwrap());
            markers.push((path.clone(), stamp));
            // A missing observation of any run precludes confirmation.
            assert!(!cargo_kept_runs(&report, &markers));
            let mut a = observe::test_access(1, true);
            a.stamp = Some(stamp);
            a.read = true;
            a.own_read = true;
            report.paths.insert(path, a);
            assert!(cargo_kept_runs(&report, &markers));
        }
        let path = &markers[0].0;
        let original = report.paths[path].clone();
        for alter in [
            |a: &mut observe::Access| a.own_read = false,
            |a: &mut observe::Access| a.stamp = None,
            |a: &mut observe::Access| a.links = 2,
            |a: &mut observe::Access| a.others = true,
            |a: &mut observe::Access| a.written = true,
            |a: &mut observe::Access| a.tried_removal = true,
        ] {
            let mut changed = original.clone();
            alter(&mut changed);
            report.paths.insert(path.clone(), changed);
            assert!(!cargo_kept_runs(&report, &markers));
        }
        report.paths.insert(path.clone(), original);
        assert!(cargo_kept_runs(&report, &markers));
        let replacement = dir.path().join("copy");
        fs::copy(path, &replacement).unwrap();
        fs::rename(replacement, path).unwrap();
        assert!(!cargo_kept_runs(&report, &markers));
    }

    #[test]
    fn script_input_matches_only_equivalent_workspace_directory_probes() {
        let mut access = observe::test_access(1, true);
        access.kind = Kind::Dir;
        access.mode = 0o755;
        access.link_only = true;
        let mut probe = Input {
            root: roots::WORK,
            path: "crate/src".into(),
            link: None,
            state: State::observed_directory(&access),
        };
        let mut stat = probe.clone();
        stat.state = State::directory(None, 0o755);
        assert_ne!(probe, stat);
        assert!(same_script_input(&probe, &stat));
        assert!(same_script_input(&stat, &probe));
        for state in [
            State::directory(None, 0o750),
            State::directory(Some([1; 32]), 0o755),
        ] {
            let mut other = stat.clone();
            other.state = state;
            assert!(!same_script_input(&probe, &other));
        }
        for root in [roots::ORIGINAL, roots::ABSOLUTE, roots::TARGET] {
            probe.root = root;
            stat.root = root;
            assert!(!same_script_input(&probe, &stat));
        }
        probe.root = roots::WORK;
        stat.root = roots::WORK;
        probe.path = "../crate/src".into();
        stat.path = probe.path.clone();
        assert!(!same_script_input(&probe, &stat));
    }

    #[test]
    fn a_script_confirmation_compares_records_across_index_changes() {
        let output = |name: &str| Output {
            root: roots::TARGET,
            path: Path::new("debug/build/sample/0123456789abcdef").join(name),
            digest: [1; 32],
            size: 1,
            mode: 0o644,
            encoding: Encoding::Raw,
        };
        let old = Manifest {
            scripts: vec![Script {
                program: 0,
                inputs: vec![0],
                outputs: vec![1],
                started: Vec::new(),
            }],
            inputs: vec![Input {
                root: roots::TARGET,
                path: output("out/file").path,
                link: None,
                state: State::RequiresAbsence,
            }],
            outputs: vec![
                output("build-script-build"),
                output("out/file"),
                output("fingerprint/run-build-script-build-script-main"),
            ],
            ..Manifest::default()
        };
        let mut edited = old.clone();
        // The consumer added another input and another output.
        edited.inputs.insert(
            0,
            Input {
                root: roots::WORK,
                path: "src/api.rs".into(),
                link: None,
                state: State::File([3; 32], 0o644, 1),
            },
        );
        edited.outputs.insert(0, output("new"));
        edited.scripts[0] = Script {
            program: 1,
            inputs: vec![1],
            outputs: vec![2],
            started: Vec::new(),
        };
        assert!(same_script_runs(&old, &edited));
        for i in [1, 2, 3] {
            let mut changed = edited.clone();
            changed.outputs[i].digest = [9; 32];
            assert!(!same_script_runs(&old, &changed));
        }
        let mut changed = edited.clone();
        changed.scripts[0].started.push(2);
        assert!(!same_script_runs(&old, &changed));
        let mut removed = edited.clone();
        removed.removed.push((roots::TARGET, "old".into()));
        assert!(!same_script_runs(&old, &removed));
        edited.inputs[1].state = State::File([1; 32], 0o644, 1);
        assert!(!same_script_runs(&old, &edited));
    }

    #[test]
    fn a_custom_script_requires_an_unambiguous_recorded_run_marker() {
        let dir = Path::new("debug/build/foo/0123456789abcdef/fingerprint");
        let output = |name: &str| Output {
            path: dir.join(name),
            root: roots::TARGET,
            mode: 0o644,
            size: 16,
            encoding: Encoding::Raw,
            digest: [1; 32],
        };
        let name = "run-build-script-build-script-main";
        let marker = output(name);
        let mut other_root = marker.clone();
        other_root.root = roots::WORK;
        let mut files = vec![
            output("run-build-script-build-script-main.json"),
            output("run-build-script-build-script-"),
            output("dep-build-script-build-script-main"),
            output("run-build-script-build-script-main.old"),
            other_root,
        ];
        assert!(script_run_markers(&files).is_empty());
        files.push(marker.clone());
        assert_eq!(script_run_markers(&files)[dir], Some(&marker));
        files.push(output("run-build-script-build-script-build"));
        assert_eq!(script_run_markers(&files)[dir], None);
        let mut executable = marker;
        executable.mode = 0o755;
        assert_eq!(script_run_markers(&[executable])[dir], None);
    }

    #[test]
    fn generated_file_recheck_leaves_changed_and_symlinked_markers_intact() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target");
        fs::create_dir(&target).unwrap();
        let mut store = Store::at(temp.path().join("cache")).unwrap();
        let job = Job::build(
            Request::current(OsStr::new("cargo"), &[]).unwrap(),
            "cargo",
            Roots {
                work: None,
                target: crate::roots::Root::new(&target),
            },
            vec![],
        );
        let rel = Path::new("debug/build/pkg/0123456789abcdef/out/a.rs");
        let marker = script_run_dir(rel)
            .unwrap()
            .join("run-build-script-build-script-main");
        let path = target.join(&marker);
        let dir = path.parent().unwrap();
        let name = path.file_name().unwrap();
        let file = |path: &Path| Output {
            path: path.to_owned(),
            mode: 0o644,
            size: 4,
            root: roots::TARGET,
            encoding: Encoding::Raw,
            digest: *blake3::hash(b"same").as_bytes(),
        };
        let manifest = Manifest {
            scripts: vec![Script {
                program: 2,
                inputs: vec![],
                outputs: vec![0],
                started: Vec::new(),
            }],
            outputs: vec![
                file(rel),
                file(&marker),
                file(Path::new("debug/build/script")),
            ],
            ..Manifest::default()
        };
        let other = temp.path().join("other");
        fs::create_dir_all(dir.parent().unwrap()).unwrap();
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join(name), "same").unwrap();
        symlink(&other, dir).unwrap();
        let _locks = crate::target_lock::Profiles::manifest(&manifest)
            .lock(&target)
            .unwrap();
        let check =
            |store: &mut Store| recheck_incomplete_scripts(&job, store, &manifest, &target, None);
        assert!(!check(&mut store));
        assert!(other.join(name).exists());
        fs::remove_file(dir).unwrap();
        fs::create_dir(dir).unwrap();
        symlink(other.join(name), &path).unwrap();
        assert!(!check(&mut store));
        assert!(path.is_symlink());
        fs::remove_file(&path).unwrap();
        fs::write(&path, "else").unwrap();
        assert!(!check(&mut store));
        assert_eq!(fs::read(&path).unwrap(), b"else");
        use std::os::unix::fs::PermissionsExt;
        fs::write(&path, "same").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(check(&mut store));
        assert!(!path.exists());
    }

    #[test]
    fn only_plain_cargo_profile_markers_can_be_rechecked_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().canonicalize().unwrap();
        let legacy = "debug/.fingerprint/leaf-0123456789abcdef/dep-lib-leaf";
        let current = "debug/build/leaf/0123456789abcdef/fingerprint/dep-lib-leaf";
        for (name, valid) in [
            (legacy.to_owned(), true),
            (current.to_owned(), true),
            (format!("aarch64-unknown-linux-gnu/{current}"), true),
            (format!("debug/other/target/{legacy}"), false),
            (format!("debug/../{legacy}"), false),
            (legacy.replace("0123456789abcdef", "unrelated"), false),
            (current.replace("dep-lib-leaf", "lib-leaf"), false),
        ] {
            let path = target.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, b"dep-info").unwrap();
            assert_eq!(profile_marker(&path, &target), valid, "{path:?}");
        }
        let configured = target.join("configured");
        std::os::unix::fs::symlink(&target, &configured).unwrap();
        assert!(profile_marker(&configured.join(legacy), &configured));
        assert!(profile_marker(&configured.join(current), &configured));
        let link = target.join("another");
        std::os::unix::fs::symlink(target.join("debug"), &link).unwrap();
        assert!(!profile_marker(
            &target.join(legacy.replace("debug", "another")),
            &target
        ));
        let alias = target.join(current.replace("dep-lib-leaf", "dep-lib-alias"));
        std::os::unix::fs::symlink(target.join(current), &alias).unwrap();
        assert!(!profile_marker(&alias, &target));
        assert!(!profile_marker(
            &target.join(current),
            &target.join("other")
        ));
    }

    #[test]
    fn other_build_candidates_retry_only_missing_entries() {
        let recent = vec![
            ([1; 32], [10; 32]),
            ([2; 32], [20; 32]),
            ([1; 32], [11; 32]),
            ([2; 32], [21; 32]),
            ([1; 32], [12; 32]),
        ];
        let mut probes = Vec::new();
        let found = other_build_candidates(recent, None, |key| {
            probes.push(key[0]);
            match key[0] {
                12 => Ok(None),
                21 => anyhow::bail!("index error"),
                11 => Ok(Some("rejected by the caller")),
                _ => panic!("retried a resolved recipe"),
            }
        });
        assert_eq!(probes, [12, 21, 11]);
        assert_eq!(found, [([1; 32], [11; 32], "rejected by the caller")]);
    }

    #[test]
    fn other_build_candidates_bound_recipes_and_history_separately() {
        let mut recent = vec![([1; 32], [10; 32])];
        recent.extend((1..=9).rev().map(|n| ([n; 32], [n; 32])));
        recent.push(([0; 32], [0; 32])); // Excluded even though newest.
        let mut probes = Vec::new();
        let found = other_build_candidates(recent, Some(&[0; 32]), |key| {
            probes.push(key[0]);
            Ok((key[0] != 1).then_some(key[0]))
        });
        // Skip 9 but still recover the earlier key for 1.
        assert_eq!(probes, [1, 2, 3, 4, 5, 6, 7, 8, 10]);
        assert_eq!(found.len(), REST_ON_RECIPES);
        assert_eq!(found.last(), Some(&([1; 32], [10; 32], 10)));

        let recent = (0..=RECENT_BUILDS)
            .map(|n| ([1; 32], [n as u8; 32]))
            .collect();
        let mut count = 0;
        let missing = other_build_candidates(recent, None, |key| {
            count += 1;
            assert_ne!(key[0], 0, "looked beyond the history bound");
            Ok(None::<()>)
        });
        assert!(missing.is_empty());
        assert_eq!(count, RECENT_BUILDS);
    }

    #[test]
    fn target_history_leaves_an_existing_staging_name_alone() {
        let dir = tempfile::tempdir().unwrap();
        let roots = Roots {
            work: None,
            target: crate::roots::Root::new(dir.path()),
        };
        let occupied = dir.path().join(format!("{BUILDS}.{}", std::process::id()));
        fs::write(&occupied, "other file").unwrap();
        note_build(&roots, &[1; 32], &[2; 32]);
        assert_eq!(fs::read_to_string(&occupied).unwrap(), "other file");
        assert_eq!(builds_here(&roots), [([1; 32], [2; 32])]);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn target_history_is_specific_to_both_spellings_of_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link");
        let roots = |p: &Path| Roots {
            work: None,
            target: crate::roots::Root::target(p),
        };
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        fs::create_dir(&first).unwrap();
        fs::create_dir(&second).unwrap();
        std::os::unix::fs::symlink(&first, &link).unwrap();
        note_build(&roots(&link), &[1; 32], &[2; 32]);
        assert_eq!(builds_here(&roots(&link)), [([1; 32], [2; 32])]);
        assert!(builds_here(&roots(&first)).is_empty());
        fs::copy(first.join(BUILDS), second.join(BUILDS)).unwrap();
        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&second, &link).unwrap();
        assert!(builds_here(&roots(&link)).is_empty());
        note_build(&roots(&second), &[3; 32], &[4; 32]);
        assert!(builds_here(&roots(&link)).is_empty());
    }

    #[test]
    fn a_target_history_only_reorders_candidates_already_in_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let roots = Roots {
            work: None,
            target: crate::roots::Root::new(dir.path()),
        };
        let recipe = [10; 32];
        let mut entries = [1, 2, 3].map(|id| crate::cas::Candidate {
            key: [id; 32],
            used: 0,
            id: u64::from(id),
        });
        note_build(&roots, &recipe, &[2; 32]);
        note_build(&roots, &recipe, &[3; 32]);
        note_build(&roots, &recipe, &[4; 32]);
        note_build(&roots, &[11; 32], &[1; 32]);
        let store = Store::at(dir.path().join("cache")).unwrap();
        prefer_local_build(&store, &roots, &recipe, &mut entries);
        assert_eq!(entries.each_ref().map(|c| c.key[0]), [3, 1, 2]);
        let file = dir.path().join(BUILDS);
        let bytes = fs::read(&file).unwrap();
        fs::write(&file, bytes.repeat(RECENT_BUILDS)).unwrap();
        assert!(builds_here(&roots).is_empty());
        fs::rename(&file, dir.path().join("prior")).unwrap();
        std::os::unix::fs::symlink("prior", file).unwrap();
        assert!(builds_here(&roots).is_empty());
    }

    #[test]
    fn target_history_does_not_admit_builds_from_before_raw_stamp_separation() {
        let dir = tempfile::tempdir().unwrap();
        let roots = Roots {
            work: None,
            target: crate::roots::Root::new(dir.path()),
        };
        let old = if cfg!(target_arch = "aarch64") {
            ".jato-builds-v24-arm64"
        } else {
            ".jato-builds-v24"
        };
        note_build(&roots, &[1; 32], &[2; 32]);
        assert_eq!(builds_here(&roots), [([1; 32], [2; 32])]);
        fs::rename(dir.path().join(BUILDS), dir.path().join(old)).unwrap();
        assert!(builds_here(&roots).is_empty());
        note_build(&roots, &[3; 32], &[4; 32]);
        assert_eq!(builds_here(&roots), [([3; 32], [4; 32])]);
    }

    #[test]
    fn target_probe_cannot_lend_another_recipes_record_to_an_edit() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target");
        fs::create_dir(&target).unwrap();
        let job = Job::build(
            Request::current(OsStr::new("cargo"), &[]).unwrap(),
            "cargo",
            Roots {
                work: None,
                target: crate::roots::Root::new(&target),
            },
            vec![],
        );
        let mut store = Store::at(temp.path().join("cache")).unwrap();
        let recipe = [1; 32];
        let other = [2; 32];
        let detail = encode_detail(0, b"", b"");
        let manifest = Manifest {
            detail: *blake3::hash(&detail).as_bytes(),
            ..Manifest::default()
        };
        let key = store
            .commit("cargo", &recipe, &manifest, &detail, 1, &mut [])
            .unwrap()
            .unwrap();
        // A stale index can offer a real record under the wrong command.
        let mut cache = LookupCache {
            candidates: Some(store.candidates(&recipe).unwrap()),
            ..LookupCache::default()
        };
        assert!(!mostly_built_cached(&job, &store, &other, Some(&mut cache)));
        assert!(cache.manifests.is_empty());
        note_build(&job.roots, &other, &key);
        assert_eq!(
            continue_from_cached(&job, &mut store, &other, Some(&mut cache)).err(),
            Some(ContinuationMiss::new("left_to_cargo_unreadable", "record"))
        );
        assert!(!mostly_built_cached(
            &job,
            &store,
            &recipe,
            Some(&mut cache)
        ));
        assert!(cache.manifests.contains_key(&key));
        note_build(&job.roots, &recipe, &key);
        assert_eq!(
            continue_from_cached(&job, &mut store, &recipe, Some(&mut cache)).err(),
            Some(ContinuationMiss::new("left_to_cargo_no_parts", "parts"))
        );
        assert!(cache.manifests.is_empty());
        store.retire(&key);
        assert_eq!(
            continue_from_cached(&job, &mut store, &recipe, None).err(),
            Some(ContinuationMiss::new("left_to_cargo_evicted", "entry"))
        );
    }

    #[test]
    fn a_selection_hint_requires_its_own_recipe_and_build_key() {
        let mut files = Manifest::default();
        files.outputs.push(Output {
            root: roots::TARGET,
            path: "debug/.fingerprint/leaf-0123456789abcdef/dep-lib-leaf".into(),
            digest: [3; 32],
            size: 42,
            mode: 0o644,
            encoding: Encoding::Raw,
        });
        let recipe = [1; 32];
        let key = [2; 32];
        let pack = |packed: &[u8]| {
            let mut body = [recipe.as_slice(), packed].concat();
            let stamp = blake3::keyed_hash(&key, &body);
            body.extend_from_slice(stamp.as_bytes());
            body
        };
        let mut bytes = pack(&files.encode().unwrap());
        assert_eq!(
            selection_files(&bytes, &recipe, &key).unwrap(),
            files.outputs
        );
        assert!(selection_files(&bytes, &[9; 32], &key).is_none());
        assert!(selection_files(&bytes, &recipe, &[9; 32]).is_none());
        assert!(selection_files(&bytes[..20], &recipe, &key).is_none());
        bytes[36] ^= 1;
        assert!(selection_files(&bytes, &recipe, &key).is_none());
        assert!(selection_files(&pack(b"bad data"), &recipe, &key).is_none());
        let too_large = zstd::bulk::compress(&vec![0; MAX_SELECTION_RAW + 1], 1).unwrap();
        assert!(selection_files(&pack(&too_large), &recipe, &key).is_none());
    }

    #[test]
    fn marker_inputs_need_proof_that_cargo_did_not_use_them() {
        for path in [
            "debug/.fingerprint/foo-0123456789abcdef/dep-lib-foo",
            "debug/build/foo/0123456789abcdef/fingerprint/dep-lib-foo",
        ] {
            let mut manifest = Manifest::default();
            manifest.inputs.push(Input {
                root: roots::TARGET,
                path: PathBuf::from(path),
                link: None,
                state: State::Absent,
            });
            assert!(!inherited_fingerprints(&manifest));
            manifest.inputs[0].link = Some(b"elsewhere".to_vec());
            assert!(inherited_fingerprints(&manifest));
            manifest.inputs[0].link = None;
            manifest.inputs[0].state = State::File([0; 32], 0o644, 1);
            assert!(inherited_fingerprints(&manifest));
            assert!(inherited_marker(&manifest, true).is_some());
            manifest.own.push(0);
            manifest.scripts.push(Script {
                program: 0,
                inputs: vec![0],
                outputs: vec![],
                started: Vec::new(),
            });
            assert!(inherited_marker(&manifest, true).is_none());
            assert!(inherited_fingerprints(&manifest));
            manifest.read.push(0);
            assert!(inherited_marker(&manifest, true).is_some());
            manifest.read.clear();
            manifest.theirs.push(0);
            assert!(inherited_marker(&manifest, true).is_some());
            manifest.theirs.clear();
            manifest.inputs[0].link = Some(b"elsewhere".to_vec());
            assert!(inherited_marker(&manifest, true).is_some());

            manifest.inputs[0].link = None;
            manifest.inputs[0].state = State::Update([7; 32], 0o644, 1);
            manifest.outputs.push(Output {
                root: roots::TARGET,
                path: PathBuf::from(path),
                digest: [7; 32],
                size: 30,
                mode: 0o644,
                encoding: Encoding::Raw,
            });
            manifest.scripts[0].outputs.push(0);
            assert!(inherited_fingerprints(&manifest));
            let nested = Path::new("nested/child").join(path);
            manifest.inputs[0].path = nested.clone();
            assert!(inherited_fingerprints(&manifest));
            manifest.outputs[0].path = nested;
            assert!(!inherited_fingerprints(&manifest));
            manifest.cargos.push(0);
            assert!(inherited_fingerprints(&manifest));
            manifest.cargos.clear();
            manifest.scripts[0].outputs.clear();
            assert!(inherited_fingerprints(&manifest));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn warm_publication_respects_session_locks_and_active_writers() {
        let root = tempfile::tempdir().unwrap();
        let lock = root.path().join("s-session.lock");
        let first = session_publication_lock(&lock).unwrap();
        assert!(session_publication_lock(&lock).is_none());
        drop(first);
        // A program another test is starting holds a copy of every open
        // file, this lock among them, until it runs.
        let start = Instant::now();
        while session_publication_lock(&lock).is_none() {
            assert!(start.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!compiler_writing(root.path()));
        fs::create_dir(root.path().join("s-session-working")).unwrap();
        assert!(compiler_writing(root.path()));
        assert!(compiler_writing(&root.path().join("missing")));
    }

    #[test]
    fn cargo_names_the_variables_it_watches_in_both_layouts() {
        // One package-relative file and no variables, as Cargo 1.100 writes.
        let new = b"\x01\0\0\0\xff\x01\x01\0\0\0\0\x0a\0\0\0src/lib.rs\0\0\0\0\0";
        assert_eq!(cargo_env_deps(new), Some(vec![]));
        let mut with = b"\x01\0\0\0\xff\x01\x01\0\0\0\0\x0a\0\0\0src/lib.rs\0".to_vec();
        with.extend_from_slice(b"\x02\0\0\0\x03\0\0\0ONE\x01\x01\0\0\0x\x03\0\0\0TWO\0");
        assert_eq!(
            cargo_env_deps(&with),
            Some(vec![b"ONE".to_vec(), b"TWO".to_vec()])
        );
        // The same without the marker and checksum, as before.
        let old = b"\x01\0\0\0\0\x0a\0\0\0src/lib.rs\x01\0\0\0\x03\0\0\0ONE\0";
        assert_eq!(cargo_env_deps(old), Some(vec![b"ONE".to_vec()]));
        assert_eq!(cargo_env_deps(&with[..with.len() - 1]), None);
        assert_eq!(cargo_env_deps(b"not this at all"), None);
    }

    #[test]
    fn a_clippy_switch_rechecks_unknown_and_linted_markers() {
        let mut marker = b"\x01\0\0\0\xff\x01\x01\0\0\0\0\x0a\0\0\0src/lib.rs\0\0\0\0\0".to_vec();
        assert!(!clippy_marker(&marker));
        assert!(clippy_marker(&marker[..marker.len() - 1]));
        marker[5] = 2;
        assert!(clippy_marker(&marker));
        marker[5] = 1;
        marker.truncate(marker.len() - 4);
        marker.extend_from_slice(b"\x01\0\0\0\x0b\0\0\0CLIPPY_ARGS\0");
        assert!(clippy_marker(&marker));
        assert_eq!(cargo_env_deps(&marker), Some(vec![b"CLIPPY_ARGS".to_vec()]));
        assert!(clippy_marker(&marker[6..]));
        assert!(!clippy_marker(b"\x01\0\0\0\0\x0a\0\0\0src/lib.rs\0\0\0\0"));
    }

    #[test]
    fn a_build_script_names_the_variables_it_watches() {
        let printed = b"cargo:rerun-if-changed=build.rs\ncargo:rerun-if-env-changed=CC\ncargo::rerun-if-env-changed=ZLIB \n";
        assert_eq!(
            script_env_deps(printed),
            vec![b"CC".to_vec(), b"ZLIB".to_vec()]
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn an_edit_without_a_watch_keeps_the_original_command_and_local_state() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let target = root.join("target");
        let out = target.join("deps");
        fs::create_dir_all(&out).unwrap();
        let job = Job::unit(
            Request {
                program: "rustc".into(),
                args: [
                    "--crate-name=lib",
                    "x.rs",
                    "--emit=dep-info,metadata",
                    "--out-dir=target/deps",
                    "-Cincremental=target/inc",
                ]
                .map(OsString::from)
                .into(),
                cwd: root.to_owned(),
                env: Env::default(),
                spare: true,
            },
            Some(&target),
        );
        if !job.remap {
            return;
        }
        assert!(job.dep_directories().is_some());
        fs::rename(out, target.join("old")).unwrap();
        for run in [Run::Continued, Run::Seeding] {
            let (run, argv, watch) = job.compiler_invocation(run);
            assert_eq!(run, Run::Continued);
            assert!(watch.is_none());
            assert_eq!(&argv[1..], job.request.args);
        }
    }

    #[test]
    fn a_target_parent_keeps_out_dir_and_incremental_literal_together() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let target = root.join("target");
        let mut job = Job::unit(
            Request {
                program: "rustc".into(),
                args: vec![
                    "--crate-name".into(),
                    "app".into(),
                    "src/main.rs".into(),
                    "--out-dir".into(),
                    target.join("debug/deps").into(),
                    "-C".into(),
                    format!("incremental={}/debug/incremental", target.display()).into(),
                    "-L".into(),
                    format!("native={}/../native", target.display()).into(),
                ],
                cwd: root.to_owned(),
                env: Env::default(),
                spare: true,
            },
            Some(&target),
        );
        assert_eq!(job.roots.path(roots::TARGET), Some(target.as_path()));
        job.enable_mount(&root.join("cache"));
        assert!(!job.remap);
        assert!(job.held().is_none() && job.mounted().is_none() && !job.state_travels());
        assert_eq!(&job.argv()[1..], job.request.args);
        let literal = job.recipe();
        job.remap = true;
        assert_ne!(literal, job.recipe());
    }

    #[test]
    fn relative_out_dir_checks_the_suffix_after_joining_to_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let cwd = root.join("work");
        let target = cwd.join("target");
        fs::create_dir_all(&target).unwrap();
        let unit = |out: &str, named: Option<&str>| {
            let mut env = Env::default();
            if let Some(name) = named {
                env.insert("CARGO_TARGET_DIR".into(), name.into());
            }
            let args = format!("x.rs {out} -Cincremental={}/inc", named.unwrap_or("target"));
            Job::unit(
                Request {
                    program: "rustc".into(),
                    args: args.split_ascii_whitespace().map(OsString::from).collect(),
                    cwd: cwd.clone(),
                    env,
                    spare: true,
                },
                None,
            )
        };
        for named in [Some("target"), None] {
            if named.is_none() {
                fs::write(target.join("CACHEDIR.TAG"), "").unwrap();
            }
            for out in [
                "--out-dir=target/../dest",
                "--out-dir target/../dest",
                "--out-dir=target/sub/../dest",
            ] {
                let mut job = unit(out, named);
                assert_eq!(job.roots.path(roots::TARGET), Some(target.as_path()));
                job.enable_mount(&root.join("cache"));
                assert!(!job.remap && job.mounted().is_none() && !job.state_travels());
                assert_eq!(&job.argv()[1..], job.request.args);
                let literal = job.recipe();
                // Even if enabled later, none of cwd, descriptor and mount
                // may be used to spell an output with a parent suffix.
                job.remap = true;
                assert_ne!(literal, job.recipe());
                assert!(job.aliased_out_dir().is_none());
                job.request.cwd = root.join("elsewhere");
                job.descriptor = true;
                assert!(job.held().is_none());
                job.mount = Some(root.join("cache/mnt/target"));
                assert!(job.aliased_out_dir().is_none());
            }
        }
        // The configured target itself can still be mounted with a clean suffix.
        let mut safe = unit("--out-dir=../target/out", Some("../target"));
        assert_eq!(
            safe.roots.path(roots::TARGET),
            Some(cwd.join("../target").as_path())
        );
        if cfg!(target_os = "linux") && env::var_os("JATO_REMAP").is_none_or(|v| v != "0") {
            assert!(safe.remap);
            safe.mount = Some(root.join("cache/mnt/target"));
            assert!(safe.aliased_out_dir().is_some());
        }
    }

    #[test]
    fn target_symlink_escapes_disable_remap_before_recipe_or_mount() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let target = root.join("target");
        let native = root.join("native");
        let nested_out = target.join("aaa/bbb/out");
        let safe_out = target.join("safe/out");
        fs::create_dir_all(&nested_out).unwrap();
        fs::create_dir_all(&safe_out).unwrap();
        fs::create_dir_all(&native).unwrap();
        fs::write(native.join("libpick.a"), b"real").unwrap();
        fs::write(safe_out.join("libfoo.so.1"), b"real").unwrap();
        symlink("../native", target.join("native-link")).unwrap();
        symlink("native-link", target.join("alias")).unwrap();
        symlink("../../../../native/libpick.a", nested_out.join("libpick.a")).unwrap();
        symlink("libfoo.so.1", safe_out.join("libfoo.so")).unwrap();

        let make = |extra: Vec<OsString>, out: String| {
            let mut args: Vec<OsString> = vec![
                "--crate-name".into(),
                "app".into(),
                "src/main.rs".into(),
                "--out-dir".into(),
                out.into(),
                "-C".into(),
                format!("incremental={}/debug/incremental", target.display()).into(),
            ];
            args.extend(extra);
            Job::unit(
                Request {
                    program: "rustc".into(),
                    args,
                    cwd: root.to_owned(),
                    env: Env::default(),
                    spare: true,
                },
                Some(&target),
            )
        };
        for extra in [
            vec![format!("-Lnative={}/native-link", target.display()).into()],
            vec![format!("-Lnative={}/alias", target.display()).into()],
            vec![format!("-Lnative={}", nested_out.display()).into()],
            vec![
                "--extern".into(),
                format!("dep={}/alias/libdep.rlib", target.display()).into(),
            ],
        ] {
            let mut job = make(extra, target.join("debug/deps").display().to_string());
            job.enable_mount(&root.join("cache"));
            assert!(!job.remap && job.mounted().is_none() && !job.state_travels());
            assert_eq!(&job.argv()[1..], job.request.args);
            let literal = job.recipe();
            job.remap = true;
            assert_ne!(literal, job.recipe());
        }
        // Relative symlinked --out-dir also stays literal even if remap is forced.
        let mut out_link = make(Vec::new(), "target/native-link".to_string());
        out_link.enable_mount(&root.join("cache"));
        assert!(!out_link.remap && out_link.mounted().is_none());
        out_link.remap = true;
        out_link.mount = Some(root.join("cache/mnt/target"));
        assert!(out_link.aliased_out_dir().is_none());

        // Safe same-dir symlink in a search directory still allows mounting.
        let safe = make(
            vec![format!("-Lnative={}", safe_out.display()).into()],
            target.join("debug/deps").display().to_string(),
        );
        if cfg!(target_os = "linux") && env::var_os("JATO_REMAP").is_none_or(|v| v != "0") {
            assert!(safe.remap);
        }
    }

    #[test]
    fn a_target_directory_is_said_alike_only_where_the_short_name_leads_to_it() {
        let real = Path::new("/home/u/checkout/target");
        let top = Path::new("/home/u/checkout");
        let says = |said: Option<&str>, cwd: &Path| says_no_more(said.map(OsStr::new), cwd, real);
        // Not set, the name, and the end of the name from the top of the
        // workspace, where Cargo was started and the compiler runs.
        assert!(says(None, top));
        assert!(says(Some("/home/u/checkout/target"), top));
        for said in ["target", "./target", "target/"] {
            assert!(says(Some(said), top), "{said}");
            assert!(names_from(OsStr::new(said), top, real), "{said}");
        }
        // A compiler that runs somewhere else is led somewhere else by
        // the end of the name: in a crate Cargo keeps, and in a build
        // that was started further down.
        let kept = Path::new("/home/u/.cargo/registry/src/index/crate-1.0.0");
        assert!(!says(Some("target"), kept));
        assert!(says(None, kept));
        assert!(says(Some("/home/u/checkout/target"), kept));
        let lower = Path::new("/home/u/checkout/target");
        assert!(!says(Some("target"), lower));
        assert!(!says(Some("checkout/target"), top));
        assert!(says(Some("checkout/target"), Path::new("/home/u")));
        // And a name of another directory says something else.
        for said in ["/somewhere/else", "out", "../checkout/target", ""] {
            assert!(!says(Some(said), top), "{said}");
        }
        // What the source asked for, by the compiler's own account.
        assert!(asks_target_dir(b"a.rs:\n# env-dep:CARGO_TARGET_DIR=/x\n"));
        assert!(asks_target_dir(b"# env-dep:CARGO_TARGET_DIR\n"));
        assert!(asks_target_dir(b"# env-dep:CARGO_TARGET_DIR"));
        assert!(!asks_target_dir(b"# env-dep:CARGO_TARGET_DIRECTORY=/x\n"));
        assert!(!asks_target_dir(b"# env-dep:OUT_DIR=CARGO_TARGET_DIR\n"));
        // The process that starts the compiler is told with the rest of
        // how to hide, and one that does not know the bit leaves it.
        let mp = Path::new("/home/u/.cache/jato/mnt/target");
        let hide = Hide {
            real,
            mp,
            packed: false,
            local: false,
            bare: true,
            work: None,
            proof: None,
            said: true,
        };
        let heard = Hide::of(hide.byte(), real, mp, None).unwrap();
        assert!(heard.said && heard.bare && !heard.packed);
        let plain = Hide {
            said: false,
            ..hide
        };
        assert!(!Hide::of(plain.byte(), real, mp, None).unwrap().said);
        assert_eq!(hide.byte() & !SAYS_TARGET, plain.byte());
        assert_eq!(SAYS_TARGET & PROOF_FOLLOWS, 0);
        assert_ne!(KEPT_AND_SAID, 1);
    }

    #[test]
    fn a_hidden_compiler_is_given_no_name_for_its_target_or_the_checkout() {
        let real = Path::new("/home/u/checkout/target");
        let mp = Path::new("/home/u/.cache/jato/mnt/target");
        let cwd = Path::new("/home/u/.cargo/registry/src/index/crate-1.0.0");
        let hide = Hide {
            real,
            mp,
            packed: true,
            local: false,
            bare: true,
            work: None,
            proof: None,
            said: false,
        };
        let given = |name: &str, value: &str| {
            given(OsStr::new(name), OsStr::new(value), &hide, cwd)
                .map(|new| new.into_string().unwrap())
        };
        assert_eq!(
            given("OUT_DIR", "/home/u/checkout/target/debug/build/a/out").as_deref(),
            Some("/home/u/.cache/jato/mnt/target/debug/build/a/out")
        );
        assert_eq!(
            given(
                "LD_LIBRARY_PATH",
                "/home/u/checkout/target/debug/deps:/usr/lib"
            )
            .as_deref(),
            Some("/home/u/.cache/jato/mnt/target/debug/deps:/usr/lib")
        );
        // A directory beside it, and one named like it, are others.
        assert_eq!(given("A", "/home/u/checkout/target2/x"), None);
        assert_eq!(given("CARGO_MANIFEST_DIR", "/home/u/checkout"), None);
        assert_eq!(given("HOME", "/home/u"), None);
        // Where the shell was says which checkout this is.
        assert_eq!(given("PWD", "/home/u/checkout").as_deref(), cwd.to_str());
        assert_eq!(
            given("OLDPWD", "/home/u/checkout/src").as_deref(),
            cwd.to_str()
        );
        assert_eq!(given("PWD", cwd.to_str().unwrap()), None);
        // What Jato says to itself stays.
        assert_eq!(given("JATO_LOG", "/home/u/checkout/target/log"), None);
        let back = Hide::of(hide.byte(), real, mp, None).unwrap();
        assert!(back.packed && !back.local && back.bare && back.work.is_none());
        assert!(Hide::of(0, real, mp, None).is_none());
        assert_eq!(
            target_remap(real),
            OsString::from("--remap-path-prefix=/home/u/checkout/target=/proc/self/cwd/target")
        );
    }

    #[test]
    fn a_compiler_shown_its_workspace_elsewhere_is_given_no_name_for_it() {
        let work = Path::new("/home/u/checkout");
        let at = Path::new("/home/u/.cache/jato/mnt/work");
        let real = Path::new("/home/u/checkout/target");
        let mp = Path::new("/home/u/.cache/jato/mnt/target");
        let hide = Hide {
            real,
            mp,
            packed: false,
            local: false,
            bare: false,
            work: Some((work, at)),
            proof: None,
            said: false,
        };
        let given = |name: &str, value: &str| {
            given(OsStr::new(name), OsStr::new(value), &hide, work)
                .map(|new| new.into_string().unwrap())
        };
        assert_eq!(
            given("CARGO_MANIFEST_DIR", "/home/u/checkout/crates/a").as_deref(),
            Some("/home/u/.cache/jato/mnt/work/crates/a")
        );
        // The target directory inside it has a place of its own.
        assert_eq!(
            given(
                "LD_LIBRARY_PATH",
                "/home/u/checkout/target/debug/deps:/home/u/checkout/libs:/usr/lib"
            )
            .as_deref(),
            Some(
                "/home/u/.cache/jato/mnt/target/debug/deps:/home/u/.cache/jato/mnt/work/libs:/usr/lib"
            )
        );
        // Where the shell was is where the compiler runs.
        assert_eq!(
            given("PWD", "/somewhere/else").as_deref(),
            Some("/home/u/.cache/jato/mnt/work")
        );
        assert_eq!(given("A", "/home/u/checkout-two/x"), None);
        assert_eq!(given("HOME", "/home/u"), None);
        assert_eq!(given("JATO_LOG", "/home/u/checkout/log"), None);
        // Said in one byte, and only to whoever is told where to show it.
        let back = Hide::of(hide.byte(), real, mp, Some((work, at))).unwrap();
        assert_eq!(back.work, Some((work, at)));
        assert!(
            Hide::of(hide.byte(), real, mp, None)
                .unwrap()
                .work
                .is_none()
        );
        assert!(
            Hide::of(1, real, mp, Some((work, at)))
                .unwrap()
                .work
                .is_none()
        );
        // The command line names the workspace by that place, and the
        // target directory by none: a compiler that is shown the
        // workspace elsewhere is not given the argument that says where
        // the target directory is, saved state or not.
        let argv: Vec<OsString> = [
            "/home/u/checkout/rustc",
            "--edition=2021",
            "crates/a/src/lib.rs",
            "-L",
            "native=/home/u/checkout/libs",
            "--remap-path-prefix=/home/u/checkout=/proc/self/cwd",
            "--remap-path-prefix=/home/u/checkout/target=/proc/self/cwd/target",
            "--remap-path-prefix=/home/u/.cache/jato/mnt/target=/proc/self/cwd/target",
        ]
        .map(OsString::from)
        .to_vec();
        assert_eq!(
            hide.argv(&argv),
            [
                "/home/u/checkout/rustc",
                "--edition=2021",
                "crates/a/src/lib.rs",
                "-L",
                "native=/home/u/.cache/jato/mnt/work/libs",
                "--remap-path-prefix=/home/u/.cache/jato/mnt/work=/proc/self/cwd",
                "--remap-path-prefix=/home/u/.cache/jato/mnt/target=/proc/self/cwd/target",
            ]
            .map(OsString::from)
        );
        // One that is only kept from its target directory keeps the
        // argument with its saved state, and loses it without.
        let target_only = Hide { work: None, ..hide };
        assert_eq!(target_only.argv(&argv), argv);
        let bare = Hide {
            bare: true,
            ..target_only
        };
        assert_eq!(bare.argv(&argv).len(), argv.len() - 1);
        assert_eq!(bare.argv(&argv)[5], argv[5]);
    }

    #[test]
    fn a_variable_is_known_to_be_used_only_to_include_a_file() {
        let name = b"OUT_DIR";
        for (text, expected) in [
            (
                r#"include!(concat!(env!("OUT_DIR"), "/private.rs"));"#,
                Some(1),
            ),
            (
                "include_str! (\n  concat! ( env! ( \"OUT_DIR\" ) , \"/a.txt\" )\n)",
                Some(1),
            ),
            (
                r#"mod a { include!(concat!(env!("OUT_DIR"), "/a.rs")); } static B: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/b"));"#,
                Some(2),
            ),
            ("fn main() {}", Some(0)),
            // Anything else may fold the name into what is compiled.
            (r#"const N: usize = env!("OUT_DIR").len();"#, None),
            (r#"pub fn out() -> &'static str { env!("OUT_DIR") }"#, None),
            (
                r#"include!(concat!(env!("OUT_DIR"), "/a.rs")); const D: &str = env!("OUT_DIR");"#,
                None,
            ),
            (r#"const D: Option<&str> = option_env!("OUT_DIR");"#, None),
            (r#"my_include!(concat!(env!("OUT_DIR"), "/a.rs"));"#, None),
            (r#"include!(concat!("x", env!("OUT_DIR")));"#, None),
            (r#"include!(concat!(env!("OUT_DIR")));"#, None),
            (r#"include!(env!("OUT_DIR"));"#, None),
            (r#"include!(concat!(env!(r"OUT_DIR"), "/a.rs"));"#, None),
            (r#"include!(concat!(env!("MY_OUT_DIR"), "/a.rs"));"#, None),
            ("// OUT_DIR holds what the build script wrote", None),
            (r#"fn f() { std::env::var("OUT_DIR").unwrap(); }"#, None),
        ] {
            assert_eq!(only_includes(text.as_bytes(), name), expected, "{text}");
        }
    }

    #[test]
    fn reported_artifacts_translates_mounted_target_paths() {
        let stderr = concat!(
            r#"{"$message_type":"artifact","artifact":"/cache/mnt/target/debug/deps/libfoo.d","emit":"dep-info"}"#,
            "\n",
            r#"{"$message_type":"artifact","artifact":"/cache/mnt/target/../libbad.d","emit":"dep-info"}"#,
            "\n",
            r#"{"$message_type":"artifact","artifact":"/proc/self/fd/219/debug/deps/libbar.d","emit":"dep-info"}"#,
            "\n",
            r#"{"$message_type":"artifact","artifact":"/proc/self/cwd/target/debug/deps/libbaz.d","emit":"dep-info"}"#,
            "\n",
        );
        let real = Path::new("/work/ws/target");
        let mp = Path::new("/cache/mnt/target");
        let got = reported_artifacts(
            stderr.as_bytes(),
            Path::new("/work/ws"),
            Some(real),
            Some((real, mp)),
        );
        assert_eq!(
            got,
            vec![
                PathBuf::from("/work/ws/target/debug/deps/libfoo.d"),
                PathBuf::from("/cache/mnt/target/../libbad.d"),
                PathBuf::from("/work/ws/target/debug/deps/libbar.d"),
                PathBuf::from("/work/ws/target/debug/deps/libbaz.d"),
            ]
        );
    }

    #[test]
    fn compiled_output_key_normalizes_layouts_and_separates_check_from_link() {
        let out = |path: &str, mode: u32| Output {
            root: roots::TARGET,
            path: PathBuf::from(path),
            digest: [0u8; 32],
            size: 1,
            mode,
            encoding: crate::manifest::Encoding::Raw,
        };
        let legacy_rlib = compiled_output_key(&out(
            "debug/deps/libshiftup_db-10d45396aefa053b.rlib",
            0o644,
        ))
        .unwrap();
        let modern_rlib = compiled_output_key(&out(
            "debug/build/shiftup-db/9999999999999999/out/libshiftup_db-9999999999999999.rlib",
            0o644,
        ))
        .unwrap();
        assert_eq!(legacy_rlib, modern_rlib);
        assert_eq!(legacy_rlib.prefix, PathBuf::from("debug"));
        assert_eq!(legacy_rlib.stem, "libshiftup_db");
        assert_eq!(legacy_rlib.ext, "rlib");

        let check_rmeta = compiled_output_key(&out(
            "debug/deps/libshiftup_db-10d45396aefa053b.rmeta",
            0o644,
        ))
        .unwrap();
        assert_ne!(legacy_rlib, check_rmeta);

        let test_bin_legacy =
            compiled_output_key(&out("debug/deps/bdd-06303e061af0d38e", 0o755)).unwrap();
        let test_bin_modern = compiled_output_key(&out(
            "debug/build/shiftup-bdd/aaaaaaaaaaaaaaaa/out/bdd-aaaaaaaaaaaaaaaa",
            0o755,
        ))
        .unwrap();
        assert_eq!(test_bin_legacy, test_bin_modern);
        assert_eq!(test_bin_legacy.ext, "");

        // Non-artifact files (.d, .dwo, fingerprints, non-executable hashless files) are ignored.
        assert!(
            compiled_output_key(&out("debug/deps/libshiftup_db-10d45396aefa053b.d", 0o644))
                .is_none()
        );
        assert!(
            compiled_output_key(&out(
                "debug/build/shiftup-db/10d45396aefa053b/out/shiftup_db-10d45396aefa053b.abc.rcgu.dwo",
                0o644
            ))
            .is_none()
        );
        assert!(
            compiled_output_key(&out(
                "debug/.fingerprint/shiftup-db-10d45396aefa053b/dep-lib-shiftup_db",
                0o644
            ))
            .is_none()
        );
        assert!(compiled_output_key(&out("debug/deps/output", 0o755)).is_none());
        let mut recorded = Manifest {
            outputs: vec![
                out(
                    "debug/build/pkg/aaaaaaaaaaaaaaaa/out/build_script_build",
                    0o755,
                ),
                out(
                    "debug/build/pkg/bbbbbbbbbbbbbbbb/out/build_script_build",
                    0o755,
                ),
                out(
                    "debug/build/other/aaaaaaaaaaaaaaaa/out/build_script_build",
                    0o755,
                ),
            ],
            ..Manifest::default()
        };
        assert!(retained_output_key(&recorded, 0).is_none());
        for program in 0..3 {
            recorded.scripts.push(Script {
                program,
                inputs: vec![],
                outputs: vec![],
                started: Vec::new(),
            });
        }
        let key = retained_output_key(&recorded, 0).unwrap();
        for i in 1..3 {
            assert_ne!(key, retained_output_key(&recorded, i).unwrap());
        }
        recorded.outputs[0].mode = 0o644;
        assert!(retained_output_key(&recorded, 0).is_none());
    }

    /// A check asks Cargo for what its own compilations read of another
    /// command's, however far down, and through a build script. A build
    /// asks for all the code there is.
    #[test]
    fn a_check_asks_for_what_its_own_compilations_read() {
        let out = |path: &str, mode: u32| Output {
            root: roots::TARGET,
            path: PathBuf::from(path),
            digest: [0u8; 32],
            size: 1,
            mode,
            encoding: crate::manifest::Encoding::Raw,
        };
        let part = |reads: &[u32], outputs: &[u32]| Part {
            selection: false,
            inputs: Vec::new(),
            reads: reads.to_vec(),
            outputs: outputs.to_vec(),
        };
        let mut record = Manifest {
            outputs: vec![
                // 0: the member, checked by this command.
                out("debug/deps/libmember-1111111111111111.rmeta", 0o644),
                // 1, 2: two dependencies Clippy described first, one
                // below the other.
                out("debug/deps/libdep-2222222222222222.rmeta", 0o644),
                out("debug/deps/libdeeper-3333333333333333.rmeta", 0o644),
                // 3: a build's archive of the dependency, which nothing
                // of the check reads.
                out("debug/deps/libdep-4444444444444444.rlib", 0o644),
                // 4: a test's program.
                out("debug/deps/member-5555555555555555", 0o755),
                // 5, 6, 7: what a build script wrote, its program, and
                // a library the program is linked with.
                out("debug/build/dep-6666666666666666/out/made.rs", 0o644),
                out(
                    "debug/build/dep-7777777777777777/build_script_build-7777777777777777",
                    0o755,
                ),
                out("debug/deps/libhelper-8888888888888888.rlib", 0o644),
            ],
            parts: vec![
                part(&[1], &[0]),
                part(&[2, 5], &[1]),
                part(&[], &[2]),
                part(&[], &[3]),
                part(&[3], &[4]),
                part(&[7], &[6]),
                part(&[], &[7]),
            ],
            theirs: vec![1, 2, 3, 4, 5, 6],
            ..Manifest::default()
        };
        record.scripts.push(Script {
            program: 6,
            inputs: vec![],
            outputs: vec![5],
            started: Vec::new(),
        });
        let keys = part_keys(&record, false);
        assert_eq!(
            asked_of_cargo(&record, false, &keys),
            [true, true, true, false, false, true, true]
        );
        // A record with no compilation of its own says nothing of it.
        record.theirs.insert(0, 0);
        assert_eq!(asked_of_cargo(&record, false, &keys), [true; 7]);
        // A build asks for code, and for no description alone.
        record.theirs.remove(0);
        let keys = part_keys(&record, true);
        assert_eq!(
            asked_of_cargo(&record, true, &keys),
            [false, false, false, true, true, true, true]
        );
    }

    /// A command in a workspace kept in `work`, started in `cwd`.
    fn selecting(work: &Path, cwd: &Path, args: &[&str]) -> Job {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        let mut request = Request::current(OsStr::new("cargo"), &args).unwrap();
        request.cwd = cwd.to_owned();
        request.env.retain(|name, _| {
            let name = name.as_bytes();
            !name.starts_with(b"CARGO_ALIAS_") && name != b"CARGO_HOME" && name != b"HOME"
        });
        request
            .env
            .insert("HOME".into(), work.join("no home").into());
        let roots = Roots {
            work: Some(roots::Root::at(work.to_owned())),
            target: Some(roots::Root::at(work.join("target"))),
        };
        Job::build(request, "cargo", roots, vec![])
    }

    #[test]
    fn a_command_line_says_which_packages_cargo_makes_primary() {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        fs::create_dir_all(work.join("member")).unwrap();
        let said = |cwd: &Path, args: &[&str]| selecting(&work, cwd, args).chosen();
        let check = said(&work, &["check"]).unwrap();
        let build = said(&work, &["build", "--locked", "-q"]).unwrap();
        let clippy = said(&work, &["clippy", "--offline", "--", "-D", "warnings"]).unwrap();
        let test = said(&work, &["test", "--no-run"]).unwrap();
        assert_eq!(check.said, build.said);
        assert_eq!(check.said, clippy.said);
        assert_eq!(check.said.1, test.said.1);
        assert_eq!(check.said.0, crate::manifest::CHOSEN_BUILT);
        assert_eq!(test.said.0, crate::manifest::CHOSEN_TESTED);
        assert!(!check.coded && !clippy.coded && build.coded && test.coded);
        assert!(!check.named && !test.named);
        // Another directory, another workspace and other words say
        // something else, and so does the name of a package.
        let differs = |job: Option<Chosen>| job.unwrap().said.1 != check.said.1;
        assert!(differs(said(&work.join("member"), &["check"])));
        assert!(differs(said(&work, &["check", "--workspace"])));
        assert!(differs(said(&work, &["check", "--bin", "app"])));
        assert!(differs(said(&work, &["check", "--features", "locked"])));
        assert!(differs(
            selecting(&tmp.path().join("other"), &work, &["check"]).chosen()
        ));
        for named in [
            &["check", "-p", "member"][..],
            &["check", "-pmember"],
            &["check", "-qp", "member"],
            &["build", "-vqpmember"],
            &["build", "--package=member"],
            &["test", "--manifest-path", "member/Cargo.toml"],
        ] {
            let job = said(&work, named).unwrap();
            assert!(job.named && job.said.1 != check.said.1, "{named:?}");
        }
        // The value of an option is no name, and nothing after `--` is.
        assert!(!said(&work, &["check", "--target-dir", "-p"]).unwrap().named);
        assert!(!said(&work, &["test", "--", "-p"]).unwrap().named);
        // What Jato cannot tell the meaning of says nothing.
        for unknown in [&["c"][..], &["run"], &["bench"], &["clippy", "--fix"], &[]] {
            assert!(said(&work, unknown).is_none(), "{unknown:?}");
        }
        fs::create_dir_all(work.join(".cargo")).unwrap();
        fs::write(
            work.join(".cargo/config.toml"),
            "[alias]\nclippy = 'check'\n",
        )
        .unwrap();
        assert!(said(&work.join("member"), &["clippy"]).is_none());
        assert!(said(&work, &["check"]).is_some());
    }

    #[test]
    fn a_package_outside_says_whether_it_names_a_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let kept = |name: &str, manifest: &str| {
            let dir = tmp.path().join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("Cargo.toml"), manifest).unwrap();
            dir
        };
        let plain = "[package]\nname = \"dep\"\nversion = \"1.0.0\"\n";
        assert!(names_no_workspace(&kept("plain", plain)));
        // A workspace of its own, and a word that is no key of the package.
        let own = format!("{plain}description = \"a workspace of tools\"\n[workspace]\n");
        assert!(names_no_workspace(&kept("own", &own)));
        let member = format!("{plain}workspace = \"../work\"\n");
        assert!(!names_no_workspace(&kept("member", &member)));
        let inline = "package = { name = \"dep\", version = \"1.0.0\", workspace = \"../work\" }\n";
        assert!(!names_no_workspace(&kept("inline", inline)));
        // What cannot be read says nothing.
        assert!(!names_no_workspace(&kept("broken", "[package\nworkspace")));
        assert!(!names_no_workspace(&tmp.path().join("none")));
    }

    #[test]
    fn members_are_below_their_workspace_where_the_manifests_say_so() {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        fs::create_dir_all(work.join("deep/member")).unwrap();
        let top = |text: &str| fs::write(work.join("Cargo.toml"), text).unwrap();
        assert!(!members_below(&work, &work));
        top("[workspace]\nmembers = ['deep/*', './other']\n");
        assert!(members_below(&work, &work));
        assert!(members_below(&work, &work.join("deep/member")));
        fs::write(
            work.join("deep/member/Cargo.toml"),
            "[package]\nname = 'member'\nworkspace = '../..'\n",
        )
        .unwrap();
        assert!(!members_below(&work, &work.join("deep/member")));
        assert!(members_below(&work, &work));
        for outside in ["['../beside']", "['/top']", "['deep/../../beside']"] {
            top(&format!("[workspace]\nmembers = {outside}\n"));
            assert!(!members_below(&work, &work), "{outside}");
        }
        top("[workspace\n");
        assert!(!members_below(&work, &work));
    }

    #[test]
    fn a_compiler_is_told_the_same_only_where_the_record_shows_it() {
        use crate::manifest::{CHOSEN_BUILT, CHOSEN_TESTED};
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        fs::create_dir_all(&work).unwrap();
        fs::write(work.join("Cargo.toml"), "[workspace]\nmembers = ['a']\n").unwrap();
        let job = |args: &[&str]| selecting(&work, &work, args);
        let said = job(&["check"]).chosen().unwrap().said.1;
        let told = |part: u32, primary, outside, described, package| Told {
            part,
            primary,
            outside,
            described,
            package,
        };
        let part = || Part {
            selection: true,
            ..Part::default()
        };
        let mut record = Manifest {
            parts: vec![part(), part(), part(), part(), part(), Part::default()],
            tellers: vec![(CHOSEN_BUILT, said), (CHOSEN_TESTED, said)],
            told: vec![
                // A member a build told that it is not primary.
                told(0, false, false, false, 5),
                // One a test told that it is.
                told(1, true, false, false, 6),
                // A description of one a build with other words told.
                told(2, true, false, true, 7),
                // A fetched crate, and one nothing is known of.
                told(3, false, true, false, 8),
                told(4, true, true, false, 0),
            ],
            packages: vec![(5, 0, false), (6, 1, true)],
            ..Manifest::default()
        };
        let alike = |record: &Manifest, args: &[&str]| told_alike(&job(args), record);
        assert_eq!(
            alike(&record, &["check"]),
            [true, true, false, true, false, false]
        );
        assert_eq!(
            alike(&record, &["build"]),
            [true, true, true, true, false, false]
        );
        // A test knows nothing of what a build told a member.
        assert_eq!(
            alike(&record, &["test"]),
            [false, true, true, true, false, false]
        );
        // Other words, a package named, and a command of unknown meaning.
        assert_eq!(
            alike(&record, &["build", "--workspace"]),
            [false, false, true, true, false, false]
        );
        assert_eq!(
            alike(&record, &["build", "-p", "a"]),
            [false, false, true, false, false, false]
        );
        assert_eq!(alike(&record, &["run"]), [false; 6]);
        // A build that told the package otherwise than the compiler was
        // told settles it against the test.
        record.packages = vec![(5, 0, false), (6, 0, false), (6, 1, true)];
        assert!(!alike(&record, &["check"])[1]);
        assert!(alike(&record, &["test"])[1]);
        // A workspace with a member kept elsewhere may make any package
        // primary, and a file of this workspace named from the top of
        // the filesystem makes the compiler one of this workspace's.
        record.inputs = vec![Input {
            root: roots::ABSOLUTE,
            path: work.join("a/src/lib.rs"),
            link: None,
            state: State::Absent,
        }];
        record.parts[0].inputs = vec![0];
        assert!(!alike(&record, &["check"])[0]);
        record.inputs[0].path = tmp.path().join("elsewhere/lib.rs");
        assert!(alike(&record, &["check"])[0]);
        fs::write(work.join("Cargo.toml"), "[workspace]\nmembers = ['../a']\n").unwrap();
        assert!(!alike(&record, &["check"])[3]);
        // Nothing is known of a record that says nothing.
        record.told.clear();
        assert_eq!(alike(&record, &["check"]), [false; 6]);
    }
}
