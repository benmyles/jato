//! Automatic, lock-safe cleanup of rustc incremental session directories and
//! shared `rust-analyzer` target directories.
//!
//! `rustc` cleans old session directories inside a single `<crate>-<hash>/`
//! directory, but Cargo never deletes older `<crate>-<hash>/` directories when
//! features, profiles, dependencies, or worktrees change the metadata hash.
//! Over a busy day across many checkouts, hundreds of gigabytes of orphaned
//! incremental sessions pile up inside target directories and shared
//! `rust-analyzer` target directories.
//!
//! This module bounds `<crate>-<hash>/` directories per crate (default: keep
//! the newest, never touching anything modified within the last hour or held
//! by any running `rustc` or Cargo process) and expires abandoned shared
//! `rust-analyzer` target directories.

mod retired;

#[cfg(target_os = "linux")]
pub(crate) use retired::tend as drain_retired;

/// Count retired state separately until a build has removed it.
pub(crate) fn reclaimable(target: &Path) -> (u64, u64) {
    let waiting = retired::visit(target, false, || false);
    (waiting.removed_dirs, waiting.reclaimed_bytes)
}

use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

/// Default number of newest `<crate>-<hash>` incremental directories kept per
/// crate in each Cargo profile directory. `0` disables automatic sweeping.
pub const DEFAULT_KEEP_INCREMENTAL: usize = 1;

/// Default minimum age (seconds) before an excess incremental directory may be
/// reclaimed. Protects active multi-branch / multi-feature workflows.
pub const DEFAULT_INCREMENTAL_GRACE_SECS: u64 = 3600;

/// Default maximum idle age (seconds) before even a crate's newest
/// `<crate>-<hash>` incremental directory is reclaimed (12 h; `0` disables).
/// Reseeded from Jato's CAS saved state when the crate is next compiled.
pub const DEFAULT_INCREMENTAL_MAX_AGE_SECS: u64 = 12 * 3600;

/// Default per-target byte cap for `incremental/` directories across all
/// profiles (2 GiB; `0` disables). Oldest unlocked crates past `grace` are
/// reclaimed first until the target fits under budget.
pub const DEFAULT_TARGET_INCREMENTAL_MAX_BYTES: u64 = 2 << 30;

/// Default per-target byte cap for `incremental/` inside shared
/// `<cache>-ra-targets/` directories (1 GiB; `0` disables). Shared analyzer
/// targets only run metadata checks and reseed from Jato's cache on demand.
pub const DEFAULT_RA_INCREMENTAL_MAX_BYTES: u64 = 1 << 30;

/// Default minimum interval (seconds) between opportunistic sweeps of the same
/// target directory so back-to-back builds pay only one `fstat`.
pub const DEFAULT_SWEEP_INTERVAL_SECS: u64 = 300;

// Finish the current crate, even if removing one session takes longer.
// Only routine, throttled cleanup can leave work for the next sweep.
struct ReclaimBudget {
    duration: Duration,
    deficit: fn(&Path) -> Option<u64>,
}

const AUTOMATIC_RECLAIM_BUDGET: ReclaimBudget = ReclaimBudget {
    duration: Duration::from_millis(250),
    deficit: crate::cas::filesystem_deficit,
};

/// Default maximum idle age (seconds) before an unowned directory inside
/// `<cache>-ra-targets/` is removed (3 d; `0` disables expiry).
pub const DEFAULT_RA_TARGET_MAX_AGE_SECS: u64 = 3 * 86_400;

/// Origin marker file stored inside each `<cache>-ra-targets/<hash>` directory
/// recording the canonical git common dir or workspace path it belongs to.
pub const RA_ORIGIN_FILE: &str = ".jato-ra-origin";

/// Grace period (seconds) before pruning an inactive RA target directory whose
/// recorded `.jato-ra-origin` path no longer exists on disk.
const ORPHAN_RA_ORIGIN_GRACE_SECS: u64 = 3600;

/// Minimum idle age (seconds) before an unlocked `*-working` incremental
/// session directory (left behind when `rustc` is killed mid-compile, e.g. a
/// cancelled `rust-analyzer` check or `Ctrl-C`) may be treated as orphaned and
/// reclaimed alongside its crate directory.
const ORPHAN_WORKING_GRACE_SECS: u64 = 6 * 3600;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SweepSummary {
    pub removed_dirs: u64,
    pub reclaimed_bytes: u64,
    pub remaining_dirs: u64,
    pub remaining_bytes: u64,
    pub targets_removed: u64,
    pub logs_removed: u64,
}

impl SweepSummary {
    pub fn merge(&mut self, other: Self) {
        self.removed_dirs += other.removed_dirs;
        self.reclaimed_bytes += other.reclaimed_bytes;
        self.remaining_dirs += other.remaining_dirs;
        self.remaining_bytes += other.remaining_bytes;
        self.targets_removed += other.targets_removed;
        self.logs_removed += other.logs_removed;
    }
}

pub fn keep_incremental() -> usize {
    env::var("JATO_KEEP_INCREMENTAL")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(DEFAULT_KEEP_INCREMENTAL)
}

pub fn incremental_grace() -> Duration {
    let secs = env::var("JATO_INCREMENTAL_GRACE")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(DEFAULT_INCREMENTAL_GRACE_SECS);
    Duration::from_secs(secs)
}

pub fn incremental_max_age() -> Option<Duration> {
    let secs = env::var("JATO_INCREMENTAL_MAX_AGE")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(DEFAULT_INCREMENTAL_MAX_AGE_SECS);
    (secs > 0).then(|| Duration::from_secs(secs))
}

fn parse_byte_budget(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(n) = s.parse::<u64>() {
        return Some(n);
    }
    let lower = s.to_ascii_lowercase();
    for (suffix, mult) in [
        ("gib", 1u64 << 30),
        ("gb", 1_000_000_000u64),
        ("g", 1u64 << 30),
        ("mib", 1u64 << 20),
        ("mb", 1_000_000u64),
        ("m", 1u64 << 20),
        ("kib", 1u64 << 10),
        ("kb", 1_000u64),
        ("k", 1u64 << 10),
    ] {
        if let Some(num) = lower.strip_suffix(suffix)
            && let Ok(n) = num.trim().parse::<u64>()
        {
            return n.checked_mul(mult);
        }
    }
    None
}

pub fn target_incremental_max_bytes() -> Option<u64> {
    let bytes = env::var("JATO_TARGET_INCREMENTAL_MAX_BYTES")
        .ok()
        .and_then(|v| parse_byte_budget(&v))
        .unwrap_or(DEFAULT_TARGET_INCREMENTAL_MAX_BYTES);
    (bytes > 0).then_some(bytes)
}

pub fn ra_target_incremental_max_bytes() -> Option<u64> {
    if let Some(bytes) = env::var("JATO_RA_INCREMENTAL_MAX_BYTES")
        .ok()
        .and_then(|v| parse_byte_budget(&v))
    {
        return (bytes > 0).then_some(bytes);
    }
    let default = DEFAULT_RA_INCREMENTAL_MAX_BYTES;
    match target_incremental_max_bytes() {
        Some(target_cap) => Some(default.min(target_cap)),
        None => Some(default),
    }
}

pub fn sweep_interval() -> Duration {
    let secs = env::var("JATO_SWEEP_INTERVAL")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(DEFAULT_SWEEP_INTERVAL_SECS);
    Duration::from_secs(secs)
}

pub fn ra_target_max_age() -> Option<Duration> {
    let secs = env::var("JATO_RA_TARGET_MAX_AGE")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(DEFAULT_RA_TARGET_MAX_AGE_SECS);
    (secs > 0).then(|| Duration::from_secs(secs))
}

/// Shared sibling directory holding per-repo `rust-analyzer` target dirs
/// (`<cache_parent>/<cache_name>-ra-targets`).
pub fn ra_target_root(cache_dir: &Path) -> PathBuf {
    let mut target_name = cache_dir
        .file_name()
        .unwrap_or_else(|| OsStr::new("jato"))
        .to_os_string();
    target_name.push("-ra-targets");
    cache_dir.with_file_name(target_name)
}

/// Parse a rustc incremental crate directory name `<crate>-<hash>` and return
/// the `<crate>` prefix. Rustc appends a base36 disambiguator hash (typically
/// 13 ASCII alphanumeric characters).
pub fn split_crate_hash(name: &str) -> Option<&str> {
    let (crate_name, hash) = name.rsplit_once('-')?;
    if crate_name.is_empty() || hash.len() < 8 || !hash.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    Some(crate_name)
}

/// Check whether a process with `pid` currently exists.
pub(crate) fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let ret = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if ret == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// A finished rustc session has a flat set of files. rustc gives its next
/// session a new name. Jato replaces an options file by rename. Either
/// changes the directory stamp. Count the blocks while Cargo works and use
/// the count only for a directory still there with that stamp. This is a
/// size estimate, never evidence that the state may be used or removed.
#[derive(Default)]
struct Sizes {
    sessions: HashMap<crate::observe::Stamp, u64>,
    used: std::cell::Cell<usize>,
}

impl Sizes {
    fn read(
        target: &Path,
        stable: impl Fn(crate::observe::Stamp) -> bool,
        mut send: impl FnMut(crate::observe::Stamp, u64) -> bool,
    ) {
        for inc in incremental_dirs(target) {
            for entry in fs::read_dir(inc).into_iter().flatten().flatten() {
                if !entry.file_type().is_ok_and(|ty| ty.is_dir())
                    || entry
                        .file_name()
                        .to_str()
                        .and_then(split_crate_hash)
                        .is_none()
                {
                    continue;
                }
                for session in fs::read_dir(entry.path()).into_iter().flatten().flatten() {
                    let name = session.file_name();
                    if !name.as_bytes().starts_with(b"s-") || name.as_bytes().ends_with(b"-working")
                    {
                        continue;
                    }
                    let Ok(meta) = session.metadata() else {
                        continue;
                    };
                    if !meta.is_dir() {
                        continue;
                    }
                    let stamp = crate::observe::Stamp::of(&meta);
                    if stable(stamp)
                        && let Some(bytes) = Self::flat(&session.path())
                        && !send(stamp, bytes)
                    {
                        return;
                    }
                }
            }
        }
    }

    fn flat(path: &Path) -> Option<u64> {
        let mut bytes = 0u64;
        for child in fs::read_dir(path).ok()? {
            let child = child.ok()?;
            let m = child.metadata().ok()?;
            if !m.is_file()
                || matches!(
                    child.file_name().as_bytes(),
                    b".cargo-lock" | b"CACHEDIR.TAG"
                )
            {
                return None;
            }
            bytes = bytes.saturating_add(m.blocks().saturating_mul(512));
        }
        Some(bytes)
    }

    fn bytes(&self, path: &Path) -> u64 {
        measure_tree(path, None, None, Some(self)).unwrap_or(0)
    }
}

/// The supervisor takes only the counts already available when it would
/// otherwise walk these directories itself. Dropping the receiver asks
/// the reader to stop. It holds no build, profile or session locks.
pub(crate) struct Counting {
    counts: std::sync::mpsc::Receiver<(crate::observe::Stamp, u64)>,
    _cancel: std::sync::mpsc::Sender<()>,
}

impl Counting {
    pub fn start(target: &Path, store: &crate::cas::Store) -> Option<Self> {
        let interval = sweep_interval();
        if interval.is_zero()
            || (keep_incremental() == 0
                && incremental_max_age().is_none()
                && target_incremental_max_bytes().is_none())
            || crate::cas::TargetUsage::pending(target, store.stamps(), interval).is_some()
        {
            return None;
        }
        // A long build can cross the interval while Cargo is running.
        // A short one drops the sender and cancels the wait.
        let delay = store.until_target_sweep(target, interval);
        let target = target.to_owned();
        let (cancel, until) = std::sync::mpsc::channel();
        let (tx, counts) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("jato-count".into())
            .spawn(move || {
                if !delay.is_zero()
                    && !matches!(
                        until.recv_timeout(delay),
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                    )
                {
                    return;
                }
                Sizes::read(&target, crate::stamps::stamp_at_rest, |stamp, bytes| {
                    tx.send((stamp, bytes)).is_ok()
                })
            })
            .ok()?;
        Some(Self {
            counts,
            _cancel: cancel,
        })
    }

    fn ready(self) -> Sizes {
        Sizes {
            sessions: self.counts.try_iter().collect(),
            ..Default::default()
        }
    }
}

/// Allocated disk bytes (512-byte blocks) of a path tree without following symlinks.
fn disk_bytes(path: &Path) -> u64 {
    allocated_bytes(path, None)
}

fn allocated_bytes(path: &Path, hardlinks: Option<&mut HashSet<(u64, u64)>>) -> u64 {
    measure_tree(path, hardlinks, None, None).unwrap_or(0)
}

/// For expiry, require every entry in the tree to be old enough.
/// A usage estimate alone can skip an unreadable entry.
fn measure_tree(
    path: &Path,
    mut hardlinks: Option<&mut HashSet<(u64, u64)>>,
    cutoff: Option<SystemTime>,
    sizes: Option<&Sizes>,
) -> Option<u64> {
    let old_enough =
        |m: &fs::Metadata| cutoff.is_none_or(|limit| m.modified().is_ok_and(|t| t <= limit));
    let meta = fs::symlink_metadata(path).ok()?;
    if !old_enough(&meta) {
        return None;
    }
    if !meta.is_dir() {
        return Some(if meta.is_file() {
            meta.blocks().saturating_mul(512)
        } else {
            0
        });
    }
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) if cutoff.is_none() => continue,
            Err(_) => return None,
        };
        for entry in entries {
            let pair = entry.and_then(|e| e.metadata().map(|m| (e, m)));
            let (entry, m) = match pair {
                Ok(pair) => pair,
                Err(_) if cutoff.is_none() => continue,
                Err(_) => return None,
            };
            if !old_enough(&m) {
                return None;
            }
            if m.is_dir() {
                if let Some(sizes) = sizes
                    && let Some(bytes) = sizes.sessions.get(&crate::observe::Stamp::of(&m))
                {
                    total = total.saturating_add(*bytes);
                    sizes.used.set(sizes.used.get() + 1);
                } else {
                    stack.push(entry.path());
                }
            } else if m.is_file() {
                if m.nlink() > 1
                    && let Some(seen) = &mut hardlinks
                    && !seen.insert((m.dev(), m.ino()))
                {
                    continue;
                }
                total = total.saturating_add(m.blocks().saturating_mul(512));
            }
        }
    }
    Some(total)
}

/// A concurrent fork can hold our open file description until exec.
/// End the reservation here so that, in particular, a dry run cannot
/// make an immediately following cleanup skip an idle target.
struct SweepLock {
    file: File,
    record: bool,
}

impl SweepLock {
    fn acquire(file: File) -> Option<Self> {
        file.try_lock().ok()?;
        Some(Self {
            file,
            record: false,
        })
    }
}

impl Drop for SweepLock {
    fn drop(&mut self) {
        if self.record {
            session_record_lock(&self.file, libc::F_UNLCK);
        }
        let _ = self.file.unlock();
    }
}

fn session_record_lock(file: &File, kind: libc::c_int) -> bool {
    let fl = libc::flock {
        l_type: kind as _,
        l_whence: libc::SEEK_SET as _,
        l_start: 0,
        l_len: 0,
        l_pid: 0,
    };
    #[cfg(target_os = "linux")]
    let op = libc::F_OFD_SETLK;
    #[cfg(not(target_os = "linux"))]
    let op = libc::F_SETLK;
    unsafe { libc::fcntl(file.as_raw_fd(), op, &fl) == 0 }
}

/// Stable and nightly rustc take flock on session files. Linux record
/// locks are independent of flock, so also cover older lockf users. Keep
/// both locks on the same open file until reclamation finishes.
fn try_session_lock(path: &Path) -> Option<SweepLock> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let opened = file.metadata().ok()?;
    if !opened.is_file() {
        return None;
    }
    let mut lock = SweepLock::acquire(file)?;
    if !session_record_lock(&lock.file, libc::F_WRLCK) {
        return None;
    }
    lock.record = true;
    let named = fs::symlink_metadata(path).ok()?;
    (opened.dev() == named.dev() && opened.ino() == named.ino()).then_some(lock)
}

fn lock_still_named(file: &File, path: &Path) -> bool {
    let Ok(open) = file.metadata() else {
        return false;
    };
    fs::symlink_metadata(path)
        .is_ok_and(|m| m.is_file() && open.dev() == m.dev() && open.ino() == m.ino())
}

/// Non-blockingly lock `<profile>/.cargo-lock` if it exists. Returns
/// `(held_lock, busy)`.
fn try_cargo_profile_lock(profile: &Path) -> (Option<SweepLock>, bool) {
    let path = profile.join(".cargo-lock");
    match OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(file) if file.metadata().is_ok_and(|m| m.is_file()) => {
            let lock = SweepLock::acquire(file).filter(|lock| lock_still_named(&lock.file, &path));
            let busy = lock.is_none();
            (lock, busy)
        }
        Ok(_) => (None, true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (None, false),
        Err(_) => (None, true),
    }
}

/// A target name can itself look like a disambiguated crate. Only a flat
/// rustc session belongs here. Leave unrecognized trees and links alone.
fn session_files_only(path: &Path) -> Option<()> {
    for entry in fs::read_dir(path).ok()? {
        let entry = entry.ok()?;
        if !entry.file_type().ok()?.is_file()
            || matches!(
                entry.file_name().as_bytes(),
                b"CACHEDIR.TAG" | b".cargo-lock"
            )
        {
            return None;
        }
    }
    Some(())
}

/// Check that a `<crate>-<hash>` directory has no live `-working` session and
/// no held `.lock` file. Returns the acquired lock files to hold while
/// deleting. An unlocked `*-working` directory whose own latest mtime is older
/// than `stale_working_cutoff` (6h) is treated as an orphan left behind by a
/// killed `rustc` and may be reclaimed once every `.lock` file in `crate_dir`
/// can be locked without waiting.
fn lock_finalized_crate_dir(
    crate_dir: &Path,
    stale_working_cutoff: Option<SystemTime>,
) -> Option<Vec<SweepLock>> {
    // The byte-limit pass can be using a path collected under a
    // previous profile lock. Reject a replacement before opening locks.
    if !is_real_dir(crate_dir) {
        return None;
    }
    let entries = fs::read_dir(crate_dir).ok()?;
    let mut locks = Vec::new();
    for entry in entries {
        let entry = entry.ok()?;
        let name = entry.file_name();
        let bytes = name.as_bytes();
        // What a quick check notes about the state goes with the state.
        if crate::diag::INC_NOTES.iter().any(|note| name == **note)
            && entry.file_type().ok()?.is_file()
        {
            continue;
        }
        if !bytes.starts_with(b"s-") {
            return None;
        }
        if bytes.ends_with(b".lock") {
            locks.push(try_session_lock(&entry.path())?);
            continue;
        }
        if !entry.file_type().ok()?.is_dir() {
            return None;
        }
        session_files_only(&entry.path())?;
        if bytes.ends_with(b"-working") {
            let cutoff = stale_working_cutoff?;
            let latest = dir_latest_mtime(&entry.path())?;
            if latest >= cutoff {
                return None;
            }
        }
    }
    Some(locks)
}

pub(crate) fn dir_latest_mtime(dir: &Path) -> Option<SystemTime> {
    let meta = fs::symlink_metadata(dir).ok()?;
    if !meta.is_dir() {
        return None;
    }
    let mut latest = meta.modified().ok()?;
    for entry in fs::read_dir(dir).ok()? {
        latest = latest.max(entry.ok()?.metadata().ok()?.modified().ok()?);
    }
    Some(latest)
}

pub(crate) fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
}

fn inside_target(path: &Path) -> bool {
    is_real_dir(path)
        && fs::symlink_metadata(path.join("CACHEDIR.TAG"))
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

/// Discover `<target>/<profile>/incremental` and
/// `<target>/<triple>/<profile>/incremental` directories without crossing
/// symlinks.
fn incremental_dirs(target: &Path) -> Vec<PathBuf> {
    if !is_real_dir(target) {
        return Vec::new();
    }
    let mut found = Vec::new();
    let Ok(level1) = fs::read_dir(target) else {
        return found;
    };
    for e1 in level1.flatten() {
        let p1 = e1.path();
        if e1.file_name() == retired::NAME || !inside_target(&p1) {
            continue;
        }
        let inc1 = p1.join("incremental");
        if inside_target(&inc1) {
            found.push(inc1);
        }
        let Ok(level2) = fs::read_dir(&p1) else {
            continue;
        };
        for e2 in level2.flatten() {
            let p2 = e2.path();
            if !is_real_dir(&p2) {
                continue;
            }
            let inc2 = p2.join("incremental");
            if inside_target(&inc2) && inside_target(&p2) {
                found.push(inc2);
            }
        }
    }
    found.sort();
    found
}

/// Reclaim only work directories from a dead publisher. The directory lock
/// also protects live producers on hosts or PID namespaces with different PID
/// tables. The ordinary compiler's finished sessions are outside this tree.
pub(crate) fn reap_saved_stages(parent: &Path, now: SystemTime, limit: u64) -> SweepSummary {
    let mut summary = SweepSummary::default();
    let Ok(parent) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(parent)
    else {
        return summary;
    };
    // Keep all removals anchored in this directory if Cargo moves or cleans
    // the target while we sweep it.
    let fd_root = if cfg!(target_os = "linux") {
        "/proc/self/fd"
    } else {
        "/dev/fd"
    };
    let Ok(entries) = fs::read_dir(Path::new(fd_root).join(parent.as_raw_fd().to_string())) else {
        return summary;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some((pid, suffix)) = name
            .to_str()
            .and_then(|s| s.strip_prefix('p'))
            .and_then(|s| s.split_once('-'))
        else {
            continue;
        };
        if pid.is_empty()
            || !pid.bytes().all(|c| c.is_ascii_digit())
            || suffix.len() != 12
            || !suffix.bytes().all(|c| c.is_ascii_alphanumeric())
        {
            continue;
        }
        let Ok(pid) = pid.parse::<i32>() else {
            continue;
        };
        if pid <= 0 {
            continue;
        }
        let path = entry.path();
        // A recent live PID may still be claiming the directory. An old,
        // unlocked directory can belong to a recycled PID or a different PID
        // namespace. Its kernel lock is authoritative in either case.
        if pid_alive(pid as u32)
            && !fs::symlink_metadata(&path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| now.duration_since(t).ok())
                .is_some_and(|age| age >= Duration::from_secs(3600))
        {
            continue;
        }
        let Ok(owner) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&path)
        else {
            continue;
        };
        if owner.try_lock().is_err() {
            continue;
        }
        let Ok(held) = owner.metadata() else { continue };
        if !fs::symlink_metadata(&path)
            .is_ok_and(|m| m.dev() == held.dev() && m.ino() == held.ino())
        {
            continue;
        }
        let bytes = disk_bytes(&path);
        if fs::remove_dir_all(&path).is_ok() {
            summary.removed_dirs += 1;
            summary.reclaimed_bytes += bytes;
            if summary.removed_dirs >= limit {
                break;
            }
        }
    }
    summary
}

/// Remove leaked `.jato-time-<pid>-<serial>` probes left by killed builds.
fn sweep_leaked_time_probes(target: &Path, now: SystemTime) {
    let Ok(entries) = fs::read_dir(target) else {
        return;
    };
    let cutoff = now.checked_sub(Duration::from_secs(3600)).unwrap_or(now);
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(rest) = name.strip_prefix(".jato-time-") else {
            continue;
        };
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let old = meta.modified().is_ok_and(|t| t < cutoff);
        let dead = rest
            .split('-')
            .next()
            .and_then(|p| p.parse::<u32>().ok())
            .is_some_and(|pid| !pid_alive(pid));
        if old && dead {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
pub(crate) fn sweep_target_incremental_at(
    target: &Path,
    keep: usize,
    grace: Duration,
    now: SystemTime,
) -> SweepSummary {
    sweep_target_incremental_bounded_at(target, keep, grace, None, None, now)
}

/// Another Cargo can finalize a session after we checked the crate.
/// Only reclaim sessions covered by the locks acquired in that check.
/// Rustc names both the working and final directory after the lock stem.
fn protected_by_held_lock(session: &Path, locks: &HashSet<(u64, u64)>) -> bool {
    let Some(name) = session.file_name() else {
        return false;
    };
    let name = name.as_bytes();
    let Some(separator) = name.iter().rposition(|&b| b == b'-') else {
        return false;
    };
    let mut stem = OsStr::from_bytes(&name[..separator]).to_os_string();
    stem.push(".lock");
    let lock = session.with_file_name(stem);
    fs::symlink_metadata(lock).is_ok_and(|m| m.is_file() && locks.contains(&(m.dev(), m.ino())))
}

fn reclaim_crate_dir(
    path: &Path,
    busy: bool,
    stale_working_cutoff: Option<SystemTime>,
    summary: &mut SweepSummary,
    seen: SystemTime,
    measured: Option<u64>,
    remove: impl FnOnce(&Path) -> std::io::Result<()>,
) -> Option<u64> {
    let session_locks = lock_finalized_crate_dir(path, stale_working_cutoff)?;
    // A later pass can reacquire the Cargo profile lock after a different
    // build has refreshed this crate. Never act on its previous age then.
    if dir_latest_mtime(path)? != seen {
        return None;
    }
    if !busy {
        // The byte-limit pass just counted every file. Use that same
        // snapshot for both sides of the accounting on a full removal.
        let bytes = measured.unwrap_or_else(|| disk_bytes(path));
        if remove(path).is_ok() {
            summary.removed_dirs += 1;
            summary.reclaimed_bytes += bytes;
            return Some(bytes);
        }
    } else if let Ok(children) = fs::read_dir(path) {
        // While Cargo holds the profile lock, reclaim finalized (or stale
        // orphaned `-working`) unlocked `s-*` session subdirectories so the
        // parent `<crate>-<hash>` stays intact for concurrent rustc.
        let held = session_locks
            .iter()
            .filter_map(|lock| lock.file.metadata().ok().map(|m| (m.dev(), m.ino())))
            .collect();
        let mut reclaimed = 0u64;
        for child in children.flatten() {
            let cname = child.file_name();
            let cbytes = cname.as_bytes();
            let cpath = child.path();
            if cbytes.starts_with(b"s-")
                && is_real_dir(&cpath)
                && protected_by_held_lock(&cpath, &held)
            {
                let is_working = cbytes.ends_with(b"-working");
                let stale_working = is_working
                    && stale_working_cutoff.is_some_and(|cutoff| {
                        dir_latest_mtime(&cpath).is_some_and(|latest| latest < cutoff)
                    });
                if is_working && !stale_working {
                    continue;
                }
                let bytes = disk_bytes(&cpath);
                if fs::remove_dir_all(&cpath).is_ok() {
                    summary.removed_dirs += 1;
                    summary.reclaimed_bytes += bytes;
                    reclaimed += bytes;
                }
            }
        }
        if reclaimed > 0 {
            return Some(reclaimed);
        }
    }
    None
}

pub(crate) fn sweep_target_incremental_bounded_at(
    target: &Path,
    keep: usize,
    grace: Duration,
    max_age: Option<Duration>,
    max_bytes: Option<u64>,
    now: SystemTime,
) -> SweepSummary {
    measured_target_sweep(
        target,
        keep,
        grace,
        max_age,
        max_bytes,
        now,
        None,
        &|_, _| false,
        &Sizes::default(),
        None,
    )
    .0
}

#[allow(clippy::too_many_arguments)]
fn measured_target_sweep(
    target: &Path,
    keep: usize,
    grace: Duration,
    max_age: Option<Duration>,
    max_bytes: Option<u64>,
    now: SystemTime,
    mut budget: Option<ReclaimBudget>,
    newest: &dyn Fn(&Path, SystemTime) -> bool,
    sizes: &Sizes,
    mut batch: Option<&mut retired::Batch>,
) -> (SweepSummary, Duration, bool) {
    let mut reclaim_time = Duration::ZERO;
    let mut deferred = false;
    let mut reclaim =
        |path: &Path, busy, locked: bool, cutoff, summary: &mut SweepSummary, seen, bytes| {
            if summary.removed_dirs != 0
                && let Some(limit) = budget.take_if(|limit| reclaim_time >= limit.duration)
            {
                // One space check per slow sweep. Fall back to a full pass
                // under disk pressure or when the filesystem cannot tell us.
                deferred = (limit.deficit)(target) == Some(0);
            }
            if deferred {
                return None;
            }
            let started = Instant::now();
            // A busy profile removes only individual sessions. A missing
            // profile lock also keeps the old, immediate path.
            let mut moved = false;
            let removed = reclaim_crate_dir(path, busy, cutoff, summary, seen, bytes, |path| {
                if locked
                    && batch
                        .as_ref()
                        .is_some_and(|b| b.take(target, path).is_some())
                {
                    moved = true;
                    Ok(())
                } else {
                    fs::remove_dir_all(path)
                }
            });
            if moved && let (Some(batch), Some(bytes)) = (batch.as_deref_mut(), removed) {
                batch.dirs += 1;
                batch.bytes += bytes;
            }
            reclaim_time += started.elapsed();
            removed
        };
    let mut summary = SweepSummary::default();
    if !is_real_dir(target) {
        return (summary, reclaim_time, deferred);
    }
    sweep_leaked_time_probes(target, now);
    let stale_working_cutoff = now.checked_sub(Duration::from_secs(ORPHAN_WORKING_GRACE_SECS));
    // Candidates remaining after Pass 1 that are past `grace`, eligible for
    // Pass 2 LRU reclamation if the target exceeds `max_bytes`.
    let mut evictable: Vec<(SystemTime, u64, PathBuf, PathBuf)> = Vec::new();
    for inc in incremental_dirs(target) {
        let Some(profile) = inc.parent() else {
            continue;
        };
        let (cargo_lock, busy) = try_cargo_profile_lock(profile);
        crate::elsewhere::drop_old_notes(&inc, now);
        let Ok(entries) = fs::read_dir(&inc) else {
            continue;
        };
        let mut groups: HashMap<String, Vec<(SystemTime, PathBuf)>> = HashMap::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !is_real_dir(&path) {
                continue;
            }
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if name_str == crate::incremental::STAGING {
                summary.merge(reap_saved_stages(&path, now, 8));
                let _ = fs::remove_dir(&path);
                continue;
            }
            let Some(crate_name) = split_crate_hash(name_str) else {
                continue;
            };
            let mtime = dir_latest_mtime(&path).unwrap_or(now);
            groups
                .entry(crate_name.to_owned())
                .or_default()
                .push((mtime, path));
        }
        for mut items in groups.into_values() {
            items.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
            for (idx, (mtime, path)) in items.into_iter().enumerate() {
                let age = now.duration_since(mtime).unwrap_or_default();
                let in_grace = age < grace;
                let aged_out = max_age.is_some_and(|ma| age >= ma);
                let excess = keep > 0 && idx >= keep;
                // Other checkouts compile the crate from it, too.
                let newest = !in_grace && !aged_out && newest(&path, mtime);
                let should_reclaim = !in_grace && !newest && (excess || aged_out);
                if should_reclaim
                    && reclaim(
                        &path,
                        busy,
                        cargo_lock.is_some(),
                        stale_working_cutoff,
                        &mut summary,
                        mtime,
                        None,
                    )
                    .is_some()
                {
                    if busy && is_real_dir(&path) {
                        summary.remaining_dirs += 1;
                        summary.remaining_bytes += disk_bytes(&path);
                    }
                    continue;
                }
                let bytes = sizes.bytes(&path);
                summary.remaining_dirs += 1;
                summary.remaining_bytes += bytes;
                if !in_grace && !newest && max_bytes.is_some() {
                    evictable.push((mtime, bytes, path, profile.to_path_buf()));
                }
            }
        }
    }
    if let Some(cap) = max_bytes
        && summary.remaining_bytes > cap
        && !evictable.is_empty()
    {
        // Reclaim oldest unlocked idle crate dirs first until the target fits
        // under its per-target byte budget.
        evictable.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));
        let mut profile_locks: HashMap<PathBuf, (Option<SweepLock>, bool)> = HashMap::new();
        for (mtime, prev_bytes, path, profile) in evictable {
            if summary.remaining_bytes <= cap {
                break;
            }
            let (cargo_lock, busy) = profile_locks
                .entry(profile.clone())
                .or_insert_with(|| try_cargo_profile_lock(&profile));
            let busy = *busy;
            if let Some(reclaimed) = reclaim(
                &path,
                busy,
                cargo_lock.is_some(),
                stale_working_cutoff,
                &mut summary,
                mtime,
                Some(prev_bytes),
            ) {
                summary.remaining_bytes = summary.remaining_bytes.saturating_sub(reclaimed);
                if !busy || !is_real_dir(&path) {
                    summary.remaining_dirs = summary.remaining_dirs.saturating_sub(1);
                    if prev_bytes > reclaimed {
                        summary.remaining_bytes = summary
                            .remaining_bytes
                            .saturating_sub(prev_bytes - reclaimed);
                    }
                }
            }
        }
    }
    (summary, reclaim_time, deferred)
}

/// Sweep a single `incremental` directory directly (used for isolated
/// `diag/<overlay>/inc` and `direct-test/<overlay>/inc` directories where the
/// caller already holds the overlay OFD lock, so there is no Cargo
/// `.cargo-lock` profile wrapper). `remove` takes a crate's directory away.
pub(crate) fn sweep_incremental_dir_at(
    inc_dir: &Path,
    keep: usize,
    grace: Duration,
    max_age: Option<Duration>,
    max_bytes: Option<u64>,
    now: SystemTime,
    remove: fn(&Path) -> std::io::Result<()>,
) -> SweepSummary {
    let mut summary = SweepSummary::default();
    if !is_real_dir(inc_dir) {
        return summary;
    }
    let stale_working_cutoff = now.checked_sub(Duration::from_secs(ORPHAN_WORKING_GRACE_SECS));
    let Ok(entries) = fs::read_dir(inc_dir) else {
        return summary;
    };
    let mut groups: HashMap<String, Vec<(SystemTime, PathBuf)>> = HashMap::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !is_real_dir(&path) {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(crate_name) = split_crate_hash(name_str) else {
            continue;
        };
        if crate::overlay::is_put_aside(name_str) {
            continue;
        }
        let mtime = dir_latest_mtime(&path).unwrap_or(now);
        groups
            .entry(crate_name.to_owned())
            .or_default()
            .push((mtime, path));
    }
    let mut evictable: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
    for mut items in groups.into_values() {
        items.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        for (idx, (mtime, path)) in items.into_iter().enumerate() {
            let age = now.duration_since(mtime).unwrap_or_default();
            let in_grace = age < grace;
            let aged_out = max_age.is_some_and(|ma| age >= ma);
            let excess = keep > 0 && idx >= keep;
            let should_reclaim = !in_grace && (excess || aged_out);
            if should_reclaim
                && reclaim_crate_dir(
                    &path,
                    false,
                    stale_working_cutoff,
                    &mut summary,
                    mtime,
                    None,
                    remove,
                )
                .is_some()
            {
                continue;
            }
            let bytes = disk_bytes(&path);
            summary.remaining_dirs += 1;
            summary.remaining_bytes += bytes;
            if !in_grace && max_bytes.is_some() {
                evictable.push((mtime, bytes, path));
            }
        }
    }
    if let Some(cap) = max_bytes
        && summary.remaining_bytes > cap
        && !evictable.is_empty()
    {
        evictable.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));
        for (mtime, prev_bytes, path) in evictable {
            if summary.remaining_bytes <= cap {
                break;
            }
            if let Some(reclaimed) = reclaim_crate_dir(
                &path,
                false,
                stale_working_cutoff,
                &mut summary,
                mtime,
                Some(prev_bytes),
                remove,
            ) {
                summary.remaining_dirs = summary.remaining_dirs.saturating_sub(1);
                summary.remaining_bytes = summary
                    .remaining_bytes
                    .saturating_sub(reclaimed.max(prev_bytes));
            }
        }
    }
    summary
}

/// Sweep a per-overlay `cache/` directory containing either per-stem files
/// (`<crate>-<16hex>.{rmeta,meta,verdict}` in `diag`) or per-unit directories
/// (`<crate>-<16hex>/` in `direct-test`). Caller holds the overlay OFD lock.
pub(crate) fn sweep_overlay_cache_at(
    cache_dir: &Path,
    keep_per_crate: usize,
    grace: Duration,
    max_age: Option<Duration>,
    max_bytes: u64,
    now: SystemTime,
) -> SweepSummary {
    let mut summary = SweepSummary::default();
    if !is_real_dir(cache_dir) {
        return summary;
    }
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return summary;
    };
    // Group by `(crate_prefix, stem)` so sibling `.rmeta`/`.meta`/`.verdict`
    // files are always kept or removed together.
    struct CacheItem {
        mtime: SystemTime,
        bytes: u64,
        paths: Vec<(PathBuf, bool)>, // (path, is_dir)
    }
    let mut by_crate: HashMap<String, HashMap<String, CacheItem>> = HashMap::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let is_dir = meta.is_dir();
        if !is_dir && !meta.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let stem = if is_dir {
            name_str
        } else {
            match name_str.rsplit_once('.') {
                Some((s, _)) if !s.is_empty() => s,
                _ => name_str,
            }
        };
        let crate_prefix = match stem.rsplit_once('-') {
            Some((prefix, hash))
                if !prefix.is_empty()
                    && hash.len() == 16
                    && hash.bytes().all(|b| b.is_ascii_hexdigit()) =>
            {
                prefix
            }
            _ => stem,
        };
        let mtime = if is_dir {
            dir_latest_mtime(&path).unwrap_or(now)
        } else {
            meta.modified().unwrap_or(now)
        };
        let bytes = if is_dir {
            disk_bytes(&path)
        } else {
            meta.blocks().saturating_mul(512)
        };
        let item = by_crate
            .entry(crate_prefix.to_owned())
            .or_default()
            .entry(stem.to_owned())
            .or_insert_with(|| CacheItem {
                mtime,
                bytes: 0,
                paths: Vec::new(),
            });
        if mtime > item.mtime {
            item.mtime = mtime;
        }
        item.bytes = item.bytes.saturating_add(bytes);
        item.paths.push((path, is_dir));
    }

    let remove_item = |item: &CacheItem, summary: &mut SweepSummary| {
        let mut removed_any = false;
        for (p, is_dir) in &item.paths {
            let ok = if *is_dir {
                fs::remove_dir_all(p).is_ok()
            } else {
                fs::remove_file(p).is_ok()
            };
            if ok {
                removed_any = true;
            }
        }
        if removed_any {
            summary.removed_dirs += 1;
            summary.reclaimed_bytes = summary.reclaimed_bytes.saturating_add(item.bytes);
        }
    };

    let mut evictable: Vec<(SystemTime, CacheItem)> = Vec::new();
    for stems in by_crate.into_values() {
        let mut items: Vec<CacheItem> = stems.into_values().collect();
        items.sort_by_key(|a| std::cmp::Reverse(a.mtime));
        for (idx, item) in items.into_iter().enumerate() {
            let age = now.duration_since(item.mtime).unwrap_or_default();
            let in_grace = age < grace;
            let aged_out = max_age.is_some_and(|ma| age >= ma);
            let excess = keep_per_crate > 0 && idx >= keep_per_crate;
            if !in_grace && (excess || aged_out) {
                remove_item(&item, &mut summary);
                continue;
            }
            summary.remaining_dirs += 1;
            summary.remaining_bytes = summary.remaining_bytes.saturating_add(item.bytes);
            if !in_grace {
                evictable.push((item.mtime, item));
            }
        }
    }
    if summary.remaining_bytes > max_bytes && !evictable.is_empty() {
        evictable.sort_by_key(|a| a.0);
        for (_, item) in evictable {
            if summary.remaining_bytes <= max_bytes {
                break;
            }
            summary.remaining_dirs = summary.remaining_dirs.saturating_sub(1);
            summary.remaining_bytes = summary.remaining_bytes.saturating_sub(item.bytes);
            remove_item(&item, &mut summary);
        }
    }
    summary
}

/// Lightweight per-overlay sweep throttle using `<overlay>/.last-swept` mtime
/// (avoids MDBX writes when sweeping isolated `diag`/`direct-test` overlays).
pub(crate) fn overlay_sweep_due(overlay_dir: &Path, interval: Duration, now: SystemTime) -> bool {
    if interval.is_zero() {
        return true;
    }
    let marker = overlay_dir.join(".last-swept");
    match fs::metadata(&marker).and_then(|m| m.modified()) {
        Ok(last) => now.duration_since(last).unwrap_or_default() >= interval,
        Err(_) => true,
    }
}

pub(crate) enum After {
    Hit,
    Cargo,
}

impl After {
    /// A whole hit adds no incremental state. When there is room it can
    /// leave the next sweep to a build, up to one grace period or one
    /// hour. Leave the last sweep time alone so hits cannot put it off
    /// indefinitely, and keep any explicit interval.
    fn interval(&self, usual: Duration, grace: Duration, explicit: bool, room: bool) -> Duration {
        if matches!(self, Self::Hit) && !explicit && room {
            usual.max(grace.min(Duration::from_secs(3600)))
        } else {
            usual
        }
    }
}

/// Opportunistically sweep `target` after a build finishes, throttled per
/// target directory via the `targets` table in `index-v3.mdbx` (zero lock
/// files created).
pub fn maybe_sweep_target<'a>(
    target: &'a Path,
    store: &mut crate::cas::Store,
    after: After,
    counting: Option<Counting>,
) -> Option<crate::cas::TargetUsage<'a>> {
    let keep = keep_incremental();
    let max_age = incremental_max_age();
    let max_bytes = target_incremental_max_bytes();
    if keep == 0 && max_age.is_none() && max_bytes.is_none() {
        return None;
    }
    let interval = sweep_interval();
    if !interval.is_zero() {
        if !store.target_sweep_due(target, interval) {
            return None;
        }
        if let Some(usage) = crate::cas::TargetUsage::pending(target, store.stamps(), interval) {
            return Some(usage);
        }
    }
    let started = Instant::now();
    let room = crate::cas::filesystem_deficit(target) == Some(0);
    let grace = incremental_grace();
    let next = after.interval(
        interval,
        grace,
        env::var_os("JATO_SWEEP_INTERVAL").is_some(),
        room,
    );
    if next > interval && !store.target_sweep_due(target, next) {
        return None;
    }
    // The newest state of a command is what other checkouts start from. It
    // stays for as long as state is kept at all, unless room is short.
    let copies = (crate::command::saved_state_wanted() && room)
        .then(|| crate::elsewhere::Copies::of(store, target))
        .flatten();
    let sizes = counting.map(Counting::ready).unwrap_or_default();
    let mut batch = retired::Batch::default();
    let later =
        cfg!(target_os = "linux") && room && !interval.is_zero() && matches!(after, After::Cargo);
    let (mut summary, reclaim, deferred) = measured_target_sweep(
        target,
        keep,
        grace,
        max_age,
        max_bytes,
        SystemTime::now(),
        (!interval.is_zero()).then_some(AUTOMATIC_RECLAIM_BUDGET),
        &|crate_dir, at| {
            copies
                .as_ref()
                .is_some_and(|copies| copies.is_newest(crate_dir, at))
        },
        &sizes,
        later.then_some(&mut batch),
    );
    // Renamed crates no longer count against the live state limit,
    // but the bytes are reclaimed only when a worker unlinks them.
    summary.removed_dirs -= batch.dirs;
    summary.reclaimed_bytes -= batch.bytes;
    if !room || interval.is_zero() {
        summary.merge(retired::visit(target, true, || false));
    }
    let line = format!(
        "incremental sweep scan_ms={} reclaim_ms={} removed_dirs={} reclaimed_bytes={} remaining_dirs={} remaining_bytes={} deferred={deferred} counted_sessions={} retired_dirs={} retired_bytes={}",
        started.elapsed().saturating_sub(reclaim).as_millis(),
        reclaim.as_millis(),
        summary.removed_dirs,
        summary.reclaimed_bytes,
        summary.remaining_dirs,
        summary.remaining_bytes,
        sizes.used.get(),
        batch.dirs,
        batch.bytes,
    );
    crate::why::build_event("cargo", &line);
    crate::command::log("cargo", line);
    if summary.removed_dirs > 0 {
        store.count("incremental_swept_dirs", summary.removed_dirs);
        store.count("incremental_swept_bytes", summary.reclaimed_bytes);
        crate::command::log(
            "sweep",
            format_args!(
                "{}: reclaimed {} incremental dirs ({:.1} MiB), {} remaining ({:.1} MiB)",
                target.display(),
                summary.removed_dirs,
                summary.reclaimed_bytes as f64 / (1024.0 * 1024.0),
                summary.remaining_dirs,
                summary.remaining_bytes as f64 / (1024.0 * 1024.0),
            ),
        );
    }
    Some(crate::cas::TargetUsage::new(
        target,
        summary.remaining_dirs,
        summary.remaining_bytes,
    ))
}

/// Latest activity time inside an RA target directory (checking root and
/// standard Cargo profile subdirectories without walking the entire tree).
fn ra_target_activity(dir: &Path) -> Option<SystemTime> {
    let mut latest = dir_latest_mtime(dir)?;
    for sub in ["debug", "release"] {
        let profile = dir.join(sub);
        if !is_real_dir(&profile) {
            continue;
        }
        latest = latest.max(dir_latest_mtime(&profile)?);
        for nested in ["incremental", "deps", "build"] {
            let p = profile.join(nested);
            if is_real_dir(&p)
                && let Ok(meta) = fs::symlink_metadata(&p)
                && let Ok(t) = meta.modified()
                && t > latest
            {
                latest = t;
            }
        }
    }
    Some(latest)
}

/// An analyzer build can disable incremental compilation, so discover
/// profiles independently of any incremental directories. Keep the
/// legacy and split Cargo locks and rustc's own locks until removal.
fn lock_abandoned_ra_target(
    cache_dir: &Path,
    target: &Path,
    now: SystemTime,
) -> Option<(crate::ofd_lock::OfdLock, Vec<SweepLock>)> {
    let canonical = fs::canonicalize(target).ok()?;
    let target_lock = crate::ofd_lock::OfdLock::try_lock(
        cache_dir,
        "targets",
        crate::ofd_lock::key_offset("jato target lock v1", canonical.as_os_str().as_bytes()),
    )
    .ok()??;
    let cutoff = now.checked_sub(Duration::from_secs(ORPHAN_WORKING_GRACE_SECS));
    let mut held = Vec::new();
    let mut profile = |path: &Path| -> Option<()> {
        for name in [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"] {
            let lock = path.join(name);
            match fs::symlink_metadata(&lock) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Ok(m) if m.is_file() => held.push(try_session_lock(&lock)?),
                _ => return None,
            }
        }
        let incremental = path.join("incremental");
        match fs::symlink_metadata(&incremental) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(()),
            Ok(m) if m.is_dir() => (),
            _ => return None,
        }
        for entry in fs::read_dir(incremental).ok()? {
            let entry = entry.ok()?;
            if entry.file_type().ok()?.is_dir() {
                held.extend(lock_finalized_crate_dir(&entry.path(), cutoff)?);
            }
        }
        Some(())
    };
    for top in fs::read_dir(target).ok()? {
        let top = top.ok()?;
        if !top.file_type().ok()?.is_dir() {
            continue;
        }
        profile(&top.path())?;
        for nested in fs::read_dir(top.path()).ok()? {
            let nested = nested.ok()?;
            if nested.file_type().ok()?.is_dir() {
                profile(&nested.path())?;
            }
        }
    }
    Some((target_lock, held))
}

/// Sweep stale `backend-*.log` files in `<cache>/rust-analyzer/`, keeping the
/// 12 newest and anything modified in the last hour.
pub(crate) fn sweep_ra_logs_at(cache_dir: &Path, now: SystemTime) -> u64 {
    let Ok(dir) = crate::target_cleanup::Directory::in_cache(cache_dir, "rust-analyzer") else {
        return 0;
    };
    let Ok(entries) = dir.entries() else {
        return 0;
    };
    let mut logs: Vec<(SystemTime, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !(name.starts_with("backend-") && name.ends_with(".log")) {
            continue;
        }
        let path = entry.path();
        if let Ok(meta) = fs::symlink_metadata(&path)
            && meta.is_file()
            && let Ok(mtime) = meta.modified()
        {
            logs.push((mtime, path));
        }
    }
    logs.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    let mut removed = 0u64;
    let grace = Duration::from_secs(3600);
    for (mtime, path) in logs.into_iter().skip(12) {
        if now.duration_since(mtime).unwrap_or_default() < grace {
            continue;
        }
        if dir.remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Publish an origin marker without writing through a previous marker.
/// The target is shared by the editor and its separate Cargo checker.
pub fn write_ra_origin(dir: &crate::target_cleanup::Directory, origin: &Path) {
    let target = dir.anchored();
    if origin.is_absolute() && !read_ra_origin(&target).is_ok_and(|p| p == origin) {
        use std::io::Write;
        if let Ok(mut file) = tempfile::NamedTempFile::new_in(&target)
            && file.write_all(origin.as_os_str().as_bytes()).is_ok()
        {
            let _ = file.persist(target.join(RA_ORIGIN_FILE));
        }
    }
}

/// Distinguish a missing marker (old check targets can borrow one) from
/// an unreadable or malformed marker, which never authorizes removal.
fn read_ra_origin(dir: &Path) -> std::io::Result<PathBuf> {
    use std::io::{Error, ErrorKind, Read};
    let invalid = || Error::new(ErrorKind::InvalidData, "invalid analyzer origin");
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join(RA_ORIGIN_FILE))?;
    let meta = file.metadata()?;
    const LIMIT: u64 = 64 * 1024;
    if !meta.is_file() || meta.len() > LIMIT {
        return Err(invalid());
    }
    let mut raw = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut raw)?;
    let path = Path::new(OsStr::from_bytes(&raw));
    if !path.is_absolute() || raw.contains(&0) || raw.len() as u64 != meta.len() {
        return Err(invalid());
    }
    Ok(path.to_owned())
}

fn ra_origin_deleted(dir: &Path) -> bool {
    let origin = match read_ra_origin(dir) {
        Ok(path) => path,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let Some(base) = dir
                .file_name()
                .and_then(OsStr::to_str)
                .and_then(|s| s.strip_suffix("-check"))
            else {
                return false;
            };
            let primary = dir.with_file_name(base);
            if !is_real_dir(&primary) {
                return false;
            }
            let Ok(path) = read_ra_origin(&primary) else {
                return false;
            };
            path
        }
        Err(_) => return false,
    };
    // A newline can be part of the actual path. Only count a missing
    // origin if neither the raw spelling nor the line form exists.
    let missing = |path: &Path| {
        fs::symlink_metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    };
    let raw = origin.as_os_str().as_bytes();
    let line = raw
        .strip_suffix(b"\r\n")
        .or_else(|| raw.strip_suffix(b"\n"));
    missing(&origin) && line.is_none_or(|bytes| missing(Path::new(OsStr::from_bytes(bytes))))
}

/// The daemon creates a 16-digit digest, an optional positive shard
/// number, then an optional suffix for the check target.
fn analyzer_target_name(name: &str) -> bool {
    let name = name.strip_suffix("-check").unwrap_or(name);
    let stem = match name.split_once("-s") {
        Some((stem, shard))
            if !shard.starts_with('0')
                && shard.bytes().all(|b| b.is_ascii_digit())
                && shard.parse::<u32>().is_ok() =>
        {
            stem
        }
        Some(_) => return false,
        None => name,
    };
    stem.len() == 16
        && stem
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// Sweep all shared `rust-analyzer` target directories in `<cache>-ra-targets`
/// (incremental session bounding + expiry of abandoned target dirs) and old
/// backend logs.
pub fn sweep_ra_targets(cache_dir: &Path, active_targets: &HashSet<PathBuf>) -> SweepSummary {
    sweep_ra_targets_with_report(cache_dir, active_targets).0
}

/// Same as `sweep_ra_targets`, additionally returning per-target remaining
/// `(target_dir, remaining_dirs, remaining_bytes)` entries so callers record
/// each RA target individually without double-counting under `<cache>-ra-targets`.
pub fn sweep_ra_targets_with_report(
    cache_dir: &Path,
    active_targets: &HashSet<PathBuf>,
) -> (SweepSummary, Vec<(PathBuf, u64, u64)>) {
    sweep_ra_targets_detailed_at(
        cache_dir,
        active_targets,
        keep_incremental(),
        incremental_grace(),
        incremental_max_age(),
        ra_target_incremental_max_bytes(),
        ra_target_max_age(),
        SystemTime::now(),
    )
}

#[cfg(test)]
pub(crate) fn sweep_ra_targets_at(
    cache_dir: &Path,
    active_targets: &HashSet<PathBuf>,
    keep: usize,
    grace: Duration,
    max_age: Option<Duration>,
    now: SystemTime,
) -> SweepSummary {
    sweep_ra_targets_detailed_at(
        cache_dir,
        active_targets,
        keep,
        grace,
        incremental_max_age(),
        ra_target_incremental_max_bytes(),
        max_age,
        now,
    )
    .0
}

#[allow(clippy::too_many_arguments)]
fn sweep_ra_targets_detailed_at(
    cache_dir: &Path,
    active_targets: &HashSet<PathBuf>,
    keep: usize,
    grace: Duration,
    inc_max_age: Option<Duration>,
    ra_inc_max_bytes: Option<u64>,
    max_age: Option<Duration>,
    now: SystemTime,
) -> (SweepSummary, Vec<(PathBuf, u64, u64)>) {
    let mut total = SweepSummary {
        logs_removed: sweep_ra_logs_at(cache_dir, now),
        ..SweepSummary::default()
    };
    let mut per_target = Vec::new();
    let root = ra_target_root(cache_dir);
    let Ok(parent) = crate::target_cleanup::Directory::open(&root) else {
        return (total, per_target);
    };
    let Ok(entries) = parent.entries() else {
        return (total, per_target);
    };
    // Older check targets borrow the primary marker. Inspect them before
    // expiring their primaries, never delete one on the other's evidence.
    let mut names: Vec<_> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| analyzer_target_name(name))
        .collect();
    names.sort_unstable_by_key(|name| !name.ends_with("-check"));
    let active_canon: HashSet<PathBuf> = active_targets
        .iter()
        .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.clone()))
        .collect();
    let anchored = parent.anchored();
    for name in names {
        let path = anchored.join(&name);
        let reported = root.join(&name);
        let Ok(opened) = parent.child(&name) else {
            continue;
        };
        let Ok(canon) = fs::canonicalize(&path) else {
            continue;
        };
        let is_active = active_targets.contains(&reported) || active_canon.contains(&canon);
        let cutoff = || {
            let last = ra_target_activity(&path)?;
            let grace = Duration::from_secs(ORPHAN_RA_ORIGIN_GRACE_SECS);
            let age = if max_age.is_none_or(|age| grace < age)
                && now.duration_since(last).ok()? >= grace
                && ra_origin_deleted(&path)
            {
                grace
            } else {
                max_age?
            };
            now.checked_sub(age).filter(|limit| last <= *limit)
        };
        if !is_active
            && let Some(before) = cutoff()
            && let Some(_locks) = lock_abandoned_ra_target(cache_dir, &path, now)
            // Updating an existing artifact need not touch the profile's
            // mtime. Check nested outputs on the same walk that counts bytes.
            && let Some(bytes) = measure_tree(&path, None, Some(before),None)
            && opened.still_named(&path)
            && cutoff().is_some_and(|limit| limit >= before)
            && fs::remove_dir_all(&path).is_ok()
        {
            total.targets_removed += 1;
            total.reclaimed_bytes += bytes;
            continue;
        }
        if !opened.still_named(&path) {
            continue;
        }
        if keep > 0 || inc_max_age.is_some() || ra_inc_max_bytes.is_some() {
            let sub = sweep_target_incremental_bounded_at(
                &path,
                keep,
                grace,
                inc_max_age,
                ra_inc_max_bytes,
                now,
            );
            if sub.remaining_dirs > 0 || sub.removed_dirs > 0 {
                per_target.push((reported, sub.remaining_dirs, sub.remaining_bytes));
            }
            total.merge(sub);
        }
    }
    (total, per_target)
}

/// Per-target on-disk usage reported by `jato stats --storage`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TargetStorage {
    pub path: String,
    pub total_bytes: u64,
    pub exclusive_bytes: Option<u64>,
    pub shared_bytes: Option<u64>,
    pub method: String,
}

/// Per-target result reported by `jato sweep`.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct TargetSweepEntry {
    pub path: String,
    pub skipped_busy: bool,
    pub skipped_excluded: bool,
    pub skipped_locked_dirs: u64,
    pub dirs: u64,
    pub logical_bytes: u64,
    pub exclusive_bytes: Option<u64>,
    pub remaining_dirs: u64,
    pub remaining_bytes: u64,
}

/// Aggregate result reported by `jato sweep [--dry-run] [--json]`.
#[derive(Debug, Clone, Serialize)]
pub struct SweepReport {
    #[cfg(target_os = "linux")]
    pub scratch_caches: Vec<crate::scratch::Trim>,
    pub dry_run: bool,
    pub targets: Vec<TargetSweepEntry>,
    pub total_dirs: u64,
    pub total_logical_bytes: u64,
    pub total_exclusive_bytes: Option<u64>,
}

fn is_btrfs(path: &Path) -> bool {
    let Ok(cpath) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    let rc = unsafe { libc::statfs(cpath.as_ptr(), stat.as_mut_ptr()) };
    if rc != 0 {
        return false;
    }
    let stat = unsafe { stat.assume_init() };
    #[allow(clippy::unnecessary_cast)]
    {
        stat.f_type as i64 == 0x9123_683e
    }
}

/// Parse `btrfs fi du -s --raw ...` stdout into `(total, exclusive, shared)` tuples.
pub(crate) fn parse_btrfs_du_raw(stdout: &str) -> Vec<(u64, u64, u64)> {
    let mut rows = Vec::new();
    for line in stdout.lines() {
        let mut parts = line.split_whitespace();
        let (Some(a), Some(b), Some(c)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if let (Ok(total), Ok(exclusive), Ok(shared)) =
            (a.parse::<u64>(), b.parse::<u64>(), c.parse::<u64>())
        {
            rows.push((total, exclusive, shared));
        }
    }
    rows
}

/// A disappeared directory can leave a plausible prefix on stdout.
fn complete_du_rows(success: bool, stdout: &str, expected: usize) -> Option<Vec<(u64, u64, u64)>> {
    if !success {
        return None;
    }
    let rows = parse_btrfs_du_raw(stdout);
    (rows.len() == expected && rows.iter().all(|(total, exclusive, _)| exclusive <= total))
        .then_some(rows)
}

/// Measure `(total, exclusive, shared)` bytes across `paths` using unprivileged
/// `btrfs fi du -s --raw`. Require a successful summary for every path.
fn measure_paths_btrfs_du(paths: &[PathBuf]) -> Option<(u64, u64, u64)> {
    let mut total = 0u64;
    let mut exclusive = 0u64;
    let mut shared = 0u64;
    for chunk in paths.chunks(64) {
        let output = Command::new("btrfs")
            .args(["fi", "du", "-s", "--raw", "--"])
            .args(chunk)
            .output()
            .ok()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let rows = complete_du_rows(output.status.success(), &stdout, chunk.len())?;
        for (t, e, s) in rows {
            total = total.saturating_add(t);
            exclusive = exclusive.saturating_add(e);
            shared = shared.saturating_add(s);
        }
    }
    Some((total, exclusive, shared))
}

/// Measure a single target directory's total, exclusive, and shared bytes.
/// On Btrfs, uses unprivileged `btrfs fi du -s --raw`; elsewhere falls back to
/// allocated blocks, which cannot tell shared extents from exclusive ones.
pub fn measure_target_storage(path: &Path) -> Option<TargetStorage> {
    if !is_real_dir(path) {
        return None;
    }
    if is_btrfs(path)
        && let Some((total, exclusive, shared)) = measure_paths_btrfs_du(&[path.to_path_buf()])
    {
        return Some(TargetStorage {
            path: path.display().to_string(),
            total_bytes: total,
            exclusive_bytes: Some(exclusive),
            shared_bytes: Some(shared),
            method: "btrfs fi du".to_owned(),
        });
    }
    let bytes = allocated_bytes(path, Some(&mut HashSet::new()));
    Some(TargetStorage {
        path: path.display().to_string(),
        total_bytes: bytes,
        exclusive_bytes: None,
        shared_bytes: None,
        method: "allocated blocks".to_owned(),
    })
}

/// Measure on-disk storage for multiple target directories in parallel (capped
/// at 8 threads), sorted by exclusive bytes descending, unknowns last.
pub fn measure_targets_storage(paths: &[PathBuf]) -> Vec<TargetStorage> {
    if paths.is_empty() {
        return Vec::new();
    }
    let workers = paths.len().min(8);
    let next = AtomicUsize::new(0);
    let results: Vec<std::sync::Mutex<Option<TargetStorage>>> = (0..paths.len())
        .map(|_| std::sync::Mutex::new(None))
        .collect();
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= paths.len() {
                        break;
                    }
                    let measured = measure_target_storage(&paths[i]);
                    *results[i].lock().unwrap() = measured;
                }
            });
        }
    });
    let mut out: Vec<TargetStorage> = results
        .into_iter()
        .filter_map(|m| m.into_inner().unwrap())
        .collect();
    out.sort_by(|a, b| {
        b.exclusive_bytes
            .cmp(&a.exclusive_bytes)
            .then_with(|| b.total_bytes.cmp(&a.total_bytes))
            .then_with(|| a.path.cmp(&b.path))
    });
    out
}

/// Resolve the entire request before the first deletion. Hold the selected
/// directories open so a renamed target never authorizes its replacement.
#[derive(Default)]
pub struct SweepTargets {
    excluded: HashSet<PathBuf>,
    only: HashMap<PathBuf, crate::target_cleanup::Directory>,
}

impl SweepTargets {
    pub fn add(&mut self, canonical: PathBuf, only: bool) -> anyhow::Result<()> {
        anyhow::ensure!(
            if only {
                self.excluded.is_empty()
            } else {
                self.only.is_empty()
            },
            "cannot mix --only-target and --exclude-target"
        );
        if only {
            if let std::collections::hash_map::Entry::Vacant(entry) = self.only.entry(canonical) {
                let dir = crate::target_cleanup::Directory::open(entry.key())?;
                entry.insert(dir);
            }
        } else {
            self.excluded.insert(canonical);
        }
        Ok(())
    }

    fn skips(&self, resolved: Option<&PathBuf>) -> bool {
        if !self.only.is_empty() {
            return resolved.is_none_or(|p| !self.only.contains_key(p));
        }
        !self.excluded.is_empty() && resolved.is_none_or(|p| self.excluded.contains(p))
    }
}

/// Measuring shared extents can take a long time. Recheck the
/// directory and profile lock after that gap.
struct SweepProfile {
    profile: crate::target_cleanup::Directory,
    incremental: crate::target_cleanup::Directory,
    lock: Option<SweepLock>,
}

impl SweepProfile {
    fn open(
        target: &Path,
        dir: Option<&crate::target_cleanup::Directory>,
        inc: &Path,
    ) -> Option<Self> {
        let parent = inc.parent()?;
        let profile = if let Some(dir) = dir {
            let mut parts = parent.strip_prefix(target).ok()?.iter();
            let mut profile = dir.child(parts.next()?.to_str()?).ok()?;
            for part in parts {
                profile = profile.child(part.to_str()?).ok()?;
            }
            profile
        } else {
            crate::target_cleanup::Directory::open(parent).ok()?
        };
        let incremental = profile.child("incremental").ok()?;
        let (lock, busy) = try_cargo_profile_lock(&profile.anchored());
        if busy || (dir.is_some() && lock.is_none()) {
            return None;
        }
        let profile = Self {
            profile,
            incremental,
            lock,
        };
        profile.still_named(inc).then_some(profile)
    }

    fn still_named(&self, inc: &Path) -> bool {
        let Some(parent) = inc.parent() else {
            return false;
        };
        let path = self.profile.anchored().join(".cargo-lock");
        self.profile.still_named(parent)
            && self.incremental.still_named(inc)
            && match &self.lock {
                Some(lock) => lock_still_named(&lock.file, &path),
                None => fs::symlink_metadata(path)
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
            }
    }
}

struct SweepCandidate {
    path: PathBuf,
    bytes: u64,
    stamp: crate::observe::Stamp,
    mtime: SystemTime,
    _locks: Vec<SweepLock>,
}

impl SweepCandidate {
    fn lock(
        path: &Path,
        bytes: u64,
        mtime: SystemTime,
        cutoff: Option<SystemTime>,
    ) -> Option<Self> {
        let stamp = crate::observe::Stamp::of(&fs::symlink_metadata(path).ok()?);
        let locks = lock_finalized_crate_dir(path, cutoff)?;
        let candidate = Self {
            path: path.to_owned(),
            bytes,
            stamp,
            mtime,
            _locks: locks,
        };
        candidate.unchanged(path).then_some(candidate)
    }
    fn unchanged(&self, path: &Path) -> bool {
        dir_latest_mtime(path) == Some(self.mtime)
            && fs::symlink_metadata(path)
                .is_ok_and(|m| m.is_dir() && crate::observe::Stamp::of(&m) == self.stamp)
    }
    fn remove(&self, profile: &SweepProfile) -> bool {
        let Some(inc) = self.path.parent() else {
            return false;
        };
        let Some(name) = self.path.file_name() else {
            return false;
        };
        let path = profile.incremental.anchored().join(name);
        profile.still_named(inc) && self.unchanged(&path) && fs::remove_dir_all(path).is_ok()
    }
}

/// Sweep idle incremental directories across all tracked targets on demand
/// (`jato sweep [--dry-run] [--json]`). Skips any target whose `targets.lock`
/// or `.cargo-lock` is held, and skips any crate directory whose session lock
/// is held or has a live `-working` session.
pub fn sweep_tracked_targets(
    store: &mut crate::cas::Store,
    dry_run: bool,
    selection: &SweepTargets,
) -> anyhow::Result<SweepReport> {
    sweep_tracked_targets_at(
        store,
        dry_run,
        selection,
        keep_incremental(),
        incremental_grace(),
        incremental_max_age(),
        target_incremental_max_bytes(),
        ra_target_incremental_max_bytes(),
        SystemTime::now(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn sweep_tracked_targets_at(
    store: &mut crate::cas::Store,
    dry_run: bool,
    selection: &SweepTargets,
    keep: usize,
    grace: Duration,
    max_age: Option<Duration>,
    max_bytes: Option<u64>,
    ra_max_bytes: Option<u64>,
    now: SystemTime,
) -> anyhow::Result<SweepReport> {
    let paths: Vec<_> = store
        .tracked_target_paths()?
        .into_iter()
        .map(|path| {
            let resolved = fs::canonicalize(&path).ok();
            (path, resolved)
        })
        .collect();
    let known: HashSet<_> = paths.iter().filter_map(|(_, p)| p.as_deref()).collect();
    // A nested target can be a candidate itself or lie anywhere below
    // it, even when empty and without Cargo's directory marker.
    let protected: HashSet<_> = known
        .iter()
        .copied()
        .chain(selection.excluded.iter().map(PathBuf::as_path))
        .flat_map(Path::ancestors)
        .collect();
    let limited = !selection.only.is_empty();
    for (path, dir) in &selection.only {
        anyhow::ensure!(
            known.contains(path.as_path()),
            "not a tracked target: {}",
            path.display()
        );
        anyhow::ensure!(dir.still_named(path), "target changed: {}", path.display());
    }
    let cache_dir = store.dir.clone();
    let ra_root = ra_target_root(&cache_dir);
    let ra_root_canon = fs::canonicalize(&ra_root).unwrap_or(ra_root);
    let stale_working_cutoff = now.checked_sub(Duration::from_secs(ORPHAN_WORKING_GRACE_SECS));
    let mut entries = Vec::with_capacity(paths.len());
    const USAGE_BATCH: usize = 64;
    let mut usage = Vec::new();

    for (path, resolved) in &paths {
        // A live program need not own a build lock. Honor explicit
        // limits before opening any lock or scanning a profile.
        if selection.skips(resolved.as_ref()) {
            entries.push(TargetSweepEntry {
                path: path.display().to_string(),
                skipped_excluded: true,
                ..Default::default()
            });
            continue;
        }
        let canon = resolved.as_ref().unwrap_or(path);
        let effective_max_bytes = if canon.starts_with(&ra_root_canon) {
            ra_max_bytes
        } else {
            max_bytes
        };
        let target_offset =
            crate::ofd_lock::key_offset("jato target lock v1", canon.as_os_str().as_bytes());
        let Ok(Some(target_lock)) =
            crate::ofd_lock::OfdLock::try_lock(&cache_dir, "targets", target_offset)
        else {
            entries.push(TargetSweepEntry {
                path: path.display().to_string(),
                skipped_busy: true,
                ..Default::default()
            });
            continue;
        };

        let selected = selection.only.get(canon);
        let mut inc_roots = incremental_dirs(canon);
        // A separate target directly below this one can look just like
        // a triple. It has its own lock and selection.
        inc_roots.retain(|inc| {
            !inc.ancestors()
                .take_while(|p| *p != canon)
                .any(|p| known.contains(p))
        });
        let mut profiles = HashMap::new();
        for inc in &inc_roots {
            let Some(profile) = SweepProfile::open(canon, selected, inc) else {
                break;
            };
            profiles.insert(inc.as_path(), profile);
        }
        if profiles.len() != inc_roots.len() || selected.is_some_and(|dir| !dir.still_named(canon))
        {
            entries.push(TargetSweepEntry {
                path: path.display().to_string(),
                skipped_busy: true,
                ..Default::default()
            });
            continue;
        }

        let mut to_remove = Vec::new();
        let mut evictable: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
        let mut remaining_dirs = 0u64;
        let mut remaining_bytes = 0u64;
        let mut skipped_locked_dirs = 0u64;

        for inc in &inc_roots {
            let Ok(read) = fs::read_dir(inc) else {
                continue;
            };
            let mut groups: HashMap<String, Vec<(SystemTime, PathBuf)>> = HashMap::new();
            for entry in read.flatten() {
                let dir_path = entry.path();
                if protected.contains(dir_path.as_path()) || !is_real_dir(&dir_path) {
                    continue;
                }
                let name = entry.file_name();
                let Some(name_str) = name.to_str() else {
                    continue;
                };
                let Some(crate_name) = split_crate_hash(name_str) else {
                    continue;
                };
                let mtime = dir_latest_mtime(&dir_path).unwrap_or(now);
                groups
                    .entry(crate_name.to_owned())
                    .or_default()
                    .push((mtime, dir_path));
            }
            for mut items in groups.into_values() {
                items.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
                for (idx, (mtime, dir_path)) in items.into_iter().enumerate() {
                    let age = now.duration_since(mtime).unwrap_or_default();
                    let in_grace = age < grace;
                    let aged_out = max_age.is_some_and(|ma| age >= ma);
                    let excess = keep > 0 && idx >= keep;
                    let bytes = disk_bytes(&dir_path);
                    if !in_grace && (excess || aged_out) {
                        if let Some(candidate) =
                            SweepCandidate::lock(&dir_path, bytes, mtime, stale_working_cutoff)
                        {
                            to_remove.push(candidate);
                            continue;
                        }
                        skipped_locked_dirs += 1;
                    }
                    remaining_dirs += 1;
                    remaining_bytes = remaining_bytes.saturating_add(bytes);
                    // A directory already skipped for its session lock must
                    // not be counted twice or retried by the byte-limit pass.
                    if !in_grace && !excess && !aged_out && effective_max_bytes.is_some() {
                        evictable.push((mtime, bytes, dir_path));
                    }
                }
            }
        }

        if let Some(cap) = effective_max_bytes
            && remaining_bytes > cap
            && !evictable.is_empty()
        {
            evictable.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));
            for (mtime, bytes, dir_path) in evictable {
                if remaining_bytes <= cap {
                    break;
                }
                if let Some(candidate) =
                    SweepCandidate::lock(&dir_path, bytes, mtime, stale_working_cutoff)
                {
                    remaining_dirs = remaining_dirs.saturating_sub(1);
                    remaining_bytes = remaining_bytes.saturating_sub(bytes);
                    to_remove.push(candidate);
                } else {
                    skipped_locked_dirs += 1;
                }
            }
        }

        let candidate_paths: Vec<PathBuf> = to_remove.iter().map(|c| c.path.clone()).collect();
        let logical_bytes: u64 = to_remove.iter().map(|c| c.bytes).sum();
        let mut exclusive_bytes = if candidate_paths.is_empty() {
            Some(0)
        } else if is_btrfs(canon) {
            measure_paths_btrfs_du(&candidate_paths).map(|(_, excl, _)| excl)
        } else {
            Some(logical_bytes)
        };

        let retired = if selected.is_none_or(|dir| dir.still_named(canon)) {
            retired::visit(canon, !dry_run, || false)
        } else {
            SweepSummary::default()
        };
        if retired.removed_dirs > 0 {
            exclusive_bytes = None;
        }
        let mut dirs_count = to_remove.len() as u64 + retired.removed_dirs;
        let mut reported_logical = logical_bytes.saturating_add(retired.reclaimed_bytes);
        if !dry_run {
            if !limited {
                sweep_leaked_time_probes(canon, now);
            }
            let mut actual_removed = retired.removed_dirs;
            let mut actual_bytes = retired.reclaimed_bytes;
            for candidate in to_remove {
                let removed = selected.is_none_or(|dir| dir.still_named(canon))
                    && candidate
                        .path
                        .parent()
                        .and_then(|inc| profiles.get(inc))
                        .is_some_and(|profile| candidate.remove(profile));
                if removed {
                    actual_removed += 1;
                    actual_bytes = actual_bytes.saturating_add(candidate.bytes);
                } else {
                    skipped_locked_dirs += 1;
                    remaining_dirs += 1;
                    remaining_bytes = remaining_bytes.saturating_add(candidate.bytes);
                    // The measurement for the complete set no longer
                    // describes the subset actually removed.
                    exclusive_bytes = None;
                }
            }
            dirs_count = actual_removed;
            reported_logical = actual_bytes;
            if actual_removed > 0 {
                store.count("incremental_swept_dirs", actual_removed);
                store.count("incremental_swept_bytes", actual_bytes);
            }
            if let Some(row) = store.measure_swept_target(canon, remaining_dirs, remaining_bytes) {
                usage.push(row);
            }
        }
        drop(profiles);
        drop(target_lock);
        // Do not make a build wait for the sweep's bookkeeping. The
        // files are already gone and the surviving sizes are only hints.
        if usage.len() == USAGE_BATCH {
            store.record_swept_targets(&usage);
            usage.clear();
        }

        entries.push(TargetSweepEntry {
            path: path.display().to_string(),
            skipped_busy: false,
            skipped_excluded: false,
            skipped_locked_dirs,
            dirs: dirs_count,
            logical_bytes: reported_logical,
            exclusive_bytes,
            remaining_dirs,
            remaining_bytes,
        });
    }

    store.record_swept_targets(&usage);
    #[cfg(target_os = "linux")]
    if !dry_run && !limited {
        crate::diag::OVERLAYS.prune(&cache_dir, None);
        crate::direct_test::overlays().prune(&cache_dir, None);
    }

    entries.sort_by(|a, b| {
        b.exclusive_bytes
            .unwrap_or(b.logical_bytes)
            .cmp(&a.exclusive_bytes.unwrap_or(a.logical_bytes))
            .then_with(|| b.logical_bytes.cmp(&a.logical_bytes))
            .then_with(|| a.path.cmp(&b.path))
    });

    let total_dirs: u64 = entries.iter().map(|e| e.dirs).sum();
    let total_logical_bytes: u64 = entries.iter().map(|e| e.logical_bytes).sum();
    let all_have_excl = entries
        .iter()
        .filter(|e| e.dirs > 0)
        .all(|e| e.exclusive_bytes.is_some());
    let total_exclusive_bytes = all_have_excl.then(|| {
        entries
            .iter()
            .filter_map(|e| e.exclusive_bytes)
            .fold(0u64, u64::saturating_add)
    });

    Ok(SweepReport {
        #[cfg(target_os = "linux")]
        scratch_caches: if limited {
            Vec::new()
        } else {
            crate::scratch::maintain(store, dry_run, false)
        },
        dry_run,
        targets: entries,
        total_dirs,
        total_logical_bytes,
        total_exclusive_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set_mtime(path: &Path, secs_ago: u64, now: SystemTime) {
        let target = now
            .checked_sub(Duration::from_secs(secs_ago))
            .unwrap_or(SystemTime::UNIX_EPOCH)
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        let ts = libc::timespec {
            tv_sec: target.as_secs() as _,
            tv_nsec: target.subsec_nanos() as _,
        };
        let times = [ts, ts];
        let cpath = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        let rc = unsafe { libc::utimensat(libc::AT_FDCWD, cpath.as_ptr(), times.as_ptr(), 0) };
        assert_eq!(rc, 0, "utimensat failed for {}", path.display());
    }

    fn make_inc_session(
        inc: &Path,
        name: &str,
        secs_ago: u64,
        working: bool,
        now: SystemTime,
    ) -> PathBuf {
        let dir = inc.join(name);
        let sess = dir.join(if working {
            "s-aaa-bbb-working"
        } else {
            "s-aaa-bbb-finalhash"
        });
        fs::create_dir_all(&sess).unwrap();
        let data = sess.join("dep-graph.bin");
        fs::write(&data, vec![7u8; 64 * 1024]).unwrap();
        let lock = dir.join("s-aaa-bbb.lock");
        fs::write(&lock, b"").unwrap();
        set_mtime(&data, secs_ago, now);
        set_mtime(&sess, secs_ago, now);
        set_mtime(&lock, secs_ago, now);
        set_mtime(&dir, secs_ago, now);
        dir
    }

    #[test]
    fn stats_counts_bytes_reclaimed_before_the_first_directory_is_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let store = crate::cas::Store::at(tmp.path().join("cache")).unwrap();
        store.count_now("incremental_swept_bytes", 3 << 20);
        let text = crate::report(&store.stats(false).unwrap());
        assert!(text.contains("3.0 MiB reclaimed"), "{text}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn another_build_can_finish_removing_state_after_a_stop_between_files() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = crate::cas::Store::at(tmp.path().join("cache")).unwrap();
        let target = tmp.path().join("target");
        let inc = target.join("debug/incremental");
        let idle = make_inc_session(&inc, "lib-11111111a", 8000, false, SystemTime::now());
        let name = |dir: &Path| dir.join("s-aaa-bbb-finalhash");
        let extra = name(&idle).join("query-cache.bin");
        fs::write(&extra, "second").unwrap();
        let batch = retired::Batch::default();
        batch.take(&target, &idle).unwrap();
        let stage = target.join(retired::NAME);
        let old = fs::read_dir(&stage)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        // The publisher is still using its private directory.
        assert_eq!(retired::visit(&target, true, || false).removed_dirs, 0);
        drop(batch);
        let stopped = || fs::read_dir(name(&old)).unwrap().count() < 2;
        let first = retired::visit(&target, true, stopped);
        assert_eq!(first.removed_dirs, 0);
        assert_eq!(fs::read_dir(name(&old)).unwrap().count(), 1);
        assert_eq!(reclaimable(&target).0, 1);

        // A compiler can hold the profile and write under the old name.
        let next = make_inc_session(&inc, "lib-11111111a", 0, true, SystemTime::now());
        let profile = File::create(target.join("debug/.cargo-lock")).unwrap();
        profile.lock().unwrap();
        store.record_target_swept(&target, 1, 100);
        let stop = std::sync::atomic::AtomicBool::new(false);
        let one = crate::ofd_lock::OfdLock::try_lock(&store.dir, "plans", 2)
            .unwrap()
            .unwrap();
        // SAFETY: zero names the calling thread for both queries.
        let priority = || unsafe {
            (
                libc::getpriority(libc::PRIO_PROCESS, 0),
                libc::syscall(libc::SYS_ioprio_get, 1, 0),
            )
        };
        let inherited = priority();
        retired::tend(&store, &stop);
        assert!(stage.exists());
        drop(one);
        retired::tend(&store, &stop);
        assert!(!stage.exists());
        assert!(next.join("s-aaa-bbb-working/dep-graph.bin").exists());
        assert_eq!(priority(), inherited);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_retired_name_cannot_reach_a_replacement_target_or_follow_a_link() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let inc = target.join("debug/incremental");
        let idle = make_inc_session(&inc, "lib-11111111a", 8000, false, SystemTime::now());
        retired::Batch::default().take(&target, &idle).unwrap();
        let stage = target.join(retired::NAME);
        let old = fs::read_dir(&stage)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        fs::remove_dir_all(target.join("debug")).unwrap();
        assert!(crate::command::target_dir_is_empty(&target));
        let new_file = old.join("s-aaa-bbb-finalhash/dep-graph.bin");
        let replace = std::cell::Cell::new(true);
        retired::visit(&target, true, || {
            if replace.replace(false) {
                fs::remove_dir_all(&target).unwrap();
                fs::create_dir_all(new_file.parent().unwrap()).unwrap();
                fs::write(&new_file, "replacement").unwrap();
            }
            false
        });
        assert!(!replace.get());
        assert_eq!(reclaimable(&target), (0, 0));
        retired::visit(&target, true, || false);
        assert_eq!(fs::read(&new_file).unwrap(), b"replacement");
        let saved = tmp.path().join("saved");
        fs::rename(&stage, &saved).unwrap();
        std::os::unix::fs::symlink(&saved, &stage).unwrap();
        retired::visit(&target, true, || false);
        assert_eq!(fs::read(&new_file).unwrap(), b"replacement");
        fs::remove_dir_all(&target).unwrap();
        assert_eq!(retired::visit(&target, true, || false).removed_dirs, 0);
        assert!(!target.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_a_locked_profile_in_the_same_tree_can_retire_a_crate() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path();
        let now = SystemTime::now();
        let subvolume = crate::own_tree::create_dir(&target.join("separate")).unwrap();
        for (profile, locked, separate) in [
            ("plain", true, false),
            ("missing", false, false),
            ("separate", true, subvolume),
        ] {
            let profile = target.join(profile);
            let inc = profile.join("incremental");
            let idle = make_inc_session(&inc, "lib-11111111a", 8000, false, now);
            if locked {
                fs::write(profile.join(".cargo-lock"), "").unwrap();
            }
            let mut batch = retired::Batch::default();
            let (summary, _, _) = measured_target_sweep(
                target,
                1,
                Duration::ZERO,
                None,
                Some(1),
                now,
                None,
                &|_, _| false,
                &Sizes::default(),
                Some(&mut batch),
            );
            assert_eq!(summary.removed_dirs, 1);
            assert!(!idle.exists());
            assert_eq!(batch.dirs, u64::from(locked && !separate));
            drop(batch);
            retired::visit(target, true, || false);
            assert!(!target.join(retired::NAME).exists());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_sweep_previews_and_removes_only_selected_retired_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = crate::cas::Store::at(tmp.path().join("cache")).unwrap();
        let target = tmp.path().join("target");
        let inc = target.join("debug/incremental");
        let idle = make_inc_session(&inc, "lib-11111111a", 8000, false, SystemTime::now());
        fs::write(target.join("debug/.cargo-lock"), "").unwrap();
        retired::Batch::default().take(&target, &idle).unwrap();
        store.record_target_swept(&target, 0, 0);
        let stage = target.join(retired::NAME);
        let mut selection = SweepTargets::default();
        selection
            .add(target.canonicalize().unwrap(), false)
            .unwrap();
        assert_eq!(
            sweep_tracked_targets(&mut store, false, &selection)
                .unwrap()
                .total_dirs,
            0
        );
        assert!(stage.exists());
        let mut selection = SweepTargets::default();
        selection.add(target.canonicalize().unwrap(), true).unwrap();
        assert_eq!(
            sweep_tracked_targets(&mut store, true, &selection)
                .unwrap()
                .total_dirs,
            1
        );
        assert!(stage.exists());
        assert_eq!(
            sweep_tracked_targets(&mut store, false, &selection)
                .unwrap()
                .total_dirs,
            1
        );
        assert!(!stage.exists());
    }

    fn write_origin_for_test(path: &Path, origin: &Path) {
        write_ra_origin(
            &crate::target_cleanup::Directory::open(path).unwrap(),
            origin,
        );
    }

    #[test]
    fn a_target_selected_for_sweeping_cannot_be_replaced_during_validation() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = crate::cas::Store::at(tmp.path().join("cache")).unwrap();
        let target = tmp.path().canonicalize().unwrap().join("target");
        fs::create_dir_all(&target).unwrap();
        store.record_target_swept(&target, 1, 1024);
        let mut selection = SweepTargets::default();
        selection.add(target.clone(), true).unwrap();
        fs::rename(&target, tmp.path().join("old")).unwrap();
        let inc = target.join("debug/incremental");
        let new = make_inc_session(&inc, "unit-00000001a", 86400, false, SystemTime::now());
        fs::write(target.join("debug/.cargo-lock"), b"").unwrap();
        for dry in [true, false] {
            assert!(sweep_tracked_targets(&mut store, dry, &selection).is_err());
            assert!(new.exists());
        }
    }

    #[test]
    fn a_sweep_rechecks_locked_directories_after_measuring_shared_extents() {
        for change in [
            "session",
            "profile",
            "lock",
            "crate",
            "incremental",
            "working",
            "mtime",
            "unchanged",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let target = tmp.path().canonicalize().unwrap();
            let root = crate::target_cleanup::Directory::open(&target).unwrap();
            let inc = target.join("cross/debug/incremental");
            let now = SystemTime::now();
            let path = make_inc_session(&inc, "probe-00000001a", 86400, false, now);
            let cargo_lock = target.join("cross/debug/.cargo-lock");
            fs::write(&cargo_lock, b"").unwrap();
            let profile = SweepProfile::open(&target, Some(&root), &inc).unwrap();
            let candidate =
                SweepCandidate::lock(&path, 123, dir_latest_mtime(&path).unwrap(), None).unwrap();
            let replace = |file: &Path| {
                fs::rename(file, target.join("old-lock")).unwrap();
                fs::write(file, b"").unwrap();
            };
            match change {
                "session" => replace(&path.join("s-aaa-bbb.lock")),
                "profile" | "incremental" | "crate" => {
                    let old = match change {
                        "profile" => inc.parent().unwrap(),
                        "incremental" => &inc,
                        _ => &path,
                    };
                    fs::rename(old, target.join("old-tree")).unwrap();
                    make_inc_session(&inc, "probe-00000001a", 86400, false, now);
                    if change == "profile" {
                        fs::write(&cargo_lock, b"").unwrap();
                    }
                }
                "lock" => replace(&cargo_lock),
                "working" => fs::create_dir(path.join("s-next-abc-working")).unwrap(),
                "mtime" => set_mtime(&path.join("s-aaa-bbb-finalhash"), 0, now),
                _ => (),
            }
            let removed = candidate.remove(&profile);
            assert_eq!(removed, change == "unchanged", "{change}");
            assert_eq!(path.exists(), !removed, "{change}");
        }
    }

    #[test]
    fn only_target_requires_a_regular_existing_profile_lock() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().canonicalize().unwrap();
        let root = crate::target_cleanup::Directory::open(&target).unwrap();
        let inc = target.join("debug/incremental");
        fs::create_dir_all(&inc).unwrap();
        let check = || SweepProfile::open(&target, Some(&root), &inc);
        let lock = target.join("debug/.cargo-lock");
        assert!(check().is_none());
        assert!(!lock.exists());
        let other = target.join("other");
        fs::write(&other, b"").unwrap();
        symlink(&other, &lock).unwrap();
        assert!(check().is_none());
        fs::remove_file(&lock).unwrap();
        let fifo = std::ffi::CString::new(lock.as_os_str().as_bytes()).unwrap();
        // SAFETY: a NUL-terminated name in this test's temporary directory.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert!(check().is_none());
        fs::remove_file(&lock).unwrap();
        fs::write(&lock, b"").unwrap();
        assert!(check().is_some());
    }

    #[test]
    fn hits_without_new_state_still_sweep_hourly_or_on_request() {
        let usual = Duration::from_secs(DEFAULT_SWEEP_INTERVAL_SECS);
        let hour = Duration::from_secs(3600);
        let short = Duration::from_secs(600);
        let long = Duration::from_secs(7200);
        assert_eq!(After::Hit.interval(usual, long, false, true), hour);
        assert_eq!(After::Hit.interval(usual, short, false, true), short);
        assert_eq!(After::Hit.interval(usual, hour, true, true), usual);
        assert_eq!(After::Hit.interval(usual, hour, false, false), usual);
        assert_eq!(
            After::Hit.interval(Duration::ZERO, hour, true, true),
            Duration::ZERO
        );
        assert_eq!(After::Cargo.interval(usual, hour, false, true), usual);
    }

    #[test]
    fn a_sweep_uses_only_finished_counts_of_the_same_session() {
        let tmp = tempfile::tempdir().unwrap();
        let inc = tmp.path().join("debug/incremental");
        let now = SystemTime::now();
        let dir = make_inc_session(&inc, "lib-00000001a", 8000, false, now);
        let working = make_inc_session(&inc, "lib-00000002a", 8000, true, now);
        let session = dir.join("s-aaa-bbb-finalhash");
        let (tx, rx) = std::sync::mpsc::channel();
        // A fresh stamp on a coarse clock yields no count.
        Sizes::read(tmp.path(), |_| false, |_, _| panic!("not stable"));
        Sizes::read(
            tmp.path(),
            |_| true,
            |stamp, bytes| tx.send((stamp, bytes)).is_ok(),
        );
        let sizes = Counting {
            counts: rx,
            _cancel: std::sync::mpsc::channel().0,
        }
        .ready();
        assert_eq!(sizes.sessions.len(), 1);
        assert_eq!(sizes.bytes(&dir), disk_bytes(&dir));
        assert_eq!(sizes.bytes(&working), disk_bytes(&working));
        assert_eq!(sizes.used.get(), 1);
        // The reader still has the sender, but the sweep has gone on.
        assert!(tx.send((crate::observe::Stamp::default(), 0)).is_err());

        // A compiler can have published a different session meanwhile.
        // Even the same name and mtime cannot carry the old measurement.
        fs::rename(&session, tmp.path().join("previous")).unwrap();
        fs::create_dir(&session).unwrap();
        fs::write(session.join("dep-graph.bin"), [1u8; 1024]).unwrap();
        set_mtime(&session, 8000, now);
        assert_eq!(sizes.bytes(&dir), disk_bytes(&dir));
        assert_eq!(sizes.used.get(), 1);
    }

    #[test]
    fn split_crate_hash_matches_rustc_layout() {
        assert_eq!(
            split_crate_hash("shiftup_loops-0blchiht71urj"),
            Some("shiftup_loops")
        );
        assert_eq!(split_crate_hash("my-crate-1234abcd"), Some("my-crate"));
        assert_eq!(split_crate_hash("plain"), None);
        assert_eq!(split_crate_hash("-12345678"), None);
        assert_eq!(split_crate_hash("crate-short"), None);
        assert_eq!(split_crate_hash("crate-has_under"), None);
    }

    #[test]
    fn incremental_sweep_keeps_newest_and_recent_and_working_and_locked() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let inc = target.join("debug/incremental");
        fs::create_dir_all(&inc).unwrap();
        let now = SystemTime::now();

        let d1 = make_inc_session(&inc, "alpha-00000001a", 100, false, now);
        let d2 = make_inc_session(&inc, "alpha-00000002b", 500, false, now);
        // Within 1h grace even though 3rd newest.
        let d3 = make_inc_session(&inc, "alpha-00000003c", 1800, false, now);
        // Old excess, finalized and unlocked -> removed.
        let d4 = make_inc_session(&inc, "alpha-00000004d", 7200, false, now);
        // Old excess, but has `-working` session -> protected.
        let d5 = make_inc_session(&inc, "alpha-00000005e", 7200, true, now);
        // Old excess, finalized, but another process holds its POSIX lock -> protected.
        let d6 = make_inc_session(&inc, "alpha-00000006f", 7200, false, now);
        let lock_path = d6.join("s-aaa-bbb.lock");

        // Hold a POSIX lock in a child process to simulate a live `rustc`.
        let mut holder = std::process::Command::new("python3")
            .args([
                "-c",
                "import fcntl, os, sys, time\nfd = os.open(sys.argv[1], os.O_RDWR)\nfcntl.lockf(fd, fcntl.LOCK_SH)\nprint('LOCKED', flush=True)\ntime.sleep(30)\n",
                lock_path.to_str().unwrap(),
            ])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(holder.stdout.take().unwrap()),
            &mut line,
        )
        .unwrap();
        assert_eq!(line.trim(), "LOCKED");

        let summary = sweep_target_incremental_at(&target, 2, Duration::from_secs(3600), now);
        let _ = holder.kill();
        let _ = holder.wait();

        assert_eq!(summary.removed_dirs, 1);
        assert!(summary.reclaimed_bytes > 0);
        assert!(d1.exists());
        assert!(d2.exists());
        assert!(d3.exists());
        assert!(!d4.exists());
        assert!(d5.exists());
        assert!(d6.exists());
    }

    #[test]
    fn sweep_respects_compiler_flocks_on_finalized_and_old_working_sessions() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path();
        let inc = target.join("debug/incremental");
        let now = SystemTime::now();
        for (name, working) in [("alpha-00000001a", false), ("beta-00000002b", true)] {
            let dir = make_inc_session(&inc, name, 8 * 3600, working, now);
            let path = dir.join("s-aaa-bbb.lock");
            let lock = File::open(&path).unwrap();
            let sweep = || {
                sweep_target_incremental_bounded_at(
                    target,
                    0,
                    Duration::ZERO,
                    Some(Duration::from_secs(3600)),
                    Some(1),
                    now,
                )
            };
            for exclusive in [false, true] {
                if exclusive {
                    lock.lock().unwrap();
                } else {
                    lock.lock_shared().unwrap();
                }
                let protected = sweep();
                lock.unlock().unwrap();
                assert_eq!(protected.removed_dirs, 0);
                assert_eq!(protected.remaining_dirs, 1);
                assert!(path.exists());
            }
            assert_eq!(sweep().removed_dirs, 1);
            assert!(!dir.exists());
        }
    }

    #[test]
    fn busy_profile_never_removes_a_session_without_its_own_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let dir = make_inc_session(tmp.path(), "beta-00000001a", 7200, false, now);
        let known = dir.join("s-aaa-bbb-finalhash");
        let new = dir.join("s-new-key-finalhash");
        let new_lock = dir.join("s-new-key.lock");
        let old_lock = dir.join("s-aaa-bbb.lock");
        let meta = fs::metadata(&old_lock).unwrap();
        let held = HashSet::from([(meta.dev(), meta.ino())]);
        assert!(protected_by_held_lock(&known, &held));
        fs::create_dir(&new).unwrap();
        File::create(&new_lock).unwrap();
        assert!(!protected_by_held_lock(&new, &held));
        fs::rename(&new_lock, &old_lock).unwrap();
        assert!(!protected_by_held_lock(&known, &held));
        let seen = dir_latest_mtime(&dir).unwrap();
        let mut summary = SweepSummary::default();
        reclaim_crate_dir(&dir, true, None, &mut summary, seen, None, |path| {
            fs::remove_dir_all(path)
        });
        assert!(new.is_dir());
        assert!(!known.exists());
        assert_eq!(summary.removed_dirs, 1);
    }

    #[test]
    fn busy_profile_reclaims_only_finalized_sessions_and_keeps_shell() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let profile = target.join("debug");
        let inc = profile.join("incremental");
        fs::create_dir_all(&inc).unwrap();
        let now = SystemTime::now();

        let _d1 = make_inc_session(&inc, "beta-00000001a", 100, false, now);
        let _d2 = make_inc_session(&inc, "beta-00000002b", 200, false, now);
        let d3 = make_inc_session(&inc, "beta-00000003c", 7200, false, now);

        // Hold Cargo's profile flock.
        let cargo_lock = File::create(profile.join(".cargo-lock")).unwrap();
        cargo_lock.lock().unwrap();

        let summary = sweep_target_incremental_at(&target, 2, Duration::from_secs(3600), now);
        assert_eq!(summary.removed_dirs, 1);
        assert!(d3.exists(), "crate dir shell stays while profile is busy");
        assert!(
            !d3.join("s-aaa-bbb-finalhash").exists(),
            "finalized session subdir should be reclaimed"
        );

        // Explicitly unlock the OFD flock before dropping so a sibling test
        // thread mid-fork() cannot momentarily hold the inherited fd until exec.
        cargo_lock.unlock().unwrap();
        drop(cargo_lock);
        // Next idle sweep removes the empty shell.
        set_mtime(&d3, 7200, now);
        let summary2 = sweep_target_incremental_at(&target, 2, Duration::from_secs(3600), now);
        assert_eq!(summary2.removed_dirs, 1);
        assert!(!d3.exists());
    }

    fn expire_analyzer(cache: &Path, now: SystemTime) -> u64 {
        sweep_ra_targets_at(
            cache,
            &HashSet::new(),
            0,
            Duration::ZERO,
            Some(Duration::from_secs(7 * 86_400)),
            now,
        )
        .targets_removed
    }

    #[test]
    fn analyzer_expiry_checks_existing_artifacts_below_stale_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        fs::create_dir_all(&cache).unwrap();
        let root = ra_target_root(&cache);
        let now = SystemTime::now();
        for (i, child) in [
            "debug/deps/current.rmeta",
            "aarch64-unknown-linux-gnu/test/deps/current.rmeta",
            "bench/build/out/current",
        ]
        .iter()
        .enumerate()
        {
            let target = root.join(format!("{i:016x}"));
            let artifact = target.join(child);
            fs::create_dir_all(artifact.parent().unwrap()).unwrap();
            fs::write(&artifact, b"recent").unwrap();
            for dir in artifact.ancestors().skip(1).take_while(|p| *p != root) {
                set_mtime(dir, 8 * 86_400, now);
            }
        }
        assert_eq!(expire_analyzer(&cache, now), 0);
        assert_eq!(
            expire_analyzer(&cache, now + Duration::from_secs(8 * 86_400)),
            3
        );
    }

    #[test]
    fn analyzer_expiry_requires_all_profile_locks_even_without_incremental_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        fs::create_dir_all(&cache).unwrap();
        let root = ra_target_root(&cache);
        let mut locks = Vec::new();
        for (i, name) in [
            "debug/.cargo-lock",
            "custom/.cargo-build-lock",
            "aarch64-unknown-linux-gnu/custom/.cargo-artifact-lock",
            "aarch64-unknown-linux-gnu/release/.cargo-lock",
        ]
        .iter()
        .enumerate()
        {
            let path = root.join(format!("{i:016x}")).join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let lock = File::create(path).unwrap();
            lock.lock().unwrap();
            locks.push(lock);
        }
        let now = SystemTime::now() + Duration::from_secs(8 * 86_400);
        assert_eq!(expire_analyzer(&cache, now), 0);
        drop(locks);
        // A program another test is starting holds a copy of every open
        // file, these locks among them, until it runs.
        let mut expired = 0;
        for _ in 0..500 {
            expired += expire_analyzer(&cache, now);
            if expired == 4 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(expired, 4);
    }

    #[test]
    fn analyzer_expiry_respects_the_compilers_own_locks() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        fs::create_dir_all(&cache).unwrap();
        let root = ra_target_root(&cache);
        let inc = root.join("0123456789abcdef-s3/debug/incremental");
        let time = SystemTime::now();
        let dir = make_inc_session(&inc, "foo-22222222b", 0, false, time);
        let lock = File::open(dir.join("s-aaa-bbb.lock")).unwrap();
        lock.lock_shared().unwrap();
        let later = time + Duration::from_secs(8 * 86_400);
        assert_eq!(expire_analyzer(&cache, later), 0);
        assert!(dir.exists());
        drop(lock);
        // As above: the lock is free once nothing being started holds it.
        let mut expired = 0;
        for _ in 0..500 {
            expired += expire_analyzer(&cache, later);
            if expired == 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(expired, 1);
    }

    #[test]
    fn analyzer_expiry_checks_the_siblings_own_age_and_origin() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        fs::create_dir_all(&cache).unwrap();
        let root = ra_target_root(&cache);
        let later = SystemTime::now() + Duration::from_secs(2 * 3600);
        for i in 0..3 {
            let primary = root.join(format!("{i:016x}"));
            let check = root.join(format!("{i:016x}-check"));
            fs::create_dir_all(&primary).unwrap();
            fs::create_dir_all(&check).unwrap();
            write_origin_for_test(&primary, &tmp.path().join("gone"));
            if i == 0 {
                write_origin_for_test(&check, &tmp.path().join("gone"));
                set_mtime(&check, 5, later);
            } else if i == 1 {
                write_origin_for_test(&check, tmp.path());
            }
        }
        assert_eq!(expire_analyzer(&cache, later), 4);
        assert!(root.join("0000000000000000-check").exists());
        assert!(root.join("0000000000000001-check").exists());
        assert!(!root.join("0000000000000002-check").exists());
    }

    #[test]
    fn analyzer_expiry_skips_unrelated_names_and_linked_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        fs::create_dir_all(&cache).unwrap();
        let root = ra_target_root(&cache);
        let later = SystemTime::now() + Duration::from_secs(8 * 86_400);
        let outside = tmp.path().join("elsewhere");
        fs::create_dir_all(outside.join("1234567890abcdef")).unwrap();
        std::os::unix::fs::symlink(&outside, &root).unwrap();
        assert_eq!(expire_analyzer(&cache, later), 0);
        fs::remove_file(&root).unwrap();
        for name in [
            "manual",
            "1234567890abcdef-check-check",
            "1234567890abcdef-s0",
            "1234567890abcdef-s2-check",
        ] {
            fs::create_dir_all(root.join(name)).unwrap();
        }
        assert_eq!(expire_analyzer(&cache, later), 1);
        assert!(root.join("manual").is_dir());
        assert!(!root.join("1234567890abcdef-s2-check").exists());
    }

    #[test]
    fn analyzer_expiry_keeps_distinct_cache_names_and_existing_origins() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join(OsStr::from_bytes(b"jato-\xff"));
        assert_eq!(
            ra_target_root(&cache),
            tmp.path().join(OsStr::from_bytes(b"jato-\xff-ra-targets"))
        );
        let dir = tmp.path().join("target");
        fs::create_dir_all(&dir).unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let mark = dir.join(RA_ORIGIN_FILE);
        for suffix in ["\n", "\r\n"] {
            fs::write(&mark, format!("{}{suffix}", repo.display())).unwrap();
            assert!(!ra_origin_deleted(&dir));
        }
        let literal = tmp.path().join("repo-with-CR\r");
        fs::create_dir_all(&literal).unwrap();
        write_origin_for_test(&dir, &literal);
        assert!(!ra_origin_deleted(&dir));
        fs::write(&mark, b"no-such-relative-path").unwrap();
        assert!(!ra_origin_deleted(&dir));
    }

    #[test]
    fn analyzer_expiry_never_follows_an_origin_link() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("target");
        fs::create_dir_all(&dir).unwrap();
        let data = tmp.path().join("existing");
        fs::write(&data, tmp.path().join("gone").as_os_str().as_bytes()).unwrap();
        let before = fs::read(&data).unwrap();
        std::os::unix::fs::symlink(&data, dir.join(RA_ORIGIN_FILE)).unwrap();
        let deleted = ra_origin_deleted(&dir);
        write_origin_for_test(&dir, tmp.path());
        assert_eq!(fs::read(&data).unwrap(), before);
        assert!(!deleted);
        assert!(!ra_origin_deleted(&dir));
    }

    #[test]
    fn ra_targets_sweep_removes_abandoned_and_bounds_active() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("jato");
        fs::create_dir_all(cache.join("rust-analyzer")).unwrap();
        let ra_root = ra_target_root(&cache);
        let active = ra_root.join("aaaa1111aaaa1111");
        let abandoned = ra_root.join("bbbb2222bbbb2222");
        fs::create_dir_all(active.join("debug/incremental")).unwrap();
        fs::create_dir_all(abandoned.join("debug/incremental")).unwrap();
        let now = SystemTime::now();

        let _k1 = make_inc_session(
            &active.join("debug/incremental"),
            "foo-11111111a",
            10,
            false,
            now,
        );
        let _k2 = make_inc_session(
            &active.join("debug/incremental"),
            "foo-22222222b",
            20,
            false,
            now,
        );
        let old = make_inc_session(
            &active.join("debug/incremental"),
            "foo-33333333c",
            7200,
            false,
            now,
        );

        let ab_s = make_inc_session(
            &abandoned.join("debug/incremental"),
            "bar-11111111a",
            10 * 86_400,
            false,
            now,
        );
        let _ = ab_s;
        set_mtime(&abandoned.join("debug/incremental"), 10 * 86_400, now);
        set_mtime(&abandoned.join("debug"), 10 * 86_400, now);
        set_mtime(&abandoned, 10 * 86_400, now);

        // Create 15 old backend logs; newest 12 should stay.
        for i in 0..15u64 {
            let log = cache.join("rust-analyzer").join(format!("backend-{i}.log"));
            fs::write(&log, b"log").unwrap();
            set_mtime(&log, 7200 + i * 60, now);
        }

        let active_set = HashSet::from([active.clone()]);
        let summary = sweep_ra_targets_at(
            &cache,
            &active_set,
            2,
            Duration::from_secs(3600),
            Some(Duration::from_secs(7 * 86_400)),
            now,
        );
        assert_eq!(summary.targets_removed, 1);
        assert_eq!(summary.removed_dirs, 1);
        assert_eq!(summary.logs_removed, 3);
        assert!(!abandoned.exists());
        assert!(active.exists());
        assert!(!old.exists());
    }

    #[test]
    fn ra_targets_sweep_prunes_deleted_origin_after_grace_and_keeps_live_origin() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("jato");
        fs::create_dir_all(&cache).unwrap();
        let ra_root = ra_target_root(&cache);

        let live_repo = tmp.path().join("live-repo");
        fs::create_dir_all(&live_repo).unwrap();
        let gone_repo = tmp.path().join("gone-repo");

        let live_target = ra_root.join("1111aaaa1111aaaa");
        let gone_target = ra_root.join("2222bbbb2222bbbb");
        let gone_check = ra_root.join("2222bbbb2222bbbb-check");
        let fresh_gone = ra_root.join("3333cccc3333cccc");
        for d in [&live_target, &gone_target, &gone_check, &fresh_gone] {
            fs::create_dir_all(d.join("debug")).unwrap();
        }
        write_origin_for_test(&live_target, &live_repo);
        write_origin_for_test(&gone_target, &gone_repo);
        write_origin_for_test(&gone_check, &gone_repo);
        write_origin_for_test(&fresh_gone, &gone_repo);

        let now = SystemTime::now();
        // Age `live_target`, `gone_target`, and `gone_check` by 2 hours (< 7d
        // max_age, > 1h deleted-origin grace). Keep `fresh_gone` at 5 min.
        for d in [&live_target, &gone_target, &gone_check] {
            set_mtime(&d.join(RA_ORIGIN_FILE), 7200, now);
            set_mtime(&d.join("debug"), 7200, now);
            set_mtime(d, 7200, now);
        }
        set_mtime(&fresh_gone.join(RA_ORIGIN_FILE), 300, now);
        set_mtime(&fresh_gone.join("debug"), 300, now);
        set_mtime(&fresh_gone, 300, now);

        let summary = sweep_ra_targets_at(
            &cache,
            &HashSet::new(),
            2,
            Duration::from_secs(3600),
            Some(Duration::from_secs(7 * 86_400)),
            now,
        );
        assert_eq!(summary.targets_removed, 2, "both primary and -check pruned");
        assert!(!gone_target.exists());
        assert!(!gone_check.exists());
        assert!(live_target.exists(), "live origin must survive");
        assert!(
            fresh_gone.exists(),
            "recent deleted origin stays within 1h grace"
        );
    }

    #[test]
    fn slow_automatic_reclamation_accounts_for_deferred_sessions() {
        // Force the handoff at a crate boundary without relying on timing
        // or available space on the test machine.
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let inc = target.join("debug/incremental");
        let now = SystemTime::now();
        for max_age in [None, Some(Duration::from_secs(7200))] {
            for i in 0..3 {
                make_inc_session(&inc, &format!("idle{i}-11111111a"), 8000 + i, false, now);
            }
            let (partial, _, deferred) = measured_target_sweep(
                &target,
                1,
                Duration::ZERO,
                max_age,
                Some(1),
                now,
                Some(ReclaimBudget {
                    duration: Duration::ZERO,
                    deficit: |_| Some(0),
                }),
                &|_, _| false,
                &Sizes::default(),
                None,
            );
            assert!(deferred);
            assert_eq!(partial.removed_dirs, 1);
            assert_eq!(partial.remaining_dirs, 2);
            assert_eq!(partial.remaining_bytes, disk_bytes(&inc));
            let rest = sweep_target_incremental_bounded_at(
                &target,
                1,
                Duration::ZERO,
                max_age,
                Some(1),
                now,
            );
            assert_eq!(rest.removed_dirs, 2);
            assert_eq!(rest.reclaimed_bytes, partial.remaining_bytes);
            assert_eq!(rest.remaining_dirs, 0);
        }
    }

    #[test]
    fn slow_sweep_continues_when_reserve_is_low_or_unknown() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let inc = target.join("debug/incremental");
        let now = SystemTime::now();
        for deficit in [None, Some(42)] {
            for i in 0..3 {
                make_inc_session(&inc, &format!("idle{i}-11111111a"), 8000 + i, false, now);
            }
            let (all, _, deferred) = measured_target_sweep(
                &target,
                1,
                Duration::ZERO,
                Some(Duration::from_secs(7200)),
                None,
                now,
                Some(ReclaimBudget {
                    duration: Duration::ZERO,
                    deficit: if deficit.is_none() {
                        |_| None
                    } else {
                        |_| Some(42)
                    },
                }),
                &|_, _| false,
                &Sizes::default(),
                None,
            );
            assert!(!deferred);
            assert_eq!(all.removed_dirs, 3);
            assert_eq!(all.remaining_dirs, 0);
        }
    }

    #[test]
    fn incremental_sweep_skips_linked_crates_and_working_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let crate_dir = dir.path().join("crate-00000001");
        let other = dir.path().join("other");
        fs::create_dir(&other).unwrap();
        let cutoff = Some(SystemTime::now() + Duration::from_secs(1));
        std::os::unix::fs::symlink(&other, &crate_dir).unwrap();
        assert!(lock_finalized_crate_dir(&crate_dir, cutoff).is_none());
        fs::remove_file(&crate_dir).unwrap();
        fs::create_dir(&crate_dir).unwrap();
        std::os::unix::fs::symlink(&other, crate_dir.join("s-001-working")).unwrap();
        assert!(lock_finalized_crate_dir(&crate_dir, cutoff).is_none());
        assert!(other.exists());
    }

    #[test]
    fn byte_limit_rechecks_the_session_after_reacquiring_the_profile() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crate-00000001");
        fs::create_dir(&path).unwrap();
        File::open(&path)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        let seen = dir_latest_mtime(&path).unwrap();
        let measured = disk_bytes(&path);
        fs::create_dir(path.join("s-refreshed")).unwrap();
        let mut summary = SweepSummary::default();
        assert_eq!(
            reclaim_crate_dir(
                &path,
                false,
                None,
                &mut summary,
                seen,
                Some(measured),
                |path| fs::remove_dir_all(path)
            ),
            None
        );
        assert!(path.join("s-refreshed").exists());
        assert_eq!(summary, SweepSummary::default());
    }

    #[test]
    fn incremental_sweep_enforces_idle_max_age_and_per_target_byte_cap() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let inc = target.join("debug/incremental");
        fs::create_dir_all(&inc).unwrap();
        let now = SystemTime::now();

        let old_idle = make_inc_session(&inc, "old_idle-11111111a", 20 * 3600, false, now);
        let mid_big = make_inc_session(&inc, "mid_big-22222222b", 4 * 3600, false, now);
        let fresh_big = make_inc_session(&inc, "fresh_big-33333333c", 600, false, now);
        let blob = vec![0x77u8; 256 << 10];
        fs::write(mid_big.join("s-aaa-bbb-finalhash/dep-graph.bin"), &blob).unwrap();
        fs::write(fresh_big.join("s-aaa-bbb-finalhash/dep-graph.bin"), &blob).unwrap();
        set_mtime(&mid_big.join("s-aaa-bbb-finalhash"), 4 * 3600, now);
        set_mtime(&mid_big, 4 * 3600, now);
        set_mtime(&fresh_big.join("s-aaa-bbb-finalhash"), 600, now);
        set_mtime(&fresh_big, 600, now);

        let s1 = sweep_target_incremental_bounded_at(
            &target,
            2,
            Duration::from_secs(3600),
            Some(Duration::from_secs(18 * 3600)),
            None,
            now,
        );
        assert_eq!(s1.removed_dirs, 1);
        assert!(
            !old_idle.exists(),
            "crate past 18h max_age must be reclaimed"
        );
        assert!(mid_big.exists());
        assert!(fresh_big.exists());

        let s2 = sweep_target_incremental_bounded_at(
            &target,
            2,
            Duration::from_secs(3600),
            Some(Duration::from_secs(18 * 3600)),
            Some(300 << 10),
            now,
        );
        assert_eq!(s2.removed_dirs, 1);
        assert!(
            !mid_big.exists(),
            "oldest crate past grace must yield to byte cap"
        );
        assert!(fresh_big.exists(), "recent crate inside grace must stay");

        assert_eq!(parse_byte_budget("8GiB"), Some(8 << 30));
        assert_eq!(parse_byte_budget("512m"), Some(512 << 20));
        assert_eq!(parse_byte_budget("0"), Some(0));
    }

    #[test]
    fn orphan_unlocked_working_dir_reclaimed_after_six_hours_while_locked_stays() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let inc = target.join("debug/incremental");
        fs::create_dir_all(&inc).unwrap();
        let now = SystemTime::now();

        let _fresh = make_inc_session(&inc, "alpha-00000001a", 100, false, now);
        // 2h old `-working` -> still protected (< 6h orphan grace).
        let recent_working = make_inc_session(&inc, "alpha-00000002b", 2 * 3600, true, now);
        // 8h old unlocked `-working` -> dead orphan, must be reclaimed.
        let orphan_working = make_inc_session(&inc, "alpha-00000003c", 8 * 3600, true, now);
        // 8h old `-working` whose `.lock` is still held -> must stay protected.
        let locked_working = make_inc_session(&inc, "alpha-00000004d", 8 * 3600, true, now);
        let lock_path = locked_working.join("s-aaa-bbb.lock");

        let mut holder = std::process::Command::new("python3")
            .args([
                "-c",
                "import fcntl, os, sys, time\nfd = os.open(sys.argv[1], os.O_RDWR)\nfcntl.lockf(fd, fcntl.LOCK_SH)\nprint('LOCKED', flush=True)\ntime.sleep(30)\n",
                lock_path.to_str().unwrap(),
            ])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(holder.stdout.take().unwrap()),
            &mut line,
        )
        .unwrap();
        assert_eq!(line.trim(), "LOCKED");

        let summary = sweep_target_incremental_at(&target, 1, Duration::from_secs(3600), now);
        let _ = holder.kill();
        let _ = holder.wait();

        assert_eq!(summary.removed_dirs, 1);
        assert!(recent_working.exists(), "2h -working must stay protected");
        assert!(
            !orphan_working.exists(),
            "8h unlocked orphan -working must be reclaimed"
        );
        assert!(
            locked_working.exists(),
            "8h locked -working must stay protected"
        );
    }

    #[test]
    fn overlay_incremental_and_cache_sweeps_bound_excess_age_and_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let inc = tmp.path().join("inc");
        let cache = tmp.path().join("cache");
        fs::create_dir_all(&inc).unwrap();
        fs::create_dir_all(&cache).unwrap();
        let now = SystemTime::now();

        let keep_inc = make_inc_session(&inc, "crate_a-00000001a", 600, false, now);
        let old_inc = make_inc_session(&inc, "crate_a-00000002b", 7200, false, now);
        let aged_inc = make_inc_session(&inc, "crate_b-00000001a", 20 * 3600, false, now);
        // What a quick check notes about its state is no reason to keep it.
        let put = |dir: &Path, name: &str, age: u64| {
            fs::write(dir.join(name), b"what it was made under").unwrap();
            set_mtime(&dir.join(name), age, now);
            set_mtime(dir, age, now);
        };
        for note in crate::diag::INC_NOTES {
            put(&old_inc, note, 7200);
            put(&aged_inc, note, 20 * 3600);
        }
        let unknown = make_inc_session(&inc, "crate_c-00000001a", 20 * 3600, false, now);
        put(&unknown, "somebody-elses", 20 * 3600);
        let s_inc = sweep_incremental_dir_at(
            &inc,
            1,
            Duration::from_secs(3600),
            Some(Duration::from_secs(18 * 3600)),
            Some(1 << 30),
            now,
            |path| fs::remove_dir_all(path),
        );
        assert!(unknown.exists());
        assert_eq!(s_inc.removed_dirs, 2);
        assert!(keep_inc.exists());
        assert!(!old_inc.exists());
        assert!(!aged_inc.exists());

        // File-based overlay cache (diag layout) + dir-based overlay cache (direct-test layout).
        let f_new_r = cache.join("libfoo-0123456789abcdef.rmeta");
        let f_new_m = cache.join("libfoo-0123456789abcdef.meta");
        let f_old_r = cache.join("libfoo-fedcba9876543210.rmeta");
        let f_old_m = cache.join("libfoo-fedcba9876543210.meta");
        fs::write(&f_new_r, vec![1u8; 64 << 10]).unwrap();
        fs::write(&f_new_m, b"meta").unwrap();
        fs::write(&f_old_r, vec![2u8; 64 << 10]).unwrap();
        fs::write(&f_old_m, b"meta").unwrap();
        set_mtime(&f_new_r, 600, now);
        set_mtime(&f_new_m, 600, now);
        set_mtime(&f_old_r, 7200, now);
        set_mtime(&f_old_m, 7200, now);

        let d_new = cache.join("libbar-0123456789abcdef");
        let d_old = cache.join("libbar-fedcba9876543210");
        fs::create_dir_all(&d_new).unwrap();
        fs::create_dir_all(&d_old).unwrap();
        fs::write(d_new.join("unit.meta"), b"ok").unwrap();
        fs::write(d_old.join("unit.meta"), b"ok").unwrap();
        set_mtime(&d_new.join("unit.meta"), 600, now);
        set_mtime(&d_new, 600, now);
        set_mtime(&d_old.join("unit.meta"), 7200, now);
        set_mtime(&d_old, 7200, now);

        let s_cache = sweep_overlay_cache_at(
            &cache,
            1,
            Duration::from_secs(3600),
            Some(Duration::from_secs(18 * 3600)),
            1 << 30,
            now,
        );
        assert_eq!(s_cache.removed_dirs, 2);
        assert!(f_new_r.exists() && f_new_m.exists());
        assert!(!f_old_r.exists() && !f_old_m.exists());
        assert!(d_new.exists());
        assert!(!d_old.exists());
    }

    #[test]
    fn btrfs_du_raw_parser_extracts_totals_and_skips_header() {
        let sample = "\
     Total   Exclusive  Set shared  Filename\n\
1926557696  1878110208    44580864  /home/ben/target with spaces\n\
         0           0           0  /tmp/empty\n";
        assert_eq!(
            parse_btrfs_du_raw(sample),
            vec![(1_926_557_696, 1_878_110_208, 44_580_864), (0, 0, 0)]
        );
    }

    #[test]
    fn failed_or_partial_du_cannot_answer_for_a_whole_set() {
        let row = "16384 8192 8192 /first\n";
        assert_eq!(
            complete_du_rows(true, row, 1),
            Some(vec![(16384, 8192, 8192)])
        );
        assert_eq!(complete_du_rows(false, row, 1), None);
        assert_eq!(complete_du_rows(true, row, 2), None);
        assert_eq!(complete_du_rows(true, "1 2 0 /broken", 1), None);
    }

    #[test]
    fn allocated_target_bytes_count_a_hardlinked_file_once() {
        let tmp = tempfile::tempdir().unwrap();
        let original = tmp.path().join("original");
        fs::write(&original, vec![1u8; 8192]).unwrap();
        fs::hard_link(&original, tmp.path().join("alias")).unwrap();
        let blocks = fs::metadata(&original).unwrap().blocks();
        assert_eq!(
            allocated_bytes(tmp.path(), Some(&mut HashSet::new())),
            blocks * 512
        );
    }

    #[test]
    fn explicit_sweep_batches_target_updates_without_writing_during_preview() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = crate::cas::Store::at(tmp.path().join("cache")).unwrap();
        for i in 0..65 {
            let target = tmp.path().join(format!("target-{i}"));
            fs::create_dir_all(&target).unwrap();
            store.record_target_swept(&target, 1, 1024);
        }
        let writes = |store: &crate::cas::Store| {
            store
                .stamps()
                .read_counters()
                .into_iter()
                .find_map(|(name, count)| (name == "index_writes").then_some(count))
                .unwrap_or(0)
        };
        let before = writes(&store);
        let preview = sweep_tracked_targets(&mut store, true, &SweepTargets::default()).unwrap();
        assert_eq!(preview.targets.len(), 65);
        assert_eq!(writes(&store), before);
        let report = sweep_tracked_targets(&mut store, false, &SweepTargets::default()).unwrap();
        assert_eq!(report.targets.len(), 65);
        assert_eq!(writes(&store) - before, 2);
    }

    #[test]
    fn sweep_locks_end_with_the_preview_even_if_a_child_inherits_the_descriptor() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".cargo-lock");
        fs::write(&path, b"").unwrap();
        for session in [false, true] {
            // A duplicate shares the open file description just like a
            // sibling thread's child between fork and exec.
            let acquire = || {
                if session {
                    try_session_lock(&path)
                } else {
                    try_cargo_profile_lock(tmp.path()).0
                }
            };
            let guard = acquire().unwrap();
            let inherited = guard.file.try_clone().unwrap();
            assert!(acquire().is_none());
            drop(guard);
            assert!(acquire().is_some(), "session={session}");
            drop(inherited);
        }
    }

    #[test]
    fn incremental_cleanup_leaves_nested_targets_and_unrelated_files_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = crate::cas::Store::at(tmp.path().join("cache")).unwrap();
        let target = tmp.path().canonicalize().unwrap().join("target");
        let inc = target.join("debug/incremental");
        let now = SystemTime::now();
        let age = 7200;
        let eligible = make_inc_session(&inc, "idle-00000001a", age, false, now);
        let marker = inc.join("other-00000001a");
        fs::create_dir(&marker).unwrap();
        fs::write(marker.join("CACHEDIR.TAG"), b"").unwrap();
        let nested = make_inc_session(&inc, "next-00000001a", age, false, now);
        let extra = nested.join("s-aaa-bbb-finalhash/project");
        fs::create_dir(&extra).unwrap();
        let empty = inc.join("empty-00000001a");
        fs::create_dir(&empty).unwrap();
        for path in [
            marker.join("CACHEDIR.TAG"),
            marker.clone(),
            extra.parent().unwrap().to_owned(),
            empty.clone(),
        ] {
            set_mtime(&path, age, now);
        }
        fs::write(target.join("debug/.cargo-lock"), b"").unwrap();
        for root in [&target, &empty, &extra] {
            store.record_target_swept(root, 1, 1024);
        }
        store.flush();
        let mut selected = SweepTargets::default();
        selected.add(target.clone(), true).unwrap();
        for preview in [true, false] {
            let report = sweep_tracked_targets_at(
                &mut store,
                preview,
                &selected,
                1,
                Duration::ZERO,
                Some(Duration::from_secs(3600)),
                Some(1),
                None,
                now,
            )
            .unwrap();
            assert_eq!(report.total_dirs, 1);
            assert_eq!(eligible.exists(), preview);
            assert!(empty.is_dir() && extra.is_dir() && marker.is_dir());
        }
        // Unregistered contents must also survive the automatic pass.
        fs::write(empty.join("unrelated"), b"").unwrap();
        set_mtime(&empty.join("unrelated"), age, now);
        set_mtime(&empty, age, now);
        let summary = sweep_target_incremental_bounded_at(
            &target,
            1,
            Duration::ZERO,
            Some(Duration::from_secs(3600)),
            Some(1),
            now,
        );
        assert_eq!(summary.removed_dirs, 0);
        assert!(empty.join("unrelated").exists() && extra.is_dir() && marker.is_dir());
    }

    #[test]
    fn sweep_counts_a_locked_directory_once_across_age_and_byte_limits() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = crate::cas::Store::at(tmp.path().join("cache")).unwrap();
        let target = tmp.path().join("target");
        let now = SystemTime::now();
        let dir = make_inc_session(
            &target.join("debug/incremental"),
            "alpha-00000001a",
            7200,
            false,
            now,
        );
        store.record_target_swept(&target, 1, 1024);
        store.flush();
        let lock = File::open(dir.join("s-aaa-bbb.lock")).unwrap();
        lock.lock_shared().unwrap();
        for preview in [true, false] {
            let report = sweep_tracked_targets_at(
                &mut store,
                preview,
                &SweepTargets::default(),
                1,
                Duration::ZERO,
                Some(Duration::from_secs(3600)),
                Some(1),
                None,
                now,
            )
            .unwrap();
            assert_eq!(report.targets[0].skipped_locked_dirs, 1);
            assert_eq!(report.total_dirs, 0);
            assert!(dir.is_dir());
        }
    }

    #[test]
    fn sweep_tracked_targets_dry_run_skips_busy_and_live_deletes_only_idle() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        let mut store = crate::cas::Store::at(cache).unwrap();
        let idle_target = tmp.path().join("idle/target");
        let busy_target = tmp.path().join("busy/target");
        let idle_inc = idle_target.join("debug/incremental");
        let busy_inc = busy_target.join("debug/incremental");
        fs::create_dir_all(&idle_inc).unwrap();
        fs::create_dir_all(&busy_inc).unwrap();

        let now = SystemTime::now();
        let idle_keep = make_inc_session(&idle_inc, "alpha-00000001a", 300, false, now);
        let idle_drop = make_inc_session(&idle_inc, "alpha-00000002b", 20 * 3600, false, now);
        let busy_drop = make_inc_session(&busy_inc, "beta-00000001a", 20 * 3600, false, now);

        store.record_target_swept(&idle_target, 2, 1024);
        store.record_target_swept(&busy_target, 1, 1024);
        store.flush();

        // Hold Cargo's profile flock on `busy_target`.
        let cargo_lock = File::create(busy_target.join("debug/.cargo-lock")).unwrap();
        cargo_lock.lock().unwrap();

        let dry = sweep_tracked_targets_at(
            &mut store,
            true,
            &SweepTargets::default(),
            2,
            Duration::from_secs(3600),
            Some(Duration::from_secs(18 * 3600)),
            Some(8 << 30),
            Some(1 << 30),
            now,
        )
        .unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.total_dirs, 1);
        assert!(idle_drop.exists(), "dry-run must delete nothing");
        assert!(busy_drop.exists(), "busy target must stay untouched");
        let busy_row = dry
            .targets
            .iter()
            .find(|t| t.path == busy_target.display().to_string())
            .unwrap();
        assert!(busy_row.skipped_busy);

        let live = sweep_tracked_targets_at(
            &mut store,
            false,
            &SweepTargets::default(),
            2,
            Duration::from_secs(3600),
            Some(Duration::from_secs(18 * 3600)),
            Some(8 << 30),
            Some(1 << 30),
            now,
        )
        .unwrap();
        assert!(!live.dry_run);
        assert_eq!(live.total_dirs, 1);
        assert!(idle_keep.exists(), "fresh dir must remain");
        assert!(!idle_drop.exists(), "idle >18h dir must be removed");
        assert!(busy_drop.exists(), "busy target must be skipped");

        cargo_lock.unlock().unwrap();
    }

    #[test]
    fn ra_targets_sweep_enforces_dedicated_ra_incremental_byte_cap() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("jato");
        fs::create_dir_all(&cache).unwrap();
        let ra_root = ra_target_root(&cache);
        let ra_check = ra_root.join("aaaa1111aaaa1111-check");
        let inc = ra_check.join("debug/incremental");
        fs::create_dir_all(&inc).unwrap();
        let now = SystemTime::now();

        let old_big = make_inc_session(&inc, "alpha-11111111a", 3 * 3600, false, now);
        let new_big = make_inc_session(&inc, "beta-22222222b", 300, false, now);
        let blob = vec![0x55u8; 256 << 10];
        fs::write(old_big.join("s-aaa-bbb-finalhash/dep-graph.bin"), &blob).unwrap();
        fs::write(new_big.join("s-aaa-bbb-finalhash/dep-graph.bin"), &blob).unwrap();
        set_mtime(&old_big.join("s-aaa-bbb-finalhash"), 3 * 3600, now);
        set_mtime(&old_big, 3 * 3600, now);
        set_mtime(&new_big.join("s-aaa-bbb-finalhash"), 300, now);
        set_mtime(&new_big, 300, now);

        let active = HashSet::from([ra_check.clone()]);
        let (summary, _) = sweep_ra_targets_detailed_at(
            &cache,
            &active,
            1,
            Duration::from_secs(3600),
            Some(Duration::from_secs(12 * 3600)),
            Some(300 << 10),
            Some(Duration::from_secs(3 * 86_400)),
            now,
        );
        assert_eq!(summary.removed_dirs, 1);
        assert!(
            !old_big.exists(),
            "old RA incremental crate past grace must yield to RA byte cap"
        );
        assert!(new_big.exists(), "recent RA crate inside grace must stay");
    }
}
