//! Single-file Linux Open File Description (`F_OFD_SETLK` / `F_OFD_SETLKW`)
//! byte-range locks.
//!
//! Replaces per-key lock files under `<cache>/locks/<hash>` (which previously
//! accumulated hundreds of thousands of un-unlinkable inodes) with 1-byte range
//! locks hashed onto 63-bit offsets inside a single zero-byte lock file per
//! namespace (`recipes.lock`, `targets.lock`, `probes.lock`, `stamps-init.lock`).
//!
//! Unlike legacy POSIX `F_SETLK` (which is per-PID and drops all locks in a
//! process when any fd to the file closes), Linux `F_OFD_SETLK` (kernel 3.15+)
//! binds each lock to its own open file description, so concurrent threads in
//! the same process AND concurrent OS processes serialize cleanly, and the
//! kernel automatically releases the lock on close or `SIGKILL`.

use anyhow::{Context, Result};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;

#[cfg(target_os = "linux")]
const F_OFD_SETLK: libc::c_int = libc::F_OFD_SETLK;
#[cfg(target_os = "linux")]
const F_OFD_SETLKW: libc::c_int = libc::F_OFD_SETLKW;

/// Guard holding a 1-byte exclusive OFD range lock until dropped.
pub struct OfdLock {
    file: File,
    #[cfg(target_os = "linux")]
    offset: i64,
}

impl Drop for OfdLock {
    fn drop(&mut self) {
        // Explicitly release before closing so a sibling thread mid-`fork()`
        // cannot momentarily keep the OFD lock held via an inherited CLOEXEC fd.
        #[cfg(target_os = "linux")]
        {
            let _ = fcntl_ofd_type(&self.file, F_OFD_SETLK, libc::F_UNLCK as _, self.offset);
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = self.file.unlock();
        }
    }
}

/// Hash an arbitrary domain + key into a non-negative 63-bit byte offset.
pub fn key_offset(domain: &str, key: &[u8]) -> i64 {
    let mut h = blake3::Hasher::new_derive_key(domain);
    h.update(key);
    let out = h.finalize();
    let raw = u64::from_le_bytes(out.as_bytes()[..8].try_into().unwrap());
    (raw & 0x7fff_ffff_ffff_ffff) as i64
}

fn open_pool_file(cache_dir: &Path, pool: &str) -> Result<File> {
    let locks = cache_dir.join("locks");
    let path = locks.join(format!("{pool}.lock"));
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    // Warm locks need a fresh open description, but no directory writes.
    // Avoid mkdir on the shared directory for every writer and every hit.
    let opened = match options.open(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(&locks).with_context(|| format!("creating {}", locks.display()))?;
            options.create(true).truncate(false).open(&path)
        }
        result => result,
    };
    opened.with_context(|| format!("opening {}", path.display()))
}

#[cfg(target_os = "linux")]
fn fcntl_ofd(file: &File, cmd: libc::c_int, offset: i64) -> io::Result<()> {
    fcntl_ofd_type(file, cmd, libc::F_WRLCK as _, offset)
}

#[cfg(target_os = "linux")]
fn fcntl_ofd_type(
    file: &File,
    cmd: libc::c_int,
    l_type: libc::c_short,
    offset: i64,
) -> io::Result<()> {
    let fl = libc::flock {
        l_type,
        l_whence: libc::SEEK_SET as _,
        l_start: offset as libc::off_t,
        l_len: 1,
        l_pid: 0,
    };
    loop {
        let rc = unsafe { libc::fcntl(file.as_raw_fd(), cmd, &fl) };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

impl OfdLock {
    /// Non-blockingly lock 1 byte at `offset` in `<cache_dir>/locks/<pool>.lock`.
    /// Returns `Ok(None)` if another thread or process holds this offset.
    pub fn try_lock(cache_dir: &Path, pool: &str, offset: i64) -> Result<Option<Self>> {
        Self::try_lock_open(open_pool_file(cache_dir, pool)?, offset)
    }

    /// The same lock on a file already opened by the caller. On Linux it also
    /// conflicts with an existing POSIX record lock over this byte.
    pub fn try_lock_open(file: File, offset: i64) -> Result<Option<Self>> {
        #[cfg(target_os = "linux")]
        {
            match fcntl_ofd(&file, F_OFD_SETLK, offset) {
                Ok(()) => Ok(Some(Self { file, offset })),
                Err(e) if matches!(e.raw_os_error(), Some(libc::EAGAIN | libc::EACCES)) => Ok(None),
                Err(e) => Err(e).with_context(|| format!("try_lock at offset {offset}")),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = offset;
            match file.try_lock() {
                Ok(()) => Ok(Some(Self { file })),
                Err(fs::TryLockError::WouldBlock) => Ok(None),
                Err(e) => Err(e).with_context(|| "try_lock"),
            }
        }
    }

    /// Block until acquiring a 1-byte exclusive lock at `offset` in
    /// `<cache_dir>/locks/<pool>.lock`.
    pub fn lock(cache_dir: &Path, pool: &str, offset: i64) -> Result<Self> {
        let file = open_pool_file(cache_dir, pool)?;
        #[cfg(target_os = "linux")]
        {
            fcntl_ofd(&file, F_OFD_SETLKW, offset)
                .with_context(|| format!("locking {pool}:{offset}"))?;
            Ok(Self { file, offset })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = offset;
            file.lock().with_context(|| format!("locking {pool}"))?;
            Ok(Self { file })
        }
    }

    /// Try to acquire without blocking; if contended, run `on_wait` and block.
    /// Returns `(lock, waited)`.
    pub fn lock_with_wait_hook<F>(
        cache_dir: &Path,
        pool: &str,
        offset: i64,
        on_wait: F,
    ) -> Result<(Self, bool)>
    where
        F: FnOnce(),
    {
        let file = open_pool_file(cache_dir, pool)?;
        #[cfg(target_os = "linux")]
        {
            match fcntl_ofd(&file, F_OFD_SETLK, offset) {
                Ok(()) => Ok((Self { file, offset }, false)),
                Err(e) if matches!(e.raw_os_error(), Some(libc::EAGAIN | libc::EACCES)) => {
                    on_wait();
                    fcntl_ofd(&file, F_OFD_SETLKW, offset)
                        .with_context(|| format!("locking {pool}:{offset}"))?;
                    Ok((Self { file, offset }, true))
                }
                Err(e) => Err(e).with_context(|| format!("locking {pool}:{offset}")),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = offset;
            match file.try_lock() {
                Ok(()) => Ok((Self { file }, false)),
                Err(fs::TryLockError::WouldBlock) => {
                    on_wait();
                    file.lock().with_context(|| format!("locking {pool}"))?;
                    Ok((Self { file }, true))
                }
                Err(e) => Err(e).with_context(|| format!("locking {pool}")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[test]
    fn cold_and_warm_lock_opens_use_the_same_file_with_independent_owners() {
        use std::os::unix::fs::MetadataExt;

        let dir = tempfile::tempdir().unwrap();
        let pool = "recipes";
        let offset = key_offset("cold", b"same");
        let barrier = std::sync::Barrier::new(4);
        let mut files = std::thread::scope(|scope| {
            let handles = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        open_pool_file(dir.path(), pool).unwrap()
                    })
                })
                .collect::<Vec<_>>();
            handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect::<Vec<_>>()
        });
        let first = files.pop().unwrap();
        let inode = first.metadata().unwrap().ino();
        let held = OfdLock::try_lock_open(first, offset).unwrap().unwrap();
        files.push(open_pool_file(dir.path(), pool).unwrap());
        for file in files {
            assert_eq!(file.metadata().unwrap().ino(), inode);
            assert!(OfdLock::try_lock_open(file, offset).unwrap().is_none());
        }
        drop(held);
        assert!(
            OfdLock::try_lock(dir.path(), pool, offset)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn ofd_range_locks_serialize_same_offset_and_allow_distinct_offsets_in_one_file() {
        let dir = tempfile::tempdir().unwrap();
        let off_a = key_offset("test", b"alpha");
        let off_b = key_offset("test", b"beta");
        assert_ne!(off_a, off_b);

        let guard_a = OfdLock::try_lock(dir.path(), "recipes", off_a)
            .unwrap()
            .expect("first lock on alpha");
        // Same offset from same process must contend!
        assert!(
            OfdLock::try_lock(dir.path(), "recipes", off_a)
                .unwrap()
                .is_none(),
            "same offset must contend across independent OFD handles"
        );
        // Distinct offset in the exact same single file must succeed immediately!
        let guard_b = OfdLock::try_lock(dir.path(), "recipes", off_b)
            .unwrap()
            .expect("distinct offset in same file must not contend");

        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        drop(guard_a);
        drop(guard_b);

        std::thread::scope(|scope| {
            for _ in 0..4 {
                let d = dir.path();
                let active = active.clone();
                let max_active = max_active.clone();
                scope.spawn(move || {
                    for _ in 0..10 {
                        let _g = OfdLock::lock(d, "recipes", off_a).unwrap();
                        let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                        max_active.fetch_max(cur, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(1));
                        active.fetch_sub(1, Ordering::SeqCst);
                    }
                });
            }
        });
        assert_eq!(max_active.load(Ordering::SeqCst), 1);

        // Exactly one zero-byte lock file exists under locks/.
        let files: Vec<_> = fs::read_dir(dir.path().join("locks"))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].metadata().unwrap().len(), 0);
    }
}
