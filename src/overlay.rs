//! Worktree overlays for direct diagnostics and tests. Hold the same OFD
//! byte throughout use and cleanup, including for concurrent temporary runs.
//! A process ID cannot identify an owner in another PID namespace.
use crate::ofd_lock::{OfdLock, key_offset};
use crate::sweep;
use anyhow::{Result, bail, ensure};
use std::fs;
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub(crate) struct Pool {
    pub folder: &'static str,
    pub locks: &'static str,
    pub domain: &'static str,
    pub max_dirs: usize,
    pub max_age: Duration,
    pub inc_bytes: u64,
    pub cache_bytes: u64,
    pub prune_shared: fn(&Path, SystemTime, Duration),
}

pub(crate) struct Overlay {
    pub dir: PathBuf,
    _lock: OfdLock,
    ephemeral: bool,
}

impl Drop for Overlay {
    fn drop(&mut self) {
        if self.ephemeral {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

fn ensure_dir(path: &Path) -> io::Result<()> {
    match fs::create_dir(path) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && sweep::is_real_dir(path) => Ok(()),
        result => result,
    }
}

/// Prepare a clean compiler search directory under the live overlay lock.
/// A warm leaf verdict often leaves the directory completely empty. Keep
/// that directory and propagate cleanup errors before rustc can use it.
pub(crate) fn reset_dir(path: &Path) -> io::Result<()> {
    ensure_dir(path)?;
    if fs::read_dir(path)?.next().transpose()?.is_some() {
        fs::remove_dir_all(path)?;
        fs::create_dir(path)?;
    }
    Ok(())
}

fn mark(path: &Path) -> io::Result<()> {
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?
        .set_modified(SystemTime::now())
}

fn last_use(dir: &Path) -> Option<SystemTime> {
    let meta = fs::symlink_metadata(dir.join(".last-used")).ok()?;
    if !meta.is_file() {
        return None;
    }
    meta.modified().ok()
}

pub(crate) fn hex_name(name: &str, len: usize) -> bool {
    name.len() == len && name.bytes().all(|c| c.is_ascii_hexdigit())
}

impl Pool {
    fn try_lock(&self, cache: &Path, name: &str) -> Result<Option<OfdLock>> {
        OfdLock::try_lock(cache, self.locks, key_offset(self.domain, name.as_bytes()))
    }

    pub fn acquire(&self, cache: &Path, name: &str) -> Result<Overlay> {
        ensure!(hex_name(name, 16), "invalid overlay key");
        let root = cache.join(self.folder);
        ensure_dir(&root)?;
        let overlay = if let Some(lock) = self.try_lock(cache, name)? {
            let dir = root.join(name);
            ensure_dir(&dir)?;
            Overlay {
                dir,
                _lock: lock,
                ephemeral: false,
            }
        } else {
            self.temporary(cache, &root)?
        };
        mark(&overlay.dir.join(".last-used"))?;
        // Stale dependency metadata or a previously materialized target
        // can shadow the verified files in the user's real target.
        reset_dir(&overlay.dir.join("deps"))?;
        let target = overlay.dir.join("target");
        match fs::symlink_metadata(&target) {
            Ok(meta) if meta.is_dir() => fs::remove_dir_all(target)?,
            Ok(_) => bail!("invalid overlay target at {}", target.display()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        for subdir in ["inc", "cache"] {
            ensure_dir(&overlay.dir.join(subdir))?;
        }
        if !overlay.ephemeral {
            let now = SystemTime::now();
            self.sweep_one(&overlay.dir, now);
            self.prune(cache, Some(name));
        }
        Ok(overlay)
    }

    fn temporary(&self, cache: &Path, root: &Path) -> Result<Overlay> {
        // Time selects a candidate. The lock and exclusive mkdir establish
        // ownership even if two machines choose the same candidate.
        let first = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)?
            .as_nanos();
        for i in 0..32 {
            let name = format!("tmp-v2-{:032x}", first + i);
            let Some(lock) = self.try_lock(cache, &name)? else {
                continue;
            };
            let dir = root.join(name);
            match fs::create_dir(&dir) {
                Ok(()) => {
                    return Ok(Overlay {
                        dir,
                        _lock: lock,
                        ephemeral: true,
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        }
        bail!("could not reserve a temporary {} overlay", self.folder)
    }

    fn sweep_one(&self, dir: &Path, now: SystemTime) {
        if !sweep::overlay_sweep_due(dir, sweep::sweep_interval(), now) {
            return;
        }
        let grace = sweep::incremental_grace();
        let max_age = sweep::incremental_max_age();
        let keep = usize::from(sweep::keep_incremental() > 0);
        if keep > 0 || max_age.is_some() {
            sweep::sweep_incremental_dir_at(
                &dir.join("inc"),
                keep,
                grace,
                max_age,
                Some(self.inc_bytes),
                now,
            );
            sweep::sweep_overlay_cache_at(
                &dir.join("cache"),
                keep.max(1),
                grace,
                max_age,
                self.cache_bytes,
                now,
            );
        }
        let _ = mark(&dir.join(".last-swept"));
    }

    /// Explicit maintenance passes None and can run before the next interval.
    /// Automatic callers skip scanning the shared shards on every request.
    pub fn prune(&self, cache: &Path, current: Option<&str>) {
        let root = cache.join(self.folder);
        let now = SystemTime::now();
        let interval = sweep::sweep_interval().min(self.max_age);
        let due = || current.is_none() || sweep::overlay_sweep_due(&root, interval, now);
        if !sweep::is_real_dir(&root) || !due() {
            return;
        }
        let Ok(Some(_scan)) = self.try_lock(cache, "prune") else {
            return;
        };
        if !due() {
            return;
        }
        let Ok(entries) = fs::read_dir(&root) else {
            return;
        };
        let mut persistent = Vec::new();
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if current == Some(&name) || !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let dir = entry.path();
            if name
                .strip_prefix("tmp-v2-")
                .is_some_and(|key| hex_name(key, 32))
            {
                if let Ok(Some(_lock)) = self.try_lock(cache, &name)
                    && sweep::is_real_dir(&dir)
                    && last_use(&dir).is_some()
                {
                    let _ = fs::remove_dir_all(&dir);
                }
            } else if hex_name(&name, 16)
                && let Some(used) = last_use(&dir)
            {
                persistent.push((used, name, dir));
            }
            // Old tmp-<pid>-<serial> overlays have no lock we can verify.
        }
        persistent.sort_by_key(|row| std::cmp::Reverse(row.0));
        let budget = self.max_dirs.saturating_sub(usize::from(current.is_some()));
        for (idx, (used, name, dir)) in persistent.into_iter().enumerate() {
            let expired =
                idx >= budget || now.duration_since(used).unwrap_or_default() >= self.max_age;
            if !expired && !sweep::overlay_sweep_due(&dir, sweep::sweep_interval(), now) {
                continue;
            }
            let Ok(Some(_lock)) = self.try_lock(cache, &name) else {
                continue;
            };
            // It could have been selected or replaced after the directory scan.
            if !sweep::is_real_dir(&dir) || last_use(&dir) != Some(used) {
                continue;
            }
            if expired {
                let _ = fs::remove_dir_all(&dir);
            } else {
                self.sweep_one(&dir, now);
            }
        }
        let shared = root.join("shared");
        if sweep::is_real_dir(&shared) {
            (self.prune_shared)(&shared, now, self.max_age);
        }
        let _ = mark(&root.join(".last-swept"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    const NAME: &str = "0123456789abcdef";

    #[test]
    fn warm_overlay_reuses_empty_deps_and_clears_stale_search_paths() {
        use std::os::unix::fs::MetadataExt;

        let tmp = tempfile::tempdir().unwrap();
        for pool in [crate::diag::OVERLAYS, crate::direct_test::overlays()] {
            let acquire = || pool.acquire(tmp.path(), NAME);
            let overlay = acquire().unwrap();
            let deps = overlay.dir.join("deps");
            let target = overlay.dir.join("target");
            let inc = overlay.dir.join("inc/session");
            let cache = overlay.dir.join("cache/kept");
            fs::write(&inc, b"state").unwrap();
            fs::write(&cache, b"kept").unwrap();
            let original = fs::File::open(&deps).unwrap();
            drop(overlay);

            let overlay = acquire().unwrap();
            assert_eq!(
                original.metadata().unwrap().ino(),
                deps.metadata().unwrap().ino()
            );
            fs::create_dir(deps.join("old")).unwrap();
            fs::write(deps.join("old/stale.rmeta"), b"stale").unwrap();
            fs::create_dir(&target).unwrap();
            fs::write(target.join("stale.rlib"), b"stale").unwrap();
            drop(overlay);

            let overlay = acquire().unwrap();
            assert!(fs::read_dir(&deps).unwrap().next().is_none());
            assert!(!target.exists());
            assert!(inc.is_file() && cache.is_file());
            // An obstruction must stop the fast path instead of silently
            // keeping part of an old target in the compiler search path.
            fs::write(&target, b"obstruction").unwrap();
            drop(overlay);
            assert!(acquire().is_err());
            assert!(target.is_file());
        }
    }

    #[test]
    fn prune_obeys_overlay_locks_and_leaves_unowned_directories_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path();
        for mut pool in [crate::diag::OVERLAYS, crate::direct_test::overlays()] {
            let root = cache.join(pool.folder);
            let normal = pool.acquire(cache, NAME).unwrap();
            let mut other = pool.acquire(cache, NAME).unwrap();
            let third = pool.acquire(cache, NAME).unwrap();
            assert_ne!(other.dir, normal.dir);
            assert_ne!(third.dir, other.dir);
            let live_path = third.dir.clone();
            let abandoned = other.dir.clone();
            let owned = normal.dir.clone();
            let unmarked = root.join("0000000000000001");
            let legacy = root.join("tmp-2147483646-0");
            let foreign = root.join("my-files");
            for dir in [&unmarked, &legacy, &foreign] {
                fs::create_dir(dir).unwrap();
            }
            mark(&foreign.join(".last-used")).unwrap();
            pool.max_age = Duration::ZERO;
            pool.prune(cache, None);
            assert!(normal.dir.is_dir() && other.dir.is_dir() && third.dir.is_dir());

            // Simulate a crashed process by releasing the lock without cleanup.
            other.ephemeral = false;
            drop(other);
            drop(third);
            assert!(!live_path.exists());
            assert!(abandoned.exists());
            pool.prune(cache, None);
            assert!(!abandoned.exists());
            assert!(owned.is_dir());
            drop(normal);
            pool.prune(cache, None);
            assert!(!owned.exists());
            assert!(legacy.is_dir() && unmarked.is_dir() && foreign.is_dir());
        }
    }

    #[test]
    fn warm_requests_skip_global_scan_and_explicit_maintenance_still_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path();
        for pool in [crate::diag::OVERLAYS, crate::direct_test::overlays()] {
            let root = cache.join(pool.folder);
            drop(pool.acquire(cache, NAME).unwrap());
            let other = root.join("1111111111111111");
            fs::create_dir(&other).unwrap();
            fs::File::create(other.join(".last-used"))
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH)
                .unwrap();
            if !sweep::sweep_interval().is_zero() && !pool.max_age.is_zero() {
                drop(pool.acquire(cache, NAME).unwrap());
                assert!(other.exists());
            }
            let scan = pool.try_lock(cache, "prune").unwrap().unwrap();
            pool.prune(cache, None);
            assert!(other.exists());
            drop(scan);
            pool.prune(cache, None);
            assert!(!other.exists());
        }
    }

    #[test]
    fn overlay_pruning_does_not_follow_links_or_consume_unrecognized_names() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path();
        for mut pool in [crate::diag::OVERLAYS, crate::direct_test::overlays()] {
            let root = cache.join(pool.folder);
            let safe = root.join("other");
            fs::create_dir_all(&safe).unwrap();
            symlink(&safe, root.join(NAME)).unwrap();
            assert!(pool.acquire(cache, NAME).is_err());
            assert!(!safe.join(".last-used").exists());
            let shared = root.join("shared");
            fs::create_dir(&shared).unwrap();
            symlink(&safe, shared.join("ab")).unwrap();
            let item = |shard: &Path, key: &str| {
                let path = shard.join(key);
                if pool.folder == "diag" {
                    let file = path.with_extension("rmeta");
                    fs::write(&file, b"data").unwrap();
                    file
                } else {
                    fs::create_dir(&path).unwrap();
                    fs::write(path.join("unit.meta"), b"data").unwrap();
                    path
                }
            };
            let linked = item(&safe, &"ab".repeat(32));
            let shard = shared.join("cd");
            fs::create_dir(&shard).unwrap();
            let foreign = item(&shard, "unrelated");
            let managed = item(&shard, &"cd".repeat(32));
            pool.max_age = Duration::ZERO;
            pool.prune(cache, None);
            assert!(!managed.exists());
            assert!(linked.exists() && foreign.exists());
        }
    }
}
