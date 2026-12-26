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

/// Guard holding a 1-byte OFD range lock until dropped.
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
            crate::cas::make_cache_dir(cache_dir)
                .and_then(|()| fs::create_dir_all(&locks))
                .with_context(|| format!("creating {}", locks.display()))?;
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
pub(crate) fn fcntl_ofd_type(
    file: &File,
    cmd: libc::c_int,
    l_type: libc::c_short,
    offset: i64,
) -> io::Result<()> {
    fcntl_range(file, cmd, l_type, offset, 1)
}

#[cfg(target_os = "linux")]
fn fcntl_range(
    file: &File,
    cmd: libc::c_int,
    l_type: libc::c_short,
    offset: i64,
    len: libc::off_t,
) -> io::Result<()> {
    let fl = libc::flock {
        l_type,
        l_whence: libc::SEEK_SET as _,
        l_start: offset as libc::off_t,
        l_len: len,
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
        Self::acquire(cache_dir, pool, offset, on_wait, false)
    }

    fn acquire(
        cache_dir: &Path,
        pool: &str,
        offset: i64,
        on_wait: impl FnOnce(),
        share_after_wait: bool,
    ) -> Result<(Self, bool)> {
        let file = open_pool_file(cache_dir, pool)?;
        #[cfg(target_os = "linux")]
        {
            match fcntl_ofd(&file, F_OFD_SETLK, offset) {
                Ok(()) => Ok((Self { file, offset }, false)),
                Err(e) if matches!(e.raw_os_error(), Some(libc::EAGAIN | libc::EACCES)) => {
                    on_wait();
                    let kind = if share_after_wait {
                        libc::F_RDLCK
                    } else {
                        libc::F_WRLCK
                    };
                    fcntl_ofd_type(&file, F_OFD_SETLKW, kind as _, offset)
                        .with_context(|| format!("locking {pool}:{offset}"))?;
                    Ok((Self { file, offset }, true))
                }
                Err(e) => Err(e).with_context(|| format!("locking {pool}:{offset}")),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (offset, share_after_wait);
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

/// The first compiler takes the byte exclusively. On Linux, waiters
/// can check and restore the published result together. Keep the guard
/// private until the caller has an exclusive lock for compilation.
pub(crate) struct RecipeLock {
    lock: OfdLock,
    pub waited: bool,
}

impl RecipeLock {
    pub fn take(dir: &Path, offset: i64, on_wait: impl FnOnce()) -> Result<Self> {
        let (lock, waited) = OfdLock::acquire(dir, "recipes", offset, on_wait, true)?;
        Ok(Self { lock, waited })
    }

    /// Return the exclusive lock and whether another compiler could
    /// have published a result since this caller checked.
    pub fn for_run(self) -> Result<(OfdLock, bool)> {
        let lock = self.lock;
        #[cfg(target_os = "linux")]
        if self.waited {
            match fcntl_ofd(&lock.file, F_OFD_SETLK, lock.offset) {
                Ok(()) => (),
                Err(e) if matches!(e.raw_os_error(), Some(libc::EAGAIN | libc::EACCES)) => {
                    // Two readers can both miss. Never block on an
                    // upgrade with either reader's lock still held.
                    fcntl_ofd_type(&lock.file, F_OFD_SETLK, libc::F_UNLCK as _, lock.offset)?;
                    fcntl_ofd(&lock.file, F_OFD_SETLKW, lock.offset)?;
                    return Ok((lock, true));
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok((lock, false))
    }
}

/// Byte 1 serializes new writers. Byte 0 still excludes every older writer,
/// including while a committed batch unlinks files under a shared lock.
/// Bytes 2 and 3 bound outstanding publications. Only a short batch
/// returning after commit can take byte 4. Byte 5 queues returning batches
/// before any writer lock. The cleanup worker owns byte 6 while it
/// accepts files. No batch acquires a lock after it starts unlinking.
pub(crate) struct IndexLock {
    #[cfg(target_os = "linux")]
    file: File,
    #[cfg(target_os = "linux")]
    overlapping: bool,
    #[cfg(target_os = "linux")]
    reserved_slot: bool,
    #[cfg(target_os = "linux")]
    retire_slot_wait: Option<std::time::Duration>,
    #[cfg(target_os = "linux")]
    dir: std::path::PathBuf,
    #[cfg(target_os = "linux")]
    objects: std::sync::OnceLock<Option<Vec<File>>>,
    #[cfg(not(target_os = "linux"))]
    _gate: OfdLock,
}

impl IndexLock {
    pub const RETIRE_BATCH: usize = 1024;

    #[cfg(target_os = "linux")]
    fn try_byte(&self, kind: libc::c_short, offset: i64) -> io::Result<bool> {
        match fcntl_ofd_type(&self.file, F_OFD_SETLK, kind, offset) {
            Ok(()) => Ok(true),
            Err(e) if matches!(e.raw_os_error(), Some(libc::EAGAIN | libc::EACCES)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    #[cfg(target_os = "linux")]
    fn open(dir: &Path) -> Result<Self> {
        Ok(Self {
            file: open_pool_file(dir, "index-writer")?,
            overlapping: false,
            reserved_slot: false,
            retire_slot_wait: None,
            dir: dir.to_owned(),
            objects: std::sync::OnceLock::new(),
        })
    }

    pub fn lock(dir: &Path) -> Result<(Self, bool)> {
        Self::acquire(dir, false)
    }

    /// A resumed batch owns neither a transaction nor a reservation.
    /// Queue it before taking byte 1 so a busy filesystem cannot leave
    /// every publisher waiting behind the deletion of unrelated names.
    pub fn for_retirement(dir: &Path, count: usize) -> Result<(Self, bool)> {
        Self::acquire(dir, (8..=Self::RETIRE_BATCH).contains(&count))
    }

    pub fn retirement_wait(&self) -> Option<std::time::Duration> {
        #[cfg(target_os = "linux")]
        return self.retire_slot_wait;
        #[cfg(not(target_os = "linux"))]
        None
    }

    #[cfg(target_os = "linux")]
    fn try_retirement_slot(&self) -> io::Result<bool> {
        // Keep both publication slots available when possible.
        for slot in [4, 2, 3] {
            if self.try_byte(libc::F_WRLCK as _, slot)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    #[cfg(target_os = "linux")]
    fn queue_retirement(&self) -> io::Result<bool> {
        // A blocking lock on 4 alone can leave both publication slots
        // idle for the rest of a slow removal. Give just the first
        // waiter a chance at every slot. Queue even new arrivals on 5
        // so they cannot take 4 ahead of the sleeping waiter.
        let mut waited = !self.try_byte(libc::F_WRLCK as _, 5)?;
        if waited {
            fcntl_ofd(&self.file, F_OFD_SETLKW, 5)?;
        }
        // OFD locks cannot wait for any one of several ranges. Only
        // the queue head retries, at most once a millisecond.
        while !self.try_retirement_slot()? {
            waited = true;
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        fcntl_ofd_type(&self.file, F_OFD_SETLK, libc::F_UNLCK as _, 5)?;
        Ok(waited)
    }

    fn acquire(dir: &Path, retiring: bool) -> Result<(Self, bool)> {
        #[cfg(target_os = "linux")]
        {
            let mut lock = Self::open(dir)?;
            let mut waited = false;
            if retiring && lock.objects().is_some() {
                let start = std::time::Instant::now();
                waited = lock.queue_retirement()?;
                if waited {
                    lock.retire_slot_wait = Some(start.elapsed());
                }
                lock.reserved_slot = true;
            }
            if !lock.try_byte(libc::F_WRLCK as _, 1)? {
                waited = true;
                fcntl_ofd(&lock.file, F_OFD_SETLKW, 1)?;
            }
            if !lock.try_byte(libc::F_WRLCK as _, 0)? {
                if !lock.try_byte(libc::F_RDLCK as _, 0)? {
                    waited = true;
                    fcntl_ofd_type(&lock.file, F_OFD_SETLKW, libc::F_RDLCK as _, 0)?;
                }
                lock.overlapping = true;
            }
            Ok((lock, waited))
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = retiring;
            let (_gate, waited) = OfdLock::lock_with_wait_hook(dir, "index-writer", 0, || {})?;
            Ok((Self { _gate }, waited))
        }
    }

    /// A version probe or optional counter update must never wait for
    /// a later name check. Require exclusive access up front.
    pub fn try_lock(dir: &Path) -> Result<Option<Self>> {
        #[cfg(target_os = "linux")]
        return Self::open(dir)?.try_exclusive();
        #[cfg(not(target_os = "linux"))]
        {
            Ok(OfdLock::try_lock(dir, "index-writer", 0)?.map(|_gate| Self { _gate }))
        }
    }

    #[cfg(target_os = "linux")]
    fn try_exclusive(self) -> Result<Option<Self>> {
        Ok(
            (self.try_byte(libc::F_WRLCK as _, 1)? && self.try_byte(libc::F_WRLCK as _, 0)?)
                .then_some(self),
        )
    }

    /// A volunteer can leave the files for the next build. Open the
    /// reservation files before taking any time from a publisher.
    #[cfg(target_os = "linux")]
    pub fn try_for_cleanup(dir: &Path) -> Result<Option<Self>> {
        let gate = Self::open(dir)?;
        gate.objects().context("cannot reserve object names")?;
        gate.try_exclusive()
    }

    #[cfg(target_os = "linux")]
    const WORKER: i64 = 6;

    #[cfg(target_os = "linux")]
    pub fn try_worker(dir: &Path) -> Result<Option<OfdLock>> {
        // Don't accept work if this process cannot reserve names.
        if !Self::room_for_pools() {
            return Ok(None);
        }
        OfdLock::try_lock(dir, "index-writer", Self::WORKER)
    }

    /// Ask on the writer's existing descriptor. If the worker exits
    /// after this, the next supervisor will find the committed batch.
    #[cfg(target_os = "linux")]
    pub fn worker_present(&self) -> bool {
        Self::locked(&self.file, Self::WORKER).unwrap_or(false)
    }

    #[cfg(target_os = "linux")]
    fn locked(file: &File, offset: i64) -> io::Result<bool> {
        let mut query = libc::flock {
            l_type: libc::F_WRLCK as _,
            l_whence: libc::SEEK_SET as _,
            l_start: offset,
            l_len: 1,
            l_pid: 0,
        };
        // SAFETY: query is writable and the descriptor stays open.
        let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_OFD_GETLK, &mut query) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(query.l_type != libc::F_UNLCK as libc::c_short)
    }

    /// Linux scans existing byte locks on an inode when adding another.
    /// Limit the size of each list even for a batch of thousands of files.
    /// Use fixed pools only during handoff and keep descriptor use bounded.
    #[cfg(target_os = "linux")]
    const POOLS: usize = 8;

    #[cfg(target_os = "linux")]
    fn pool(digest: &[u8; 32]) -> usize {
        usize::from(digest[8]) % Self::POOLS
    }

    #[cfg(target_os = "linux")]
    fn room_for_pools() -> bool {
        let mut limit = std::mem::MaybeUninit::<libc::rlimit>::uninit();
        // SAFETY: getrlimit initializes both fields on success.
        unsafe {
            libc::getrlimit(libc::RLIMIT_NOFILE, limit.as_mut_ptr()) == 0
                && limit.assume_init().rlim_cur >= 128
        }
    }

    #[cfg(target_os = "linux")]
    fn objects(&self) -> Option<&[File]> {
        self.objects
            .get_or_init(|| {
                if !Self::room_for_pools() {
                    return None;
                }
                (0..Self::POOLS)
                    .map(|i| open_pool_file(&self.dir, &format!("index-objects-{i}")).ok())
                    .collect()
            })
            .as_deref()
    }

    /// A collision only causes a wait. Both storage encodings of one
    /// digest are always protected by the same byte.
    #[cfg(target_os = "linux")]
    fn offset(digest: &[u8; 32]) -> i64 {
        4 + (i64::from_le_bytes(digest[..8].try_into().unwrap()) & ((1i64 << 62) - 1))
    }

    /// Called after commit and sync. Keep byte 1 through all unlinks
    /// unless every name has its own reservation.
    pub fn defer(&self, names: &[[u8; 33]], more: &[[u8; 33]]) -> bool {
        names.len() + more.len() >= 8 && self.reserve(names, more)
    }

    // A background trim must release the writer even for a single file.
    pub(crate) fn reserve(&self, names: &[[u8; 33]], more: &[[u8; 33]]) -> bool {
        #[cfg(target_os = "linux")]
        {
            let file = &self.file;
            let limit = if self.reserved_slot {
                Self::RETIRE_BATCH
            } else {
                8192
            };
            if !(1..=limit).contains(&(names.len() + more.len()))
                || (!self.reserved_slot
                    && !(2..=3).any(|slot| fcntl_ofd(file, F_OFD_SETLK, slot).is_ok()))
            {
                return false;
            }
            let Some(pools) = self.objects() else {
                return false;
            };
            let mut count = [0; Self::POOLS];
            let reserved = names.iter().chain(more).all(|name| {
                let digest = name.first_chunk::<32>().unwrap();
                let group = Self::pool(digest);
                count[group] += 1;
                count[group] <= 2048
                    && fcntl_ofd(&pools[group], F_OFD_SETLK, Self::offset(digest)).is_ok()
            }) && fcntl_ofd_type(file, F_OFD_SETLK, libc::F_RDLCK as _, 0).is_ok()
                && fcntl_ofd_type(file, F_OFD_SETLK, libc::F_UNLCK as _, 1).is_ok();
            if !reserved {
                // Byte 1 still excludes subsequent writers. Release any
                // partial set before the caller tries the larger batch
                // alone, so the two attempts share a single pool budget.
                self.release_objects();
            }
            reserved
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (names, more);
            false
        }
    }

    /// Byte 1 excludes new reservations. An older batch may still be
    /// unlinking this digest. Drain just that reservation when possible
    /// and continue checking other digests until the writer is released.
    pub fn protect(&mut self, digest: &[u8; 32]) -> Result<()> {
        #[cfg(target_os = "linux")]
        if self.overlapping {
            let available = self.objects().is_some_and(|pools| {
                let pool = &pools[Self::pool(digest)];
                let at = Self::offset(digest);
                match Self::locked(pool, at) {
                    Ok(false) => return true,
                    Err(_) => return false,
                    Ok(true) => {}
                }
                // A committed remover needs no further locks. Its range
                // can include adjacent offsets, so wait on our byte only.
                // No one can reserve it again while we still hold byte 1.
                fcntl_ofd(pool, F_OFD_SETLKW, at).is_ok()
                    && fcntl_ofd_type(pool, F_OFD_SETLK, libc::F_UNLCK as _, at).is_ok()
            });
            if !available {
                fcntl_ofd(&self.file, F_OFD_SETLKW, 0)?;
                self.overlapping = false;
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = digest;
        Ok(())
    }
}

#[cfg(target_os = "linux")]
impl IndexLock {
    fn release_objects(&self) {
        if let Some(Some(files)) = self.objects.get() {
            for file in files {
                let _ = fcntl_range(file, F_OFD_SETLK, libc::F_UNLCK as _, 0, 0);
            }
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for IndexLock {
    fn drop(&mut self) {
        // A child between fork and exec can share the file description.
        // Release the object ranges before the corresponding gate.
        self.release_objects();
        let _ = fcntl_range(&self.file, F_OFD_SETLK, libc::F_UNLCK as _, 0, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[cfg(target_os = "linux")]
    #[test]
    fn waiters_can_check_one_publication_together_but_only_one_can_compile() -> Result<()> {
        use std::sync::mpsc;
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let offset = 23;
        let timeout = Duration::from_secs(10);
        std::thread::scope(|scope| -> Result<()> {
            let writer = OfdLock::lock(dir, "recipes", offset)?;
            let (waiting, queued) = mpsc::channel();
            let (checking, guards) = mpsc::channel();
            for _ in 0..2 {
                let waiting = waiting.clone();
                let checking = checking.clone();
                scope.spawn(move || {
                    let lock = RecipeLock::take(dir, offset, || {
                        let _ = waiting.send(());
                    });
                    let _ = checking.send(lock);
                });
            }
            queued.recv_timeout(timeout)?;
            queued.recv_timeout(timeout)?;
            assert!(guards.try_recv().is_err());
            drop(writer);

            // Neither lookup needs to finish for the other to start.
            let a = guards.recv_timeout(timeout)??;
            let b = guards.recv_timeout(timeout)??;
            assert!(a.waited && b.waited);
            assert!(OfdLock::try_lock(dir, "recipes", offset)?.is_none());
            assert!(OfdLock::try_lock(dir, "recipes", offset + 1)?.is_some());

            // Both lookups miss. One must let go and check again after
            // the other compiler finishes, even if it wanted to run first.
            let (started, running) = mpsc::channel();
            for ticket in [a, b] {
                let started = started.clone();
                scope.spawn(move || {
                    let _ = started.send(ticket.for_run());
                });
            }
            let (first, _) = running.recv_timeout(timeout)??;
            assert!(OfdLock::try_lock(dir, "recipes", offset)?.is_none());
            assert!(running.try_recv().is_err());
            drop(first);
            let (second, recheck) = running.recv_timeout(timeout)??;
            assert!(recheck);
            drop(second);
            assert!(OfdLock::try_lock(dir, "recipes", offset)?.is_some());
            Ok(())
        })
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_retiring_writer_only_blocks_reuse_of_its_own_names() -> Result<()> {
        use std::sync::mpsc;
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let legacy = OfdLock::lock(dir, "index-writer", 0)?;
        assert!(IndexLock::try_lock(dir)?.is_none());
        drop(legacy);

        let names: Vec<_> = (2..=33).map(|n| [n; 33]).collect();
        let retiring = IndexLock::try_lock(dir)?.unwrap();
        assert!(IndexLock::try_lock(dir)?.is_none());
        assert!(!retiring.defer(&names[..7], &[]));
        // Reserve two batches together even if one is too small alone.
        assert!(retiring.defer(&names[..3], &names[3..]));
        assert!(OfdLock::try_lock(dir, "index-objects-1", IndexLock::offset(&[33; 32]))?.is_none());
        assert!(OfdLock::try_lock(dir, "index-writer", 0)?.is_none());
        assert!(OfdLock::try_lock(dir, "index-objects-3", IndexLock::offset(&[3; 32]))?.is_none());
        assert!(IndexLock::try_lock(dir)?.is_none());
        let mut next = IndexLock::lock(dir)?.0;
        assert!(IndexLock::try_lock(dir)?.is_none());
        for digest in [[0; 32], [1; 32], [34; 32]] {
            next.protect(&digest)?;
        }
        assert!(next.overlapping);
        // Two different names in the same lock pool. Keep the second
        // cleanup alive while publishing the first name.
        assert!(next.defer(&(34..=65).map(|n| [n; 33]).collect::<Vec<_>>(), &[]));
        let mut publisher = IndexLock::lock(dir)?.0;
        let (ready, about_to_publish) = mpsc::sync_channel(0);
        let (notify, published) = mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                ready.send(()).unwrap();
                for n in [2, 34] {
                    publisher.protect(&[n; 32]).unwrap();
                    notify.send(n).unwrap();
                }
            });
            about_to_publish.recv().unwrap();
            let conflict = published.recv_timeout(Duration::from_millis(50));
            drop(retiring);
            let first = published.recv_timeout(Duration::from_secs(10));
            let second = published.recv_timeout(Duration::from_millis(50));
            drop(next);
            assert_eq!(conflict, Err(mpsc::RecvTimeoutError::Timeout));
            assert_eq!(first, Ok(2), "waiting for unrelated names");
            assert_eq!(second, Err(mpsc::RecvTimeoutError::Timeout));
            assert_eq!(published.recv_timeout(Duration::from_secs(10)), Ok(34));
        });
        assert!(OfdLock::try_lock(dir, "index-writer", 0)?.is_none());
        drop(publisher);
        assert!(OfdLock::try_lock(dir, "index-writer", 0)?.is_some());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn resumed_removals_keep_their_slot_and_only_block_their_own_names() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let a = IndexLock::lock(dir)?.0;
        assert!(a.defer(&[[10; 33]; 8], &[]));
        let b = IndexLock::lock(dir)?.0;
        assert!(b.defer(&[[20; 33]; 8], &[]));
        let c = std::thread::scope(|scope| -> Result<IndexLock> {
            let writer = IndexLock::lock(dir)?.0;
            let waiting = scope.spawn(|| IndexLock::for_retirement(dir, IndexLock::RETIRE_BATCH));
            // The batch must queue for a slot before asking for the writer.
            let start = std::time::Instant::now();
            while OfdLock::try_lock(dir, "index-writer", 4)?.is_some() {
                assert!(start.elapsed() < Duration::from_secs(10));
                std::thread::yield_now();
            }
            drop(writer);
            Ok(waiting.join().unwrap()?.0)
        })?;
        assert!(OfdLock::try_lock(dir, "index-writer", 4)?.is_none());
        assert!(!c.defer(&[[30; 33]; 1024], &[[31; 33]]));
        assert!(!c.defer(&[[20; 33]; 8], &[]));
        assert!(c.defer(&[[30; 33]; 1024], &[]));

        // An unrelated writer can enter, but even the spare slot cannot
        // be reused until the corresponding names have been removed.
        let mut other = IndexLock::lock(dir)?.0;
        other.protect(&[40; 32])?;
        assert!(!other.defer(&[[40; 33]; 8], &[]));
        assert!(OfdLock::try_lock(dir, "index-writer", 0)?.is_none());
        drop(a);
        assert!(!other.defer(&[[30; 33]; 8], &[]));
        drop(c);
        assert!(OfdLock::try_lock(dir, "index-writer", 4)?.is_some());
        assert!(other.defer(&[[30; 33]; 8], &[]));
        drop(b);
        drop(other);
        assert!(IndexLock::try_lock(dir)?.is_some());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_resumed_batch_leaves_both_publication_slots_free() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let resumed = IndexLock::for_retirement(dir, 64)?.0;
        assert!(resumed.defer(&[[1; 33]; 64], &[]));
        let a = IndexLock::lock(dir)?.0;
        assert!(a.defer(&[[2; 33]; 32], &[]));
        let b = IndexLock::lock(dir)?.0;
        assert!(b.defer(&[[3; 33]; 32], &[]));
        let c = IndexLock::lock(dir)?.0;
        assert!(!c.defer(&[[4; 33]; 32], &[]));
        drop(a);
        assert!(!c.defer(&[[1; 33]; 32], &[]));
        drop(resumed);
        assert!(c.defer(&[[1; 33]; 32], &[]));
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_first_waiting_batch_can_take_a_publication_slot_that_opens() -> Result<()> {
        use std::sync::mpsc;
        use std::time::Instant;

        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        // Whether the batch had to wait: on a busy host it can enter the
        // queue and first look at the slots when one is free already.
        let round = |freed| {
            std::thread::scope(|scope| -> Result<bool> {
                let a = IndexLock::lock(dir)?.0;
                assert!(a.defer(&[[2; 33]; 16], &[]));
                let b = IndexLock::lock(dir)?.0;
                assert!(b.defer(&[[3; 33]; 16], &[]));
                let dedicated = IndexLock::for_retirement(dir, 16)?.0;
                assert!(dedicated.defer(&[[4; 33]; 16], &[]));
                let (first, other) = if freed == 2 { (a, b) } else { (b, a) };
                let (tx, rx) = mpsc::channel();
                scope.spawn(move || {
                    let _ = tx.send(IndexLock::for_retirement(dir, 16));
                });
                let vacant = |byte| OfdLock::try_lock(dir, "index-writer", byte);
                let until = Instant::now() + Duration::from_secs(10);
                while vacant(5)?.is_some() {
                    assert!(Instant::now() < until, "no batch entered the queue");
                    std::thread::yield_now();
                }
                assert!(vacant(1)?.is_some());
                // Only one of the two publications completes. The batch
                // on 4 may have hundreds of slow file removals left.
                drop(first);
                let (resumed, waited) = rx.recv_timeout(Duration::from_secs(5))??;
                let said = resumed.retirement_wait().is_some();
                assert!(waited || !said);
                assert!(vacant(freed)?.is_none());
                assert!(vacant(5)?.is_some());
                assert!(resumed.defer(&[[7; 33]; 16], &[]));
                assert!(vacant(1)?.is_some());
                drop((resumed, other, dedicated));
                assert!(IndexLock::try_lock(dir)?.is_some());
                Ok(said)
            })
        };
        for freed in [2, 3] {
            let mut left = 50;
            while !round(freed)? {
                left -= 1;
                assert!(left > 0, "a batch that waited for its slot never said so");
            }
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn queued_retirements_recheck_vacated_publication_slots_before_taking_the_writer() -> Result<()>
    {
        use std::sync::mpsc;
        use std::time::Instant;
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        // Whether the first batch had to wait for its slot, as above. For
        // the writer it always has to.
        let round = || {
            std::thread::scope(|scope| -> Result<bool> {
                let a = IndexLock::lock(dir)?.0;
                assert!(a.defer(&[[2; 33]; 16], &[]));
                let b = IndexLock::lock(dir)?.0;
                assert!(b.defer(&[[3; 33]; 16], &[]));
                let dedicated = IndexLock::for_retirement(dir, 16)?.0;
                assert!(dedicated.retirement_wait().is_none());
                assert!(dedicated.defer(&[[4; 33]; 16], &[]));
                let head = scope.spawn(|| -> Result<bool> {
                    let (lock, waited) = IndexLock::for_retirement(dir, 16)?;
                    assert!(waited);
                    assert!(lock.defer(&[[7; 33]; 16], &[]));
                    Ok(lock.retirement_wait().is_some())
                });
                let vacant = |byte| OfdLock::try_lock(dir, "index-writer", byte);
                let until = Instant::now() + Duration::from_secs(10);
                while vacant(5)?.is_some() {
                    assert!(Instant::now() < until, "no batch entered the queue");
                    std::thread::yield_now();
                }
                let writer =
                    vacant(1)?.expect("a batch waiting for a slot must not block the writer");
                let next = IndexLock::open(dir)?;
                assert!(!next.try_retirement_slot()?);
                let (tx, rx) = mpsc::channel();
                scope.spawn(move || {
                    let result = next.queue_retirement().map(|_| next);
                    let _ = tx.send(result);
                });
                drop(a);
                drop(dedicated);
                // The first batch is waiting for our writer. Its successor
                // can already take 2, without waiting for 4 a second time.
                let next = rx.recv_timeout(Duration::from_secs(10))??;
                assert!(vacant(2)?.is_none());
                assert!(vacant(4)?.is_none());
                assert!(vacant(5)?.is_some());
                drop(writer);
                let said = head.join().unwrap()?;
                drop(next);
                drop(b);
                assert!(IndexLock::try_lock(dir)?.is_some());
                Ok(said)
            })
        };
        let mut left = 50;
        while !round()? {
            left -= 1;
            assert!(left > 0, "a batch that waited for its slot never said so");
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn active_retirements_are_bounded_and_cannot_overlap_names() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let a = IndexLock::lock(tmp.path())?.0;
        let files: Vec<_> = (10..=100).map(|n| [n; 33]).collect();
        assert!(a.defer(&files[..30], &[]));
        let b = IndexLock::lock(tmp.path())?.0;
        // A conflict in the second batch must not leave reservations
        // from the first behind when the larger batch can run on its own.
        let byte = IndexLock::offset(&[40; 32]);
        assert!(!b.defer(&files[30..31], &files[..30]));
        assert!(OfdLock::try_lock(tmp.path(), "index-objects-0", byte)?.is_some());
        assert!(OfdLock::try_lock(tmp.path(), "index-writer", 1)?.is_none());
        assert!(b.defer(&files[31..60], &[]));
        let c = IndexLock::lock(tmp.path())?.0;
        assert!(!c.defer(&files[60..], &[]));
        drop(a);
        assert!(c.defer(&files[60..], &[]));
        assert!(OfdLock::try_lock(tmp.path(), "index-writer", 0)?.is_none());
        drop(b);
        drop(c);
        assert!(OfdLock::try_lock(tmp.path(), "index-writer", 0)?.is_some());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn large_retirements_use_fixed_pools_or_keep_the_writer() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let files: Vec<_> = (0..8192u32)
            .map(|n| {
                let mut name = [0; 33];
                name[..32].copy_from_slice(blake3::hash(&n.to_le_bytes()).as_bytes());
                name[32] = (n % 2) as u8;
                name
            })
            .collect();
        let holder = IndexLock::lock(dir.path())?.0;
        assert!(!holder.defer(&files, &files[..1]));
        assert!(holder.defer(&files[..4096], &files[4096..]));
        let mut next = IndexLock::lock(dir.path())?.0;
        next.protect(&[0; 32])?;
        for file in files.iter().step_by(79) {
            let key = file.first_chunk::<32>().unwrap();
            let pool = format!("index-objects-{}", IndexLock::pool(key));
            assert!(OfdLock::try_lock(dir.path(), &pool, IndexLock::offset(key))?.is_none());
        }
        drop(holder);
        next.protect(files.last().unwrap().first_chunk().unwrap())?;
        drop(next);
        let locks = dir.path().join("locks");
        assert_eq!(fs::read_dir(&locks)?.count(), 1 + IndexLock::POOLS);

        // A single unavailable pool leaves the writer exclusive even
        // after committing the removal of thousands of object rows.
        let dir = tempfile::tempdir()?;
        let holder = IndexLock::lock(dir.path())?.0;
        fs::create_dir(dir.path().join("locks/index-objects-7.lock"))?;
        assert!(!holder.defer(&files, &[]));
        assert!(IndexLock::try_lock(dir.path())?.is_none());
        assert!(OfdLock::try_lock(dir.path(), "index-writer", 0)?.is_none());
        Ok(())
    }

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
