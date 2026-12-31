//! Automatic cleanup of rustc incremental sessions.
//!
//! rustc removes old sessions inside one crate directory. Changes to
//! features, profiles and dependencies can leave whole crate directories
//! behind. Keep recent sessions and reclaim idle ones under the same
//! profile and session locks Cargo and rustc use.

mod retired;

#[cfg(target_os = "linux")]
pub(crate) use retired::tend as drain_retired;

/// Count retired state separately until a build has removed it.
pub(crate) fn reclaimable(target: &Path) -> (u64, u64) {
    let waiting = retired::visit(target, false, || false);
    (waiting.removed_dirs, waiting.reclaimed_bytes)
}

use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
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

/// A working session left by an interrupted compiler can be reclaimed
/// after six hours if its session lock is free.
const ORPHAN_WORKING_GRACE_SECS: u64 = 6 * 3600;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SweepSummary {
    pub removed_dirs: u64,
    pub reclaimed_bytes: u64,
    pub remaining_dirs: u64,
    pub remaining_bytes: u64,
}

impl SweepSummary {
    pub fn merge(&mut self, other: Self) {
        self.removed_dirs += other.removed_dirs;
        self.reclaimed_bytes += other.reclaimed_bytes;
        self.remaining_dirs += other.remaining_dirs;
        self.remaining_bytes += other.remaining_bytes;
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

pub fn sweep_interval() -> Duration {
    let secs = env::var("JATO_SWEEP_INTERVAL")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(DEFAULT_SWEEP_INTERVAL_SECS);
    Duration::from_secs(secs)
}

/// Parse a rustc incremental crate directory name and return its crate prefix.
/// Newer rustc also uses `<crate>-<13 lowercase base36 characters>-main`.
pub fn split_crate_hash(name: &str) -> Option<&str> {
    if let Some(base) = name.strip_suffix("-main") {
        let (crate_name, hash) = base.rsplit_once('-')?;
        return (!crate_name.is_empty()
            && hash.len() == 13
            && hash
                .bytes()
                .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase()))
        .then_some(crate_name);
    }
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
        measure_tree(path, Some(self))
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
    measure_tree(path, None)
}

fn measure_tree(path: &Path, sizes: Option<&Sizes>) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if !meta.is_dir() {
        return if meta.is_file() {
            meta.blocks().saturating_mul(512)
        } else {
            0
        };
    }
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(m) = entry.metadata() else { continue };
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
                total = total.saturating_add(m.blocks().saturating_mul(512));
            }
        }
    }
    total
}

/// A concurrent fork can hold our open file description until exec.
/// Release the lock on drop so the next build can use the profile.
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

#[cfg(test)]
fn sweep_target_incremental_bounded_at(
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
        assert_eq!(split_crate_hash("leaf-0krreagrrriel-main"), Some("leaf"));
        assert_eq!(
            split_crate_hash("my-crate-0krreagrrriel-main"),
            Some("my-crate")
        );
        assert_eq!(split_crate_hash("crate-0krreagrrrie-main"), None);
        assert_eq!(split_crate_hash("crate-0krreagrrriell-main"), None);
        assert_eq!(split_crate_hash("crate-0krreagrrrieL-main"), None);
        assert_eq!(split_crate_hash("crate-0krreagrrrie_-main"), None);
        assert_eq!(split_crate_hash("crate-0krreagrrriel-other"), None);
        assert_eq!(split_crate_hash("-0krreagrrriel-main"), None);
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
    fn sweep_locks_end_on_drop_even_if_a_child_inherits_the_descriptor() {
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
        assert_eq!(summary.removed_dirs, 1);
        assert!(!eligible.exists());
        assert!(empty.join("unrelated").exists() && extra.is_dir() && marker.is_dir());
    }

    #[test]
    fn sweep_counts_a_locked_directory_once_across_age_and_byte_limits() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let now = SystemTime::now();
        let dir = make_inc_session(
            &target.join("debug/incremental"),
            "alpha-00000001a",
            7200,
            false,
            now,
        );
        let lock = File::open(dir.join("s-aaa-bbb.lock")).unwrap();
        lock.lock_shared().unwrap();
        let summary = sweep_target_incremental_bounded_at(
            &target,
            1,
            Duration::ZERO,
            Some(Duration::from_secs(3600)),
            Some(1),
            now,
        );
        assert_eq!(summary.removed_dirs, 0);
        assert_eq!(summary.remaining_dirs, 1);
        assert_eq!(summary.remaining_bytes, disk_bytes(&dir));
        assert!(dir.is_dir());
    }
}
