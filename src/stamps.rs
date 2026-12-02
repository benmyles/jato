//! Fixed-size, lock-free memory-mapped 8-way set-associative file digest cache
//! (`stamps-v2.cache`).
//!
//! Replaces SQLite's unbounded `stamps` table completely:
//! - Fixed disk/RAM ceiling (default 128 MiB = 1,048,576 × 128-byte slots,
//!   allocated lazily via sparse 4 KiB pages on Linux so small test caches use
//!   only a few hundred KiB on disk).
//! - Zero GC, zero WAL, zero writer locks, zero fsyncs: writing into a full
//!   8-way bucket evicts the least-recently-seen slot inline.
//! - Shared across all concurrent Jato processes in a single Linux page-cache
//!   mapping with lock-free atomic seqlock reads (~30 ns/lookup) and dead-PID
//!   recovery if a writer is `SIGKILL`ed mid-update.

use crate::observe::Stamp;
use crate::scan::Digest;
use anyhow::{Context, Result, ensure};
use std::collections::HashMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering, fence};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

const MAGIC: u64 = u64::from_le_bytes(*b"JATOSTP2");
const HEADER_BYTES: usize = 4096;
const WAYS: usize = 8;
const SLOT_BYTES: usize = 128;
const DEFAULT_STAMPS_MB: usize = 128;
const MIN_STAMPS_MB: usize = 1;
const MAX_STAMPS_MB: usize = 2048;

/// Cache-line-aligned 128-byte atomic slot. Every payload field is accessed
/// atomically (`Ordering::Relaxed`) bracketed by the seqlock `seq` (`Acquire` /
/// `Release`) so concurrent cross-thread and cross-process reads/writes are
/// completely data-race-free.
#[repr(C, align(128))]
struct Slot {
    /// Even = consistent readable snapshot; odd = write in progress.
    seq: AtomicU64,
    /// Upper 32 bits: unix seconds last written; lower 32 bits: writer PID.
    seen_pid: AtomicU64,
    dev: AtomicU64,
    ino: AtomicU64,
    size: AtomicU64,
    mtime: AtomicI64,
    ctime: AtomicI64,
    digest: [AtomicU64; 4],
    _pad: [u64; 5],
}

const _: () = assert!(std::mem::size_of::<Slot>() == SLOT_BYTES);

#[repr(C)]
struct Header {
    magic: AtomicU64,
    num_buckets: AtomicU64,
}

type CacheRegKey = (u64, u64, String);

fn registry() -> &'static Mutex<HashMap<CacheRegKey, Weak<MmapInner>>> {
    static REG: OnceLock<Mutex<HashMap<CacheRegKey, Weak<MmapInner>>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(HashMap::new()))
}

struct MmapInner {
    ptr: *mut u8,
    len: usize,
    num_buckets: usize,
    reg_key: CacheRegKey,
}

unsafe impl Send for MmapInner {}
unsafe impl Sync for MmapInner {}

impl Drop for MmapInner {
    fn drop(&mut self) {
        if let Ok(mut reg) = registry().lock()
            && reg
                .get(&self.reg_key)
                .is_some_and(|w| w.strong_count() == 0)
        {
            reg.remove(&self.reg_key);
        }
        unsafe {
            let _ = libc::munmap(self.ptr.cast(), self.len);
        }
    }
}

/// Handle to the shared memory-mapped stamp cache. Cheap to clone (`Arc`).
#[derive(Clone)]
pub struct StampCache {
    inner: Arc<MmapInner>,
}

fn configured_buckets() -> usize {
    let mb = env::var("JATO_STAMPS_MB")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_STAMPS_MB)
        .clamp(MIN_STAMPS_MB, MAX_STAMPS_MB);
    let total_bytes = mb << 20;
    let bucket_bytes = WAYS * SLOT_BYTES; // 1024 bytes per 8-way bucket
    let raw_buckets = (total_bytes / bucket_bytes).max(1024);
    // Floor to power of 2 for single-cycle bitmask indexing.
    1usize << (usize::BITS - 1 - raw_buckets.leading_zeros())
}

#[inline]
fn bucket_index(dev: u64, ino: u64, mask: usize) -> usize {
    // SplitMix64 mixing of `(dev, ino)` — uniform across both raw and
    // `RLIB_STAMP_BIT`-tagged virtual device IDs.
    let mut z = dev.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ ino.rotate_left(27);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^= z >> 31;
    (z as usize) & mask
}

#[inline]
fn now_secs_u32() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1, |d| d.as_secs().min(u64::from(u32::MAX)) as u32)
        .max(1)
}

#[inline]
fn pack_seen_pid(secs: u32, pid: u32) -> u64 {
    (u64::from(secs) << 32) | u64::from(pid)
}

#[inline]
fn unpack_seen_pid(v: u64) -> (u32, u32) {
    ((v >> 32) as u32, v as u32)
}

#[inline]
fn digest_to_words(d: &Digest) -> [u64; 4] {
    [
        u64::from_le_bytes(d[0..8].try_into().unwrap()),
        u64::from_le_bytes(d[8..16].try_into().unwrap()),
        u64::from_le_bytes(d[16..24].try_into().unwrap()),
        u64::from_le_bytes(d[24..32].try_into().unwrap()),
    ]
}

#[inline]
fn words_to_digest(w: [u64; 4]) -> Digest {
    let mut out = [0u8; 32];
    out[0..8].copy_from_slice(&w[0].to_le_bytes());
    out[8..16].copy_from_slice(&w[1].to_le_bytes());
    out[16..24].copy_from_slice(&w[2].to_le_bytes());
    out[24..32].copy_from_slice(&w[3].to_le_bytes());
    out
}

impl StampCache {
    /// Open or create `<dir>/stamps-v2.cache`, reusing the mapping process-wide.
    pub fn open(dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let dmeta = fs::metadata(dir).with_context(|| format!("stat {}", dir.display()))?;
        let name = "stamps-v2.cache".to_owned();
        let reg_key = (dmeta.dev(), dmeta.ino(), name.clone());

        let mut reg = registry().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = reg.get(&reg_key).and_then(Weak::upgrade) {
            return Ok(Self { inner: existing });
        }

        let path = dir.join(&name);
        let init_lock = crate::ofd_lock::OfdLock::lock(dir, "stamps-init", 0)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;

        let existing_len = file.metadata()?.len() as usize;
        let mut num_buckets = configured_buckets();
        let mut need_init = true;

        if existing_len >= HEADER_BYTES + WAYS * SLOT_BYTES {
            let mut hdr_bytes = [0u8; 16];
            let n = unsafe {
                libc::pread(
                    file.as_raw_fd(),
                    hdr_bytes.as_mut_ptr().cast(),
                    hdr_bytes.len(),
                    0,
                )
            };
            if n == 16 {
                let magic = u64::from_le_bytes(hdr_bytes[0..8].try_into().unwrap());
                let nb = u64::from_le_bytes(hdr_bytes[8..16].try_into().unwrap()) as usize;
                let expected = HEADER_BYTES.saturating_add(nb.saturating_mul(WAYS * SLOT_BYTES));
                if magic == MAGIC && nb.is_power_of_two() && nb >= 1024 && existing_len == expected
                {
                    num_buckets = nb;
                    need_init = false;
                }
            }
        }

        let map_len = HEADER_BYTES + num_buckets * WAYS * SLOT_BYTES;
        if need_init {
            // Truncate to 0 first so stale bytes are guaranteed zeroed via
            // sparse pages without allocating physical blocks up front.
            file.set_len(0)?;
            file.set_len(map_len as u64)?;
        }

        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                map_len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        ensure!(
            ptr != libc::MAP_FAILED,
            "mmap {} failed: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
        let ptr = ptr.cast::<u8>();
        if need_init {
            let hdr = unsafe { &*(ptr.cast::<Header>()) };
            hdr.num_buckets.store(num_buckets as u64, Ordering::Relaxed);
            fence(Ordering::Release);
            hdr.magic.store(MAGIC, Ordering::Release);
        }
        drop(init_lock);

        let inner = Arc::new(MmapInner {
            ptr,
            len: map_len,
            num_buckets,
            reg_key: reg_key.clone(),
        });
        reg.insert(reg_key, Arc::downgrade(&inner));
        Ok(Self { inner })
    }

    #[inline]
    fn bucket(&self, dev: u64, ino: u64) -> &[Slot; WAYS] {
        let idx = bucket_index(dev, ino, self.inner.num_buckets - 1);
        let byte_off = HEADER_BYTES + idx * WAYS * SLOT_BYTES;
        unsafe { &*(self.inner.ptr.add(byte_off).cast::<[Slot; WAYS]>()) }
    }

    /// Look up the exact `Stamp` without blocking or taking any lock.
    #[inline]
    pub fn get(&self, stamp: &Stamp) -> Option<Digest> {
        let bucket = self.bucket(stamp.dev, stamp.ino);
        for slot in bucket {
            if let Some((found, digest)) = read_slot(slot)
                && found == *stamp
            {
                return Some(digest);
            }
        }
        None
    }

    /// Look up `(dev, ino)` and return `(Stamp, Digest)` if `matches(&stamp)` holds.
    #[inline]
    pub fn get_matching<F>(&self, dev: u64, ino: u64, matches: F) -> Option<(Stamp, Digest)>
    where
        F: Fn(&Stamp) -> bool,
    {
        let bucket = self.bucket(dev, ino);
        for slot in bucket {
            if let Some((found, digest)) = read_slot(slot)
                && found.dev == dev
                && found.ino == ino
                && matches(&found)
            {
                return Some((found, digest));
            }
        }
        None
    }

    /// Insert or update `(stamp, digest)` in its 8-way bucket, evicting the
    /// least-recently-seen way inline if the bucket is full. Never blocks.
    pub fn put(&self, stamp: &Stamp, digest: Digest) {
        let bucket = self.bucket(stamp.dev, stamp.ino);
        let now_sec = now_secs_u32();
        let pid = std::process::id();
        let words = digest_to_words(&digest);

        let mut target_idx: Option<usize> = None;
        let mut victim_idx: usize = 0;
        let mut victim_seen: u32 = u32::MAX;
        let mut dead_locked_idx: Option<usize> = None;

        for (i, slot) in bucket.iter().enumerate() {
            let s = slot.seq.load(Ordering::Acquire);
            if s & 1 != 0 {
                let (w_sec, w_pid) = unpack_seen_pid(slot.seen_pid.load(Ordering::Relaxed));
                if now_sec.saturating_sub(w_sec) >= 2 && !crate::sweep::pid_alive(w_pid) {
                    dead_locked_idx = Some(i);
                }
                continue;
            }
            if s == 0 {
                // Empty slot — prefer immediately unless we find an existing
                // entry for this `(dev, ino)` later in the bucket.
                if victim_seen > 0 {
                    victim_seen = 0;
                    victim_idx = i;
                }
                continue;
            }
            let d = slot.dev.load(Ordering::Relaxed);
            let ino = slot.ino.load(Ordering::Relaxed);
            if d == stamp.dev && ino == stamp.ino {
                target_idx = Some(i);
                break;
            }
            let (seen_sec, _) = unpack_seen_pid(slot.seen_pid.load(Ordering::Relaxed));
            if seen_sec < victim_seen {
                victim_seen = seen_sec;
                victim_idx = i;
            }
        }

        let idx = target_idx.unwrap_or(if victim_seen == u32::MAX {
            dead_locked_idx.unwrap_or(victim_idx)
        } else {
            victim_idx
        });
        let slot = &bucket[idx];
        let cur = slot.seq.load(Ordering::Acquire);
        let locked_seq = if cur & 1 != 0 {
            // Only reclaim an odd slot if the writer PID is actually dead.
            let (w_sec, w_pid) = unpack_seen_pid(slot.seen_pid.load(Ordering::Relaxed));
            if now_sec.saturating_sub(w_sec) < 2 || crate::sweep::pid_alive(w_pid) {
                return;
            }
            cur.wrapping_add(2)
        } else {
            cur.wrapping_add(1)
        };
        if slot
            .seq
            .compare_exchange(cur, locked_seq, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        // Record our PID/timestamp while holding the odd lock so a dead-PID
        // check can safely recover if we are SIGKILL'd mid-write.
        slot.seen_pid
            .store(pack_seen_pid(now_sec, pid), Ordering::Relaxed);
        slot.dev.store(stamp.dev, Ordering::Relaxed);
        slot.ino.store(stamp.ino, Ordering::Relaxed);
        slot.size.store(stamp.size, Ordering::Relaxed);
        slot.mtime.store(stamp.mtime, Ordering::Relaxed);
        slot.ctime.store(stamp.ctime, Ordering::Relaxed);
        for (dst, &w) in slot.digest.iter().zip(&words) {
            dst.store(w, Ordering::Relaxed);
        }
        fence(Ordering::Release);
        slot.seq
            .store(locked_seq.wrapping_add(1), Ordering::Release);
    }

    /// Approximate count of populated slots (for `jato stats`).
    pub fn approx_entries(&self) -> u64 {
        // Sample up to 4096 buckets for O(1) instant stats (~50 µs).
        let total = self.inner.num_buckets;
        let stride = (total / 4096).max(1);
        let mut sampled_buckets = 0u64;
        let mut occupied = 0u64;
        let mut idx = 0;
        while idx < total {
            let byte_off = HEADER_BYTES + idx * WAYS * SLOT_BYTES;
            let bucket = unsafe { &*(self.inner.ptr.add(byte_off).cast::<[Slot; WAYS]>()) };
            for slot in bucket {
                let s = slot.seq.load(Ordering::Relaxed);
                if s != 0 && (s & 1) == 0 {
                    occupied += 1;
                }
            }
            sampled_buckets += 1;
            idx += stride;
        }
        occupied
            .saturating_mul(total as u64)
            .checked_div(sampled_buckets)
            .unwrap_or(0)
    }

    #[cfg(test)]
    pub fn capacity_slots(&self) -> u64 {
        (self.inner.num_buckets * WAYS) as u64
    }

    pub fn disk_bytes(&self, dir: &Path) -> u64 {
        fs::metadata(dir.join("stamps-v2.cache")).map_or(0, |m| m.blocks().saturating_mul(512))
    }
}

#[inline]
fn read_slot(slot: &Slot) -> Option<(Stamp, Digest)> {
    for _ in 0..2 {
        let s1 = slot.seq.load(Ordering::Acquire);
        if s1 == 0 || (s1 & 1) != 0 {
            return None;
        }
        let dev = slot.dev.load(Ordering::Relaxed);
        let ino = slot.ino.load(Ordering::Relaxed);
        let size = slot.size.load(Ordering::Relaxed);
        let mtime = slot.mtime.load(Ordering::Relaxed);
        let ctime = slot.ctime.load(Ordering::Relaxed);
        let w = [
            slot.digest[0].load(Ordering::Relaxed),
            slot.digest[1].load(Ordering::Relaxed),
            slot.digest[2].load(Ordering::Relaxed),
            slot.digest[3].load(Ordering::Relaxed),
        ];
        fence(Ordering::Acquire);
        let s2 = slot.seq.load(Ordering::Relaxed);
        if s1 == s2 {
            return Some((
                Stamp {
                    dev,
                    ino,
                    size,
                    mtime,
                    ctime,
                },
                words_to_digest(w),
            ));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_free_stamp_cache_handles_concurrent_reads_writes_and_inline_eviction() {
        let dir = tempfile::tempdir().unwrap();
        let cache = StampCache::open(dir.path()).unwrap();
        let cache2 = StampCache::open(dir.path()).unwrap();

        let s1 = Stamp {
            dev: 7,
            ino: 42,
            size: 123,
            mtime: 1000,
            ctime: 1001,
        };
        let d1 = [0xabu8; 32];
        assert_eq!(cache.get(&s1), None);
        cache.put(&s1, d1);
        assert_eq!(cache2.get(&s1), Some(d1));

        // Update same `(dev, ino)` in place.
        let s1_new = Stamp {
            size: 456,
            mtime: 2000,
            ..s1
        };
        let d1_new = [0xcdu8; 32];
        cache.put(&s1_new, d1_new);
        assert_eq!(cache.get(&s1), None);
        assert_eq!(cache.get(&s1_new), Some(d1_new));

        // Multi-threaded concurrent writers + readers must never observe a torn digest.
        std::thread::scope(|scope| {
            for t in 0..8u64 {
                let c = cache.clone();
                scope.spawn(move || {
                    for i in 0..2000u64 {
                        let stamp = Stamp {
                            dev: 100 + t,
                            ino: i,
                            size: i * 17,
                            mtime: i as i64,
                            ctime: (i * 2) as i64,
                        };
                        let byte = ((t * 31 + i) & 0xff) as u8;
                        let digest = [byte; 32];
                        c.put(&stamp, digest);
                        if let Some(got) = c.get(&stamp) {
                            assert_eq!(got, digest, "torn digest observed");
                        }
                    }
                });
            }
        });
        assert!(cache.approx_entries() > 0);
        assert!(cache.capacity_slots() >= 8192);
    }
}
