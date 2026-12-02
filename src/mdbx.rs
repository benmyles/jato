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
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::ptr;
use std::slice;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};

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
    fn jato_mdbx_dbi_entries(txn: *const RawTxn, dbi: u32, out_entries: *mut u64) -> c_int;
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

type EnvRegistryKey = (u64, u64, String);

fn registry() -> &'static Mutex<HashMap<EnvRegistryKey, Weak<EnvInner>>> {
    static REG: OnceLock<Mutex<HashMap<EnvRegistryKey, Weak<EnvInner>>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(HashMap::new()))
}

struct EnvInner {
    raw: *mut RawEnv,
    reg_key: EnvRegistryKey,
    write_mu: Mutex<()>,
}

// `MDBX_env` opened with `MDBX_NOSTICKYTHREADS` is safe to share across threads;
// write transactions are additionally serialized by `write_mu`.
unsafe impl Send for EnvInner {}
unsafe impl Sync for EnvInner {}

impl Drop for EnvInner {
    fn drop(&mut self) {
        if let Ok(mut reg) = registry().lock()
            && reg
                .get(&self.reg_key)
                .is_some_and(|w| w.strong_count() == 0)
        {
            reg.remove(&self.reg_key);
        }
        unsafe {
            let _ = jato_mdbx_close(self.raw);
        }
    }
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
    /// Open or reuse the process-wide `libmdbx` environment at `path` (single-file
    /// `MDBX_NOSUBDIR` layout, so `path` is e.g. `<cache>/index-v3.mdbx`).
    pub fn open(path: &Path, geo: Geometry) -> Result<Self> {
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
        let reg_key = (pmeta.dev(), pmeta.ino(), fname);

        let mut reg = registry().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = reg.get(&reg_key).and_then(Weak::upgrade) {
            return Ok(Self { inner: existing });
        }

        let c_path = CString::new(path.as_os_str().as_bytes())
            .context("mdbx path contains interior NUL byte")?;
        let mut raw: *mut RawEnv = ptr::null_mut();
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
                &mut raw,
            )
        };
        check(rc, "opening libmdbx environment")?;
        let inner = Arc::new(EnvInner {
            raw,
            reg_key: reg_key.clone(),
            write_mu: Mutex::new(()),
        });
        reg.insert(reg_key, Arc::downgrade(&inner));
        Ok(Self { inner })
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
        let _guard = self
            .inner
            .write_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let rc = unsafe { jato_mdbx_sync(self.inner.raw) };
        if rc == 0 || rc == -1 {
            Ok(())
        } else {
            check(rc, "syncing libmdbx environment")
        }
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

    pub fn cursor<'txn>(&'txn mut self, dbi: Dbi) -> Result<RwCursor<'txn>> {
        let mut raw: *mut RawCursor = ptr::null_mut();
        let rc = unsafe { jato_mdbx_cursor_open(self.raw, dbi.0, &mut raw) };
        check(rc, "opening libmdbx write cursor")?;
        Ok(RwCursor {
            raw,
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
}

pub struct RwCursor<'txn> {
    raw: *mut RawCursor,
    _marker: PhantomData<&'txn mut ()>,
}

impl Drop for RwCursor<'_> {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { jato_mdbx_cursor_close(self.raw) };
            self.raw = ptr::null_mut();
        }
    }
}

impl RwCursor<'_> {
    fn step(&mut self, op: c_int, seek: Option<&[u8]>) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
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
                Vec::new()
            } else {
                unsafe { slice::from_raw_parts(key_ptr.cast::<u8>(), key_len) }.to_vec()
            };
            let v = if val_len == 0 {
                Vec::new()
            } else {
                unsafe { slice::from_raw_parts(val_ptr.cast::<u8>(), val_len) }.to_vec()
            };
            Ok(Some((k, v)))
        } else if unsafe { jato_mdbx_is_notfound(rc) != 0 } {
            Ok(None)
        } else {
            Err(anyhow::Error::new(MdbxError { code: rc }).context("libmdbx rw cursor step"))
        }
    }

    pub fn first(&mut self) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        self.step(CUR_FIRST, None)
    }

    pub fn next(&mut self) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        self.step(CUR_NEXT, None)
    }

    pub fn set_range(&mut self, key: &[u8]) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        self.step(CUR_SET_RANGE, Some(key))
    }

    pub fn del_current(&mut self) -> Result<()> {
        let rc = unsafe { jato_mdbx_cursor_del(self.raw) };
        check(rc, "libmdbx cursor delete")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
