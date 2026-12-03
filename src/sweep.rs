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
//! the 2 newest, never touching anything modified within the last hour or held
//! by any running `rustc` or Cargo process) and expires abandoned shared
//! `rust-analyzer` target directories.

use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Default number of newest `<crate>-<hash>` incremental directories kept per
/// crate in each Cargo profile directory. `0` disables automatic sweeping.
pub const DEFAULT_KEEP_INCREMENTAL: usize = 2;

/// Default minimum age (seconds) before an excess incremental directory may be
/// reclaimed. Protects active multi-branch / multi-feature workflows.
pub const DEFAULT_INCREMENTAL_GRACE_SECS: u64 = 3600;

/// Default maximum idle age (seconds) before even a crate's newest
/// `<crate>-<hash>` incremental directory is reclaimed (18 h; `0` disables).
/// Reseeded from Jato's CAS saved state when the crate is next compiled.
pub const DEFAULT_INCREMENTAL_MAX_AGE_SECS: u64 = 18 * 3600;

/// Default per-target byte cap for `incremental/` directories across all
/// profiles (8 GiB; `0` disables). Oldest unlocked crates past `grace` are
/// reclaimed first until the target fits under budget.
pub const DEFAULT_TARGET_INCREMENTAL_MAX_BYTES: u64 = 8 << 30;

/// Default minimum interval (seconds) between opportunistic sweeps of the same
/// target directory so back-to-back builds pay only one `fstat`.
pub const DEFAULT_SWEEP_INTERVAL_SECS: u64 = 300;

/// Default maximum idle age (seconds) before an unowned directory inside
/// `<cache>-ra-targets/` is removed. `0` disables expiry.
pub const DEFAULT_RA_TARGET_MAX_AGE_SECS: u64 = 7 * 86_400;

/// Origin marker file stored inside each `<cache>-ra-targets/<hash>` directory
/// recording the canonical git common dir or workspace path it belongs to.
pub const RA_ORIGIN_FILE: &str = ".jato-ra-origin";

/// Grace period (seconds) before pruning an inactive RA target directory whose
/// recorded `.jato-ra-origin` path no longer exists on disk.
const ORPHAN_RA_ORIGIN_GRACE_SECS: u64 = 3600;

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
    let target_name = format!(
        "{}-ra-targets",
        cache_dir
            .file_name()
            .and_then(OsStr::to_str)
            .unwrap_or("jato")
    );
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

/// Allocated disk bytes (512-byte blocks) of a path tree without following symlinks.
fn disk_bytes(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.file_type().is_symlink() {
        return 0;
    }
    if meta.is_file() {
        return meta.blocks().saturating_mul(512);
    }
    if !meta.is_dir() {
        return 0;
    }
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(m) = fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if m.file_type().is_symlink() {
                continue;
            }
            if m.is_dir() {
                stack.push(entry.path());
            } else if m.is_file() {
                total = total.saturating_add(m.blocks().saturating_mul(512));
            }
        }
    }
    total
}

/// Try to acquire a non-blocking exclusive POSIX (`fcntl` `F_SETLK`) record
/// lock on `path`. Rustc uses POSIX record locks on `s-*.lock` files inside
/// `incremental/<crate>-<hash>/`. Jato itself never holds those locks, so
/// probing from Jato is process-safe and detects any active `rustc` reader or
/// writer.
fn try_posix_wrlck(path: &Path) -> Option<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    let fl = libc::flock {
        l_type: libc::F_WRLCK as _,
        l_whence: libc::SEEK_SET as _,
        l_start: 0,
        l_len: 0,
        l_pid: 0,
    };
    let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &fl) };
    (rc == 0).then_some(file)
}

/// Non-blockingly lock `<profile>/.cargo-lock` if it exists. Returns
/// `(held_lock, busy)`.
fn try_cargo_profile_lock(profile: &Path) -> (Option<File>, bool) {
    let path = profile.join(".cargo-lock");
    match OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
    {
        Ok(file) => match file.try_lock() {
            Ok(()) => (Some(file), false),
            Err(_) => (None, true),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (None, false),
        Err(_) => (None, true),
    }
}

/// Check that a `<crate>-<hash>` directory has no `-working` session and no
/// held `.lock` file. Returns the acquired lock files to hold while deleting.
fn lock_finalized_crate_dir(crate_dir: &Path) -> Option<Vec<File>> {
    let entries = fs::read_dir(crate_dir).ok()?;
    let mut locks = Vec::new();
    for entry in entries {
        let entry = entry.ok()?;
        let name = entry.file_name();
        let bytes = name.as_bytes();
        if bytes.ends_with(b"-working") {
            return None;
        }
        if bytes.ends_with(b".lock") {
            let lock = try_posix_wrlck(&entry.path())?;
            locks.push(lock);
        }
    }
    Some(locks)
}

fn dir_latest_mtime(dir: &Path) -> Option<SystemTime> {
    let mut latest = fs::symlink_metadata(dir).ok()?.modified().ok()?;
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            if let Ok(meta) = fs::symlink_metadata(entry.path())
                && let Ok(t) = meta.modified()
                && t > latest
            {
                latest = t;
            }
        }
    }
    Some(latest)
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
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
        if !is_real_dir(&p1) {
            continue;
        }
        let inc1 = p1.join("incremental");
        if is_real_dir(&inc1) {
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
            if is_real_dir(&inc2) {
                found.push(inc2);
            }
        }
    }
    found.sort();
    found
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

fn reclaim_crate_dir(path: &Path, busy: bool, summary: &mut SweepSummary) -> Option<u64> {
    let _session_locks = lock_finalized_crate_dir(path)?;
    if !busy {
        let bytes = disk_bytes(path);
        if fs::remove_dir_all(path).is_ok() {
            summary.removed_dirs += 1;
            summary.reclaimed_bytes += bytes;
            return Some(bytes);
        }
    } else if let Ok(children) = fs::read_dir(path) {
        // While Cargo holds the profile lock, reclaim only finalized, unlocked
        // `s-*` session subdirectories so the parent `<crate>-<hash>` stays
        // intact for concurrent rustc.
        let mut reclaimed = 0u64;
        for child in children.flatten() {
            let cname = child.file_name();
            let cbytes = cname.as_bytes();
            let cpath = child.path();
            if cbytes.starts_with(b"s-") && !cbytes.ends_with(b"-working") && is_real_dir(&cpath) {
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
    let mut summary = SweepSummary::default();
    if !is_real_dir(target) {
        return summary;
    }
    sweep_leaked_time_probes(target, now);
    // Candidates remaining after Pass 1 that are past `grace`, eligible for
    // Pass 2 LRU reclamation if the target exceeds `max_bytes`.
    let mut evictable: Vec<(SystemTime, u64, PathBuf, PathBuf)> = Vec::new();
    for inc in incremental_dirs(target) {
        let Some(profile) = inc.parent() else {
            continue;
        };
        let (_cargo_lock, busy) = try_cargo_profile_lock(profile);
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
                let should_reclaim = !in_grace && (excess || aged_out);
                if should_reclaim && reclaim_crate_dir(&path, busy, &mut summary).is_some() {
                    if busy && is_real_dir(&path) {
                        summary.remaining_dirs += 1;
                        summary.remaining_bytes += disk_bytes(&path);
                    }
                    continue;
                }
                let bytes = disk_bytes(&path);
                summary.remaining_dirs += 1;
                summary.remaining_bytes += bytes;
                if !in_grace && max_bytes.is_some() {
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
        let mut profile_locks: HashMap<PathBuf, (Option<File>, bool)> = HashMap::new();
        for (_, prev_bytes, path, profile) in evictable {
            if summary.remaining_bytes <= cap {
                break;
            }
            let busy = profile_locks
                .entry(profile.clone())
                .or_insert_with(|| try_cargo_profile_lock(&profile))
                .1;
            if let Some(reclaimed) = reclaim_crate_dir(&path, busy, &mut summary) {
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
    summary
}

/// Opportunistically sweep `target` after a build finishes, throttled per
/// target directory via the `targets` table in `index-v3.mdbx` (zero lock
/// files created).
pub fn maybe_sweep_target(target: &Path, has_target_lock: bool, store: &mut crate::cas::Store) {
    if !has_target_lock {
        return;
    }
    let keep = keep_incremental();
    let max_age = incremental_max_age();
    let max_bytes = target_incremental_max_bytes();
    if keep == 0 && max_age.is_none() && max_bytes.is_none() {
        return;
    }
    let interval = sweep_interval();
    if !interval.is_zero() && !store.target_sweep_due(target, interval) {
        return;
    }
    let summary = sweep_target_incremental_bounded_at(
        target,
        keep,
        incremental_grace(),
        max_age,
        max_bytes,
        SystemTime::now(),
    );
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
    store.record_target_swept(target, summary.remaining_dirs, summary.remaining_bytes);
}

/// Latest activity time inside an RA target directory (checking root and
/// standard Cargo profile subdirectories without walking the entire tree).
fn ra_target_activity(dir: &Path) -> Option<SystemTime> {
    let mut latest = dir_latest_mtime(dir)?;
    for sub in ["debug", "release"] {
        let profile = dir.join(sub);
        if is_real_dir(&profile)
            && let Some(t) = dir_latest_mtime(&profile)
            && t > latest
        {
            latest = t;
        }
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

/// Try non-blocking acquisition of Jato's target OFD lock and any Cargo
/// `.cargo-lock` inside `target` before removing an abandoned RA target.
fn lock_abandoned_ra_target(
    cache_dir: &Path,
    target: &Path,
) -> Option<(crate::ofd_lock::OfdLock, Vec<File>)> {
    let canonical = fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
    let target_lock = crate::ofd_lock::OfdLock::try_lock(
        cache_dir,
        "targets",
        crate::ofd_lock::key_offset("jato target lock v1", canonical.as_os_str().as_bytes()),
    )
    .ok()??;
    let mut held = Vec::new();
    for inc in incremental_dirs(target) {
        if let Some(profile) = inc.parent() {
            let (lock, busy) = try_cargo_profile_lock(profile);
            if busy {
                return None;
            }
            if let Some(f) = lock {
                held.push(f);
            }
        }
    }
    Some((target_lock, held))
}

/// Sweep stale `backend-*.log` files in `<cache>/rust-analyzer/`, keeping the
/// 12 newest and anything modified in the last hour.
pub(crate) fn sweep_ra_logs_at(cache_dir: &Path, now: SystemTime) -> u64 {
    let dir = cache_dir.join("rust-analyzer");
    let Ok(entries) = fs::read_dir(&dir) else {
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
        if fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Record the canonical source repository / workspace origin inside an RA
/// target directory so `sweep_ra_targets` can reclaim it promptly once the
/// source repository is deleted.
pub fn write_ra_origin(target_dir: &Path, origin: &Path) {
    let marker = target_dir.join(RA_ORIGIN_FILE);
    let want = origin.as_os_str().as_bytes();
    if fs::read(&marker).is_ok_and(|existing| existing == want) {
        return;
    }
    let _ = fs::write(&marker, want);
}

/// Whether `dir` carries a `.jato-ra-origin` marker (or, for `<hash>-check`,
/// its primary `<hash>` sibling does) pointing to a repository/workspace path
/// that no longer exists on disk (`ENOENT`).
fn ra_origin_deleted(dir: &Path) -> bool {
    let read_origin = |d: &Path| -> Option<PathBuf> {
        let raw = fs::read(d.join(RA_ORIGIN_FILE)).ok()?;
        let trimmed = raw
            .strip_suffix(b"\n")
            .unwrap_or(&raw)
            .strip_suffix(b"\r")
            .unwrap_or(&raw);
        if trimmed.is_empty() {
            return None;
        }
        Some(PathBuf::from(OsStr::from_bytes(trimmed)))
    };
    let origin = read_origin(dir).or_else(|| {
        let name = dir.file_name()?.to_str()?;
        let base = name.strip_suffix("-check")?;
        read_origin(&dir.with_file_name(base))
    });
    let Some(origin) = origin else {
        return false;
    };
    fs::symlink_metadata(&origin).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

/// Sweep all shared `rust-analyzer` target directories in `<cache>-ra-targets`
/// (incremental session bounding + expiry of abandoned target dirs) and old
/// backend logs.
pub fn sweep_ra_targets(cache_dir: &Path, active_targets: &HashSet<PathBuf>) -> SweepSummary {
    sweep_ra_targets_at(
        cache_dir,
        active_targets,
        keep_incremental(),
        incremental_grace(),
        ra_target_max_age(),
        SystemTime::now(),
    )
}

pub(crate) fn sweep_ra_targets_at(
    cache_dir: &Path,
    active_targets: &HashSet<PathBuf>,
    keep: usize,
    grace: Duration,
    max_age: Option<Duration>,
    now: SystemTime,
) -> SweepSummary {
    let mut total = SweepSummary {
        logs_removed: sweep_ra_logs_at(cache_dir, now),
        ..SweepSummary::default()
    };
    let root = ra_target_root(cache_dir);
    let Ok(entries) = fs::read_dir(&root) else {
        return total;
    };
    let active_canon: HashSet<PathBuf> = active_targets
        .iter()
        .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.clone()))
        .collect();
    for entry in entries.flatten() {
        let path = entry.path();
        if !is_real_dir(&path) {
            continue;
        }
        let canon = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        let is_active = active_targets.contains(&path) || active_canon.contains(&canon);
        let last_activity = (!is_active).then(|| ra_target_activity(&path)).flatten();
        let orphan_deleted = last_activity.is_some_and(|last| {
            ra_origin_deleted(&path)
                && now.duration_since(last).unwrap_or_default()
                    >= Duration::from_secs(ORPHAN_RA_ORIGIN_GRACE_SECS)
        });
        let aged_out = max_age.is_some_and(|ma| {
            last_activity.is_some_and(|last| now.duration_since(last).unwrap_or_default() >= ma)
        });
        if !is_active
            && (orphan_deleted || aged_out)
            && let Some(_locks) = lock_abandoned_ra_target(cache_dir, &path)
        {
            let bytes = disk_bytes(&path);
            if fs::remove_dir_all(&path).is_ok() {
                total.targets_removed += 1;
                total.reclaimed_bytes += bytes;
                if orphan_deleted {
                    let check_sibling = PathBuf::from(format!("{}-check", path.display()));
                    let sib_canon =
                        fs::canonicalize(&check_sibling).unwrap_or_else(|_| check_sibling.clone());
                    let sib_active = active_targets.contains(&check_sibling)
                        || active_canon.contains(&sib_canon);
                    if !sib_active
                        && is_real_dir(&check_sibling)
                        && let Some(_sib_locks) =
                            lock_abandoned_ra_target(cache_dir, &check_sibling)
                    {
                        let sib_bytes = disk_bytes(&check_sibling);
                        if fs::remove_dir_all(&check_sibling).is_ok() {
                            total.targets_removed += 1;
                            total.reclaimed_bytes += sib_bytes;
                        }
                    }
                }
                continue;
            }
        }
        if keep > 0 {
            let sub = sweep_target_incremental_bounded_at(
                &path,
                keep,
                grace,
                incremental_max_age(),
                target_incremental_max_bytes(),
                now,
            );
            total.merge(sub);
        }
    }
    total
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
        write_ra_origin(&live_target, &live_repo);
        write_ra_origin(&gone_target, &gone_repo);
        write_ra_origin(&gone_check, &gone_repo);
        write_ra_origin(&fresh_gone, &gone_repo);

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
}
