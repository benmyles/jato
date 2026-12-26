//! Safe, zero-copy Rust interface to vendored `libmdbx` (Apache-2.0).
//!
//! `libmdbx` provides true multi-process MVCC over a shared memory-mapped
//! copy-on-write B+tree with wait-free reads, automatic LIFO page reuse,
//! automatic file shrinking on commit, and automatic dead-reader cleanup.
//!
//! Because `libmdbx` (like LMDB) forbids opening the same environment file
//! twice inside a single OS process, `Env::open` deduplicates open handles
//! process-wide by `(dev, ino)` of the parent directory and database name.

use anyhow::{Context, Result, anyhow, bail};
use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::fs;
use std::marker::PhantomData;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr;
use std::slice;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak};

#[repr(C)]
struct RawEnv {
    _unused: [u8; 0],
}

#[repr(C)]
struct RawTxn {
    _unused: [u8; 0],
}

#[repr(C)]
struct RawCursor {
    _unused: [u8; 0],
}

const CUR_FIRST: c_int = 0;
const CUR_NEXT: c_int = 1;
const CUR_LAST: c_int = 2;
const CUR_PREV: c_int = 3;
const CUR_SET_RANGE: c_int = 4;

unsafe extern "C" {
    fn jato_mdbx_open(
        path: *const c_char,
        size_lower: isize,
        size_now: isize,
        size_upper: isize,
        growth_step: isize,
        shrink_threshold: isize,
        max_dbs: u64,
        max_readers: u64,
        exclusive: c_int,
        out_env: *mut *mut RawEnv,
    ) -> c_int;
    fn jato_mdbx_close(env: *mut RawEnv) -> c_int;
    fn jato_mdbx_reader_check(env: *mut RawEnv, dead: *mut c_int) -> c_int;
    fn jato_mdbx_sync(env: *mut RawEnv) -> c_int;
    fn jato_mdbx_txn_begin(env: *mut RawEnv, read_only: c_int, out_txn: *mut *mut RawTxn) -> c_int;
    fn jato_mdbx_txn_commit(txn: *mut RawTxn) -> c_int;
    fn jato_mdbx_txn_abort(txn: *mut RawTxn) -> c_int;
    fn jato_mdbx_dbi_open(
        txn: *mut RawTxn,
        name: *const c_char,
        create: c_int,
        out_dbi: *mut u32,
    ) -> c_int;
    fn jato_mdbx_get(
        txn: *const RawTxn,
        dbi: u32,
        key_ptr: *const c_void,
        key_len: usize,
        val_ptr: *mut *const c_void,
        val_len: *mut usize,
    ) -> c_int;
    fn jato_mdbx_put(
        txn: *mut RawTxn,
        dbi: u32,
        key_ptr: *const c_void,
        key_len: usize,
        val_ptr: *const c_void,
        val_len: usize,
        no_overwrite: c_int,
    ) -> c_int;
    fn jato_mdbx_del(txn: *mut RawTxn, dbi: u32, key_ptr: *const c_void, key_len: usize) -> c_int;
    fn jato_mdbx_cursor_open(txn: *mut RawTxn, dbi: u32, out_cur: *mut *mut RawCursor) -> c_int;
    fn jato_mdbx_cursor_close(cur: *mut RawCursor);
    fn jato_mdbx_cursor_get(
        cur: *mut RawCursor,
        op_code: c_int,
        key_ptr: *mut *const c_void,
        key_len: *mut usize,
        val_ptr: *mut *const c_void,
        val_len: *mut usize,
    ) -> c_int;
    fn jato_mdbx_cursor_del(cur: *mut RawCursor) -> c_int;
    fn jato_mdbx_ask_ahead(cur: *mut RawCursor, prefix: *const c_void, len: usize) -> c_int;
    fn jato_mdbx_dbi_entries(txn: *const RawTxn, dbi: u32, out_entries: *mut u64) -> c_int;
    fn jato_mdbx_dbi_bytes(txn: *const RawTxn, dbi: u32, out_bytes: *mut u64) -> c_int;
    fn jato_mdbx_env_info(
        env: *const RawEnv,
        txn: *const RawTxn,
        out_map_size: *mut u64,
        out_file_size: *mut u64,
        out_recent_txnid: *mut u64,
        out_readers: *mut u32,
    ) -> c_int;
    fn jato_mdbx_strerror(rc: c_int) -> *const c_char;
    fn jato_mdbx_is_notfound(rc: c_int) -> c_int;
    fn jato_mdbx_is_keyexist(rc: c_int) -> c_int;
    fn jato_mdbx_is_corrupted(rc: c_int) -> c_int;
    fn jato_mdbx_is_unusable_handle(rc: c_int) -> c_int;
    #[cfg(test)]
    fn jato_mdbx_test_close_as_before(on: c_int);
    #[cfg(all(test, target_os = "linux"))]
    fn jato_mdbx_test_linger(pause: extern "C" fn());
    fn jato_mdbx_is_readers_full(rc: c_int) -> c_int;
}

#[derive(Debug, Clone, Copy)]
pub struct MdbxError {
    pub code: i32,
}

impl MdbxError {
    pub fn is_corrupted(self) -> bool {
        unsafe { jato_mdbx_is_corrupted(self.code) != 0 }
    }

    /// The handle could not be used: the mutexes in the lock file were not
    /// there, or the handle gave up after finding that. It says nothing of
    /// the index.
    pub fn is_unusable_handle(self) -> bool {
        unsafe { jato_mdbx_is_unusable_handle(self.code) != 0 }
    }
}

impl std::fmt::Display for MdbxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ptr = unsafe { jato_mdbx_strerror(self.code) };
        if ptr.is_null() {
            write!(f, "libmdbx error {}", self.code)
        } else {
            let s = unsafe { CStr::from_ptr(ptr) }.to_string_lossy();
            write!(f, "libmdbx error {}: {s}", self.code)
        }
    }
}

impl std::error::Error for MdbxError {}

pub fn is_corrupted_anyhow(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<MdbxError>()
            .is_some_and(|e| e.is_corrupted())
    })
}

#[inline]
fn check(rc: c_int, what: &str) -> Result<()> {
    if rc == 0 {
        Ok(())
    } else {
        Err(anyhow::Error::new(MdbxError { code: rc }).context(what.to_owned()))
    }
}

/// Geometry settings for `libmdbx` automatic growth and automatic file shrinking.
#[derive(Clone, Copy, Debug)]
pub struct Geometry {
    pub size_lower: isize,
    pub size_now: isize,
    pub size_upper: isize,
    pub growth_step: isize,
    pub shrink_threshold: isize,
    pub max_dbs: u64,
    pub max_readers: u64,
}

impl Default for Geometry {
    fn default() -> Self {
        const MIB: isize = 1 << 20;
        const GIB: isize = 1 << 30;
        Self {
            size_lower: MIB,
            size_now: 4 * MIB,
            size_upper: 64 * GIB,
            growth_step: 16 * MIB,
            shrink_threshold: 32 * MIB,
            max_dbs: 32,
            max_readers: 512,
        }
    }
}

type EnvRegistryKey = (crate::own_tree::DirectoryId, String);

#[derive(Default)]
struct Registry {
    // A key with no upgradeable handle is reserved while native open or
    // close is in progress. In particular, the last Arc becomes impossible
    // to upgrade *before* its destructor starts.
    entries: Mutex<HashMap<EnvRegistryKey, Weak<EnvInner>>>,
    changed: Condvar,
}

fn registry() -> &'static Registry {
    static REG: OnceLock<Registry> = OnceLock::new();
    REG.get_or_init(Registry::default)
}

impl Registry {
    /// Return a live handle or reserve the key for the caller to open.
    /// Scratch cleanup is opportunistic and never waits for a transition.
    fn acquire(&self, key: &EnvRegistryKey, exclusive: bool) -> Result<Option<Arc<EnvInner>>> {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let Some(entry) = entries.get(key) else {
                entries.insert(key.clone(), Weak::new());
                return Ok(None);
            };
            anyhow::ensure!(!exclusive, "cache is in use");
            if let Some(existing) = entry.upgrade() {
                // This could be the last strong reference if we decline
                // a live exclusive handle. Drop the mutex before it.
                drop(entries);
                anyhow::ensure!(!existing.exclusive, "cache is in use");
                return Ok(Some(existing));
            }
            entries = self
                .changed
                .wait(entries)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    fn publish(&self, inner: &Arc<EnvInner>) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.insert(inner.reg_key.clone(), Arc::downgrade(inner));
        self.changed.notify_all();
    }

    fn release(&self, key: &EnvRegistryKey) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.remove(key);
        self.changed.notify_all();
    }
}

struct EnvInner {
    raw: *mut RawEnv,
    reg_key: EnvRegistryKey,
    exclusive: bool,
    write_mu: Mutex<()>,
    opened_again: std::sync::atomic::AtomicU32,
}

// `MDBX_env` opened with `MDBX_NOSTICKYTHREADS` is safe to share across threads;
// write transactions are additionally serialized by `write_mu`.
unsafe impl Send for EnvInner {}
unsafe impl Sync for EnvInner {}

impl Drop for EnvInner {
    fn drop(&mut self) {
        unsafe {
            let _ = jato_mdbx_close(self.raw);
        }
        registry().release(&self.reg_key);
    }
}

/// How often an index is opened again whose lock file had no mutexes, or
/// whose data file another process was still leaving.
const LOCKLESS_TRIES: u32 = 400;

/// How often this process opened an index again for that.
static OPENED_AGAIN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

#[cfg(test)]
pub(crate) fn opened_again() -> u32 {
    OPENED_AGAIN.load(std::sync::atomic::Ordering::Relaxed)
}

/// How long to stay away before opening such an index again: no two
/// processes the same, so that one of them finds nobody there, and longer
/// the more often it was tried.
fn apart(tries: u32) -> std::time::Duration {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let mixed = (now ^ std::process::id().wrapping_mul(0x9e37_79b9)).wrapping_mul(0x85eb_ca6b);
    let step = 100 * u64::from(tries.min(40));
    std::time::Duration::from_micros(50 + step + u64::from(mixed >> 16) % (2 * step + 400))
}

/// Close as an earlier Jato did, which destroyed the mutexes of a lock
/// file it left in place and kept the data file locked until it had
/// unmapped it.
#[cfg(test)]
pub(crate) fn close_as_an_earlier_jato(on: bool) {
    unsafe { jato_mdbx_test_close_as_before(i32::from(on)) }
}

/// Shared handle to an open `libmdbx` environment. Cloning is cheap (`Arc`).
#[derive(Clone)]
pub struct Env {
    inner: Arc<EnvInner>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dbi(u32);

#[derive(Clone, Copy, Debug)]
#[allow(dead_code)]
pub struct EnvInfo {
    pub map_size: u64,
    pub file_size: u64,
    pub recent_txnid: u64,
    pub readers: u32,
}

impl Env {
    pub(crate) fn same_index(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// Open or reuse the process-wide `libmdbx` environment at `path` (single-file
    /// `MDBX_NOSUBDIR` layout, so `path` is e.g. `<cache>/index-v3.mdbx`).
    pub fn open(path: &Path, geo: Geometry) -> Result<Self> {
        Self::open_mode(path, geo, false)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn open_idle(path: &Path) -> Result<Self> {
        Self::open_mode(path, Geometry::default(), true)
    }

    fn open_mode(path: &Path, geo: Geometry, exclusive: bool) -> Result<Self> {
        let parent = path
            .parent()
            .ok_or_else(|| anyhow!("mdbx path {} has no parent directory", path.display()))?;
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        let pmeta = fs::metadata(parent).with_context(|| format!("stat {}", parent.display()))?;
        let fname = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| anyhow!("non-UTF-8 mdbx filename {}", path.display()))?
            .to_owned();
        let reg_key = (crate::own_tree::directory_id(&pmeta), fname);

        let c_path = CString::new(path.as_os_str().as_bytes())
            .context("mdbx path contains interior NUL byte")?;
        let registry = registry();
        if let Some(inner) = registry.acquire(&reg_key, exclusive)? {
            return Ok(Self { inner });
        }
        // Lock-file initialization can synchronously flush storage. Only
        // callers opening this same key need to wait for it.
        let mut raw: *mut RawEnv = ptr::null_mut();
        let mut tries = 0;
        loop {
            let rc = unsafe {
                jato_mdbx_open(
                    c_path.as_ptr(),
                    geo.size_lower,
                    geo.size_now,
                    geo.size_upper,
                    geo.growth_step,
                    geo.shrink_threshold,
                    geo.max_dbs,
                    geo.max_readers,
                    i32::from(exclusive),
                    &mut raw,
                )
            };
            // The last process to close, if it is an earlier Jato, lets
            // others in while it still holds the data file, and two of
            // them that come at once are refused. It is gone in a moment.
            if rc == libc::EAGAIN && !exclusive && tries < LOCKLESS_TRIES {
                tries += 1;
                OPENED_AGAIN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                std::thread::sleep(apart(tries));
                continue;
            }
            if let Err(error) = check(rc, "opening libmdbx environment") {
                registry.release(&reg_key);
                return Err(error);
            }
            // Whoever has the index for itself made the mutexes in its
            // lock file. Anybody else finds them as they were left, and
            // an earlier Jato left none as the last to close: two that
            // open together then are each turned away at every
            // transaction until both have closed at one moment. Find
            // that out here, where closing costs nothing, and come
            // back: the first to find nobody there makes them anew.
            if exclusive {
                break;
            }
            let mut txn: *mut RawTxn = ptr::null_mut();
            let rc = unsafe { jato_mdbx_txn_begin(raw, 1, &mut txn) };
            if rc == 0 {
                unsafe {
                    let _ = jato_mdbx_txn_abort(txn);
                }
                break;
            }
            let error = MdbxError { code: rc };
            if !error.is_unusable_handle() {
                // Anything else is for the first transaction to say.
                break;
            }
            unsafe {
                let _ = jato_mdbx_close(raw);
            }
            raw = ptr::null_mut();
            if tries == LOCKLESS_TRIES {
                registry.release(&reg_key);
                return Err(anyhow::Error::new(error).context(format!(
                    "the lock file of {} has no mutexes, and other processes hold it",
                    path.display()
                )));
            }
            tries += 1;
            OPENED_AGAIN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            std::thread::sleep(apart(tries));
        }
        let inner = Arc::new(EnvInner {
            raw,
            reg_key,
            exclusive,
            write_mu: Mutex::new(()),
            opened_again: std::sync::atomic::AtomicU32::new(tries),
        });
        registry.publish(&inner);
        Ok(Self { inner })
    }

    /// Number of times opening this environment retried because the lock file
    /// had no mutexes (left by an earlier Jato), returned once to the first
    /// `Store` that records it.
    pub fn take_opened_again(&self) -> u32 {
        self.inner
            .opened_again
            .swap(0, std::sync::atomic::Ordering::Relaxed)
    }

    /// Begin a wait-free read-only MVCC snapshot transaction.
    pub fn begin_ro(&self) -> Result<RoTxn<'_>> {
        let mut raw: *mut RawTxn = ptr::null_mut();
        let mut rc = unsafe { jato_mdbx_txn_begin(self.inner.raw, 1, &mut raw) };
        if unsafe { jato_mdbx_is_readers_full(rc) != 0 } {
            let mut dead = 0;
            unsafe {
                let _ = jato_mdbx_reader_check(self.inner.raw, &mut dead);
            }
            rc = unsafe { jato_mdbx_txn_begin(self.inner.raw, 1, &mut raw) };
        }
        check(rc, "beginning libmdbx read transaction")?;
        Ok(RoTxn {
            env: self,
            raw,
            _marker: PhantomData,
        })
    }

    /// Begin an exclusive read-write transaction (serialized intra-process by
    /// `write_mu` and inter-process by `libmdbx`).
    pub fn begin_rw(&self) -> Result<RwTxn<'_>> {
        let guard = self
            .inner
            .write_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut raw: *mut RawTxn = ptr::null_mut();
        let rc = unsafe { jato_mdbx_txn_begin(self.inner.raw, 0, &mut raw) };
        check(rc, "beginning libmdbx write transaction")?;
        Ok(RwTxn {
            env: self,
            raw,
            _guard: guard,
        })
    }

    /// Reclaim stale reader table slots left behind by crashed/killed processes
    /// so dead readers never pin the MVCC GC horizon.
    pub fn reader_check(&self) -> i32 {
        let mut dead = 0;
        unsafe {
            let _ = jato_mdbx_reader_check(self.inner.raw, &mut dead);
        }
        dead
    }

    /// Establish a steady sync point so `SAFE_NOSYNC` retired pages can be
    /// recycled and truncated back to the filesystem immediately.
    ///
    /// Serializes with `write_mu`: under `MDBX_NOSTICKYTHREADS`, `libmdbx`'s
    /// `env_owned_wrtxn()` treats ANY active write transaction in this process
    /// as owned by the caller of `mdbx_env_sync_ex()` and skips `lck_txn_lock`,
    /// which would otherwise race with a sibling thread's commit inside
    /// `dxb_sync_locked` (`Assertion 'legal4overwrite' failed`).
    pub fn sync(&self) -> Result<()> {
        self.sync_timed().1
    }

    /// As `sync`, and how long this process's own writers kept it waiting.
    pub fn sync_timed(&self) -> (std::time::Duration, Result<()>) {
        let asked = std::time::Instant::now();
        let _guard = self
            .inner
            .write_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let waited = asked.elapsed();
        let rc = unsafe { jato_mdbx_sync(self.inner.raw) };
        let done = if rc == 0 || rc == -1 {
            Ok(())
        } else {
            check(rc, "syncing libmdbx environment")
        };
        (waited, done)
    }

    /// Return current environment map size, file size, recent txnid, and active reader count.
    pub fn info(&self) -> Result<EnvInfo> {
        let ro = self.begin_ro()?;
        ro.info()
    }

    /// Monotonic transaction ID across all processes sharing this database.
    pub fn recent_txnid(&self) -> u64 {
        self.info().map_or(0, |i| i.recent_txnid)
    }
}

pub struct RoTxn<'env> {
    env: &'env Env,
    raw: *mut RawTxn,
    _marker: PhantomData<&'env Env>,
}

impl Drop for RoTxn<'_> {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe {
                let _ = jato_mdbx_txn_abort(self.raw);
            }
            self.raw = ptr::null_mut();
        }
    }
}

impl<'env> RoTxn<'env> {
    pub fn open_db(&self, name: &str) -> Result<Dbi> {
        let cname = CString::new(name).context("db name contains NUL")?;
        let mut dbi = 0u32;
        let rc = unsafe { jato_mdbx_dbi_open(self.raw, cname.as_ptr(), 0, &mut dbi) };
        check(rc, "opening libmdbx table")?;
        Ok(Dbi(dbi))
    }

    /// Zero-copy lookup returning a slice directly into the shared mmap.
    pub fn get<'txn>(&'txn self, dbi: Dbi, key: &[u8]) -> Result<Option<&'txn [u8]>> {
        let mut val_ptr: *const c_void = ptr::null();
        let mut val_len: usize = 0;
        let rc = unsafe {
            jato_mdbx_get(
                self.raw,
                dbi.0,
                key.as_ptr().cast(),
                key.len(),
                &mut val_ptr,
                &mut val_len,
            )
        };
        if rc == 0 {
            let bytes = if val_len == 0 {
                &[]
            } else {
                unsafe { slice::from_raw_parts(val_ptr.cast::<u8>(), val_len) }
            };
            Ok(Some(bytes))
        } else if unsafe { jato_mdbx_is_notfound(rc) != 0 } {
            Ok(None)
        } else {
            Err(anyhow::Error::new(MdbxError { code: rc }).context("libmdbx get"))
        }
    }

    pub fn exists(&self, dbi: Dbi, key: &[u8]) -> Result<bool> {
        Ok(self.get(dbi, key)?.is_some())
    }

    #[cfg(test)]
    pub fn entries(&self, dbi: Dbi) -> Result<u64> {
        let mut count = 0u64;
        let rc = unsafe { jato_mdbx_dbi_entries(self.raw, dbi.0, &mut count) };
        check(rc, "reading libmdbx table entries")?;
        Ok(count)
    }

    /// The room a table takes in the file, in whole pages.
    pub fn table_bytes(&self, dbi: Dbi) -> Result<u64> {
        let mut bytes = 0u64;
        let rc = unsafe { jato_mdbx_dbi_bytes(self.raw, dbi.0, &mut bytes) };
        check(rc, "reading the size of a libmdbx table")?;
        Ok(bytes)
    }

    pub fn cursor<'txn>(&'txn self, dbi: Dbi) -> Result<RoCursor<'txn>> {
        let mut raw: *mut RawCursor = ptr::null_mut();
        let rc = unsafe { jato_mdbx_cursor_open(self.raw, dbi.0, &mut raw) };
        check(rc, "opening libmdbx read cursor")?;
        Ok(RoCursor {
            raw,
            _marker: PhantomData,
        })
    }

    pub fn info(&self) -> Result<EnvInfo> {
        let mut map_size = 0u64;
        let mut file_size = 0u64;
        let mut recent_txnid = 0u64;
        let mut readers = 0u32;
        let rc = unsafe {
            jato_mdbx_env_info(
                self.env.inner.raw,
                self.raw,
                &mut map_size,
                &mut file_size,
                &mut recent_txnid,
                &mut readers,
            )
        };
        check(rc, "reading libmdbx env info")?;
        Ok(EnvInfo {
            map_size,
            file_size,
            recent_txnid,
            readers,
        })
    }
}

pub struct RwTxn<'env> {
    #[allow(dead_code)]
    env: &'env Env,
    raw: *mut RawTxn,
    _guard: MutexGuard<'env, ()>,
}

impl Drop for RwTxn<'_> {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe {
                let _ = jato_mdbx_txn_abort(self.raw);
            }
            self.raw = ptr::null_mut();
        }
    }
}

impl RwTxn<'_> {
    pub fn open_or_create_db(&mut self, name: &str) -> Result<Dbi> {
        let cname = CString::new(name).context("db name contains NUL")?;
        let mut dbi = 0u32;
        let rc = unsafe { jato_mdbx_dbi_open(self.raw, cname.as_ptr(), 1, &mut dbi) };
        check(rc, "opening/creating libmdbx table")?;
        Ok(Dbi(dbi))
    }

    pub fn get<'txn>(&'txn self, dbi: Dbi, key: &[u8]) -> Result<Option<&'txn [u8]>> {
        let mut val_ptr: *const c_void = ptr::null();
        let mut val_len: usize = 0;
        let rc = unsafe {
            jato_mdbx_get(
                self.raw,
                dbi.0,
                key.as_ptr().cast(),
                key.len(),
                &mut val_ptr,
                &mut val_len,
            )
        };
        if rc == 0 {
            let bytes = if val_len == 0 {
                &[]
            } else {
                unsafe { slice::from_raw_parts(val_ptr.cast::<u8>(), val_len) }
            };
            Ok(Some(bytes))
        } else if unsafe { jato_mdbx_is_notfound(rc) != 0 } {
            Ok(None)
        } else {
            Err(anyhow::Error::new(MdbxError { code: rc }).context("libmdbx get"))
        }
    }

    pub fn exists(&self, dbi: Dbi, key: &[u8]) -> Result<bool> {
        Ok(self.get(dbi, key)?.is_some())
    }

    pub fn put(&mut self, dbi: Dbi, key: &[u8], val: &[u8]) -> Result<()> {
        let rc = unsafe {
            jato_mdbx_put(
                self.raw,
                dbi.0,
                key.as_ptr().cast(),
                key.len(),
                val.as_ptr().cast(),
                val.len(),
                0,
            )
        };
        check(rc, "libmdbx put")
    }

    /// Insert only if `key` is absent. Returns `true` if inserted, `false` if already present.
    pub fn put_if_absent(&mut self, dbi: Dbi, key: &[u8], val: &[u8]) -> Result<bool> {
        let rc = unsafe {
            jato_mdbx_put(
                self.raw,
                dbi.0,
                key.as_ptr().cast(),
                key.len(),
                val.as_ptr().cast(),
                val.len(),
                1,
            )
        };
        if rc == 0 {
            Ok(true)
        } else if unsafe { jato_mdbx_is_keyexist(rc) != 0 } {
            Ok(false)
        } else {
            Err(anyhow::Error::new(MdbxError { code: rc }).context("libmdbx put_if_absent"))
        }
    }

    /// Delete `key`. Returns `true` if removed, `false` if not found.
    pub fn del(&mut self, dbi: Dbi, key: &[u8]) -> Result<bool> {
        let rc = unsafe { jato_mdbx_del(self.raw, dbi.0, key.as_ptr().cast(), key.len()) };
        if rc == 0 {
            Ok(true)
        } else if unsafe { jato_mdbx_is_notfound(rc) != 0 } {
            Ok(false)
        } else {
            Err(anyhow::Error::new(MdbxError { code: rc }).context("libmdbx del"))
        }
    }

    pub fn entries(&self, dbi: Dbi) -> Result<u64> {
        let mut count = 0u64;
        let rc = unsafe { jato_mdbx_dbi_entries(self.raw, dbi.0, &mut count) };
        check(rc, "reading libmdbx table entries")?;
        Ok(count)
    }

    /// The room a table takes in the file, in whole pages, with what
    /// this transaction has written and removed.
    pub fn table_bytes(&self, dbi: Dbi) -> Result<u64> {
        let mut bytes = 0u64;
        let rc = unsafe { jato_mdbx_dbi_bytes(self.raw, dbi.0, &mut bytes) };
        check(rc, "reading the size of a libmdbx table")?;
        Ok(bytes)
    }

    /// Borrow index rows in a write transaction. The cursor and its
    /// results borrow the transaction, so no update or commit can
    /// invalidate them while they are in use.
    pub fn scan<'txn>(&'txn self, dbi: Dbi) -> Result<RoCursor<'txn>> {
        let mut raw: *mut RawCursor = ptr::null_mut();
        let rc = unsafe { jato_mdbx_cursor_open(self.raw, dbi.0, &mut raw) };
        check(rc, "opening libmdbx read cursor")?;
        Ok(RoCursor {
            raw,
            _marker: PhantomData,
        })
    }

    pub fn cursor<'txn>(&'txn mut self, dbi: Dbi) -> Result<RwCursor<'txn>> {
        Ok(RwCursor {
            scan: self.scan(dbi)?,
            value_limit: usize::MAX,
            _marker: PhantomData,
        })
    }

    pub fn commit(mut self) -> Result<()> {
        let raw = self.raw;
        self.raw = ptr::null_mut();
        if raw.is_null() {
            bail!("libmdbx transaction already closed");
        }
        let rc = unsafe { jato_mdbx_txn_commit(raw) };
        check(rc, "committing libmdbx transaction")
    }
}

pub struct RoCursor<'txn> {
    raw: *mut RawCursor,
    _marker: PhantomData<&'txn ()>,
}

impl Drop for RoCursor<'_> {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { jato_mdbx_cursor_close(self.raw) };
            self.raw = ptr::null_mut();
        }
    }
}

impl<'txn> RoCursor<'txn> {
    fn step(&mut self, op: c_int, seek: Option<&[u8]>) -> Result<Option<(&'txn [u8], &'txn [u8])>> {
        let mut key_ptr: *const c_void = seek.map_or(ptr::null(), |k| k.as_ptr().cast());
        let mut key_len: usize = seek.map_or(0, <[u8]>::len);
        let mut val_ptr: *const c_void = ptr::null();
        let mut val_len: usize = 0;
        let rc = unsafe {
            jato_mdbx_cursor_get(
                self.raw,
                op,
                &mut key_ptr,
                &mut key_len,
                &mut val_ptr,
                &mut val_len,
            )
        };
        if rc == 0 {
            let k = if key_len == 0 {
                &[]
            } else {
                unsafe { slice::from_raw_parts(key_ptr.cast::<u8>(), key_len) }
            };
            let v = if val_len == 0 {
                &[]
            } else {
                unsafe { slice::from_raw_parts(val_ptr.cast::<u8>(), val_len) }
            };
            Ok(Some((k, v)))
        } else if unsafe { jato_mdbx_is_notfound(rc) != 0 } {
            Ok(None)
        } else {
            Err(anyhow::Error::new(MdbxError { code: rc }).context("libmdbx cursor step"))
        }
    }

    pub fn first(&mut self) -> Result<Option<(&'txn [u8], &'txn [u8])>> {
        self.step(CUR_FIRST, None)
    }

    pub fn next(&mut self) -> Result<Option<(&'txn [u8], &'txn [u8])>> {
        self.step(CUR_NEXT, None)
    }

    #[allow(dead_code)]
    pub fn last(&mut self) -> Result<Option<(&'txn [u8], &'txn [u8])>> {
        self.step(CUR_LAST, None)
    }

    #[allow(dead_code)]
    pub fn prev(&mut self) -> Result<Option<(&'txn [u8], &'txn [u8])>> {
        self.step(CUR_PREV, None)
    }

    pub fn set_range(&mut self, key: &[u8]) -> Result<Option<(&'txn [u8], &'txn [u8])>> {
        self.step(CUR_SET_RANGE, Some(key))
    }

    /// Have the kernel read every row under `prefix` that isn't in memory,
    /// all of them at once. Reading them one after the other waits for each.
    pub fn ask_ahead(self, prefix: &[u8]) -> Result<()> {
        let rc = unsafe { jato_mdbx_ask_ahead(self.raw, prefix.as_ptr().cast(), prefix.len()) };
        check(rc, "libmdbx asking for rows")
    }
}

/// Deleting a row can invalidate references to other rows. Hold the
/// exclusive borrow for the cursor's lifetime and return only copies.
pub struct RwCursor<'txn> {
    scan: RoCursor<'txn>,
    value_limit: usize,
    _marker: PhantomData<&'txn mut ()>,
}

impl RwCursor<'_> {
    /// Limit copies to a fixed-size header when scanning only metadata.
    pub fn limit_values(mut self, bytes: usize) -> Self {
        self.value_limit = bytes;
        self
    }

    fn step(&mut self, op: c_int) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        Ok(self
            .scan
            .step(op, None)?
            .map(|(k, v)| (k.to_vec(), v[..v.len().min(self.value_limit)].to_vec())))
    }

    pub fn first(&mut self) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        self.step(CUR_FIRST)
    }

    pub fn next(&mut self) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        self.step(CUR_NEXT)
    }

    pub fn del_current(&mut self) -> Result<()> {
        let rc = unsafe { jato_mdbx_cursor_del(self.scan.raw) };
        check(rc, "libmdbx cursor delete")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn what_is_read_of_the_index_counts_as_used() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("index-v3.mdbx");
        // How the kernel was told the index is read, for each mapping of it
        // in this process.
        let advice = || {
            let maps = std::fs::read_to_string("/proc/self/smaps").unwrap();
            let mut of_index = false;
            let mut found = Vec::new();
            for line in maps.lines() {
                if line.contains('-') && line.contains(" r") {
                    of_index = line.ends_with(path.to_str().unwrap());
                } else if let Some(flags) = line.strip_prefix("VmFlags:")
                    && of_index
                {
                    found.push(flags.to_owned());
                }
            }
            found
        };
        let check = |when: &str| {
            let found = advice();
            assert!(!found.is_empty(), "{when}");
            for flags in found {
                // "rr" is MADV_RANDOM and "sr" MADV_SEQUENTIAL: Linux takes
                // neither kind of page for one that is used again.
                assert!(
                    !flags.split(' ').any(|flag| matches!(flag, "rr" | "sr")),
                    "{when}: {flags}"
                );
            }
        };
        let env = Env::open(&path, Geometry::default())?;
        check("new");
        let mut writer = env.begin_rw()?;
        let db = writer.open_or_create_db("rows")?;
        let row = vec![7; 1 << 20];
        for n in 0..64_u32 {
            writer.put(db, &n.to_be_bytes(), &row)?;
        }
        writer.commit()?;
        check("grown");
        drop(env);
        let env = Env::open(&path, Geometry::default())?;
        let ro = env.begin_ro()?;
        let db = ro.open_db("rows")?;
        assert_eq!(ro.get(db, &9_u32.to_be_bytes())?, Some(&row[..]));
        check("opened again");
        Ok(())
    }

    /// Have the kernel forget a file, and count from then on how many of its
    /// pages are in memory. None where a filesystem in memory keeps them.
    #[cfg(target_os = "linux")]
    fn forgotten(path: &Path) -> Result<Option<impl Fn() -> usize>> {
        use std::os::fd::AsRawFd;
        let file = std::fs::File::open(path)?;
        file.sync_all()?;
        let len = file.metadata()?.len() as usize;
        unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
        let there = move || {
            let mut pages = vec![0_u8; len.div_ceil(4096)];
            unsafe {
                let map = libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    file.as_raw_fd(),
                    0,
                );
                assert_ne!(map, libc::MAP_FAILED);
                assert_eq!(libc::mincore(map, len, pages.as_mut_ptr().cast()), 0);
                libc::munmap(map, len);
            }
            pages.iter().filter(|page| *page & 1 != 0).count()
        };
        let small = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } == 4096;
        Ok((small && there() <= 100).then_some(there))
    }

    /// Look at an index that is not in memory until `as_expected`. Where
    /// memory is short, a page that was asked for can be gone again before
    /// anybody looks at it. It is then read with all that lies around it,
    /// 1,024 pages on Btrfs: seen once in some 200 runs, on a busy host. A
    /// Jato that asks for no page by itself never does as expected.
    #[cfg(target_os = "linux")]
    fn forgotten_until(
        path: &Path,
        mut as_expected: impl FnMut(&dyn Fn() -> usize) -> Result<std::result::Result<(), String>>,
    ) -> Result<()> {
        let mut said = Vec::new();
        for _ in 0..5 {
            let Some(there) = forgotten(path)? else {
                return Ok(());
            };
            match as_expected(&there)? {
                Ok(()) => return Ok(()),
                Err(why) => said.push(why),
            }
        }
        panic!("{said:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn all_rows_under_a_prefix_are_asked_for_at_once() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("index-v3.mdbx");
        // Values of one page, of several and small ones beside their keys,
        // under three prefixes of 600 keys each: several leaves, and values
        // that lie one after the other in the file.
        let row = |n: u32| vec![n as u8; [100, 3000, 5000, 40_000][n as usize % 4]];
        let key = |prefix: u8, n: u32| [&[prefix; 40][..], &n.to_be_bytes()].concat();
        {
            let env = Env::open(&path, Geometry::default())?;
            let mut writer = env.begin_rw()?;
            let db = writer.open_or_create_db("rows")?;
            for prefix in [1, 2, 3] {
                for n in 0..600 {
                    writer.put(db, &key(prefix, n), &row(n))?;
                }
            }
            writer.commit()?;
            env.sync()?;
        }
        forgotten_until(&path, |there| {
            let env = Env::open(&path, Geometry::default())?;
            let ro = env.begin_ro()?;
            let db = ro.open_db("rows")?;
            let before = there();
            ro.cursor(db)?.ask_ahead(&[2; 40])?;
            // 150 values each of 3,000 and 5,000 bytes in one page and in
            // two, or beside their keys, and 150 of ten or eleven pages.
            let wanted = 150 * 10;
            let more = || there().saturating_sub(before);
            for _ in 0..200 {
                if more() >= wanted {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            let read = more();
            // Nothing is missing, and nothing more is read for it.
            let mut cursor = ro.cursor(db)?;
            let mut item = cursor.set_range(&[2; 40])?;
            for n in 0..600 {
                let (k, v) = item.unwrap();
                assert_eq!((k, v), (&key(2, n)[..], &row(n)[..]));
                item = cursor.next()?;
            }
            let then = more();
            // Prefixes with no rows, before, between and behind the others.
            for prefix in [&[0_u8][..], &[2, 3], &[9; 40], &[]] {
                ro.cursor(db)?.ask_ahead(prefix)?;
            }
            Ok(
                if (wanted..wanted + 1200).contains(&read) && then <= read + 40 {
                    Ok(())
                } else {
                    Err(format!("{read} pages, then {then}"))
                },
            )
        })
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_index_that_is_not_in_memory_is_read_by_the_page() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("index-v3.mdbx");
        const ROWS: u32 = 200_000;
        let key = |n: u32| *blake3::hash(&n.to_be_bytes()).as_bytes();
        let large = vec![7; 1 << 20];
        {
            let env = Env::open(&path, Geometry::default())?;
            let mut writer = env.begin_rw()?;
            let db = writer.open_or_create_db("rows")?;
            for n in 0..ROWS {
                writer.put(db, &key(n), &[7; 400])?;
            }
            writer.put(db, b"large", &large)?;
            writer.commit()?;
            env.sync()?;
        }
        forgotten_until(&path, |there| {
            let env = Env::open(&path, Geometry::default())?;
            let ro = env.begin_ro()?;
            let db = ro.open_db("rows")?;
            let before = there();
            for n in 0..16 {
                assert_eq!(ro.get(db, &key(n * 12_345))?, Some(&[7; 400][..]));
            }
            // A leaf for each, and the few branches above them. With what
            // lies around them it would be 32 pages a time on ext4 and
            // 1,024 on Btrfs.
            let rows = there().saturating_sub(before);
            // A large value comes whole, and with nothing around it.
            let before = there();
            assert_eq!(ro.get(db, b"large")?, Some(&large[..]));
            let value = there().saturating_sub(before);
            Ok(
                if (16..100).contains(&rows) && (256..356).contains(&value) {
                    Ok(())
                } else {
                    Err(format!("{rows} pages for 16 rows, {value} for 1 MB"))
                },
            )
        })
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn equal_pids_can_hold_independent_snapshots_across_namespaces() -> Result<()> {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::process::{Command, Stdio};

        if std::env::var_os("JATO_TEST_PID_NAMESPACES").as_deref()
            != Some(std::ffi::OsStr::new("1"))
        {
            return Ok(());
        }
        if let Some(path) = std::env::var_os("JATO_TEST_SNAPSHOT") {
            assert_eq!(std::process::id(), 1);
            let env = Env::open(Path::new(&path), Geometry::default())?;
            let ro = env.begin_ro()?;
            let db = ro.open_db("snapshots")?;
            assert_eq!(ro.get(db, b"key")?, Some(&b"old"[..]));
            println!("snapshot open");
            std::io::stdout().flush()?;
            let mut action = [0];
            std::io::stdin().read_exact(&mut action)?;
            if action[0] == b'x' {
                // SAFETY: exit this test subprocess without cleaning its reader.
                unsafe { libc::_exit(0) }
            }
            assert_eq!(ro.get(db, b"key")?, Some(&b"old"[..]));
            drop(ro);
            assert_eq!(env.begin_ro()?.get(db, b"key")?, Some(&b"new"[..]));
            return Ok(());
        }

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("index-v3.mdbx");
        let env = Env::open(&path, Geometry::default())?;
        let mut writer = env.begin_rw()?;
        let db = writer.open_or_create_db("snapshots")?;
        writer.put(db, b"key", b"old")?;
        writer.commit()?;
        let launch = || -> Result<_> {
            let mut child = Command::new("unshare")
                .args([
                    "--user",
                    "--map-current-user",
                    "--pid",
                    "--fork",
                    "--mount-proc",
                ])
                .arg(std::env::current_exe()?)
                .args([
                    "--exact",
                    "mdbx::tests::equal_pids_can_hold_independent_snapshots_across_namespaces",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env("JATO_TEST_SNAPSHOT", &path)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()?;
            let mut out = BufReader::new(child.stdout.take().unwrap());
            let mut line = String::new();
            while !line.ends_with("snapshot open\n") {
                line.clear();
                if out.read_line(&mut line)? == 0 {
                    anyhow::bail!("snapshot client exited early: {}", child.wait()?);
                }
            }
            child.stdout = Some(out.into_inner());
            Ok(child)
        };
        let mut first = launch()?;
        let mut second = launch()?;
        // A replacement PID 1 can take the abandoned lock byte before
        // any surviving client has done a dead-reader check.
        first.stdin.take().unwrap().write_all(b"x")?;
        assert!(first.wait()?.success());
        let mut replacement = launch()?;
        let mut writer = env.begin_rw()?;
        writer.put(db, b"key", b"new")?;
        writer.commit()?;
        assert_eq!(env.reader_check(), 0);
        replacement.stdin.take().unwrap().write_all(b"x")?;
        assert!(replacement.wait()?.success());
        assert_eq!(env.reader_check(), 1);
        second.stdin.take().unwrap().write_all(b"r")?;
        assert!(second.wait_with_output()?.status.success());
        assert_eq!(env.reader_check(), 0);
        Ok(())
    }

    #[test]
    fn a_handle_that_gave_up_is_no_damage_to_the_index() {
        const MDBX_CORRUPTED: i32 = -30796;
        const MDBX_PANIC: i32 = -30795;
        let gave_up = MdbxError { code: MDBX_PANIC };
        assert!(gave_up.is_unusable_handle() && !gave_up.is_corrupted());
        let no_mutex = MdbxError { code: libc::EINVAL };
        assert!(no_mutex.is_unusable_handle() && !no_mutex.is_corrupted());
        let damaged = MdbxError {
            code: MDBX_CORRUPTED,
        };
        assert!(damaged.is_corrupted() && !damaged.is_unusable_handle());
    }

    /// Processes that open one index at the same moment, where nobody
    /// had it open, look, close it, open it again, write a record and go:
    /// as the compilers Cargo starts together do under a Cargo that only
    /// starts Jato's wrapper, each of which asks what is known of its
    /// compiler before it looks its command up. A second wave starts as
    /// the first ends. Every record has to be there for whoever looks
    /// next, and none of an earlier round may be gone.
    #[cfg(target_os = "linux")]
    #[test]
    fn records_of_processes_that_open_together_are_all_kept() {
        use std::io::Write;
        use std::process::Command;

        const CHILD: &str = "JATO_TEST_OPEN_TOGETHER";
        const WAVE: usize = 4;
        // What a child found wrong: a record of an earlier round that is
        // not there (3), or an index that could not be used at all (5).
        const GONE: i32 = 3;
        const UNUSABLE: i32 = 5;
        if let Some(spec) = std::env::var_os(CHILD) {
            let spec = spec.into_string().unwrap();
            let mut parts = spec.split('\n');
            let path = Path::new(parts.next().unwrap());
            let go = Path::new(parts.next().unwrap());
            let key = parts.next().unwrap();
            let pause: u64 = parts.next().unwrap().parse().unwrap();
            let round: usize = parts.next().unwrap().parse().unwrap();
            // A child whose parent is gone must not wait for ever.
            let waiting = std::time::Instant::now();
            while !go.exists() {
                if waiting.elapsed() > std::time::Duration::from_secs(20) {
                    std::process::exit(4);
                }
                std::hint::spin_loop();
            }
            // Said where the parent's own output goes: the test's output
            // is not shown for a child.
            let said = |code: i32, step: &str, what: &dyn std::fmt::Display| -> ! {
                let _ = writeln!(std::io::stderr(), "child {key}: {step}: {what:#}");
                std::process::exit(code);
            };
            let earlier = |ro: &RoTxn<'_>, step: &str| {
                let Ok(dbi) = ro.open_db("t") else {
                    if round > 0 {
                        said(GONE, step, &"the table is not there");
                    }
                    return;
                };
                for back in 1..=round.min(3) {
                    for i in 0..2 * WAVE {
                        let was = format!("{}-{i}", round - back);
                        match ro.exists(dbi, was.as_bytes()) {
                            Ok(true) => {}
                            Ok(false) => said(GONE, step, &format!("{was} is gone")),
                            Err(e) => said(UNUSABLE, step, &e),
                        }
                    }
                }
            };
            {
                let env = Env::open(path, Geometry::default())
                    .unwrap_or_else(|e| said(UNUSABLE, "open", &e));
                let ro = env
                    .begin_ro()
                    .unwrap_or_else(|e| said(UNUSABLE, "read", &e));
                earlier(&ro, "first look");
            }
            std::thread::sleep(std::time::Duration::from_micros(pause / 3));
            let env = Env::open(path, Geometry::default())
                .unwrap_or_else(|e| said(UNUSABLE, "open again", &e));
            {
                let ro = env
                    .begin_ro()
                    .unwrap_or_else(|e| said(UNUSABLE, "read again", &e));
                earlier(&ro, "second look");
            }
            std::thread::sleep(std::time::Duration::from_micros(pause));
            for part in ["", "+"] {
                let mut rw = env
                    .begin_rw()
                    .unwrap_or_else(|e| said(UNUSABLE, "write", &e));
                let dbi = rw
                    .open_or_create_db("t")
                    .unwrap_or_else(|e| said(UNUSABLE, "table", &e));
                rw.put(dbi, format!("{key}{part}").as_bytes(), b"made")
                    .unwrap_or_else(|e| said(UNUSABLE, "put", &e));
                rw.commit().unwrap_or_else(|e| said(UNUSABLE, "commit", &e));
            }
            return;
        }
        let rounds: usize = std::env::var("JATO_TEST_OPEN_ROUNDS")
            .ok()
            .and_then(|n| n.parse().ok())
            .unwrap_or(20);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index-v3.mdbx");
        let mut unusable = 0;
        for round in 0..rounds {
            let wave = |second: usize| -> (std::path::PathBuf, Vec<std::process::Child>) {
                let go = dir.path().join(format!("go-{round}-{second}"));
                let children = (0..WAVE)
                    .map(|i| {
                        let i = i + second * WAVE;
                        let spec = format!(
                            "{}\n{}\n{round}-{i}\n{}\n{round}",
                            path.display(),
                            go.display(),
                            (round * 7 + i * 13) % 5 * 700
                        );
                        Command::new(std::env::current_exe().unwrap())
                            .args([
                                "--exact",
                                "mdbx::tests::records_of_processes_that_open_together_are_all_kept",
                            ])
                            .env(CHILD, spec)
                            .stdout(std::process::Stdio::null())
                            .spawn()
                            .unwrap()
                    })
                    .collect();
                (go, children)
            };
            let (first_go, first) = wave(0);
            let (second_go, second) = wave(1);
            std::thread::sleep(std::time::Duration::from_millis(3));
            fs::write(&first_go, "").unwrap();
            // The second wave starts while the first one is ending.
            std::thread::sleep(std::time::Duration::from_micros(
                1500 + (round as u64 * 311) % 3000,
            ));
            fs::write(&second_go, "").unwrap();
            let mut failed = false;
            for mut child in first.into_iter().chain(second) {
                match child.wait().unwrap().code() {
                    Some(0) => {}
                    Some(UNUSABLE) => failed = true,
                    status => panic!("round {round}: a child ended with {status:?}"),
                }
            }
            let _ = fs::remove_file(first_go);
            let _ = fs::remove_file(second_go);
            let env = Env::open(&path, Geometry::default()).unwrap();
            if failed {
                // What a child could not write, nobody misses.
                unusable += 1;
                let mut rw = env.begin_rw().unwrap();
                let dbi = rw.open_or_create_db("t").unwrap();
                for i in 0..2 * WAVE {
                    for part in ["", "+"] {
                        rw.put(dbi, format!("{round}-{i}{part}").as_bytes(), b"made")
                            .unwrap();
                    }
                }
                rw.commit().unwrap();
            }
            let ro = env.begin_ro().unwrap();
            let dbi = ro.open_db("t").unwrap();
            for back in 0..=round.min(40) {
                for i in 0..2 * WAVE {
                    for part in ["", "+"] {
                        let was = format!("{}-{i}{part}", round - back);
                        assert!(
                            ro.exists(dbi, was.as_bytes()).unwrap(),
                            "after round {round}, {was} is gone"
                        );
                    }
                }
            }
            // Commits that are never made steady keep every page they
            // retire: the file would grow by the round.
            if round % 50 == 49 {
                drop(ro);
                env.sync().unwrap();
            }
        }
        assert_eq!(
            unusable, 0,
            "rounds in which a process could not use the index"
        );
    }

    /// The last process to close an index unmaps it after it has given up
    /// its locks, and that takes as long as the index is large. Whoever
    /// opens the index meanwhile is let in, two at once as well: the data
    /// file used to be locked until it was unmapped, and two that had met
    /// on the lock file were told that it was "temporarily unavailable". A
    /// process of an earlier Jato still closes that way, and is waited for.
    #[cfg(target_os = "linux")]
    #[test]
    fn two_can_open_an_index_that_its_last_user_is_still_unmapping() {
        use std::io::{Read, Write};
        use std::os::fd::{AsFd, OwnedFd};
        use std::os::unix::net::UnixStream;
        use std::process::{Command, Stdio};
        use std::time::Duration;

        const CHILD: &str = "JATO_TEST_OPENS_WHILE_UNMAPPED";

        // Each child has one socket to the parent on stdin. No Rust
        // panic may cross the native close that calls this function.
        extern "C" fn pause() {
            let exchange = || -> std::io::Result<()> {
                let mut socket = UnixStream::from(std::io::stdin().as_fd().try_clone_to_owned()?);
                socket.write_all(b"!")?;
                socket.read_exact(&mut [0])
            };
            if let Err(error) = exchange() {
                eprintln!("waiting for the other index users: {error}");
                std::process::exit(5);
            }
        }

        if let Ok(role) = std::env::var(CHILD) {
            let path = std::env::current_dir().unwrap().join("index-v3.mdbx");
            if let Some(how) = role.strip_prefix("closes") {
                close_as_an_earlier_jato(how == "-as-before");
                let env = Env::open(&path, Geometry::default()).unwrap();
                let mut rw = env.begin_rw().unwrap();
                let dbi = rw.open_or_create_db("t").unwrap();
                rw.put(dbi, b"kept", b"yes").unwrap();
                rw.commit().unwrap();
                unsafe { jato_mdbx_test_linger(pause) };
                drop(env);
                return;
            }

            let retry = role == "retry";
            if retry {
                // libmdbx closes its failed first attempt before returning
                // EAGAIN. Wait there for the earlier user to unmap.
                unsafe { jato_mdbx_test_linger(pause) };
            }
            let env = Env::open(&path, Geometry::default()).unwrap();
            let ro = env.begin_ro().unwrap();
            let dbi = ro.open_db("t").unwrap();
            assert_eq!(ro.get(dbi, b"kept").unwrap(), Some(b"yes".as_slice()));
            assert_eq!(opened_again() > 0, retry);
            if !retry {
                // Both readers must be in while the mapping still exists.
                pause();
            }
            return;
        }

        for earlier in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let dir = temp.path();
            let start = |role: &str| {
                let (socket, peer) = UnixStream::pair().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(30)))
                    .unwrap();
                let child = Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "mdbx::tests::two_can_open_an_index_that_its_last_user_is_still_unmapping",
                    ])
                    .current_dir(dir)
                    .env(CHILD, role)
                    .stdin(Stdio::from(OwnedFd::from(peer)))
                    .stdout(Stdio::null())
                    .spawn()
                    .unwrap();
                (child, socket)
            };
            let (mut last, mut closing) = start(if earlier {
                "closes-as-before"
            } else {
                "closes"
            });
            closing.read_exact(&mut [0]).unwrap();
            // Keep the first lock byte shared as it is when two openers
            // meet, even when the scheduler runs them one at a time.
            let lock = fs::File::open(dir.join("index-v3.mdbx-lck")).unwrap();
            crate::ofd_lock::fcntl_ofd_type(&lock, libc::F_OFD_SETLK, libc::F_RDLCK as _, 0)
                .unwrap();
            let mut readers = [(); 2].map(|()| start(if earlier { "retry" } else { "read" }));
            for (_, socket) in &mut readers {
                socket.read_exact(&mut [0]).unwrap();
            }
            drop(lock);
            closing.write_all(b"!").unwrap();
            assert!(last.wait().unwrap().success());
            for (mut reader, mut socket) in readers {
                socket.write_all(b"!").unwrap();
                assert!(
                    reader.wait().unwrap().success(),
                    "closed as before: {earlier}"
                );
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_closing_index_is_still_in_use_until_native_close_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index-v3.mdbx");
        let env = Env::open(&path, Geometry::default()).unwrap();
        // Reproduce the exact gap between the last strong reference
        // going away and EnvInner::drop closing the native environment.
        let pending = match Arc::try_unwrap(env.inner) {
            Ok(inner) => inner,
            Err(_) => panic!("unexpected index user"),
        };
        let err = Env::open_idle(&path)
            .err()
            .expect("scratch cleanup raced a closing environment");
        assert_eq!(err.to_string(), "cache is in use");
        drop(pending);
        drop(Env::open_idle(&path).unwrap());
    }

    #[test]
    fn a_failed_open_releases_its_reservation_and_concurrent_callers_share_the_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index-v3.mdbx");
        let obstruction = dir.path().join("index-v3.mdbx-lck");
        fs::create_dir(&obstruction).unwrap();
        assert!(Env::open(&path, Geometry::default()).is_err());
        fs::remove_dir(obstruction).unwrap();
        let start = std::sync::Barrier::new(8);
        let environments = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        Env::open(&path, Geometry::default()).unwrap()
                    })
                })
                .collect();
            crate::parallel::join_all(workers).unwrap()
        });
        assert!(
            environments
                .iter()
                .all(|env| Arc::ptr_eq(&env.inner, &environments[0].inner))
        );
        drop(environments);
        #[cfg(target_os = "linux")]
        drop(Env::open_idle(&path).unwrap());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_slow_open_reserves_only_its_own_cache() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opening.mdbx");
        let meta = dir.path().metadata().unwrap();
        let key = (
            crate::own_tree::directory_id(&meta),
            "opening.mdbx".to_owned(),
        );
        assert!(registry().acquire(&key, false).unwrap().is_none());
        assert!(Env::open_idle(&path).is_err());
        let other = Env::open(&dir.path().join("other.mdbx"), Geometry::default()).unwrap();
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| Env::open(&path, Geometry::default()).unwrap());
            registry().release(&key);
            let opened = waiter.join().unwrap();
            assert!(!other.same_index(&opened));
            assert!(opened.same_index(&Env::open(&path, Geometry::default()).unwrap()));
        });
    }

    #[test]
    fn env_deduplicates_per_process_supports_cursors_and_auto_shrinks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index-v3.mdbx");
        let geo = Geometry {
            size_lower: 1 << 20,
            size_now: 1 << 20,
            size_upper: 256 << 20,
            growth_step: 1 << 20,
            shrink_threshold: 2 << 20,
            max_dbs: 16,
            max_readers: 64,
        };
        let env1 = Env::open(&path, geo).unwrap();
        let env2 = Env::open(&path, geo).unwrap();
        let v0 = env1.recent_txnid();

        let dbi = {
            let mut rw = env1.begin_rw().unwrap();
            let dbi = rw.open_or_create_db("kv").unwrap();
            assert!(rw.put_if_absent(dbi, b"k1", b"v1").unwrap());
            assert!(!rw.put_if_absent(dbi, b"k1", b"v2").unwrap());
            rw.put(dbi, b"k2", b"v2").unwrap();
            rw.commit().unwrap();
            dbi
        };
        assert!(env2.recent_txnid() > v0);

        {
            let ro = env2.begin_ro().unwrap();
            assert_eq!(ro.get(dbi, b"k1").unwrap(), Some(&b"v1"[..]));
            assert_eq!(ro.get(dbi, b"k2").unwrap(), Some(&b"v2"[..]));
            assert_eq!(ro.get(dbi, b"missing").unwrap(), None);
            assert_eq!(ro.entries(dbi).unwrap(), 2);

            let mut cur = ro.cursor(dbi).unwrap();
            let mut pairs = Vec::new();
            let mut item = cur.first().unwrap();
            while let Some((k, v)) = item {
                pairs.push((k.to_vec(), v.to_vec()));
                item = cur.next().unwrap();
            }
            assert_eq!(
                pairs,
                vec![
                    (b"k1".to_vec(), b"v1".to_vec()),
                    (b"k2".to_vec(), b"v2".to_vec())
                ]
            );
        }

        // Grow the DB with ~8 MiB of values, then run 5 full rounds of
        // delete-old + insert-new (40 MiB total churn) and verify libmdbx
        // recycles freed pages continuously with zero unbounded file growth
        // and zero VACUUM.
        let payload = vec![0x5au8; 64 * 1024];
        {
            let mut rw = env1.begin_rw().unwrap();
            for i in 0..128u32 {
                rw.put(dbi, &i.to_be_bytes(), &payload).unwrap();
            }
            rw.commit().unwrap();
        }
        env1.sync().unwrap();
        let baseline = env1.info().unwrap().file_size;
        assert!(
            baseline >= 8 << 20,
            "expected grown file >= 8 MiB, got {baseline}"
        );

        for round in 0..5u32 {
            {
                let mut rw = env1.begin_rw().unwrap();
                for i in 0..128u32 {
                    let oldk = round * 128 + i;
                    assert!(rw.del(dbi, &oldk.to_be_bytes()).unwrap());
                }
                rw.commit().unwrap();
            }
            env1.sync().unwrap();
            {
                let mut rw = env1.begin_rw().unwrap();
                for i in 0..128u32 {
                    let newk = (round + 1) * 128 + i;
                    rw.put(dbi, &newk.to_be_bytes(), &payload).unwrap();
                }
                rw.commit().unwrap();
            }
            env1.sync().unwrap();
        }
        let after_churn = env1.info().unwrap().file_size;
        assert!(
            after_churn <= baseline + (2 << 20),
            "expected libmdbx to recycle freed pages without growing across 40 MiB churn (baseline={baseline}, after_churn={after_churn})"
        );
    }

    #[test]
    fn concurrent_write_transactions_and_sync_never_abort_under_nostickythreads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index-v3.mdbx");
        let geo = Geometry {
            size_lower: 1 << 20,
            size_now: 2 << 20,
            size_upper: 128 << 20,
            growth_step: 1 << 20,
            shrink_threshold: 4 << 20,
            max_dbs: 16,
            max_readers: 128,
        };
        let env = Env::open(&path, geo).unwrap();
        let dbi = {
            let mut rw = env.begin_rw().unwrap();
            let dbi = rw.open_or_create_db("stress").unwrap();
            rw.commit().unwrap();
            dbi
        };
        // Regression test for `dxb_sync_locked: Assertion 'legal4overwrite' failed`:
        // Under MDBX_NOSTICKYTHREADS, libmdbx's env_owned_wrtxn() checks
        // `basal_txn->owner != 0` without thread identity, so Env::sync() MUST
        // serialize on `write_mu` alongside begin_rw()/commit().
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|outer| {
            for _ in 0..4 {
                let env = env.clone();
                let done = &done;
                outer.spawn(move || {
                    while !done.load(std::sync::atomic::Ordering::Acquire) {
                        let _ = env.reader_check();
                        env.sync().unwrap();
                    }
                });
            }
            std::thread::scope(|writers| {
                for t in 0..8u32 {
                    let env = env.clone();
                    writers.spawn(move || {
                        let payload = vec![(t as u8).wrapping_add(7); 4096];
                        for i in 0..200u32 {
                            let key = ((t as u64) << 32) | (i as u64);
                            let mut rw = env.begin_rw().unwrap();
                            rw.put(dbi, &key.to_be_bytes(), &payload).unwrap();
                            if i >= 32 {
                                let old = ((t as u64) << 32) | ((i - 32) as u64);
                                let _ = rw.del(dbi, &old.to_be_bytes()).unwrap();
                            }
                            rw.commit().unwrap();
                        }
                    });
                }
            });
            done.store(true, std::sync::atomic::Ordering::Release);
        });
        let ro = env.begin_ro().unwrap();
        assert_eq!(ro.entries(dbi).unwrap(), 8 * 32);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_idle_index_reopens_after_the_next_writer_dies() {
        const CHILD: &str = "JATO_TEST_EXIT_DURING_WRITE";
        if let Some(path) = std::env::var_os(CHILD) {
            let env = Env::open(Path::new(&path), Geometry::default()).unwrap();
            let mut rw = env.begin_rw().unwrap();
            let db = rw.open_or_create_db("kv").unwrap();
            rw.put(db, b"key", b"uncommitted").unwrap();
            // Leave both the transaction and the IPC region in use.
            std::process::exit(77);
        }

        for pending in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("index-v3.mdbx");
            let lock = tmp.path().join("index-v3.mdbx-lck");
            let open = || Env::open(&path, Geometry::default()).unwrap();
            let check = || {
                let env = open();
                let ro = env.begin_ro().unwrap();
                let db = ro.open_db("kv").unwrap();
                assert_eq!(ro.get(db, b"key").unwrap(), Some(&b"committed"[..]));
            };
            {
                let env = open();
                let mut rw = env.begin_rw().unwrap();
                let db = rw.open_or_create_db("kv").unwrap();
                rw.put(db, b"key", b"earlier").unwrap();
                rw.commit().unwrap();
                env.sync().unwrap();
                let mut rw = env.begin_rw().unwrap();
                rw.put(db, b"key", b"committed").unwrap();
                rw.commit().unwrap();
                if !pending {
                    env.sync().unwrap();
                }
            }
            // Steady closes truncate the lock file. Read-only hits on a
            // pending commit must leave both the file and the commit intact.
            for _ in 0..2 {
                assert_eq!(lock.metadata().unwrap().len() > 0, pending);
                check();
            }
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "mdbx::tests::an_idle_index_reopens_after_the_next_writer_dies",
                ])
                .env(CHILD, &path)
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(77));
            assert!(lock.metadata().unwrap().len() > 0);
            check();
            check();
            open().sync().unwrap();
            assert_eq!(lock.metadata().unwrap().len(), 0);
            check();
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn scratch_cleanup_respects_an_index_user_without_a_scratch_lease() {
        use std::io::{BufRead, BufReader, Read};
        use std::process::{Command, Stdio};

        const CHILD: &str = "JATO_TEST_ACTIVE_SCRATCH_INDEX";
        if let Some(path) = std::env::var_os(CHILD) {
            let _env = Env::open(Path::new(&path), Geometry::default()).unwrap();
            println!("scratch index is open");
            std::io::stdin().read_to_end(&mut Vec::new()).unwrap();
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("index-v3.mdbx");
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "mdbx::tests::scratch_cleanup_respects_an_index_user_without_a_scratch_lease",
                "--nocapture",
            ])
            .env(CHILD, &path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        assert!(
            stdout
                .by_ref()
                .lines()
                .map_while(Result::ok)
                .any(|line| line.contains("scratch index is open"))
        );
        assert!(Env::open_idle(&path).is_err());
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
        assert!(Env::open_idle(&path).is_ok());
    }

    /// One index is shared by processes in different PID namespaces: agents
    /// in sandboxes of their own, containers with one cache between them.
    /// The mutexes in its lock file must not go by thread ids, which mean
    /// something in their owner's namespace only. With priority inheritance a
    /// reader that waited for another namespace's reader ended in glibc's
    /// "assertion failed: e != ESRCH || !robust", or in
    /// "lck_rdt_unlock() failed: err 1" (third_party/libmdbx/jato_mdbx.c).
    ///
    /// The test runs itself again, twice, each in a PID namespace of its own,
    /// and has both read and write one index at the same time.
    #[cfg(target_os = "linux")]
    #[test]
    fn two_pid_namespaces_read_and_write_one_index() {
        use std::os::unix::process::{CommandExt, ExitStatusExt};
        use std::path::PathBuf;
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        const STAGE: &str = "JATO_TEST_PIDNS_STAGE";
        const DIR: &str = "JATO_TEST_PIDNS_DIR";
        const SKIP: &str = "JATO_TEST_PIDNS_SKIP";

        fn geo() -> Geometry {
            Geometry {
                size_lower: 1 << 20,
                size_now: 2 << 20,
                size_upper: 128 << 20,
                growth_step: 1 << 20,
                shrink_threshold: 4 << 20,
                max_dbs: 16,
                max_readers: 128,
            }
        }

        /// This test alone, in a process of its own, at a later stage.
        fn again(stage: &str) -> Command {
            let module = module_path!();
            let module = module.split_once("::").map_or(module, |(_, rest)| rest);
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .arg("--exact")
                .arg(format!(
                    "{module}::two_pid_namespaces_read_and_write_one_index"
                ))
                .args(["--nocapture", "--test-threads=1"])
                .env(STAGE, stage);
            command
        }

        fn os_error<T>() -> std::io::Result<T> {
            Err(std::io::Error::last_os_error())
        }

        /// Between fork and exec (system calls only, nothing allocated): what
        /// is executed is process 1 of a PID namespace of its own. The user is
        /// who it was, as a sandbox has it. A process that has asked for a new
        /// namespace starts no thread any more, so the test cannot be run in
        /// it: it only waits for process 1 and ends as that ended.
        fn in_its_own_namespace() -> impl FnMut() -> std::io::Result<()> + Send + Sync + 'static {
            let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
            let files = [
                (c"/proc/self/setgroups", b"deny".to_vec()),
                (c"/proc/self/uid_map", format!("{uid} {uid} 1").into_bytes()),
                (c"/proc/self/gid_map", format!("{gid} {gid} 1").into_bytes()),
            ];
            move || unsafe {
                if libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWPID) != 0 {
                    return os_error();
                }
                for (name, text) in &files {
                    let fd = libc::open(name.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
                    if fd < 0 {
                        return os_error();
                    }
                    let written = libc::write(fd, text.as_ptr().cast(), text.len());
                    let failed = os_error::<()>();
                    libc::close(fd);
                    if written != text.len() as isize {
                        return failed;
                    }
                }
                // Each ends with the process that started it, and so with the
                // test. (Set only now: a change of capabilities clears it.)
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return os_error();
                }
                match libc::fork() {
                    -1 => os_error(),
                    0 if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 => os_error(),
                    0 => Ok(()),
                    first => {
                        // Nothing stays open here, least of all the pipe on
                        // which `Command` hears of an exec that failed.
                        libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 0u32);
                        let mut status = 0;
                        while libc::waitpid(first, &mut status, 0) == -1
                            && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
                        {
                        }
                        libc::_exit(if libc::WIFEXITED(status) {
                            libc::WEXITSTATUS(status)
                        } else {
                            128 + libc::WTERMSIG(status)
                        })
                    }
                }
            }
        }

        fn worker() {
            let dir = PathBuf::from(std::env::var_os(DIR).unwrap());
            let skip = std::env::var(SKIP).unwrap();
            let env = Env::open(&dir.join("index-v3.mdbx"), geo()).unwrap();
            let dbi = env.begin_ro().unwrap().open_db("kv").unwrap();
            let namespace = fs::read_link("/proc/self/ns/pid").unwrap();
            fs::write(
                dir.join(format!("ready-{skip}")),
                format!("{} {}", std::process::id(), namespace.display()),
            )
            .unwrap();
            while !dir.join("go").exists() {
                std::thread::sleep(Duration::from_millis(2));
            }
            let until = Instant::now() + Duration::from_millis(1500);
            let (reads, writes) = std::thread::scope(|scope| {
                let readers: Vec<_> = (0..3)
                    .map(|_| {
                        scope.spawn(|| {
                            let mut reads = 0u64;
                            while Instant::now() < until {
                                let ro = env.begin_ro().unwrap();
                                assert_eq!(ro.get(dbi, b"k").unwrap(), Some(&b"v"[..]));
                                reads += 1;
                            }
                            reads
                        })
                    })
                    .collect();
                let mut writes = 0u64;
                while Instant::now() < until {
                    let mut rw = env.begin_rw().unwrap();
                    writes += 1;
                    rw.put(dbi, skip.as_bytes(), &writes.to_le_bytes()).unwrap();
                    rw.commit().unwrap();
                    // As the index does it: pages a commit gave up are only
                    // used again after a sync.
                    if writes.is_multiple_of(64) {
                        env.sync().unwrap();
                    }
                }
                let reads: u64 = readers.into_iter().map(|r| r.join().unwrap()).sum();
                (reads, writes)
            });
            eprintln!("worker {skip}: {reads} reads, {writes} writes");
            assert!(reads > 0 && writes > 0);
        }

        match std::env::var(STAGE).as_deref() {
            // Process 1 of the new namespace. It uses up as many process ids
            // as it is told to, so that the two workers' ids differ.
            Ok("first") => {
                let skip: u32 = std::env::var(SKIP).unwrap().parse().unwrap();
                for _ in 0..skip {
                    assert!(again("nothing").status().unwrap().success());
                }
                let status = again("worker").status().unwrap();
                if let Some(signal) = status.signal() {
                    eprintln!("the worker was ended by signal {signal}");
                }
                std::process::exit(status.code().unwrap_or(103));
            }
            Ok("nothing") => return,
            Ok("worker") => return worker(),
            _ => {}
        }

        let mut probe = again("nothing");
        probe.stdout(Stdio::null()).stderr(Stdio::null());
        unsafe { probe.pre_exec(in_its_own_namespace()) };
        match probe.status() {
            Ok(status) if status.success() => {}
            other => {
                eprintln!(
                    "two_pid_namespaces_read_and_write_one_index was not run: this process may not make a PID namespace of its own ({other:?})"
                );
                return;
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index-v3.mdbx");
        {
            let env = Env::open(&path, geo()).unwrap();
            let mut rw = env.begin_rw().unwrap();
            let dbi = rw.open_or_create_db("kv").unwrap();
            rw.put(dbi, b"k", b"v").unwrap();
            rw.commit().unwrap();
        }
        let skips = ["0", "16"];
        let mut children: Vec<_> = skips
            .iter()
            .map(|skip| {
                let mut command = again("first");
                command.env(DIR, dir.path()).env(SKIP, skip);
                unsafe { command.pre_exec(in_its_own_namespace()) };
                command.spawn().unwrap()
            })
            .collect();
        let deadline = Instant::now() + Duration::from_secs(120);
        let mut ended = [None, None];
        let mut started = false;
        while ended.iter().any(Option::is_none) {
            if !started
                && skips
                    .iter()
                    .all(|skip| dir.path().join(format!("ready-{skip}")).exists())
            {
                fs::write(dir.path().join("go"), b"").unwrap();
                started = true;
            }
            for (child, ended) in children.iter_mut().zip(&mut ended) {
                if ended.is_none() {
                    *ended = child.try_wait().unwrap();
                }
            }
            if Instant::now() > deadline {
                for child in &mut children {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                panic!("the workers did not end: {ended:?}");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        for (skip, status) in skips.iter().zip(ended) {
            assert!(status.unwrap().success(), "worker {skip}: {status:?}");
        }

        // Each worker was in a namespace of its own, under a process id of its
        // own: the same process id in two namespaces is another matter
        // (TODO.md).
        let said: Vec<Vec<String>> = skips
            .iter()
            .map(|skip| {
                fs::read_to_string(dir.path().join(format!("ready-{skip}")))
                    .unwrap()
                    .split(' ')
                    .map(str::to_owned)
                    .collect()
            })
            .collect();
        let here = fs::read_link("/proc/self/ns/pid").unwrap();
        assert_ne!(said[0][0], said[1][0], "process ids");
        assert_ne!(said[0][1], said[1][1], "namespaces");
        for worker in &said {
            assert_ne!(worker[1], here.display().to_string());
        }

        let env = Env::open(&path, geo()).unwrap();
        let ro = env.begin_ro().unwrap();
        let dbi = ro.open_db("kv").unwrap();
        assert_eq!(ro.entries(dbi).unwrap(), 3);
        for skip in skips {
            assert!(ro.get(dbi, skip.as_bytes()).unwrap().is_some());
        }
    }
}
