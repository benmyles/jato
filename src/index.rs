//! Typed `libmdbx` index layer for Jato's content-addressed cache (`index-v3.mdbx`).
//!
//! Replaces SQLite completely:
//! - Wait-free zero-copy mmap reads shared across all concurrent processes.
//! - Inline O(1) object reference counting (`objects.refcount`) and live
//!   byte/count aggregates (`_stored_bytes`, `_logical_bytes`, `_raw_bytes`,
//!   `_object_count`, `_entry_count`) — zero table scans on `stats()` or
//!   `use_hot_tier()`.
//! - O(K) LRU eviction with 60 s age-tiered `cost_ms` protection.
//! - Inline expiry of `ran` markers (>14 d), `storage_minutes` (>60 min),
//!   `targets` (>7 d), and `aux` cap (4096), plus automatic page recycling in
//!   `libmdbx` without `VACUUM` or manual GC.

use crate::cas::object_path;
use crate::mdbx::{Dbi, Env, Geometry, RoTxn, RwTxn};
use crate::ofd_lock::OfdLock;
use crate::scan::Digest;
use anyhow::{Context, Result};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{Read, Seek, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const ENTRY_OVERHEAD: u64 = 512;
pub const RAN_MAX_AGE_US: i64 = 14 * 86_400_000_000;
const AUX_MAX_ENTRIES: u64 = 4096;
// A single large build can write thousands of state origins. Reserve at
// most 1/16 of the existing budget for recent self-contained selections.
const KEEP_TEST_SELECTIONS: usize = AUX_MAX_ENTRIES as usize / 16;

pub const AUX_KIND_MARK: u8 = 1;
pub const AUX_KIND_PROBE: u8 = 2;
pub const AUX_KIND_SCRIPT_INPUTS: u8 = 3;
pub const AUX_KIND_STATE_ORIGIN: u8 = 4;
pub const AUX_KIND_TEST_MARKERS: u8 = 5;
pub const AUX_KIND_TEST_FILES: u8 = 6;

#[derive(Clone, Copy)]
pub struct Tables {
    pub settings: Dbi,
    pub counters: Dbi,
    pub entries: Dbi,
    pub entry_manifest: Dbi,
    pub entry_detail: Dbi,
    pub entry_outputs: Dbi,
    pub entries_by_recipe: Dbi,
    pub entries_by_lru: Dbi,
    pub objects: Dbi,
    pub builds_by_tag: Dbi,
    pub build_by_key: Dbi,
    pub build_by_recipe: Dbi,
    pub ran: Dbi,
    pub ran_by_at: Dbi,
    pub reasons: Dbi,
    pub storage_minutes: Dbi,
    pub targets: Dbi,
    pub aux: Dbi,
    pub check_plans: Dbi,
}

impl Tables {
    pub(crate) fn open_ro(ro: &RoTxn<'_>) -> Result<Self> {
        Ok(Self {
            settings: ro.open_db("settings")?,
            counters: ro.open_db("counters")?,
            entries: ro.open_db("entries")?,
            entry_manifest: ro.open_db("entry_manifest")?,
            entry_detail: ro.open_db("entry_detail")?,
            entry_outputs: ro.open_db("entry_outputs")?,
            entries_by_recipe: ro.open_db("entries_by_recipe")?,
            entries_by_lru: ro.open_db("entries_by_lru")?,
            objects: ro.open_db("objects")?,
            builds_by_tag: ro.open_db("builds_by_tag")?,
            build_by_key: ro.open_db("build_by_key")?,
            build_by_recipe: ro.open_db("build_by_recipe")?,
            ran: ro.open_db("ran")?,
            ran_by_at: ro.open_db("ran_by_at")?,
            reasons: ro.open_db("reasons")?,
            storage_minutes: ro.open_db("storage_minutes")?,
            targets: ro.open_db("targets")?,
            aux: ro.open_db("aux")?,
            check_plans: ro.open_db("check_plans")?,
        })
    }

    fn open_or_create(rw: &mut RwTxn<'_>) -> Result<Self> {
        Ok(Self {
            settings: rw.open_or_create_db("settings")?,
            counters: rw.open_or_create_db("counters")?,
            entries: rw.open_or_create_db("entries")?,
            entry_manifest: rw.open_or_create_db("entry_manifest")?,
            entry_detail: rw.open_or_create_db("entry_detail")?,
            entry_outputs: rw.open_or_create_db("entry_outputs")?,
            entries_by_recipe: rw.open_or_create_db("entries_by_recipe")?,
            entries_by_lru: rw.open_or_create_db("entries_by_lru")?,
            objects: rw.open_or_create_db("objects")?,
            builds_by_tag: rw.open_or_create_db("builds_by_tag")?,
            build_by_key: rw.open_or_create_db("build_by_key")?,
            build_by_recipe: rw.open_or_create_db("build_by_recipe")?,
            ran: rw.open_or_create_db("ran")?,
            ran_by_at: rw.open_or_create_db("ran_by_at")?,
            reasons: rw.open_or_create_db("reasons")?,
            storage_minutes: rw.open_or_create_db("storage_minutes")?,
            targets: rw.open_or_create_db("targets")?,
            aux: rw.open_or_create_db("aux")?,
            check_plans: rw.open_or_create_db("check_plans")?,
        })
    }
}

/// Open `<dir>/index-v3.mdbx` and all named sub-DBs. Uses a lock-free read
/// check on existing databases and acquires `env-init` OFD lock only once on
/// brand-new creation so concurrent starters never race.
pub fn open_index(dir: &Path) -> Result<(Env, Tables)> {
    let path = dir.join("index-v3.mdbx");
    let env = Env::open(&path, Geometry::default())
        .with_context(|| format!("opening {}", path.display()))?;
    // Fast path: if all tables already exist, open their DBI handles read-only
    // with zero write lock.
    let existing = env.begin_ro().ok().and_then(|ro| Tables::open_ro(&ro).ok());
    if let Some(tables) = existing {
        return Ok((env, tables));
    }
    let _init = OfdLock::lock(dir, "env-init", 0)?;
    let mut rw = env.begin_rw()?;
    let tables = Tables::open_or_create(&mut rw)?;
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let _ = rw.put_if_absent(
        tables.settings,
        b"storage_tracking_since",
        &now_secs.to_le_bytes(),
    )?;
    rw.commit()?;
    Ok((env, tables))
}

/// Drop the transaction before the OFD lock, including on errors. Report
/// timing only after releasing both so the log itself cannot stall writers.
pub struct WriteGuard<'env> {
    pub tx: RwTxn<'env>,
    ofd: OfdLock,
    timing: WriterTiming,
}

/// Wall time between consecutive points inside one writer lease.
#[derive(Clone, Copy, Default)]
pub(crate) struct WritePhases {
    begin: Duration,
    pub claim: Duration,
    pub check: Duration,
    pub insert: Duration,
    pub link: Duration,
    pub storage: Duration,
}

impl std::fmt::Display for WritePhases {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "begin_us={} claim_us={} check_us={} insert_us={} link_us={} storage_us={}",
            self.begin.as_micros(),
            self.claim.as_micros(),
            self.check.as_micros(),
            self.insert.as_micros(),
            self.link.as_micros(),
            self.storage.as_micros(),
        )
    }
}

/// A top-level supervisor owns one target at a time. Collect only two
/// maxima across its recorder threads. Neither the collector nor the
/// target report is touched until after releasing the writer lease.
#[derive(Default)]
struct WriterPeaks {
    leases: u64,
    wait: Duration,
    waiter: &'static str,
    held: Duration,
    holder: &'static str,
    phases: WritePhases,
    commit: Duration,
    sync: Duration,
    unlink: Duration,
}

impl WriterPeaks {
    fn observe(&mut self, sample: &WriterTiming, wait: Duration, held: Duration) {
        self.leases += 1;
        if self.leases == 1 || wait > self.wait {
            self.wait = wait;
            self.waiter = sample.operation;
        }
        if self.leases == 1 || held > self.held {
            self.held = held;
            self.holder = sample.operation;
            self.phases = sample.phases;
            self.commit = sample.commit;
            self.sync = sample.sync;
            self.unlink = sample
                .removals
                .as_ref()
                .map(|(variants, capacity)| variants.unlink_time + capacity.unlink_time)
                .unwrap_or_default();
        }
    }
}

static PEAKS: std::sync::OnceLock<std::sync::Mutex<Option<WriterPeaks>>> =
    std::sync::OnceLock::new();

pub(crate) struct TargetWriters;

impl TargetWriters {
    pub(crate) fn begin() -> Self {
        *PEAKS
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(WriterPeaks::default());
        Self
    }
}

impl Drop for TargetWriters {
    fn drop(&mut self) {
        let Some(peaks) = PEAKS
            .get()
            .and_then(|p| p.lock().unwrap_or_else(|e| e.into_inner()).take())
        else {
            return;
        };
        if peaks.leases != 0 {
            crate::why::build_event(
                "cargo",
                &format!(
                    "index leases={} max_wait_us={} waiter={} max_held_us={} holder={} {} commit_us={} sync_us={} unlink_us={}",
                    peaks.leases,
                    peaks.wait.as_micros(),
                    peaks.waiter,
                    peaks.held.as_micros(),
                    peaks.holder,
                    peaks.phases,
                    peaks.commit.as_micros(),
                    peaks.sync.as_micros(),
                    peaks.unlink.as_micros()
                ),
            );
        }
    }
}

struct WriterTiming {
    phases: WritePhases,
    last: Instant,
    operation: &'static str,
    requested: Instant,
    acquired: Instant,
    committed: bool,
    sync: Duration,
    sync_reason: Option<&'static str>,
    reader_check: Duration,
    readers_cleared: i32,
    sync_error: Option<anyhow::Error>,
    commit: Duration,
    released: Option<Instant>,
    deferred_closes: usize,
    close_time: Duration,
    removals: Option<(Removals, Removals)>,
}

impl Drop for WriterTiming {
    fn drop(&mut self) {
        let released = self.released.unwrap_or_else(Instant::now);
        let wait = self.acquired.duration_since(self.requested);
        let held = released.duration_since(self.acquired);
        if let Some(peaks) = PEAKS.get()
            && let Some(active) = peaks.lock().unwrap_or_else(|e| e.into_inner()).as_mut()
        {
            active.observe(self, wait, held);
        }
        let slow = wait.max(held).max(self.close_time) >= Duration::from_secs(1);
        if !slow && self.sync_error.is_none() && std::env::var_os("JATO_LOG").is_none() {
            return;
        }
        // A compiler stand-in probing options inside a watched script must
        // not create an observed write to JATO_LOG or the workspace report.
        // Its committed timings still contribute to the shared counters.
        if std::env::var_os("JATO_SESSION").is_some()
            || std::env::var_os("JATO_SCRIPT_TARGET").is_some()
        {
            return;
        }
        let detail = format!(
            "operation={} wait_us={} held_us={} commit_us={} sync_us={} {} committed={}",
            self.operation,
            wait.as_micros(),
            held.as_micros(),
            self.commit.as_micros(),
            self.sync.as_micros(),
            self.phases,
            self.committed
        );
        crate::command::log("index-writer", &detail);
        if slow || self.sync_error.is_some() {
            crate::why::event("index-writer", &detail);
        }
        if let Some(reason) = self.sync_reason {
            let detail = format!(
                "operation={} reason={} reader_check_us={} readers_cleared={} env_sync_us={} sync_us={}",
                self.operation,
                reason,
                self.reader_check.as_micros(),
                self.readers_cleared,
                (self.sync - self.reader_check).as_micros(),
                self.sync.as_micros(),
            );
            crate::command::log("index-sync", &detail);
            if slow || self.sync_error.is_some() {
                crate::why::event("index-sync", &detail);
            }
        }
        if let Some((variants, capacity)) = &self.removals {
            let detail = format!(
                "operation={} variants_us={} trimmed={} capacity_us={} evicted={} pending={} unlinks={} unlink_us={} deferred_closes={} close_us={}",
                self.operation,
                variants.elapsed.as_micros(),
                variants.entries,
                capacity.elapsed.as_micros(),
                capacity.entries,
                capacity.pending,
                if self.committed {
                    variants.unlinks + capacity.unlinks
                } else {
                    0
                },
                (variants.unlink_time + capacity.unlink_time).as_micros(),
                self.deferred_closes,
                self.close_time.as_micros(),
            );
            crate::command::log("index-trim", &detail);
            if slow {
                crate::why::event("index-trim", &detail);
            }
        }
        if let Some(err) = &self.sync_error {
            let message =
                format!("index sync failed after commit, next writer will retry ({err:#})");
            crate::command::log("index-sync", &message);
            crate::why::event("index-sync", &message);
        }
    }
}

impl<'env> WriteGuard<'env> {
    pub fn begin(env: &'env Env, dir: &Path, operation: &'static str) -> Result<Self> {
        let requested = Instant::now();
        let ofd = OfdLock::lock(dir, "index-writer", 0)?;
        Self::acquired(env, ofd, operation, requested)
    }

    pub fn try_begin(env: &'env Env, dir: &Path, operation: &'static str) -> Result<Option<Self>> {
        let requested = Instant::now();
        let Some(ofd) = OfdLock::try_lock(dir, "index-writer", 0)? else {
            return Ok(None);
        };
        Self::acquired(env, ofd, operation, requested).map(Some)
    }

    fn acquired(
        env: &'env Env,
        ofd: OfdLock,
        operation: &'static str,
        requested: Instant,
    ) -> Result<Self> {
        let acquired = Instant::now();
        let tx = env.begin_rw()?;
        let last = Instant::now();
        let timing = WriterTiming {
            last,
            phases: WritePhases {
                begin: last.duration_since(acquired),
                ..Default::default()
            },
            operation,
            requested,
            acquired,
            committed: false,
            sync: Duration::ZERO,
            sync_reason: None,
            reader_check: Duration::ZERO,
            readers_cleared: 0,
            sync_error: None,
            commit: Duration::ZERO,
            released: None,
            deferred_closes: 0,
            close_time: Duration::ZERO,
            removals: None,
        };
        Ok(Self { tx, ofd, timing })
    }

    pub(crate) fn mark(&mut self, phase: fn(&mut WritePhases) -> &mut Duration) {
        let now = Instant::now();
        *phase(&mut self.timing.phases) = now.duration_since(self.timing.last);
        self.timing.last = now;
    }

    pub fn record_removals(&mut self, variants: Removals, capacity: Removals) {
        self.timing.removals = Some((variants, capacity));
    }

    pub fn commit_synced(self, env: &Env, stamps: &crate::stamps::StampCache) -> Result<()> {
        self.finish(env, stamps, false, || {})
    }

    pub fn commit_and_sync_now(self, env: &Env, stamps: &crate::stamps::StampCache) -> Result<()> {
        self.finish(env, stamps, true, || {})
    }

    /// Retain the OFD lease across steady sync. Lock order is always
    /// index-writer.lock -> write_mu -> libmdbx's transaction lock.
    pub fn finish(
        self,
        env: &Env,
        stamps: &crate::stamps::StampCache,
        force: bool,
        on_commit: impl FnOnce(),
    ) -> Result<()> {
        let Self {
            tx,
            ofd,
            mut timing,
        } = self;
        let committing = Instant::now();
        let committed = tx.commit();
        timing.commit = committing.elapsed();
        // A publisher passes its rollback guard by value. On failure it must
        // clean up before a new writer can adopt any of the same files.
        let mut deferred = DeferredClose::default();
        if committed.is_ok() {
            on_commit();
            // No new writer can adopt these names until the OFD lease
            // drops. An abort leaves all previously published files intact.
            if let Some((variants, capacity)) = &mut timing.removals {
                variants.unlink_committed(&mut deferred);
                capacity.unlink_committed(&mut deferred);
            }
            timing.committed = true;
            stamps.sync_if_due(force, |reason| {
                timing.sync_reason = Some(reason);
                let sync = Instant::now();
                timing.readers_cleared = env.reader_check();
                timing.reader_check = sync.elapsed();
                // The transaction has committed. Only retry the sync.
                timing.sync_error = env.sync().err();
                timing.sync = sync.elapsed();
                timing.sync_error.is_none()
            });
        } else {
            drop(on_commit);
        }
        drop(ofd);
        let released = Instant::now();
        timing.released = Some(released);
        timing.deferred_closes = deferred.files.len();
        if timing.deferred_closes != 0 {
            drop(deferred);
            timing.close_time = released.elapsed();
        }
        if timing.committed {
            let wait = timing.acquired.duration_since(timing.requested);
            let held = released.duration_since(timing.acquired);
            let count = |name, value| {
                if value > 0 {
                    stamps.add_counter(crate::stamps::counter_slot(name).unwrap(), value);
                }
            };
            count("index_writes", 1);
            count("index_wait_us", wait.as_micros() as u64);
            count("index_held_us", held.as_micros() as u64);
            count("index_commit_us", timing.commit.as_micros() as u64);
            if timing.sync_reason.is_some() {
                count("index_sync_us", timing.sync.as_micros() as u64);
                count("index_syncs", 1);
                count("index_forced_syncs", u64::from(force));
                count(
                    "index_sync_failures",
                    u64::from(timing.sync_error.is_some()),
                );
            }
            count("index_long_waits", u64::from(wait.as_secs() > 0));
            count("index_long_holds", u64::from(held.as_secs() > 0));
            if matches!(timing.operation, "publish" | "remote_publish") {
                count("index_publish_us", held.as_micros() as u64);
            }
        }
        committed
    }
}

// ---- binary row encodings --------------------------------------------------

#[derive(Clone, Copy, Debug)]
pub struct EntryRow {
    pub id: u64,
    pub recipe: Digest,
    pub used: i64,
    pub cost_ms: i64,
    pub meta_len: u64,
}

impl EntryRow {
    pub fn encode(&self) -> [u8; 64] {
        let mut out = [0u8; 64];
        out[0..8].copy_from_slice(&self.id.to_le_bytes());
        out[8..40].copy_from_slice(&self.recipe);
        out[40..48].copy_from_slice(&self.used.to_le_bytes());
        out[48..56].copy_from_slice(&self.cost_ms.to_le_bytes());
        out[56..64].copy_from_slice(&self.meta_len.to_le_bytes());
        out
    }

    pub fn decode(raw: &[u8]) -> Option<Self> {
        if raw.len() != 64 {
            return None;
        }
        Some(Self {
            id: u64::from_le_bytes(raw[0..8].try_into().ok()?),
            recipe: raw[8..40].try_into().ok()?,
            used: i64::from_le_bytes(raw[40..48].try_into().ok()?),
            cost_ms: i64::from_le_bytes(raw[48..56].try_into().ok()?),
            meta_len: u64::from_le_bytes(raw[56..64].try_into().ok()?),
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ObjectRow {
    pub size: u64,
    pub stored: u64,
    pub refcount: u64,
    pub packed: bool,
}

impl ObjectRow {
    pub fn encode(&self) -> [u8; 25] {
        let mut out = [0u8; 25];
        out[0..8].copy_from_slice(&self.size.to_le_bytes());
        out[8..16].copy_from_slice(&self.stored.to_le_bytes());
        out[16..24].copy_from_slice(&self.refcount.to_le_bytes());
        out[24] = u8::from(self.packed);
        out
    }

    pub fn decode(raw: &[u8]) -> Option<Self> {
        if raw.len() != 25 {
            return None;
        }
        Some(Self {
            size: u64::from_le_bytes(raw[0..8].try_into().ok()?),
            stored: u64::from_le_bytes(raw[8..16].try_into().ok()?),
            refcount: u64::from_le_bytes(raw[16..24].try_into().ok()?),
            packed: raw[24] != 0,
        })
    }
}

#[inline]
pub fn inv_used(used: i64) -> u64 {
    u64::MAX - (used.max(0) as u64)
}

pub fn recipe_idx_key(recipe: &Digest, used: i64, id: u64) -> [u8; 48] {
    let mut k = [0u8; 48];
    k[0..32].copy_from_slice(recipe);
    k[32..40].copy_from_slice(&inv_used(used).to_be_bytes());
    k[40..48].copy_from_slice(&id.to_be_bytes());
    k
}

pub fn recipe_idx_val(key: &Digest, used: i64) -> [u8; 40] {
    let mut v = [0u8; 40];
    v[0..32].copy_from_slice(key);
    v[32..40].copy_from_slice(&used.to_le_bytes());
    v
}

pub fn lru_idx_key(used: i64, id: u64) -> [u8; 16] {
    let mut k = [0u8; 16];
    k[0..8].copy_from_slice(&(used.max(0) as u64).to_be_bytes());
    k[8..16].copy_from_slice(&id.to_be_bytes());
    k
}

pub fn lru_idx_val(key: &Digest, recipe: &Digest, cost_ms: i64, stored_bytes: u64) -> [u8; 80] {
    let mut v = [0u8; 80];
    v[0..32].copy_from_slice(key);
    v[32..64].copy_from_slice(recipe);
    v[64..72].copy_from_slice(&cost_ms.to_le_bytes());
    v[72..80].copy_from_slice(&stored_bytes.to_le_bytes());
    v
}

/// Sum the stored bytes of all unique objects referenced by `entry_id`.
pub fn entry_stored_bytes(rw: &RwTxn<'_>, tables: &Tables, entry_id: u64) -> Result<u64> {
    let Some(blob) = rw.get(tables.entry_outputs, &entry_id.to_be_bytes())? else {
        return Ok(0);
    };
    let mut total = 0u64;
    for chunk in blob.as_chunks::<32>().0 {
        if let Some(obj) = rw.get(tables.objects, chunk)?.and_then(ObjectRow::decode) {
            total = total.saturating_add(obj.stored);
        }
    }
    Ok(total)
}

pub fn build_tag_key(env_tag: &Digest, inv: u64, recipe: &Digest) -> [u8; 72] {
    let mut k = [0u8; 72];
    k[0..32].copy_from_slice(env_tag);
    k[32..40].copy_from_slice(&inv.to_be_bytes());
    k[40..72].copy_from_slice(recipe);
    k
}

pub fn build_tag_val(key: &Digest, outputs: u64, kind: u8, used: i64) -> [u8; 49] {
    let mut v = [0u8; 49];
    v[0..32].copy_from_slice(key);
    v[32..40].copy_from_slice(&outputs.to_le_bytes());
    v[40] = kind;
    v[41..49].copy_from_slice(&used.to_le_bytes());
    v
}

pub fn build_by_key_key(key: &Digest, recipe: &Digest) -> [u8; 64] {
    let mut k = [0u8; 64];
    k[0..32].copy_from_slice(key);
    k[32..64].copy_from_slice(recipe);
    k
}

pub fn build_by_key_val(env_tag: &Digest, inv: u64) -> [u8; 40] {
    let mut v = [0u8; 40];
    v[0..32].copy_from_slice(env_tag);
    v[32..40].copy_from_slice(&inv.to_be_bytes());
    v
}

pub fn build_by_recipe_val(key: &Digest, env_tag: &Digest, inv: u64) -> [u8; 72] {
    let mut v = [0u8; 72];
    v[0..32].copy_from_slice(key);
    v[32..64].copy_from_slice(env_tag);
    v[64..72].copy_from_slice(&inv.to_be_bytes());
    v
}

pub fn ran_at_key(at: i64, key: &Digest) -> [u8; 40] {
    let mut k = [0u8; 40];
    k[0..8].copy_from_slice(&(at.max(0) as u64).to_be_bytes());
    k[8..40].copy_from_slice(key);
    k
}

pub fn reason_bucket_key(recipe: &Digest) -> [u8; 2] {
    [recipe[0], recipe[1]]
}

/// 3-byte disjoint bucket key inside `tables.reasons` recording the exact
/// capacity-evicted manifest key and timestamp (distinct from 2-byte recipe
/// reason buckets, bounded to <= 65,536 rows with zero schema change).
pub fn evicted_key_bucket(key: &Digest) -> [u8; 3] {
    [b'E', key[0], key[1]]
}

pub fn put_evicted_key(
    rw: &mut RwTxn<'_>,
    tables: &Tables,
    key: &Digest,
    at_us: i64,
) -> Result<()> {
    let mut val = [0u8; 40];
    val[0..32].copy_from_slice(key);
    val[32..40].copy_from_slice(&at_us.to_le_bytes());
    rw.put(tables.reasons, &evicted_key_bucket(key), &val)
}

/// Check whether `key` was capacity-evicted within `window_us` microseconds of
/// `now_us`, consuming any matching tombstone so each eviction->recompute cycle
/// is counted at most once.
pub fn take_evicted_key_within(
    rw: &mut RwTxn<'_>,
    tables: &Tables,
    key: &Digest,
    now_us: i64,
    window_us: i64,
) -> Result<bool> {
    let bucket = evicted_key_bucket(key);
    let Some(val) = rw.get(tables.reasons, &bucket)? else {
        return Ok(false);
    };
    if val.len() != 40 || &val[0..32] != key.as_slice() {
        return Ok(false);
    }
    let evicted_at = i64::from_le_bytes(val[32..40].try_into().unwrap());
    let _ = rw.del(tables.reasons, &bucket)?;
    let age = now_us.saturating_sub(evicted_at);
    Ok(age >= 0 && age <= window_us)
}

// ---- counters & settings helpers -------------------------------------------

pub fn get_u64_setting(ro: &RoTxn<'_>, tables: &Tables, name: &[u8]) -> Result<Option<u64>> {
    Ok(ro
        .get(tables.settings, name)?
        .and_then(|b| (b.len() == 8).then(|| u64::from_le_bytes(b.try_into().unwrap()))))
}

pub fn get_u64_setting_rw(rw: &RwTxn<'_>, tables: &Tables, name: &[u8]) -> Result<Option<u64>> {
    Ok(rw
        .get(tables.settings, name)?
        .and_then(|b| (b.len() == 8).then(|| u64::from_le_bytes(b.try_into().unwrap()))))
}

pub fn set_u64_setting(rw: &mut RwTxn<'_>, tables: &Tables, name: &[u8], val: u64) -> Result<()> {
    rw.put(tables.settings, name, &val.to_le_bytes())
}

pub fn get_counter_ro(ro: &RoTxn<'_>, tables: &Tables, name: &[u8]) -> Result<i64> {
    Ok(ro
        .get(tables.counters, name)?
        .and_then(|b| (b.len() == 8).then(|| i64::from_le_bytes(b.try_into().unwrap())))
        .unwrap_or(0))
}

pub fn get_counter_rw(rw: &RwTxn<'_>, tables: &Tables, name: &[u8]) -> Result<i64> {
    Ok(rw
        .get(tables.counters, name)?
        .and_then(|b| (b.len() == 8).then(|| i64::from_le_bytes(b.try_into().unwrap())))
        .unwrap_or(0))
}

pub fn add_counter(rw: &mut RwTxn<'_>, tables: &Tables, name: &[u8], delta: i64) -> Result<i64> {
    if delta == 0 {
        return get_counter_rw(rw, tables, name);
    }
    let next = get_counter_rw(rw, tables, name)?.saturating_add(delta);
    rw.put(tables.counters, name, &next.to_le_bytes())?;
    Ok(next)
}

pub fn usage_rw(rw: &RwTxn<'_>, tables: &Tables) -> Result<u64> {
    Ok(get_counter_rw(rw, tables, b"bytes")?.max(0) as u64)
}

pub fn next_entry_id(rw: &mut RwTxn<'_>, tables: &Tables) -> Result<u64> {
    let id = get_u64_setting_rw(rw, tables, b"next_entry_id")?.unwrap_or(0) + 1;
    set_u64_setting(rw, tables, b"next_entry_id", id)?;
    Ok(id)
}

// ---- entry / object / build mutations --------------------------------------

pub fn put_reason(
    rw: &mut RwTxn<'_>,
    tables: &Tables,
    recipe: &Digest,
    at: i64,
    why: &str,
) -> Result<()> {
    let why = crate::why::bounded(why, 512);
    let mut val = Vec::with_capacity(40 + why.len());
    val.extend_from_slice(recipe);
    val.extend_from_slice(&at.to_le_bytes());
    val.extend_from_slice(why.as_bytes());
    rw.put(tables.reasons, &reason_bucket_key(recipe), &val)
}

pub fn touch_entry(rw: &mut RwTxn<'_>, tables: &Tables, key: &Digest, new_used: i64) -> Result<()> {
    let Some(raw) = rw.get(tables.entries, key)? else {
        return Ok(());
    };
    let Some(mut row) = EntryRow::decode(raw) else {
        return Ok(());
    };
    if row.used == new_used {
        return Ok(());
    }
    let old_used = row.used;
    row.used = new_used;
    rw.del(
        tables.entries_by_recipe,
        &recipe_idx_key(&row.recipe, old_used, row.id),
    )?;
    rw.put(
        tables.entries_by_recipe,
        &recipe_idx_key(&row.recipe, new_used, row.id),
        &recipe_idx_val(key, new_used),
    )?;
    let old_lru_key = lru_idx_key(old_used, row.id);
    let stored_bytes = match rw.get(tables.entries_by_lru, &old_lru_key)? {
        Some(v) if v.len() == 80 => u64::from_le_bytes(v[72..80].try_into().unwrap()),
        _ => entry_stored_bytes(rw, tables, row.id)?,
    };
    rw.del(tables.entries_by_lru, &old_lru_key)?;
    rw.put(
        tables.entries_by_lru,
        &lru_idx_key(new_used, row.id),
        &lru_idx_val(key, &row.recipe, row.cost_ms, stored_bytes),
    )?;
    rw.put(tables.entries, key, &row.encode())
}

pub fn note_ran(rw: &mut RwTxn<'_>, tables: &Tables, key: &Digest, time: i64) -> Result<()> {
    if let Some(prev) = rw.get(tables.ran, key)?
        && prev.len() == 8
    {
        let old_at = i64::from_le_bytes(prev.try_into().unwrap());
        if old_at == time {
            return Ok(());
        }
        let _ = rw.del(tables.ran_by_at, &ran_at_key(old_at, key))?;
    }
    rw.put(tables.ran, key, &time.to_le_bytes())?;
    rw.put(tables.ran_by_at, &ran_at_key(time, key), &[])
}

/// Inline O(1)-amortized expiry of `ran` markers older than 14 days.
pub fn expire_old_ran(
    rw: &mut RwTxn<'_>,
    tables: &Tables,
    cutoff: i64,
    limit: usize,
) -> Result<()> {
    let cutoff_u = cutoff.max(0) as u64;
    let mut expired: Vec<(Vec<u8>, Digest)> = Vec::new();
    {
        let mut cur = rw.cursor(tables.ran_by_at)?;
        let mut item = cur.first()?;
        while let Some((k, _)) = item {
            if k.len() != 40 || expired.len() >= limit {
                break;
            }
            let at = u64::from_be_bytes(k[0..8].try_into().unwrap());
            if at >= cutoff_u {
                break;
            }
            let digest: Digest = k[8..40].try_into().unwrap();
            expired.push((k, digest));
            item = cur.next()?;
        }
    }
    for (at_k, digest) in expired {
        let _ = rw.del(tables.ran_by_at, &at_k)?;
        let _ = rw.del(tables.ran, &digest)?;
    }
    Ok(())
}

pub fn write_bookkeeping(
    rw: &mut RwTxn<'_>,
    tables: &Tables,
    counts: &BTreeMap<String, i64>,
    used: &[Digest],
    noted: &[Digest],
    time: i64,
) -> Result<()> {
    for key in used {
        touch_entry(rw, tables, key, time)?;
    }
    for key in noted {
        note_ran(rw, tables, key, time)?;
    }
    if !noted.is_empty() {
        expire_old_ran(rw, tables, time - RAN_MAX_AGE_US, 64)?;
    }
    for (name, value) in counts {
        add_counter(rw, tables, name.as_bytes(), *value)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn note_build(
    rw: &mut RwTxn<'_>,
    tables: &Tables,
    recipe: &Digest,
    key: &Digest,
    outputs: usize,
    env_tag: &Digest,
    kind: u8,
    time: i64,
) -> Result<()> {
    // Remove any previous build index row for this recipe.
    if let Some(prev) = rw.get(tables.build_by_recipe, recipe)?
        && prev.len() == 72
    {
        let old_key: Digest = prev[0..32].try_into().unwrap();
        let old_tag: Digest = prev[32..64].try_into().unwrap();
        let old_inv = u64::from_be_bytes(prev[64..72].try_into().unwrap());
        let _ = rw.del(
            tables.builds_by_tag,
            &build_tag_key(&old_tag, old_inv, recipe),
        )?;
        let _ = rw.del(tables.build_by_key, &build_by_key_key(&old_key, recipe))?;
    }
    let inv = inv_used(time);
    rw.put(
        tables.builds_by_tag,
        &build_tag_key(env_tag, inv, recipe),
        &build_tag_val(key, outputs as u64, kind, time),
    )?;
    rw.put(
        tables.build_by_key,
        &build_by_key_key(key, recipe),
        &build_by_key_val(env_tag, inv),
    )?;
    rw.put(
        tables.build_by_recipe,
        recipe,
        &build_by_recipe_val(key, env_tag, inv),
    )
}

/// Remove any `builds_*` index rows pointing to `key` in O(1).
fn remove_builds_for_key(rw: &mut RwTxn<'_>, tables: &Tables, key: &Digest) -> Result<()> {
    let mut matches: Vec<(Digest, Digest, u64)> = Vec::new();
    {
        let mut seek = [0u8; 64];
        seek[0..32].copy_from_slice(key);
        let mut cur = rw.cursor(tables.build_by_key)?;
        let mut item = cur.set_range(&seek)?;
        while let Some((k, v)) = item {
            if k.len() != 64 || &k[0..32] != key {
                break;
            }
            if v.len() == 40 {
                let recipe: Digest = k[32..64].try_into().unwrap();
                let env_tag: Digest = v[0..32].try_into().unwrap();
                let inv = u64::from_be_bytes(v[32..40].try_into().unwrap());
                matches.push((recipe, env_tag, inv));
            }
            item = cur.next()?;
        }
    }
    for (recipe, env_tag, inv) in matches {
        let _ = rw.del(tables.build_by_key, &build_by_key_key(key, &recipe))?;
        let _ = rw.del(tables.builds_by_tag, &build_tag_key(&env_tag, inv, &recipe))?;
        let _ = rw.del(tables.build_by_recipe, &recipe)?;
    }
    Ok(())
}

/// New digests for one entry. Both publishers deduplicate their inputs
/// and check which objects are missing under the writer. Install each new
/// row with its first reference and charge the totals once per entry.
#[derive(Default)]
pub struct NewObjects {
    pub sizes: HashMap<Digest, u64>,
    stored: i64,
    logical: i64,
    raw: i64,
}

impl NewObjects {
    pub fn insert(
        &mut self,
        rw: &mut RwTxn<'_>,
        tables: &Tables,
        digest: &Digest,
        size: u64,
        stored: u64,
        packed: bool,
    ) -> Result<()> {
        let row = ObjectRow {
            size,
            stored,
            refcount: 1,
            packed,
        };
        rw.put(tables.objects, digest, &row.encode())?;
        self.sizes.insert(*digest, stored);
        self.stored = self.stored.saturating_add(stored as i64);
        self.logical = self.logical.saturating_add(size as i64);
        if !packed {
            self.raw = self.raw.saturating_add(stored as i64);
        }
        Ok(())
    }

    /// Link the entry's unique outputs and saved files. Only existing
    /// rows need a read and a refcount increment. A missing object or
    /// inconsistent set of links aborts the entire publication.
    pub fn link_entry_outputs(
        &self,
        rw: &mut RwTxn<'_>,
        tables: &Tables,
        entry_id: u64,
        digests: &[Digest],
    ) -> Result<Option<u64>> {
        let mut total_stored = 0u64;
        let mut linked = 0;
        for digest in digests {
            let stored = if let Some(&stored) = self.sizes.get(digest) {
                linked += 1;
                stored
            } else {
                let Some(mut obj) = rw.get(tables.objects, digest)?.and_then(ObjectRow::decode)
                else {
                    return Ok(None);
                };
                obj.refcount = obj.refcount.saturating_add(1);
                rw.put(tables.objects, digest, &obj.encode())?;
                obj.stored
            };
            total_stored = total_stored.saturating_add(stored);
        }
        anyhow::ensure!(
            linked == self.sizes.len(),
            "unreferenced object during publication"
        );
        if linked != 0 {
            add_counter(rw, tables, b"_stored_bytes", self.stored)?;
            add_counter(rw, tables, b"_logical_bytes", self.logical)?;
            if self.raw != 0 {
                add_counter(rw, tables, b"_raw_bytes", self.raw)?;
            }
            add_counter(rw, tables, b"_object_count", linked as i64)?;
        }
        rw.put(
            tables.entry_outputs,
            &entry_id.to_be_bytes(),
            digests.as_flattened(),
        )?;
        Ok(Some(total_stored))
    }
}

#[allow(clippy::too_many_arguments)]
pub fn insert_entry(
    rw: &mut RwTxn<'_>,
    tables: &Tables,
    key: &Digest,
    recipe: &Digest,
    used: i64,
    cost_ms: u64,
    manifest: &[u8],
    detail: &[u8],
) -> Result<u64> {
    let id = next_entry_id(rw, tables)?;
    let meta_len = (manifest.len() + detail.len()) as u64;
    let row = EntryRow {
        id,
        recipe: *recipe,
        used,
        cost_ms: cost_ms as i64,
        meta_len,
    };
    rw.put(tables.entries, key, &row.encode())?;
    rw.put(tables.entry_manifest, key, manifest)?;
    rw.put(tables.entry_detail, key, detail)?;
    rw.put(
        tables.entries_by_recipe,
        &recipe_idx_key(recipe, used, id),
        &recipe_idx_val(key, used),
    )?;
    rw.put(
        tables.entries_by_lru,
        &lru_idx_key(used, id),
        &lru_idx_val(key, recipe, cost_ms as i64, 0),
    )?;
    add_counter(rw, tables, b"_entry_count", 1)?;
    Ok(id)
}

/// Record the exact stored byte footprint on a newly inserted entry's LRU index
/// row so cost-density eviction (`cost_ms / MiB`) runs in O(1) without rescanning
/// `entry_outputs`.
#[allow(clippy::too_many_arguments)]
pub fn set_entry_lru_bytes(
    rw: &mut RwTxn<'_>,
    tables: &Tables,
    entry_id: u64,
    key: &Digest,
    recipe: &Digest,
    used: i64,
    cost_ms: u64,
    stored_bytes: u64,
) -> Result<()> {
    rw.put(
        tables.entries_by_lru,
        &lru_idx_key(used, entry_id),
        &lru_idx_val(key, recipe, cost_ms as i64, stored_bytes),
    )
}

/// The caller owns cleanup of orphaned files after committing the rows.
pub(crate) fn remove_entry_with(
    rw: &mut RwTxn<'_>,
    tables: &Tables,
    key: &Digest,
    mut orphan: impl FnMut(&Digest, &ObjectRow) -> Result<()>,
) -> Result<bool> {
    let Some(row) = rw.get(tables.entries, key)?.and_then(EntryRow::decode) else {
        return Ok(false);
    };
    let _ = rw.del(tables.entries, key)?;
    let _ = rw.del(tables.entry_manifest, key)?;
    let _ = rw.del(tables.entry_detail, key)?;
    let _ = rw.del(
        tables.entries_by_recipe,
        &recipe_idx_key(&row.recipe, row.used, row.id),
    )?;
    let _ = rw.del(tables.entries_by_lru, &lru_idx_key(row.used, row.id))?;
    remove_builds_for_key(rw, tables, key)?;

    let outputs_blob: Vec<u8> = rw
        .get(tables.entry_outputs, &row.id.to_be_bytes())?
        .map(<[u8]>::to_vec)
        .unwrap_or_default();
    let _ = rw.del(tables.entry_outputs, &row.id.to_be_bytes())?;

    let mut freed = ENTRY_OVERHEAD + row.meta_len;
    let mut stored_delta = 0i64;
    let mut logical_delta = 0i64;
    let mut raw_delta = 0i64;
    let mut obj_count_delta = 0i64;
    for chunk in outputs_blob.as_chunks::<32>().0 {
        let digest: Digest = *chunk;
        let Some(obj) = rw.get(tables.objects, &digest)?.and_then(ObjectRow::decode) else {
            continue;
        };
        if obj.refcount <= 1 {
            let _ = rw.del(tables.objects, &digest)?;
            orphan(&digest, &obj)?;
            freed = freed.saturating_add(obj.stored);
            stored_delta -= obj.stored as i64;
            logical_delta -= obj.size as i64;
            if !obj.packed {
                raw_delta -= obj.stored as i64;
            }
            obj_count_delta -= 1;
        } else {
            let updated = ObjectRow {
                refcount: obj.refcount - 1,
                ..obj
            };
            rw.put(tables.objects, &digest, &updated.encode())?;
        }
    }
    if stored_delta != 0 {
        add_counter(rw, tables, b"_stored_bytes", stored_delta)?;
    }
    if logical_delta != 0 {
        add_counter(rw, tables, b"_logical_bytes", logical_delta)?;
    }
    if raw_delta != 0 {
        add_counter(rw, tables, b"_raw_bytes", raw_delta)?;
    }
    if obj_count_delta != 0 {
        add_counter(rw, tables, b"_object_count", obj_count_delta)?;
    }
    add_counter(rw, tables, b"_entry_count", -1)?;
    add_counter(rw, tables, b"bytes", -(freed as i64))?;
    Ok(true)
}

/// Unlink under the writer, but let Linux reclaim the last reference
/// after releasing it. Closing an O_PATH handle cannot affect a new file
/// another writer has since published at the same name.
#[derive(Default)]
struct DeferredClose {
    files: Vec<fs::File>,
    #[cfg(target_os = "linux")]
    pin_limits: Option<(usize, i32)>,
}

impl DeferredClose {
    #[cfg(target_os = "linux")]
    fn pin(&mut self, path: &Path) {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;

        // One capacity batch can evict 64 entries, and even one entry
        // can drop millions of objects. Cap pins per writer and stop at
        // half the descriptor budget across all its concurrent workers.
        let (max_pins, ceiling) = *self.pin_limits.get_or_insert_with(|| {
            let mut limit: libc::rlimit = unsafe { std::mem::zeroed() };
            if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } != 0 {
                return (0, 0);
            }
            match limit.rlim_cur {
                0..=255 => (0, 0),
                256..=1023 => (16, 128),
                _ => (64, 512),
            }
        });
        if self.files.len() >= max_pins {
            return;
        }
        match fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
            .open(path)
        {
            Ok(file) if file.as_raw_fd() < ceiling => self.files.push(file),
            _ => self.pin_limits = Some((0, 0)),
        }
    }

    fn unlink(&mut self, path: &Path) {
        #[cfg(target_os = "linux")]
        self.pin(path);
        let _ = fs::remove_file(path);
    }
}

/// Keep small trims in memory. Explicit GC can drop millions of objects,
/// so spill complete batches to an anonymous file in the cache. Only a
/// verified batch may supply names for deletion. Any unreadable remainder
/// is unindexed and will be collected by the ordinary stray sweep.
const UNLINK_BATCH: usize = 8192;

#[derive(Default)]
struct PendingUnlinks {
    dir: PathBuf,
    records: Vec<[u8; 33]>,
    spill: Option<fs::File>,
}

impl PendingUnlinks {
    fn push(&mut self, digest: &Digest, packed: bool) -> std::io::Result<()> {
        if self.records.len() == UNLINK_BATCH {
            if self.spill.is_none() {
                self.spill = Some(tempfile::tempfile_in(&self.dir)?);
            }
            let file = self.spill.as_mut().unwrap();
            let batch = self.records.as_flattened();
            file.write_all(blake3::hash(batch).as_bytes())?;
            file.write_all(batch)?;
            self.records.clear();
        }
        let mut record = [0; 33];
        record[..32].copy_from_slice(digest);
        record[32] = u8::from(packed);
        self.records.push(record);
        Ok(())
    }

    fn unlink(mut self, deferred: &mut DeferredClose) -> u64 {
        let mut unlink = |records: &[[u8; 33]]| {
            for record in records {
                let (digest, packed) = record.split_first_chunk::<32>().unwrap();
                deferred.unlink(&object_path(&self.dir, digest, packed[0] != 0));
            }
        };
        unlink(&self.records);
        let mut attempts = self.records.len() as u64;
        if let Some(mut file) = self.spill
            && file.rewind().is_ok()
        {
            self.records.resize(UNLINK_BATCH, [0; 33]);
            let mut checksum = [0; 32];
            while file.read_exact(&mut checksum).is_ok() {
                let bytes = self.records.as_flattened_mut();
                if file.read_exact(bytes).is_err() || blake3::hash(bytes).as_bytes() != &checksum {
                    break;
                }
                unlink(&self.records);
                attempts += UNLINK_BATCH as u64;
            }
        }
        attempts
    }
}

#[derive(Default)]
#[must_use = "pass removals to WriteGuard::record_removals before committing"]
pub struct Removals {
    pub entries: u64,
    pub pending: bool,
    pub force_sync: bool,
    elapsed: Duration,
    unlinks: u64,
    unlink_time: Duration,
    files: Option<Box<PendingUnlinks>>,
}

impl Removals {
    pub fn retire(rw: &mut RwTxn<'_>, tables: &Tables, dir: &Path, key: &Digest) -> Result<Self> {
        let started = Instant::now();
        let mut removed = Self::default();
        removed.remove(rw, tables, dir, key)?;
        removed.elapsed = started.elapsed();
        Ok(removed)
    }

    fn remove(
        &mut self,
        rw: &mut RwTxn<'_>,
        tables: &Tables,
        dir: &Path,
        key: &Digest,
    ) -> Result<bool> {
        let removed = remove_entry_with(rw, tables, key, |digest, obj| {
            let files = self.files.get_or_insert_with(|| {
                Box::new(PendingUnlinks {
                    dir: dir.to_owned(),
                    ..PendingUnlinks::default()
                })
            });
            files.push(digest, obj.packed)?;
            self.unlinks += 1;
            Ok(())
        })?;
        self.entries += u64::from(removed);
        Ok(removed)
    }

    pub fn replace_state(
        &mut self,
        rw: &mut RwTxn<'_>,
        tables: &Tables,
        dir: &Path,
        recipe: &Digest,
        published: &Digest,
        earlier: &[crate::cas::Candidate],
    ) -> Result<()> {
        let started = Instant::now();
        for old in earlier {
            if old.key != *published
                && rw
                    .get(tables.entries, &old.key)?
                    .and_then(EntryRow::decode)
                    .is_some_and(|row| &row.recipe == recipe)
            {
                self.remove(rw, tables, dir, &old.key)?;
            }
        }
        self.elapsed += started.elapsed();
        Ok(())
    }

    fn unlink_committed(&mut self, deferred: &mut DeferredClose) {
        if let Some(files) = self.files.take() {
            let started = Instant::now();
            self.unlinks = files.unlink(deferred);
            self.unlink_time = started.elapsed();
            self.elapsed += self.unlink_time;
        }
    }
}

/// Enforce the per-recipe `VARIANTS` cap by dropping oldest entries beyond `keep`.
pub fn trim_recipe_variants(
    rw: &mut RwTxn<'_>,
    tables: &Tables,
    dir: &Path,
    recipe: &Digest,
    keep: usize,
) -> Result<Removals> {
    let started = Instant::now();
    let mut result = Removals::default();
    let mut surplus = Vec::new();
    {
        let mut seek = [0u8; 48];
        seek[0..32].copy_from_slice(recipe);
        let mut cur = rw.cursor(tables.entries_by_recipe)?;
        let mut item = cur.set_range(&seek)?;
        let mut count = 0usize;
        while let Some((k, v)) = item {
            if k.len() != 48 || &k[0..32] != recipe {
                break;
            }
            count += 1;
            if count > keep && v.len() == 40 {
                let key: Digest = v[0..32].try_into().unwrap();
                surplus.push(key);
            }
            item = cur.next()?;
        }
    }
    for key in surplus {
        result.remove(rw, tables, dir, &key)?;
    }
    result.elapsed = started.elapsed();
    Ok(result)
}

/// Keep the hard ceiling in every publication. Once under it, share
/// further trimming to the lower target across subsequent publications.
/// Explicit GC passes the same limit and target and always finishes here.
pub fn evict_entries(
    rw: &mut RwTxn<'_>,
    tables: &Tables,
    dir: &Path,
    effective_limit: u64,
    effective_target: u64,
    now_us: i64,
) -> Result<Removals> {
    const PENDING: &[u8] = b"capacity_trim_limit";
    let started = Instant::now();
    let mut result = Removals::default();
    let mut used = usage_rw(rw, tables)?;
    let pending = get_u64_setting_rw(rw, tables, PENDING)?;
    let continuing = pending == Some(effective_limit) && effective_target < effective_limit;
    if used <= effective_limit && (!continuing || used <= effective_target) {
        if pending.is_some() {
            rw.del(tables.settings, PENDING)?;
        }
        result.elapsed = started.elapsed();
        return Ok(result);
    }
    let before = used;
    const EVICT_WINDOW: usize = 2048;
    const EVICT_BATCH: usize = 64;
    // Maximum cost-density protection bonus (+24 hours) for compact, high-value
    // shared crates, tiny C/asm tool objects, and whole-build manifests.
    const MAX_DENSITY_BONUS_US: i64 = 86_400_000_000;
    // Entries touched within the last 60 s are strictly protected ahead of any
    // bonused older entry so brand-new results are never evicted prematurely.
    const FRESH_FLOOR_US: i64 = MAX_DENSITY_BONUS_US + 60_000_000;
    let cutoff = now_us - 60_000_000;
    while used > effective_target {
        // Sample up to 2,048 oldest entries by `used` timestamp and rank them by
        // KiB-accurate cost-density (`cost_ms / MiB`, up to +24 h) so compact
        // shared dependencies, tiny C `.o` files, and whole-build manifests
        // outrank multi-hundred-MiB one-off linked binaries and stale saved state.
        let mut raw_window: Vec<(i64, u64, Digest, Digest, i64, Option<u64>)> =
            Vec::with_capacity(EVICT_WINDOW);
        {
            let mut cur = rw.cursor(tables.entries_by_lru)?;
            let mut item = cur.first()?;
            while let Some((k, v)) = item {
                if k.len() == 16 && (v.len() == 72 || v.len() == 80) {
                    let entry_used = u64::from_be_bytes(k[0..8].try_into().unwrap()) as i64;
                    let id = u64::from_be_bytes(k[8..16].try_into().unwrap());
                    let key: Digest = v[0..32].try_into().unwrap();
                    let recipe: Digest = v[32..64].try_into().unwrap();
                    let cost_ms = i64::from_le_bytes(v[64..72].try_into().unwrap());
                    let stored_bytes =
                        (v.len() == 80).then(|| u64::from_le_bytes(v[72..80].try_into().unwrap()));
                    raw_window.push((entry_used, id, key, recipe, cost_ms, stored_bytes));
                    if raw_window.len() >= EVICT_WINDOW {
                        break;
                    }
                }
                item = cur.next()?;
            }
        }
        if raw_window.is_empty() {
            break;
        }
        let mut window: Vec<(i64, u64, Digest, Digest)> = Vec::with_capacity(raw_window.len());
        for (entry_used, id, key, recipe, cost_ms, stored_opt) in raw_window {
            let stored_bytes = match stored_opt {
                Some(b) => b,
                None => entry_stored_bytes(rw, tables, id)?,
            };
            // Legacy whole-build manifests stored the sum of all shared
            // refcounted outputs (>= 64 outputs, often multi-GiB) in
            // `entries_by_lru`. Removing a whole-build manifest frees only its
            // small metadata while destroying whole-build hits, so score it by
            // its metadata footprint instead of its shared output sum.
            let effective_bytes = if stored_bytes >= (64 << 20)
                && rw
                    .get(tables.entry_outputs, &id.to_be_bytes())?
                    .is_some_and(|blob| blob.len() >= 64 * 32)
            {
                rw.get(tables.entries, &key)?
                    .and_then(EntryRow::decode)
                    .map_or(256 << 10, |row| row.meta_len.max(4096))
            } else {
                stored_bytes
            };
            let score = if entry_used >= cutoff {
                entry_used.saturating_add(FRESH_FLOOR_US)
            } else {
                let denom = effective_bytes.max(4096) as u128;
                let density_ms_per_mib = (cost_ms.max(1) as u128).saturating_mul(1 << 20) / denom;
                // 1,000 ms/MiB => +1,000 s (~16.7 min), capped at +24 hours.
                let bonus = density_ms_per_mib
                    .saturating_mul(1_000_000)
                    .min(MAX_DENSITY_BONUS_US as u128) as i64;
                entry_used.saturating_add(bonus)
            };
            window.push((score, id, key, recipe));
        }
        if window.len() > EVICT_BATCH {
            window.select_nth_unstable_by_key(EVICT_BATCH, |&(score, id, _, _)| (score, id));
            window.truncate(EVICT_BATCH);
        }
        window.sort_unstable_by_key(|&(score, id, _, _)| (score, id));
        let mut removed_any = false;
        for (_, _, key, recipe) in window {
            put_reason(
                rw,
                tables,
                &recipe,
                now_us,
                "a prior result was evicted for cache capacity",
            )?;
            if result.remove(rw, tables, dir, &key)? {
                put_evicted_key(rw, tables, &key, now_us)?;
                removed_any = true;
            }
            used = usage_rw(rw, tables)?;
            if used <= effective_target
                || (used <= effective_limit && result.entries >= EVICT_BATCH as u64)
            {
                break;
            }
        }
        if !removed_any || used <= effective_limit {
            break;
        }
    }
    result.pending = used > effective_target && used <= effective_limit;
    // Small, frequent trims share the steady sync deadline with other
    // publications. Finish a full batch or a multi-batch trim with a sync
    // so the pages retired by a large cleanup can be reused promptly.
    result.force_sync = !result.pending
        && result.entries > 0
        && (continuing
            || result.entries >= EVICT_BATCH as u64
            || result.unlinks >= EVICT_BATCH as u64);
    if result.pending {
        if !continuing {
            set_u64_setting(rw, tables, PENDING, effective_limit)?;
        }
    } else if pending.is_some() {
        rw.del(tables.settings, PENDING)?;
    }
    if result.entries > 0 {
        add_counter(rw, tables, b"evicted", result.entries as i64)?;
        add_counter(
            rw,
            tables,
            b"evicted_bytes",
            before.saturating_sub(used) as i64,
        )?;
    }
    result.elapsed = started.elapsed();
    Ok(result)
}

// ---- targets & aux helpers -------------------------------------------------

pub const MAX_TARGET_PATH_BYTES: usize = 1024;

pub fn encode_target_path(target: &Path) -> Option<Vec<u8>> {
    let canonical = fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
    let bytes = canonical.as_os_str().as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_TARGET_PATH_BYTES {
        return None;
    }
    Some(bytes.to_vec())
}

pub fn target_sweep_due(
    ro: &RoTxn<'_>,
    tables: &Tables,
    target: &Path,
    interval: Duration,
) -> bool {
    if interval.is_zero() {
        return true;
    }
    let Some(key) = encode_target_path(target) else {
        return true;
    };
    let Ok(Some(val)) = ro.get(tables.targets, &key) else {
        return true;
    };
    if val.len() != 32 {
        return true;
    }
    let last_sweep = i64::from_le_bytes(val[24..32].try_into().unwrap());
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    now_secs.saturating_sub(last_sweep) >= interval.as_secs() as i64
}

/// Only index operations belong under the writer lease. Callers resolve
/// target names before admission and run expiry once per transaction.
pub fn record_target(
    rw: &mut RwTxn<'_>,
    tables: &Tables,
    key: &[u8],
    dirs: u64,
    bytes: u64,
    now_secs: i64,
    swept: bool,
) -> Result<()> {
    if dirs == 0 && bytes == 0 && !swept {
        let _ = rw.del(tables.targets, key)?;
    } else {
        let last_sweep = if swept {
            now_secs
        } else {
            rw.get(tables.targets, key)?
                .and_then(|v| {
                    (v.len() == 32).then(|| i64::from_le_bytes(v[24..32].try_into().unwrap()))
                })
                .unwrap_or(0)
        };
        let mut val = [0u8; 32];
        val[0..8].copy_from_slice(&dirs.to_le_bytes());
        val[8..16].copy_from_slice(&bytes.to_le_bytes());
        val[16..24].copy_from_slice(&now_secs.to_le_bytes());
        val[24..32].copy_from_slice(&last_sweep.to_le_bytes());
        rw.put(tables.targets, key, &val)?;
    }
    Ok(())
}

pub fn expire_targets(rw: &mut RwTxn<'_>, tables: &Tables, now_secs: i64) -> Result<()> {
    // Inline expiry of targets untouched for >7 days.
    let cutoff = now_secs - 7 * 86_400;
    let mut stale = Vec::new();
    {
        let mut cur = rw.cursor(tables.targets)?;
        let mut item = cur.first()?;
        while let Some((k, v)) = item {
            if v.len() == 32 {
                let updated = i64::from_le_bytes(v[16..24].try_into().unwrap());
                if updated < cutoff {
                    stale.push(k);
                }
            }
            item = cur.next()?;
        }
    }
    for k in stale {
        let _ = rw.del(tables.targets, &k)?;
    }
    Ok(())
}

pub fn aux_get(ro: &RoTxn<'_>, tables: &Tables, kind: u8, key: &[u8]) -> Option<(i64, Vec<u8>)> {
    let mut full = Vec::with_capacity(1 + key.len());
    full.push(kind);
    full.extend_from_slice(key);
    let raw = ro.get(tables.aux, &full).ok()??;
    if raw.len() < 8 {
        return None;
    }
    let at = i64::from_le_bytes(raw[0..8].try_into().ok()?);
    Some((at, raw[8..].to_vec()))
}

pub fn aux_put(
    rw: &mut RwTxn<'_>,
    tables: &Tables,
    kind: u8,
    key: &[u8],
    at_secs: i64,
    payload: &[u8],
) -> Result<()> {
    let mut full = Vec::with_capacity(1 + key.len());
    full.push(kind);
    full.extend_from_slice(key);
    let mut val = Vec::with_capacity(8 + payload.len());
    val.extend_from_slice(&at_secs.to_le_bytes());
    val.extend_from_slice(payload);
    rw.put(tables.aux, &full, &val)?;
    let count = rw.entries(tables.aux)?;
    if count > AUX_MAX_ENTRIES {
        let mut entries = Vec::with_capacity(count as usize);
        let mut selections = Vec::new();
        {
            // Only the timestamp is needed under the shared writer. A
            // selection can have another 128 KiB after that timestamp.
            let mut cur = rw.cursor(tables.aux)?.limit_values(8);
            let mut item = cur.first()?;
            while let Some((k, v)) = item {
                let at = if v.len() >= 8 {
                    i64::from_le_bytes(v[0..8].try_into().unwrap())
                } else {
                    0
                };
                if k.first() == Some(&AUX_KIND_TEST_FILES) {
                    selections.push((at, k));
                } else {
                    entries.push((at, k));
                }
                item = cur.next()?;
            }
        }
        if selections.len() > KEEP_TEST_SELECTIONS {
            selections.sort_unstable_by_key(|(at, _)| std::cmp::Reverse(*at));
            entries.extend(selections.into_iter().skip(KEEP_TEST_SELECTIONS));
        }
        entries.sort_unstable_by_key(|(at, _)| *at);
        let drop_n = count - AUX_MAX_ENTRIES * 3 / 4;
        for (_, k) in entries.into_iter().take(drop_n as usize) {
            let _ = rw.del(tables.aux, &k)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::FileExt;

    #[test]
    fn auxiliary_churn_keeps_a_bounded_set_of_recent_test_selections() {
        let tmp = tempfile::tempdir().unwrap();
        let (env, tables) = open_index(tmp.path()).unwrap();
        let mut rw = env.begin_rw().unwrap();
        // Keep the newest 256 compact selections through two consecutive
        // trims during a burst of compiler state publication.
        for i in 0..300u64 {
            aux_put(
                &mut rw,
                &tables,
                AUX_KIND_TEST_FILES,
                &i.to_le_bytes(),
                i as i64,
                b"selection",
            )
            .unwrap();
        }
        for i in 0..5000u64 {
            aux_put(
                &mut rw,
                &tables,
                AUX_KIND_STATE_ORIGIN,
                &i.to_le_bytes(),
                300,
                b"origin",
            )
            .unwrap();
        }
        assert!(rw.entries(tables.aux).unwrap() <= AUX_MAX_ENTRIES);
        rw.commit().unwrap();
        let ro = env.begin_ro().unwrap();
        for i in 0..300u64 {
            let record = aux_get(&ro, &tables, AUX_KIND_TEST_FILES, &i.to_le_bytes());
            assert_eq!(record.is_some(), i >= 44, "selection {i}");
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn closing_unlinked_objects_cannot_remove_a_replacement() {
        use std::os::unix::fs::MetadataExt;
        use std::process::Command;
        // Exercise the real descriptor limit in a fresh process, isolated
        // from other tests opening files or starting compilers.
        const CHILD: &str = "JATO_TEST_CLOSE_LIMIT";
        let mut limit: libc::rlimit = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) },
            0
        );
        let Ok(requested) = std::env::var(CHILD) else {
            for count in [32, 256, 1024] {
                if count <= limit.rlim_cur {
                    let out = Command::new(std::env::current_exe().unwrap())
                        .args([
                            "--exact",
                            "index::tests::closing_unlinked_objects_cannot_remove_a_replacement",
                        ])
                        .env(CHILD, count.to_string())
                        .output()
                        .unwrap();
                    assert!(out.status.success(), "{out:?}");
                    assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
                }
            }
            return;
        };
        limit.rlim_cur = requested.parse().unwrap();
        assert_eq!(
            unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const limit) },
            0
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("object");
        let mut deferred = DeferredClose::default();
        for _ in 0..80 {
            fs::write(&path, b"old").unwrap();
            deferred.unlink(&path);
            assert!(!path.exists());
        }
        assert_eq!(
            deferred.files.len(),
            match limit.rlim_cur {
                32 => 0,
                256 => 16,
                _ => 64,
            }
        );
        fs::write(&path, b"new").unwrap();
        for file in &deferred.files {
            assert_eq!(file.metadata().unwrap().nlink(), 0);
        }
        drop(deferred);
        assert_eq!(fs::read(&path).unwrap(), b"new");
    }

    #[test]
    fn large_removals_spill_in_checked_batches() {
        let dir = tempfile::tempdir().unwrap();
        let first = object_path(dir.path(), &[1; 32], true);
        let last = object_path(dir.path(), &[2; 32], false);
        for path in [&first, &last] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
        }
        for corrupt in [false, true] {
            let mut files = PendingUnlinks {
                dir: dir.path().to_owned(),
                ..PendingUnlinks::default()
            };
            fs::write(&first, b"packed").unwrap();
            fs::write(&last, b"raw").unwrap();
            for _ in 0..UNLINK_BATCH {
                files.push(&[1; 32], true).unwrap();
            }
            files.push(&[2; 32], false).unwrap();
            assert_eq!(files.records.len(), 1);
            if corrupt {
                // A bad record anywhere must disqualify the entire batch.
                files
                    .spill
                    .as_ref()
                    .unwrap()
                    .write_all_at(&[3], 32)
                    .unwrap();
            }
            assert!(first.exists() && last.exists());
            assert_eq!(
                files.unlink(&mut DeferredClose::default()),
                if corrupt { 1 } else { UNLINK_BATCH as u64 + 1 }
            );
            assert_eq!(first.exists(), corrupt);
            assert!(!last.exists());
        }
    }
}
