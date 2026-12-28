//! Typed `libmdbx` index layer for Jato's content-addressed cache (`index-v3.mdbx`).
//!
//! Replaces SQLite completely:
//! - Wait-free zero-copy mmap reads shared across all concurrent processes.
//! - Inline O(1) object reference counting (`objects.refcount`) and live
//!   byte/count aggregates (`_stored_bytes`, `_logical_bytes`, `_raw_bytes`,
//!   `_object_count`, `_entry_count`) without scanning the object table.
//! - O(K) LRU eviction with 60 s age-tiered `cost_ms` protection.
//! - Inline expiry of `ran` markers (>14 d),
//!   `targets` (>7 d), and `aux` cap (4096), plus automatic page recycling in
//!   `libmdbx`.

#[cfg(test)]
use crate::cas::object_path;
use crate::mdbx::{Dbi, Env, Geometry, RoTxn, RwTxn};
use crate::ofd_lock::{IndexLock, OfdLock};
use crate::scan::Digest;
use crate::target_cleanup::Directory;
use anyhow::{Context, Result};
use std::collections::{BTreeMap, BinaryHeap, HashMap};
use std::fs;
use std::io::{Read, Seek, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(target_os = "linux")]
pub(crate) mod room;

pub const ENTRY_OVERHEAD: u64 = 512;
pub const RAN_MAX_AGE_US: i64 = 14 * 86_400_000_000;
const AUX_MAX_ENTRIES: u64 = 4096;
// A single large build can write thousands of state origins. Reserve at
// most 1/16 of the existing budget for recent self-contained selections.
const KEEP_TEST_SELECTIONS: usize = AUX_MAX_ENTRIES as usize / 16;
// Repeating a capability probe can block every compiler behind the
// same per-program lock and then the shared writer. Reserve at most
// 1/64 of the existing budget for the newest probe answers.
const KEEP_PROBES: usize = AUX_MAX_ENTRIES as usize / 64;

pub const AUX_KIND_MARK: u8 = 1;
pub const AUX_KIND_PROBE: u8 = 2;
// Earlier indexes use kind 3. Leave those rows to normal auxiliary eviction.
pub const AUX_KIND_STATE_ORIGIN: u8 = 4;
pub const AUX_KIND_TEST_MARKERS: u8 = 5;
pub const AUX_KIND_TEST_FILES: u8 = 6;
#[cfg(target_os = "linux")]
pub(crate) const AUX_KIND_DEV_LAUNCH: u8 = 7;
// A checkout's latest managed snapshot, never a seed for ordinary Cargo.
pub(crate) const DEV_BUILD: u8 = 4;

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
    pub targets: Dbi,
    pub aux: Dbi,
    /// Sealed script-file lists and older entries awaiting bounded cleanup.
    pub check_plans: Dbi,
    /// What each record has earned, by entry id (`retain.rs`).
    pub entry_notes: Dbi,
    /// What each recipe and kind of record has shown.
    pub learned: Dbi,
    /// Records given up for room, by key, and by the time they went.
    pub ghosts: Dbi,
    pub ghosts_by_at: Dbi,
    /// When each plan was last written, by plan and by time (`plans.rs`).
    pub plan_times: Dbi,
    /// Large entries (`stored_bytes >= LARGE_ENTRY_BYTES`), ordered largest
    /// first (`(!stored_bytes, id) -> key`), so retention sampling always
    /// considers multi-megabyte records and whole builds even in caches with
    /// tens of thousands of tiny entries (`retain.rs`).
    pub entries_by_bytes: Dbi,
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
            targets: ro.open_db("targets")?,
            aux: ro.open_db("aux")?,
            check_plans: ro.open_db("check_plans")?,
            entry_notes: ro.open_db("entry_notes")?,
            learned: ro.open_db("learned")?,
            ghosts: ro.open_db("ghosts")?,
            ghosts_by_at: ro.open_db("ghosts_by_at")?,
            plan_times: ro.open_db("plan_times")?,
            entries_by_bytes: ro.open_db("entries_by_bytes")?,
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
            targets: rw.open_or_create_db("targets")?,
            aux: rw.open_or_create_db("aux")?,
            check_plans: rw.open_or_create_db("check_plans")?,
            entry_notes: rw.open_or_create_db("entry_notes")?,
            learned: rw.open_or_create_db("learned")?,
            ghosts: rw.open_or_create_db("ghosts")?,
            ghosts_by_at: rw.open_or_create_db("ghosts_by_at")?,
            plan_times: rw.open_or_create_db("plan_times")?,
            entries_by_bytes: rw.open_or_create_db("entries_by_bytes")?,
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
    // A brand-new index has no earlier entries to backfill into
    // `entries_by_bytes`. An upgraded index from before this table already
    // holds `entries_by_lru` rows, so leave backfill pending for `retain`.
    if rw.scan(tables.entries_by_lru)?.first()?.is_none() {
        let _ = rw.put_if_absent(
            tables.settings,
            crate::retain::LARGE_BACKFILL,
            crate::retain::LARGE_BACKFILL_DONE,
        )?;
    }
    rw.commit()?;
    Ok((env, tables))
}

/// Drop the transaction before the OFD lock, including on errors. Report
/// timing only after releasing both so the log itself cannot stall writers.
pub struct WriteGuard<'env> {
    pub tx: RwTxn<'env>,
    ofd: IndexLock,
    timing: WriterTiming,
}

/// A supervisor can return a committed unit to Cargo before steady sync.
/// Transfer the open file description itself: even a process in another
/// namespace must wait for this sync before starting its next write.
struct PendingSync {
    ofd: IndexLock,
    env: Env,
    stamps: crate::stamps::StampCache,
    timing: WriterTiming,
    reason: &'static str,
}

impl PendingSync {
    fn run(mut self) {
        self.timing.sync(&self.env, &self.stamps, self.reason);
        // A later writer can itself be waiting on this worker. Never
        // queue again for the writer from here.
        self.timing.release(self.ofd, &self.stamps, false, None);
    }
}

#[derive(Default)]
enum SyncState {
    #[default]
    Idle,
    Running(
        std::sync::mpsc::SyncSender<Box<PendingSync>>,
        std::thread::JoinHandle<()>,
    ),
    Closed,
}

#[derive(Default)]
pub(crate) struct SyncWorker {
    state: std::sync::Mutex<SyncState>,
    after_cargo: std::sync::atomic::AtomicBool,
}

impl SyncWorker {
    #[cfg(target_os = "linux")]
    pub(crate) fn cargo_exited(&self) {
        self.after_cargo
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn after_cargo(&self) -> bool {
        self.after_cargo.load(std::sync::atomic::Ordering::Acquire)
    }

    fn submit(&self, task: Box<PendingSync>) {
        use std::sync::mpsc;
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(*state, SyncState::Idle) {
            let (send, receive) = mpsc::sync_channel::<Box<PendingSync>>(1);
            *state = match std::thread::Builder::new()
                .name("jato-sync".into())
                .spawn(move || {
                    for task in receive {
                        task.stamps
                            .add_counter(crate::stamps::Counter::index_worker_syncs as usize, 1);
                        task.run();
                    }
                }) {
                Ok(thread) => SyncState::Running(send, thread),
                Err(_) => SyncState::Closed,
            };
        }
        let pending = match &*state {
            SyncState::Running(send, _) => match send.try_send(task) {
                Ok(()) => return,
                Err(mpsc::TrySendError::Disconnected(t) | mpsc::TrySendError::Full(t)) => t,
            },
            _ => task,
        };
        drop(state);
        pending.run();
    }

    pub(crate) fn close(&self) {
        let state = std::mem::replace(
            &mut *self.state.lock().unwrap_or_else(|e| e.into_inner()),
            SyncState::Closed,
        );
        if let SyncState::Running(send, thread) = state {
            drop(send);
            let _ = thread.join();
        }
    }
}

impl Drop for SyncWorker {
    fn drop(&mut self) {
        self.close();
    }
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

/// A top-level supervisor owns one target at a time. Keep the maxima
/// and totals across its recorder threads. Neither the collector nor the
/// target report is touched until after releasing the writer lease.
#[derive(Default)]
struct WriterPeaks {
    leases: u64,
    total_wait_us: u128,
    total_held_us: u128,
    retire_leases: u64,
    retire_wait_us: u128,
    retire_held_us: u128,
    retire_slot_wait_us: u128,
    deferred_unlinks: u64,
    deferred_unlink_us: u128,
    close_us: u128,
    room: BTreeMap<&'static str, u64>,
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
        self.total_wait_us += wait.as_micros();
        self.total_held_us += held.as_micros();
        if sample.operation == "retire" {
            self.retire_leases += 1;
            self.retire_wait_us += wait.as_micros();
            self.retire_held_us += held.as_micros();
            if let Some(slot) = sample.retire_slot_wait {
                self.retire_slot_wait_us += slot.as_micros();
            }
        }
        // Unlinks in reserved batches and the last closes happen after
        // the writer is released. Include both resumed and direct batches.
        self.deferred_unlinks += sample.deferred_unlinks;
        self.deferred_unlink_us += sample.deferred_time.as_micros();
        self.close_us += sample.close_time.as_micros();
        if sample.committed
            && let Some((outcome, names)) = sample.room
        {
            *self.room.entry(outcome).or_default() += 1;
            if outcome == "index_room_queued" {
                *self.room.entry("index_room_names").or_default() += names;
            }
        }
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
            self.unlink = sample.held_unlink();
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
            let mut room = String::new();
            for (name, count) in peaks.room {
                use std::fmt::Write;
                let _ = write!(room, " {name}={count}");
            }
            crate::why::build_event(
                "cargo",
                &format!(
                    "index leases={} max_wait_us={} waiter={} max_held_us={} holder={} {} commit_us={} sync_us={} unlink_us={} total_wait_us={} total_held_us={} retire_leases={} retire_wait_us={} retire_held_us={} deferred_unlinks={} deferred_unlink_us={} close_us={} retire_slot_wait_us={}{room}",
                    peaks.leases,
                    peaks.wait.as_micros(),
                    peaks.waiter,
                    peaks.held.as_micros(),
                    peaks.holder,
                    peaks.phases,
                    peaks.commit.as_micros(),
                    peaks.sync.as_micros(),
                    peaks.unlink.as_micros(),
                    peaks.total_wait_us,
                    peaks.total_held_us,
                    peaks.retire_leases,
                    peaks.retire_wait_us,
                    peaks.retire_held_us,
                    peaks.deferred_unlinks,
                    peaks.deferred_unlink_us,
                    peaks.close_us,
                    peaks.retire_slot_wait_us,
                ),
            );
        }
    }
}

struct WriterTiming {
    contended: bool,
    phases: WritePhases,
    last: Instant,
    operation: &'static str,
    retire_slot_wait: Option<Duration>,
    requested: Instant,
    acquired: Instant,
    committed: bool,
    sync: Duration,
    sync_reason: Option<&'static str>,
    reader_check: Duration,
    sync_own_writers: Duration,
    readers_cleared: i32,
    sync_error: Option<anyhow::Error>,
    commit: Duration,
    released: Option<Instant>,
    deferred_unlinks: u64,
    deferred_time: Duration,
    deferred_closes: usize,
    close_time: Duration,
    removals: Option<(Removals, Removals)>,
    room: Option<(&'static str, u64)>,
}

#[cfg(all(test, target_os = "linux"))]
thread_local! {
    pub(crate) static BEFORE_SYNC: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
}

impl WriterTiming {
    fn new(
        operation: &'static str,
        requested: Instant,
        acquired: Instant,
        last: Instant,
        contended: bool,
    ) -> Self {
        Self {
            contended,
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
            sync_own_writers: Duration::ZERO,
            retire_slot_wait: None,
            readers_cleared: 0,
            sync_error: None,
            commit: Duration::ZERO,
            released: None,
            deferred_unlinks: 0,
            deferred_time: Duration::ZERO,
            deferred_closes: 0,
            close_time: Duration::ZERO,
            removals: None,
            room: None,
        }
    }

    fn sync(&mut self, env: &Env, stamps: &crate::stamps::StampCache, reason: &'static str) {
        self.sync_reason = Some(reason);
        let sync = Instant::now();
        self.readers_cleared = env.reader_check();
        self.reader_check = sync.elapsed();
        // The transaction has committed. Only retry the sync.
        let (own_writers, synced) = env.sync_timed();
        self.sync_own_writers = own_writers;
        self.sync_error = synced.err();
        self.sync = sync.elapsed();
        if self.sync_error.is_none() {
            stamps.sync_completed();
        }
    }

    // Short trims can finish under the same writer or reservation.
    // A batch that may need to reacquire the writer stays on the caller.
    fn can_sync_on_worker(&self) -> bool {
        self.removals.as_ref().is_none_or(|(variants, capacity)| {
            [variants, capacity]
                .into_iter()
                .all(|r| !r.needs_another_lease() && !r.force_sync)
        })
    }

    fn held_unlink(&self) -> Duration {
        self.removals
            .as_ref()
            .map_or(Duration::ZERO, |(variants, capacity)| {
                variants.unlink_time + capacity.unlink_time - self.deferred_time
            })
    }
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
        let slow =
            wait.max(held).max(self.deferred_time).max(self.close_time) >= Duration::from_secs(1);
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
        let mut detail = format!(
            "operation={} wait_us={} held_us={} commit_us={} sync_us={} {} committed={}",
            self.operation,
            wait.as_micros(),
            held.as_micros(),
            self.commit.as_micros(),
            self.sync.as_micros(),
            self.phases,
            self.committed
        );
        if self.operation == "retire" {
            use std::fmt::Write;
            let _ = write!(
                detail,
                " slot_wait_us={}",
                self.retire_slot_wait.unwrap_or_default().as_micros()
            );
        }
        crate::command::log("index-writer", &detail);
        if slow || self.sync_error.is_some() {
            crate::why::event("index-writer", &detail);
        }
        if let Some(reason) = self.sync_reason {
            let detail = format!(
                "operation={} reason={} reader_check_us={} readers_cleared={} env_sync_us={} sync_us={} own_writers_us={}",
                self.operation,
                reason,
                self.reader_check.as_micros(),
                self.readers_cleared,
                (self.sync - self.reader_check).as_micros(),
                self.sync.as_micros(),
                self.sync_own_writers.as_micros(),
            );
            crate::command::log("index-sync", &detail);
            if slow || self.sync_error.is_some() {
                crate::why::event("index-sync", &detail);
            }
        }
        if let Some((variants, capacity)) = &self.removals {
            let mut detail = format!(
                "operation={} variants_us={} trimmed={} capacity_us={} evicted={} pending={} contended={} unlinks={} unlink_us={} deferred_closes={} close_us={} max_entry_unlinks={} evict_rows={} evict_extra_rows={} evict_extended={} evict_extra_entries={} evict_resumed={} deferred_unlinks={} deferred_unlink_us={} evict_deferred={}",
                self.operation,
                variants.elapsed.as_micros(),
                variants.entries,
                capacity.elapsed.as_micros(),
                capacity.entries,
                capacity.pending,
                self.contended,
                if self.committed || self.operation == "retire" {
                    variants.unlinks + capacity.unlinks
                } else {
                    0
                },
                self.held_unlink().as_micros(),
                self.deferred_closes,
                self.close_time.as_micros(),
                if self.committed {
                    variants.max_entry_unlinks.max(capacity.max_entry_unlinks)
                } else {
                    0
                },
                capacity.evict_rows,
                capacity.evict_extra_rows,
                capacity.evict_extended,
                if self.committed {
                    capacity.evict_extra_entries
                } else {
                    0
                },
                capacity.evict_resumed,
                self.deferred_unlinks,
                self.deferred_time.as_micros(),
                capacity.evict_deferred,
            );
            if self.committed
                && let Some((outcome, names)) = self.room
            {
                use std::fmt::Write;
                let _ = write!(detail, " {outcome}=1 room_candidates={names}");
            }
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

#[derive(Clone, Copy)]
pub(crate) enum SyncPolicy<'a> {
    Inline,
    Worker(&'a SyncWorker),
    DeferSteady,
}

impl<'env> WriteGuard<'env> {
    pub fn begin(env: &'env Env, dir: &Path, operation: &'static str) -> Result<Self> {
        let requested = Instant::now();
        let (ofd, contended) = IndexLock::lock(dir)?;
        Self::acquired(env, ofd, operation, requested, contended)
    }

    pub fn try_begin(env: &'env Env, dir: &Path, operation: &'static str) -> Result<Option<Self>> {
        let requested = Instant::now();
        let Some(ofd) = IndexLock::try_lock(dir)? else {
            return Ok(None);
        };
        Self::acquired(env, ofd, operation, requested, false).map(Some)
    }

    fn acquired(
        env: &'env Env,
        ofd: IndexLock,
        operation: &'static str,
        requested: Instant,
        contended: bool,
    ) -> Result<Self> {
        let acquired = Instant::now();
        let tx = env.begin_rw()?;
        let last = Instant::now();
        let timing = WriterTiming::new(operation, requested, acquired, last, contended);
        Ok(Self { tx, ofd, timing })
    }

    pub(crate) fn contended(&self) -> bool {
        self.timing.contended
    }

    pub(crate) fn mark(&mut self, phase: fn(&mut WritePhases) -> &mut Duration) {
        let now = Instant::now();
        *phase(&mut self.timing.phases) += now.duration_since(self.timing.last);
        self.timing.last = now;
    }

    /// Keep the last entry's trimming and bookkeeping out of the next
    /// one's object claim time.
    pub fn begin_next_publication(&mut self) {
        self.timing.last = Instant::now();
    }

    /// A retiring batch holds only names it has removed from the
    /// object table. Before a new row can be inserted or an unindexed
    /// link claimed, drain any deletion of that same digest. A later
    /// lookup of an existing row is then sufficient on its own.
    pub fn protect_new(&mut self, digest: &Digest) -> Result<()> {
        self.ofd.protect(digest)
    }

    pub fn can_append(&self) -> bool {
        self.timing
            .removals
            .as_ref()
            .is_none_or(|(trim, capacity)| {
                trim.entries <= 16
                    && trim.unlinks <= 32
                    && trim.files.as_ref().is_none_or(|f| f.spill.is_none())
                    && capacity.entries == 0
                    && !capacity.pending
                    && capacity.files.is_none()
            })
    }

    /// A queued publisher may refer to at most 32 objects. It must
    /// never adopt a file this writer is about to unlink. Match the
    /// digest regardless of storage representation.
    pub fn can_claim(&self, linked: &[Digest]) -> bool {
        self.can_append()
            && self
                .timing
                .removals
                .as_ref()
                .and_then(|(trim, _)| trim.files.as_deref())
                .is_none_or(|files| {
                    !files
                        .records
                        .iter()
                        .any(|r| linked.contains(r.first_chunk::<32>().unwrap()))
                })
    }

    pub fn record_removals(&mut self, mut variants: Removals, mut capacity: Removals) {
        assert!(self.can_append());
        if let Some((old_trim, old_capacity)) = self.timing.removals.take() {
            variants.elapsed += old_trim.elapsed;
            if let Some(prior) = old_trim.by_kind {
                if let Some(current) = &mut variants.by_kind {
                    current.merge(&prior);
                } else {
                    variants.by_kind = Some(prior);
                }
            }
            variants.transferred += old_trim.transferred;
            variants.entries += old_trim.entries;
            variants.unlinks += old_trim.unlinks;
            variants.max_entry_unlinks = variants.max_entry_unlinks.max(old_trim.max_entry_unlinks);
            if let Some(old) = old_trim.files {
                if let Some(files) = &mut variants.files {
                    // The old tail contains at most 32 records. No more
                    // pushes follow this merge, even when the new trim
                    // has spilled complete batches to disk.
                    assert_eq!(files.dir, old.dir);
                    files.records.extend(old.records);
                } else {
                    variants.files = Some(old);
                }
            }
            capacity.elapsed += old_capacity.elapsed;
        }
        self.timing.phases.link += variants.link_time;
        self.timing.removals = Some((variants, capacity));
    }

    /// The last variant trim can already have files pending unlink.
    /// Attach capacity cleanup to the same commit without replacing it.
    pub fn record_group_eviction(&mut self, evicted: Removals) {
        let (_, capacity) = self.timing.removals.as_mut().expect("new group entry");
        assert!(capacity.entries == 0 && capacity.files.is_none() && !capacity.pending);
        *capacity = evicted;
    }

    pub fn commit_synced(self, env: &Env, stamps: &crate::stamps::StampCache) -> Result<()> {
        self.finish(env, stamps, false, || {})
    }

    pub(crate) fn commit_deferred(
        self,
        env: &Env,
        stamps: &crate::stamps::StampCache,
    ) -> Result<()> {
        self.finish_with_policy(env, stamps, false, SyncPolicy::DeferSteady, || {})
    }

    #[cfg(test)]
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
        self.finish_with_policy(env, stamps, force, SyncPolicy::Inline, on_commit)
    }

    pub(crate) fn finish_unit(
        self,
        env: &Env,
        stamps: &crate::stamps::StampCache,
        force: bool,
        worker: Option<&SyncWorker>,
        on_commit: impl FnOnce(),
    ) -> Result<()> {
        let policy = match worker {
            Some(worker) => SyncPolicy::Worker(worker),
            None => SyncPolicy::Inline,
        };
        self.finish_with_policy(env, stamps, force, policy, on_commit)
    }

    pub(crate) fn finish_with_policy(
        self,
        env: &Env,
        stamps: &crate::stamps::StampCache,
        force: bool,
        policy: SyncPolicy<'_>,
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
        if committed.is_ok() {
            on_commit();
            timing.committed = true;
            #[cfg(all(test, target_os = "linux"))]
            if let Some(check) = BEFORE_SYNC.take() {
                check();
            }
            // Cargo may have exited while a recorder queued for the
            // writer or prepared this commit. Decide under the lease.
            let policy = match policy {
                SyncPolicy::Worker(worker) if worker.after_cargo() => SyncPolicy::DeferSteady,
                other => other,
            };
            let due = match policy {
                SyncPolicy::DeferSteady => stamps.sync_due_deferred(force),
                SyncPolicy::Inline | SyncPolicy::Worker(_) => stamps.sync_due(force),
            };
            if let Some(reason) = due {
                if let SyncPolicy::Worker(worker) = policy
                    && matches!(reason, "commits" | "elapsed")
                    && timing.can_sync_on_worker()
                {
                    worker.submit(Box::new(PendingSync {
                        ofd,
                        env: env.clone(),
                        stamps: stamps.clone(),
                        timing,
                        reason,
                    }));
                    return committed;
                }
                timing.sync(env, stamps, reason);
            }
        } else {
            drop(on_commit);
        }
        let mut separate = Vec::new();
        timing.release(ofd, stamps, force, Some(&mut separate));
        // Re-enter with no writer transaction or reservation held. Each
        // batch has to check whether another writer has claimed its names.
        for files in separate {
            files.resume(env, stamps);
        }
        committed
    }
}

impl WriterTiming {
    /// The reservation and any deferred file handles travel with the
    /// commit. Only a caller outside the sync worker can resume a batch
    /// later under a new lease.
    fn release(
        mut self,
        ofd: IndexLock,
        stamps: &crate::stamps::StampCache,
        force: bool,
        mut separate: Option<&mut Vec<PendingUnlinks>>,
    ) {
        let mut deferred = DeferredClose::default();
        let mut handed_off = None;
        if self.committed
            && let Some((variants, capacity)) = &mut self.removals
        {
            let publish = matches!(self.operation, "publish" | "remote_publish");
            // If the batches do not fit together, give the larger
            // reservable group the chance to release the writer.
            let rank = |b: &Removals| (b.in_memory_names().is_some(), b.unlinks);
            let (first, last) = if rank(variants) > rank(capacity) {
                (capacity, variants)
            } else {
                (variants, capacity)
            };
            let together = publish
                && first.unlinks != 0
                && first
                    .in_memory_names()
                    .zip(last.in_memory_names())
                    .is_some_and(|(a, b)| ofd.defer(a, b));
            if together {
                handed_off = Some(Instant::now());
            }
            if publish
                && !together
                && let Some(batches) = separate.as_deref_mut()
            {
                first.split_large(batches);
            }
            first.unlink_committed(&mut deferred, together);
            if together {
                self.deferred_unlinks = first.unlinks;
                self.deferred_time = first.unlink_time;
            } else if publish
                && let Some(names) = last.in_memory_names()
                && ofd.defer(names, &[])
            {
                handed_off = Some(Instant::now());
            }
            if publish
                && handed_off.is_none()
                && let Some(batches) = separate
            {
                last.split_large(batches);
            }
            last.unlink_committed(&mut deferred, handed_off.is_some());
            if handed_off.is_some() {
                self.deferred_unlinks += last.unlinks;
                self.deferred_time += last.unlink_time;
            }
        }
        drop(ofd);
        let released = handed_off.unwrap_or_else(Instant::now);
        self.released = Some(released);
        self.deferred_closes = deferred.files.len();
        if self.deferred_closes != 0 {
            let closing = Instant::now();
            drop(deferred);
            self.close_time = closing.elapsed();
        }
        if self.committed {
            self.report(stamps, released, force);
        }
    }

    fn report(&self, stamps: &crate::stamps::StampCache, released: Instant, force: bool) {
        let wait = self.acquired.duration_since(self.requested);
        let held = released.duration_since(self.acquired);
        use crate::stamps::Counter;
        let count = |key: Counter, value| stamps.add_counter(key as usize, value);
        let micros = |key, duration: Duration| count(key, duration.as_micros() as u64);
        if let Some(slot) = self.retire_slot_wait {
            count(Counter::index_retire_slot_waits, 1);
            micros(Counter::index_retire_slot_wait_us, slot);
        }
        micros(Counter::index_begin_us, self.phases.begin);
        micros(Counter::index_claim_us, self.phases.claim);
        micros(Counter::index_check_us, self.phases.check);
        micros(Counter::index_insert_us, self.phases.insert);
        micros(Counter::index_link_us, self.phases.link);
        micros(Counter::index_storage_us, self.phases.storage);
        if let Some((variants, capacity)) = &self.removals {
            use crate::stamps::RemovalReason;
            if let Some(by_kind) = &capacity.by_kind {
                by_kind.publish(stamps, RemovalReason::Capacity);
            }
            if let Some(by_kind) = &variants.by_kind {
                let cause = if self.operation == "retire" {
                    RemovalReason::Retired
                } else {
                    RemovalReason::Superseded
                };
                by_kind.publish(stamps, cause);
            }
            let unlink = variants.unlink_time + capacity.unlink_time;
            // Each trim trace includes its post-commit unlinks. Split
            // those out for non-overlapping totals across the cache.
            micros(
                Counter::index_trim_us,
                variants.elapsed + capacity.elapsed - unlink,
            );
            count(Counter::index_transferred, variants.transferred);
            count(Counter::index_unlinks, variants.unlinks + capacity.unlinks);
            count(Counter::index_evict_rows, capacity.evict_rows);
            count(Counter::index_evict_extra_rows, capacity.evict_extra_rows);
            count(Counter::index_evict_extended, capacity.evict_extended);
            count(Counter::index_evict_resumed, capacity.evict_resumed);
            count(Counter::index_evict_deferred, capacity.evict_deferred);
            count(
                Counter::index_evict_extra_entries,
                capacity.evict_extra_entries,
            );
            micros(Counter::index_unlink_us, self.held_unlink());
            if self.deferred_unlinks > 0 {
                count(Counter::index_deferred_unlinks, self.deferred_unlinks);
                micros(Counter::index_deferred_unlink_us, self.deferred_time);
            }
            micros(Counter::index_close_us, self.close_time);
        }
        stamps.note_writer(
            self.operation,
            crate::stamps::WriterStats {
                writes: 1,
                contended: u64::from(self.contended),
                wait_us: wait.as_micros() as u64,
                held_us: held.as_micros() as u64,
                commit_us: self.commit.as_micros() as u64,
                syncs: u64::from(self.sync_reason.is_some()),
                sync_us: self.sync.as_micros() as u64,
                unlink_us: self.held_unlink().as_micros() as u64,
            },
        );
        if self.committed {
            count(Counter::index_writes, 1);
        }
        micros(Counter::index_wait_us, wait);
        micros(Counter::index_held_us, held);
        micros(Counter::index_commit_us, self.commit);
        if let Some(reason) = self.sync_reason {
            match reason {
                "elapsed" => count(Counter::index_elapsed_syncs, 1),
                "commits" => count(Counter::index_commit_syncs, 1),
                "retry" => count(Counter::index_sync_retries, 1),
                _ => {}
            }
            micros(Counter::index_sync_us, self.sync);
            count(Counter::index_syncs, 1);
            count(Counter::index_forced_syncs, u64::from(force));
            count(
                Counter::index_sync_failures,
                u64::from(self.sync_error.is_some()),
            );
        }
        count(Counter::index_long_waits, u64::from(wait.as_secs() > 0));
        count(Counter::index_long_holds, u64::from(held.as_secs() > 0));
        if matches!(self.operation, "publish" | "remote_publish") {
            micros(Counter::index_publish_us, held);
        }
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
    pub fn lookup(rw: &RwTxn<'_>, tables: &Tables, digest: &Digest) -> Result<Option<Self>> {
        rw.get(tables.objects, digest)?
            .map(|bytes| Self::decode(bytes).context("invalid object row"))
            .transpose()
    }

    /// A new verified copy can have a different physical representation.
    /// Neither the logical bytes nor any existing references change.
    pub fn refill(
        self,
        rw: &mut RwTxn<'_>,
        tables: &Tables,
        digest: &Digest,
        size: u64,
        stored: u64,
        packed: bool,
    ) -> Result<Self> {
        anyhow::ensure!(
            size == self.size && (packed || stored == size),
            "inconsistent object size"
        );
        let updated = Self {
            stored,
            packed,
            ..self
        };
        if packed != self.packed || stored != self.stored {
            let old = i64::try_from(self.stored)?;
            let new = i64::try_from(stored)?;
            let raw = if packed { 0 } else { new };
            let was_raw = if self.packed { 0 } else { old };
            rw.put(tables.objects, digest, &updated.encode())?;
            add_counter(rw, tables, b"bytes", new - old)?;
            add_counter(rw, tables, b"_stored_bytes", new - old)?;
            add_counter(rw, tables, b"_raw_bytes", raw - was_raw)?;
        }
        Ok(updated)
    }

    pub fn encode(&self) -> [u8; 25] {
        let mut out = [0u8; 25];
        out[0..8].copy_from_slice(&self.size.to_le_bytes());
        out[8..16].copy_from_slice(&self.stored.to_le_bytes());
        out[16..24].copy_from_slice(&self.refcount.to_le_bytes());
        out[24] = u8::from(self.packed);
        out
    }

    pub fn decode(raw: &[u8]) -> Option<Self> {
        if raw.len() != 25 || raw[24] > 1 {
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

pub const LARGE_ENTRY_BYTES: u64 = 1 << 20;

pub fn bytes_idx_key(stored_bytes: u64, id: u64) -> [u8; 16] {
    let mut k = [0u8; 16];
    k[0..8].copy_from_slice(&(!stored_bytes).to_be_bytes());
    k[8..16].copy_from_slice(&id.to_be_bytes());
    k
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
pub fn entry_stored_bytes(
    rw: &impl crate::retain::Reads,
    tables: &Tables,
    entry_id: u64,
) -> Result<u64> {
    let Some(blob) = rw.read(tables.entry_outputs, &entry_id.to_be_bytes())? else {
        return Ok(0);
    };
    let mut total = 0u64;
    for chunk in blob.as_chunks::<32>().0 {
        if let Some(obj) = rw.read(tables.objects, chunk)?.and_then(ObjectRow::decode) {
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

#[cfg(test)]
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
    counter(ro, tables, name)
}

pub fn get_counter_rw(rw: &RwTxn<'_>, tables: &Tables, name: &[u8]) -> Result<i64> {
    counter(rw, tables, name)
}

fn counter(view: &impl crate::retain::Reads, tables: &Tables, name: &[u8]) -> Result<i64> {
    Ok(view
        .read(tables.counters, name)?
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

/// A delayed compiler hint can share its two-byte bucket with a more
/// recent eviction, a test backoff or another command's explanation.
pub fn put_pending_reason(
    rw: &mut RwTxn<'_>,
    tables: &Tables,
    recipe: &Digest,
    at: i64,
    why: &str,
) -> Result<()> {
    if let Some(current) = rw.get(tables.reasons, &reason_bucket_key(recipe))?
        && let Some(stamp) = current.get(32..40)
        && i64::from_le_bytes(stamp.try_into().unwrap()) >= at
    {
        return Ok(());
    }
    put_reason(rw, tables, recipe, at, why)
}

pub(crate) const CAPACITY_REASON: &str = "a prior result was evicted for cache capacity";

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
    // Moving a large row forward cannot put it inside a compact prefix.
    if new_used < old_used {
        check_compact_prefix(rw, tables, &lru_idx_key(new_used, row.id), stored_bytes)?;
    }
    rw.del(tables.entries_by_lru, &old_lru_key)?;
    rw.put(
        tables.entries_by_lru,
        &lru_idx_key(new_used, row.id),
        &lru_idx_val(key, &row.recipe, row.cost_ms, stored_bytes),
    )?;
    rw.put(tables.entries, key, &row.encode())
}

/// Reuse the entry id, LRU positions and object references when all
/// linked digests are identical. The metadata can change independently.
pub(crate) fn refresh_record(
    rw: &mut RwTxn<'_>,
    tables: &Tables,
    key: &Digest,
    manifest: &[u8],
    detail: &[u8],
    cost_ms: u64,
    build: bool,
) -> Result<()> {
    let mut row = rw
        .get(tables.entries, key)?
        .and_then(EntryRow::decode)
        .context("missing entry for metadata refresh")?;
    rw.put(tables.entry_manifest, key, manifest)?;
    rw.put(tables.entry_detail, key, detail)?;
    let meta_len = (manifest.len() + detail.len()) as u64;
    if meta_len == row.meta_len && cost_ms as i64 == row.cost_ms {
        return Ok(());
    }
    let lru = lru_idx_key(row.used, row.id);
    let prev = rw
        .get(tables.entries_by_lru, &lru)?
        .filter(|v| v.len() == 80)
        .map(|v| u64::from_le_bytes(v[72..80].try_into().unwrap()));
    let bytes = if build && !crate::retain::enabled() {
        ENTRY_OVERHEAD + meta_len
    } else if build {
        prev.unwrap_or(0).max(ENTRY_OVERHEAD + meta_len)
    } else if let Some(stored) = prev {
        stored
    } else {
        entry_stored_bytes(rw, tables, row.id)?
    };
    if row.meta_len != meta_len {
        add_counter(rw, tables, b"bytes", meta_len as i64 - row.meta_len as i64)?;
    }
    row.meta_len = meta_len;
    row.cost_ms = cost_ms as i64;
    if build {
        check_compact_prefix(rw, tables, &lru, bytes)?;
    }
    rw.put(tables.entries, key, &row.encode())?;
    if let Some(old) = prev
        && old >= LARGE_ENTRY_BYTES
        && old != bytes
    {
        let _ = rw.del(tables.entries_by_bytes, &bytes_idx_key(old, row.id))?;
    }
    if bytes >= LARGE_ENTRY_BYTES {
        rw.put(tables.entries_by_bytes, &bytes_idx_key(bytes, row.id), key)?;
    }
    rw.put(
        tables.entries_by_lru,
        &lru,
        &lru_idx_val(key, &row.recipe, row.cost_ms, bytes),
    )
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

/// How long a use that was written keeps later ones from being written.
pub const TOUCH_INTERVAL_US: i64 = 300_000_000;

pub fn write_bookkeeping(
    rw: &mut RwTxn<'_>,
    tables: &Tables,
    counts: &BTreeMap<String, i64>,
    used: &[Digest],
    noted: &[Digest],
    time: i64,
) -> Result<()> {
    let learning = crate::retain::enabled();
    let mut counted = std::collections::HashSet::new();
    for key in used {
        // One use however often a process asked before it wrote.
        if !counted.insert(key) {
            continue;
        }
        if !(learning && crate::retain::used(rw, tables, key, time)?) {
            touch_entry(rw, tables, key, time)?;
        }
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
        let mut cur = rw.scan(tables.build_by_key)?;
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

const MAX_PENDING_LINKS: usize = 32_768;

/// Existing references owed by one new entry in the current writer.
/// An outgoing reference can pay for one incoming reference to the
/// same object. The first retirement consumes the pending increment.
/// Subsequent retirements see the live row and decrement it normally.
#[must_use = "apply before capacity eviction or commit"]
#[derive(Default)]
pub struct PendingLinks {
    pub stored: u64,
    increments: Vec<(Digest, ObjectRow)>,
    retired: Removals,
    /// When the records that go for this one are remembered as given up.
    learn_at: Option<i64>,
}

/// New digests for one entry. Both publishers deduplicate their inputs
/// and check which objects are missing under the writer. Install each new
/// row with its first reference and charge the totals once per entry.
#[derive(Default)]
pub struct NewObjects {
    pub sizes: HashMap<Digest, u64>,
    existing: Vec<(Digest, ObjectRow)>,
    stored: i64,
    logical: i64,
    raw: i64,
}

impl NewObjects {
    /// Keep the rows the local missing-object check already read. No
    /// other writer can change them between this check and linking.
    pub fn retain(&mut self, digest: &Digest, row: ObjectRow) {
        if self.existing.len() < MAX_PENDING_LINKS {
            self.existing.push((*digest, row));
        }
    }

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
        &mut self,
        rw: &mut RwTxn<'_>,
        tables: &Tables,
        entry_id: u64,
        outputs: &[u8],
    ) -> Result<Option<PendingLinks>> {
        let (digests, tag) = outputs.as_chunks::<32>();
        anyhow::ensure!(tag.len() <= 1, "invalid object list");
        let mut links = PendingLinks {
            increments: std::mem::take(&mut self.existing),
            ..Default::default()
        };
        let checked = links.increments.len();
        let mut reused = 0;
        let mut linked = 0;
        for digest in digests {
            let stored = if let Some(&stored) = self.sizes.get(digest) {
                linked += 1;
                stored
            } else if reused < checked {
                let (key, row) = &mut links.increments[reused];
                anyhow::ensure!(key == digest, "out-of-order checked object");
                reused += 1;
                row.refcount = row.refcount.saturating_add(1);
                row.stored
            } else {
                let Some(mut row) = rw.get(tables.objects, digest)?.and_then(ObjectRow::decode)
                else {
                    return Ok(None);
                };
                row.refcount = row.refcount.saturating_add(1);
                if links.increments.len() < MAX_PENDING_LINKS {
                    links.increments.push((*digest, row));
                } else {
                    rw.put(tables.objects, digest, &row.encode())?;
                }
                row.stored
            };
            links.stored = links.stored.saturating_add(stored);
        }
        anyhow::ensure!(
            linked == self.sizes.len() && reused == checked,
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
        rw.put(tables.entry_outputs, &entry_id.to_be_bytes(), outputs)?;
        Ok(Some(links))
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
    write_entry(rw, tables, id, key, recipe, used, cost_ms, manifest, detail)?;
    Ok(id)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn write_entry(
    rw: &mut RwTxn<'_>,
    tables: &Tables,
    id: u64,
    key: &Digest,
    recipe: &Digest,
    used: i64,
    cost_ms: u64,
    manifest: &[u8],
    detail: &[u8],
) -> Result<()> {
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
    Ok(())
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
    let lru = lru_idx_key(used, entry_id);
    if let Some(old) = rw.get(tables.entries_by_lru, &lru)?
        && old.len() == 80
    {
        let prev = u64::from_le_bytes(old[72..80].try_into().unwrap());
        if prev >= LARGE_ENTRY_BYTES && prev != stored_bytes {
            let _ = rw.del(tables.entries_by_bytes, &bytes_idx_key(prev, entry_id))?;
        }
    }
    check_compact_prefix(rw, tables, &lru, stored_bytes)?;
    rw.put(
        tables.entries_by_lru,
        &lru,
        &lru_idx_val(key, recipe, cost_ms as i64, stored_bytes),
    )?;
    if stored_bytes >= LARGE_ENTRY_BYTES {
        rw.put(
            tables.entries_by_bytes,
            &bytes_idx_key(stored_bytes, entry_id),
            key,
        )?;
    }
    Ok(())
}

/// The caller owns cleanup of orphaned files after committing the rows.
pub(crate) fn remove_entry_with(
    rw: &mut RwTxn<'_>,
    tables: &Tables,
    key: &Digest,
    orphan: impl FnMut(&Digest, &ObjectRow) -> Result<()>,
) -> Result<bool> {
    remove_entry(rw, tables, key, |_| false, None, orphan)
}

fn remove_entry(
    rw: &mut RwTxn<'_>,
    tables: &Tables,
    key: &Digest,
    mut transferred: impl FnMut(&Digest) -> bool,
    totals: Option<&mut crate::stamps::RemovalTotals>,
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
    let lru = lru_idx_key(row.used, row.id);
    if let Some(old) = rw.get(tables.entries_by_lru, &lru)?
        && old.len() == 80
    {
        let stored_bytes = u64::from_le_bytes(old[72..80].try_into().unwrap());
        if stored_bytes >= LARGE_ENTRY_BYTES {
            let _ = rw.del(
                tables.entries_by_bytes,
                &bytes_idx_key(stored_bytes, row.id),
            )?;
        }
    }
    let _ = rw.del(tables.entries_by_lru, &lru)?;
    crate::retain::forget(rw, tables, row.id)?;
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
    // Legacy rows contain only complete digests. A trailing byte on
    // newer rows labels the producer. It is never a reference, even
    // for older readers which also walk only complete digests.
    let (digests, tag) = outputs_blob.as_chunks::<32>();
    if tag == [crate::stamps::producer_code("whole build")] {
        rw.del(tables.check_plans, &crate::script_files::record_key(key))?;
    }
    for chunk in digests {
        if transferred(chunk) {
            continue;
        }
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
    if let Some(totals) = totals {
        totals.record(tag, freed);
    }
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
    fn pin(&mut self, dir: &Directory, path: &Path) {
        use std::os::fd::AsRawFd;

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
        match dir.pin_file(path) {
            Ok(file) if file.as_raw_fd() < ceiling => self.files.push(file),
            _ => self.pin_limits = Some((0, 0)),
        }
    }

    fn unlink(&mut self, dir: &Directory, path: &Path) {
        #[cfg(target_os = "linux")]
        self.pin(dir, path);
        let _ = dir.remove_file(path);
    }
}

/// Keep small trims in memory and spill complete batches of a large trim
/// to an anonymous file in the cache. Only a
/// verified batch may supply names for deletion. Any unreadable remainder
/// is unindexed and will be collected by the ordinary stray sweep.
const UNLINK_BATCH: usize = 8192;
// Bound each recheck and keep it small enough for the retirement slot.
const RETIRE_BATCH: usize = IndexLock::RETIRE_BATCH;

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

    fn batches(mut self, mut visit: impl FnMut(&[[u8; 33]])) {
        // Group each verified spill before dividing the ownership
        // checks. Sorting only the short chunks reopens nearly every
        // shard on each pass through a large replacement.
        let mut ordered = |records: &mut [[u8; 33]]| {
            records.sort_unstable_by_key(|record| record[0]);
            visit(records);
        };
        ordered(&mut self.records);
        if let Some(mut file) = self.spill
            && file.rewind().is_ok()
        {
            let mut checksum = [0; 32];
            while file.read_exact(&mut checksum).is_ok() {
                self.records.resize(UNLINK_BATCH, [0; 33]);
                let bytes = self.records.as_flattened_mut();
                if file.read_exact(bytes).is_err() || blake3::hash(bytes).as_bytes() != &checksum {
                    break;
                }
                ordered(&mut self.records);
            }
        }
    }

    fn unlink(self, deferred: &mut DeferredClose, reserved: bool) -> u64 {
        let Ok(objects) = Directory::in_cache(&self.dir, "objects") else {
            return 0;
        };
        let mut attempts = 0;
        self.batches(|records| {
            attempts += records.len() as u64;
            Self::unlink_batch(&objects, records, deferred, reserved);
        });
        attempts
    }

    fn unlink_batch(
        objects: &Directory,
        records: &[[u8; 33]],
        deferred: &mut DeferredClose,
        reserved: bool,
    ) {
        // Reservations require a soft file descriptor limit of at least
        // 128. Two regular slots and a retirement slot can overlap.
        let workers = if reserved && records.len() >= 128 {
            // A trim often removes only a few hundred files. A full
            // batch also shrinks when another publisher reclaims a name.
            // Share one reservation until the last worker finishes.
            std::thread::available_parallelism().map_or(1, |n| n.get().min(4))
        } else {
            1
        };
        Self::unlink_sorted(objects, records, deferred, workers);
    }

    fn unlink_sorted(
        objects: &Directory,
        records: &[[u8; 33]],
        deferred: &mut DeferredClose,
        workers: usize,
    ) {
        let primary = |dir: &Directory, path: &Path| deferred.unlink(dir, path);
        if workers <= 1 {
            return Self::unlink_shards(objects, records, primary);
        }
        // The caller owns all pins and keeps all reservations until the
        // last worker joins. Thread creation failure is a serial fallback.
        std::thread::scope(|scope| {
            let mut groups = records.chunks(records.len().div_ceil(workers));
            let main = groups.next().unwrap();
            for group in groups {
                let work = move || {
                    Self::unlink_shards(objects, group, |dir, path| {
                        let _ = dir.remove_file(path);
                    })
                };
                if std::thread::Builder::new()
                    .spawn_scoped(scope, work)
                    .is_err()
                {
                    work();
                }
            }
            Self::unlink_shards(objects, main, primary);
        });
    }

    fn unlink_shards(
        objects: &Directory,
        records: &[[u8; 33]],
        mut unlink: impl FnMut(&Directory, &Path),
    ) {
        for group in records.chunk_by(|a, b| a[0] == b[0]) {
            let Ok(shard) = objects.child(&format!("{:02x}", group[0][0])) else {
                continue;
            };
            for record in group {
                let (digest, packed) = record.split_first_chunk::<32>().unwrap();
                let hex = blake3::Hash::from(*digest).to_hex();
                let name = &hex[2..];
                if packed[0] == 0 {
                    unlink(&shard, Path::new(name));
                } else {
                    unlink(&shard, Path::new(&format!("{name}.zst")));
                }
            }
        }
    }

    fn resume(self, env: &Env, stamps: &crate::stamps::StampCache) {
        let dir = self.dir.clone();
        self.batches(|records| {
            // Bound even the fallback with no name reservations. One
            // publication can retire many more names than a single batch.
            for chunk in records.chunks(RETIRE_BATCH) {
                Self::resume_batch(&dir, env, stamps, chunk);
            }
        });
    }

    fn resume_batch(dir: &Path, env: &Env, stamps: &crate::stamps::StampCache, chunk: &[[u8; 33]]) {
        let requested = Instant::now();
        let Ok((gate, contended)) = IndexLock::for_retirement(dir, chunk.len()) else {
            return;
        };
        let acquired = Instant::now();
        // Take a fresh snapshot under the same lease that a claimant
        // holds. A row under either encoding protects both names.
        // On any uncertainty leave the file for the normal stray sweep.
        let Ok(ro) = env.begin_ro() else {
            return;
        };
        let Ok(objects) = ro.open_db("objects") else {
            return;
        };
        let records: Vec<_> = chunk
            .iter()
            .copied()
            .filter(|record| matches!(ro.get(objects, &record[..32]), Ok(None)))
            .collect();
        drop(ro);
        let mut timing = WriterTiming::new("retire", requested, acquired, acquired, contended);
        timing.retire_slot_wait = gate.retirement_wait();
        let Ok(parent) = Directory::in_cache(dir, "objects") else {
            return;
        };
        // While byte 1 is still held, either protect all remaining
        // digests from adoption or finish deletion under this lease.
        let handed_off = gate.defer(&records, &[]);
        let start = Instant::now();
        timing.phases.check = start.duration_since(acquired);
        let mut deferred = DeferredClose::default();
        Self::unlink_batch(&parent, &records, &mut deferred, handed_off);
        let unlink_time = start.elapsed();
        drop(gate);
        let released = if handed_off { start } else { Instant::now() };
        timing.released = Some(released);
        timing.deferred_closes = deferred.files.len();
        let closing = Instant::now();
        drop(deferred);
        timing.close_time = closing.elapsed();
        let unlinks = records.len() as u64;
        if handed_off {
            timing.deferred_unlinks = unlinks;
            timing.deferred_time = unlink_time;
        }
        timing.removals = Some((
            Removals {
                unlinks,
                unlink_time,
                elapsed: unlink_time,
                ..Default::default()
            },
            Removals::default(),
        ));
        timing.report(stamps, released, false);
    }
}

#[derive(Default)]
#[must_use = "pass removals to WriteGuard::record_removals before committing"]
pub struct Removals {
    pub entries: u64,
    pub pending: bool,
    pub force_sync: bool,
    pub(crate) headroom: Option<bool>,
    elapsed: Duration,
    unlinks: u64,
    max_entry_unlinks: u64,
    evict_rows: u64,
    evict_extra_rows: u64,
    evict_extended: u64,
    evict_resumed: u64,
    evict_deferred: u64,
    evict_next: Option<[u8; 16]>,
    evict_extra_entries: u64,
    transferred: u64,
    link_time: Duration,
    unlink_time: Duration,
    files: Option<Box<PendingUnlinks>>,
    by_kind: Option<Box<crate::stamps::RemovalTotals>>,
}

impl Removals {
    /// The preceding dev build can have a different recipe even for the
    /// same selection (e.g. a different tool-call ID). Retire it only in
    /// the transaction that publishes its successor, after adding the new
    /// references to any shared files.
    pub(crate) fn supersede_build(
        &mut self,
        rw: &mut RwTxn<'_>,
        tables: &Tables,
        dir: &Path,
        tag: &Digest,
        published: &Digest,
    ) -> Result<()> {
        let (key, recipe): (Digest, Digest) = {
            let mut cur = rw.scan(tables.builds_by_tag)?;
            let Some((k, v)) = cur.set_range(tag)? else {
                return Ok(());
            };
            if k.len() != 72 || &k[..32] != tag || v.len() != 49 || v[40] != DEV_BUILD {
                return Ok(());
            }
            (v[..32].try_into().unwrap(), k[40..].try_into().unwrap())
        };
        if &key != published
            && rw
                .get(tables.entries, &key)?
                .and_then(EntryRow::decode)
                .is_some_and(|row| row.recipe == recipe)
        {
            self.remove(rw, tables, dir, &key, |_| false)?;
        }
        Ok(())
    }

    pub fn retire(rw: &mut RwTxn<'_>, tables: &Tables, dir: &Path, key: &Digest) -> Result<Self> {
        let started = Instant::now();
        let mut removed = Self::default();
        removed.remove(rw, tables, dir, key, |_| false)?;
        removed.elapsed = started.elapsed();
        Ok(removed)
    }

    fn remove(
        &mut self,
        rw: &mut RwTxn<'_>,
        tables: &Tables,
        dir: &Path,
        key: &Digest,
        transferred: impl FnMut(&Digest) -> bool,
    ) -> Result<bool> {
        let before = self.unlinks;
        let removed = remove_entry(
            rw,
            tables,
            key,
            transferred,
            Some(self.by_kind.get_or_insert_with(Box::default)),
            |digest, obj| {
                let files = self.files.get_or_insert_with(|| {
                    Box::new(PendingUnlinks {
                        dir: dir.to_owned(),
                        ..PendingUnlinks::default()
                    })
                });
                files.push(digest, obj.packed)?;
                self.unlinks += 1;
                Ok(())
            },
        )?;
        self.max_entry_unlinks = self.max_entry_unlinks.max(self.unlinks - before);
        self.entries += u64::from(removed);
        Ok(removed)
    }

    pub fn replace_state(
        &mut self,
        rw: &mut RwTxn<'_>,
        tables: &Tables,
        dir: &Path,
        recipe: &Digest,
        (published, earlier): (&Digest, &[crate::cas::Candidate]),
        links: &mut HashMap<Digest, ObjectRow>,
    ) -> Result<()> {
        let started = Instant::now();
        for old in earlier {
            if old.key != *published
                && rw
                    .get(tables.entries, &old.key)?
                    .and_then(EntryRow::decode)
                    .is_some_and(|row| &row.recipe == recipe)
            {
                self.remove(rw, tables, dir, &old.key, |digest| {
                    links.remove(digest).is_some()
                })?;
            }
        }
        self.elapsed += started.elapsed();
        Ok(())
    }

    fn in_memory_names(&self) -> Option<&[[u8; 33]]> {
        let files = self.files.as_deref()?;
        files.spill.is_none().then_some(files.records.as_slice())
    }

    /// The commit succeeded but another writer may reclaim any of
    /// these names before a later batch runs. Only publication calls this helper.
    fn needs_another_lease(&self) -> bool {
        self.unlinks > RETIRE_BATCH as u64
            || (cfg!(target_os = "linux") && self.unlinks >= EVICT_UNLINKS)
    }

    fn split_large(&mut self, separate: &mut Vec<PendingUnlinks>) {
        // Under pressure even one ordinary trim can take seconds on a
        // busy filesystem. Once both publication slots are busy, release
        // the writer and recheck ownership in a separate pass.
        if self.needs_another_lease()
            && let Some(files) = self.files.take()
        {
            self.unlinks = 0;
            separate.push(*files);
        }
    }

    fn unlink_committed(&mut self, deferred: &mut DeferredClose, reserved: bool) {
        if let Some(files) = self.files.take() {
            let started = Instant::now();
            self.unlinks = files.unlink(deferred, reserved);
            self.unlink_time = started.elapsed();
            self.elapsed += self.unlink_time;
        }
    }
}

impl PendingLinks {
    /// What goes for a newer record may be asked for again as much as
    /// what goes for room: remember each as given up at `now`.
    pub fn remembering(mut self, now: i64) -> Self {
        self.learn_at = Some(now);
        self
    }

    /// The same observations can produce new bytes. Link the incoming
    /// objects first so a shared file never loses its last reference.
    /// The old key still names the old entry until this operation returns.
    pub(crate) fn retire_previous(
        &mut self,
        rw: &mut RwTxn<'_>,
        tables: &Tables,
        dir: &Path,
        key: &Digest,
        inserted: &NewObjects,
    ) -> Result<()> {
        let start = Instant::now();
        let pending = self.increments.len();
        let mut transfers: HashMap<_, _> = self.increments.drain(..).collect();
        anyhow::ensure!(
            self.retired.remove(rw, tables, dir, key, |digest| {
                // A missing row repaired in this transaction has only the
                // incoming reference. Do not remove it with a stale link.
                transfers.remove(digest).is_some() || inserted.sizes.contains_key(digest)
            })?,
            "cannot retire the previous entry"
        );
        self.retired.transferred = (pending - transfers.len()) as u64;
        self.increments.extend(transfers);
        self.retired.elapsed = start.elapsed();
        Ok(())
    }

    fn apply(
        rw: &mut RwTxn<'_>,
        tables: &Tables,
        increments: impl IntoIterator<Item = (Digest, ObjectRow)>,
    ) -> Result<Duration> {
        let started = Instant::now();
        for (digest, row) in increments {
            rw.put(tables.objects, &digest, &row.encode())?;
        }
        Ok(started.elapsed())
    }

    /// Drop the oldest entries beyond `keep` and complete the entry's
    /// references in the same transaction. Nothing else can change the
    /// buffered rows between the missing-object check and this point.
    /// Each record that goes is remembered as given up where the caller
    /// said when (`remembering`).
    pub fn trim_recipe_variants(
        self,
        rw: &mut RwTxn<'_>,
        tables: &Tables,
        dir: &Path,
        recipe: &Digest,
        keep: usize,
        replace: Option<(&Digest, &[crate::cas::Candidate])>,
    ) -> Result<Removals> {
        let started = Instant::now();
        let mut result = self.retired;
        let mut surplus = Vec::new();
        {
            let mut seek = [0u8; 48];
            seek[0..32].copy_from_slice(recipe);
            let mut cur = rw.scan(tables.entries_by_recipe)?;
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
        let pending = self.increments.len();
        // The usual publication retires nothing. Keep that path as a
        // sequential walk over the checked rows, without hashing them.
        if surplus.is_empty() && replace.is_none() {
            result.elapsed += started.elapsed();
            if pending > 0 {
                result.link_time = Self::apply(rw, tables, self.increments)?;
            }
            return Ok(result);
        }
        let mut transfers: HashMap<_, _> = self.increments.into_iter().collect();
        // What goes for a newer record may be asked for again as much as
        // what goes for room.
        let learn_at = self.learn_at.filter(|_| crate::retain::enabled());
        for key in surplus {
            if let Some(now) = learn_at {
                crate::retain::superseded(rw, tables, &key, now)?;
            }
            result.remove(rw, tables, dir, &key, |digest| {
                transfers.remove(digest).is_some()
            })?;
        }
        result.elapsed += started.elapsed();
        if let Some((published, earlier)) = replace
            && !earlier.is_empty()
            && rw.exists(tables.entries, published)?
        {
            result.replace_state(
                rw,
                tables,
                dir,
                recipe,
                (published, earlier),
                &mut transfers,
            )?;
        }
        result.transferred += (pending - transfers.len()) as u64;
        if !transfers.is_empty() {
            result.link_time = Self::apply(rw, tables, transfers)?;
        }
        Ok(result)
    }
}

const EVICT_BATCH: usize = 64;
const EVICT_UNLINKS: u64 = 64;
pub(crate) const COMPACT: u64 = 64 << 10;
const COMPACT_PREFIX: &[u8] = b"capacity_compact_prefix";
const PREFIX_LIFETIME_US: i64 = 86_400_000_000;

fn compact_lru(row: &[u8]) -> bool {
    row.len() == 80 && u64::from_le_bytes(row[72..80].try_into().unwrap()) < COMPACT
}

// An optional seek position across trims, independent of the cursor for a
// pending trim. Only a run of known compact rows can establish this hint.
// A backdated insertion or a larger metadata charge can break that run.
fn check_compact_prefix(
    rw: &mut RwTxn<'_>,
    tables: &Tables,
    key: &[u8; 16],
    bytes: u64,
) -> Result<()> {
    if bytes >= COMPACT
        && let Some(saved) = rw.get(tables.settings, COMPACT_PREFIX)?
        && saved.get(..16).is_some_and(|end| key.as_slice() <= end)
    {
        rw.del(tables.settings, COMPACT_PREFIX)?;
    }
    Ok(())
}

fn compact_prefix(
    rw: &mut RwTxn<'_>,
    tables: &Tables,
    limit: u64,
    now_us: i64,
) -> Result<Option<[u8; 16]>> {
    let Some(saved) = rw.get(tables.settings, COMPACT_PREFIX)? else {
        return Ok(None);
    };
    if saved.len() == 32
        && saved[16..24] == limit.to_le_bytes()
        && (0..PREFIX_LIFETIME_US)
            .contains(&now_us.saturating_sub(i64::from_le_bytes(saved[24..].try_into().unwrap())))
    {
        return Ok(Some(saved[..16].try_into().unwrap()));
    }
    rw.del(tables.settings, COMPACT_PREFIX)?;
    Ok(None)
}

#[cfg(test)]
fn eviction_batch(rw: &RwTxn<'_>, tables: &Tables, now_us: i64) -> Result<Vec<(Digest, Digest)>> {
    Ok(
        scan_eviction_batch(rw, tables, now_us, &mut Removals::default(), &mut None)?
            .into_iter()
            .map(|row| (row.key, row.recipe))
            .collect(),
    )
}

struct EvictionCandidate {
    key: Digest,
    recipe: Digest,
    extra: bool,
    compact: bool,
}

impl EvictionCandidate {
    fn scored(scored: &crate::retain::Batch) -> Vec<Self> {
        scored
            .victims
            .iter()
            .map(|&(key, recipe)| Self {
                key,
                recipe,
                extra: false,
                compact: false,
            })
            .collect()
    }

    fn evict(
        &self,
        rw: &mut RwTxn<'_>,
        tables: &Tables,
        dir: &Path,
        now_us: i64,
        weights: Option<&HashMap<Digest, u64>>,
        result: &mut Removals,
    ) -> Result<bool> {
        put_reason(rw, tables, &self.recipe, now_us, CAPACITY_REASON)?;
        if let Some(weights) = weights {
            crate::retain::ghost(
                rw,
                tables,
                &self.key,
                now_us,
                weights.get(&self.key).copied(),
                crate::retain::Gone::Room,
            )?;
        }
        if !result.remove(rw, tables, dir, &self.key, |_| false)? {
            return Ok(false);
        }
        result.evict_extra_entries += u64::from(self.extra);
        put_evicted_key(rw, tables, &self.key, now_us)?;
        Ok(true)
    }
}

// Score the oldest window in place. Only the selected entries need
// owned keys after the transaction becomes writable again.
fn scan_eviction_batch(
    rw: &impl crate::retain::Reads,
    tables: &Tables,
    now_us: i64,
    stats: &mut Removals,
    prefix: &mut Option<[u8; 16]>,
) -> Result<Vec<EvictionCandidate>> {
    const EVICT_WINDOW: usize = 2048;
    const MAX_WINDOW: usize = 4 * EVICT_WINDOW;
    // Maximum cost-density protection bonus (+24 hours) for compact, high-value
    // shared crates, tiny C/asm tool objects, and whole-build manifests.
    const MAX_DENSITY_BONUS_US: i64 = 86_400_000_000;
    // Entries touched within the last 60 s are strictly protected ahead of any
    // bonused older entry so brand-new results are never evicted prematurely.
    const FRESH_FLOOR_US: i64 = MAX_DENSITY_BONUS_US + 60_000_000;
    let cutoff = now_us - 60_000_000;

    let mut cur = rw.walk(tables.entries_by_lru)?;
    let mut batch = BinaryHeap::<(i64, u64, &[u8], bool)>::with_capacity(EVICT_BATCH);
    let mut examined: usize = 0;
    let resume = stats.evict_next.take();
    let saved = prefix.take();
    let mut contiguous = true;
    let mut extra_lists = EVICT_BATCH;
    let mut item = cur.first()?;
    while let Some((k, v)) = item {
        contiguous = contiguous && k.len() == 16 && compact_lru(v);
        if k.len() == 16 && (v.len() == 72 || v.len() == 80) {
            let entry_used =
                u64::from_be_bytes(k[0..8].try_into().unwrap()).min(i64::MAX as u64) as i64;
            let id = u64::from_be_bytes(k[8..16].try_into().unwrap());
            // The index is ordered by (used, id). Every bonus is
            // nonnegative. Once the next unadjusted key cannot beat
            // the worst retained score, neither can any later key.
            if batch.len() == EVICT_BATCH
                && batch
                    .peek()
                    .is_some_and(|&(score, last, ..)| (entry_used, id) >= (score, last))
            {
                break;
            }
            let score = if entry_used >= cutoff {
                // All later rows are fresh too. They already follow in
                // (used, id) order, after every older candidate.
                if batch.len() == EVICT_BATCH {
                    break;
                }
                entry_used.saturating_add(FRESH_FLOOR_US)
            } else {
                let cost_ms = i64::from_le_bytes(v[64..72].try_into().unwrap());
                let stored_bytes = if v.len() == 80 {
                    u64::from_le_bytes(v[72..80].try_into().unwrap())
                } else if examined >= EVICT_WINDOW {
                    break;
                } else {
                    entry_stored_bytes(rw, tables, id)?
                };
                // Keep the extra scan sequential apart from at most
                // one batch of output-list probes for legacy charges.
                if examined >= EVICT_WINDOW && stored_bytes >= (64 << 20) {
                    if extra_lists == 0 {
                        break;
                    }
                    extra_lists -= 1;
                }
                // Legacy whole-build manifests stored the sum of all shared
                // refcounted outputs (>= 64 outputs, often multi-GiB) in
                // `entries_by_lru`. Removing a whole-build manifest frees only its
                // small metadata while destroying whole-build hits, so score it by
                // its metadata footprint instead of its shared output sum.
                // A tagged list was published with the correct LRU size.
                // Treating every long list as a whole build also protects
                // large compiler sessions and generated files by mistake.
                let effective_bytes = if stored_bytes >= (64 << 20)
                    && rw
                        .read(tables.entry_outputs, &id.to_be_bytes())?
                        .is_some_and(|blob| blob.len() >= 64 * 32 && blob.len().is_multiple_of(32))
                {
                    rw.read(tables.entries, &v[..32])?
                        .and_then(EntryRow::decode)
                        .map_or(256 << 10, |row| row.meta_len.max(4096))
                } else {
                    stored_bytes
                };

                let denom = effective_bytes.max(4096) as u128;
                let density_ms_per_mib = (cost_ms.max(1) as u128).saturating_mul(1 << 20) / denom;
                // 1,000 ms/MiB => +1,000 s (~16.7 min), capped at +24 hours.
                let bonus = density_ms_per_mib
                    .saturating_mul(1_000_000)
                    .min(MAX_DENSITY_BONUS_US as u128) as i64;
                entry_used.saturating_add(bonus)
            };
            if batch.len() < EVICT_BATCH {
                batch.push((score, id, v, false));
            } else if let Some(mut worst) = batch.peek_mut()
                && (score, id) < (worst.0, worst.1)
            {
                *worst = (score, id, v, examined >= EVICT_WINDOW);
            }
            examined += 1;
            if contiguous && examined > MAX_WINDOW / 2 {
                *prefix = Some(k.try_into().unwrap());
            }
            if examined.is_multiple_of(EVICT_WINDOW) {
                // A burst of small recordings can crowd every large
                // object out of the first window. Keep scoring when at
                // least an eighth of the victims would free little, up
                // to three more windows and the same 64 removals.
                if batch
                    .iter()
                    .filter(|(_, _, row, _)| compact_lru(row))
                    .nth(EVICT_BATCH / 8 - 1)
                    .is_none()
                {
                    break;
                }
                if examined == MAX_WINDOW {
                    // The batch still includes many tiny entries. Give the
                    // next writer a chance to find cheaper bytes without
                    // increasing the number of rows scored by this writer.
                    stats.evict_next = u128::from_be_bytes(k.try_into().unwrap())
                        .checked_add(1)
                        .map(u128::to_be_bytes);
                    break;
                }
                if examined == MAX_WINDOW / 2
                    && contiguous
                    && let Some(end) = saved
                    && end.as_slice() > k
                    && rw
                        .read(tables.entries_by_lru, &end)?
                        .is_some_and(compact_lru)
                {
                    *prefix = Some(end);
                }
                if examined == MAX_WINDOW / 2
                    && let Some(next) = resume.or(*prefix)
                    && next.as_slice() > k
                {
                    // Always score the oldest two windows first. A saved
                    // position is only a hint for the remaining two. Never
                    // revisit a row in this batch, even if other writers
                    // have touched or removed entries since the last scan.
                    // NEXT may have passed a large or unknown row. Only
                    // extend a prefix when the entire gap was compact.
                    contiguous = prefix.is_some_and(|end| {
                        u128::from_be_bytes(next) <= u128::from_be_bytes(end).saturating_add(1)
                    });
                    item = cur.set_range(&next)?;
                    if item.is_none() {
                        *prefix = None;
                    }
                    stats.evict_resumed += 1;
                    continue;
                }
                // Stay with one window if the average entry is small too.
                if examined == EVICT_WINDOW {
                    let count = counter(rw, tables, b"_entry_count")?.max(0) as u64;
                    if count <= EVICT_WINDOW as u64
                        || counter(rw, tables, b"bytes")?.max(0) as u64
                            <= count.saturating_mul(COMPACT)
                    {
                        break;
                    }
                }
            }
        }
        item = cur.next()?;
    }
    if item.is_none() && contiguous {
        *prefix = None;
    }
    stats.evict_rows += examined as u64;
    stats.evict_extra_rows += examined.saturating_sub(EVICT_WINDOW) as u64;
    stats.evict_extended += u64::from(examined > EVICT_WINDOW);
    Ok(batch
        .into_sorted_vec()
        .into_iter()
        .map(|(_, _, v, extra)| EvictionCandidate {
            key: v[..32].try_into().unwrap(),
            recipe: v[32..64].try_into().unwrap(),
            extra,
            compact: compact_lru(v),
        })
        .collect())
}

/// Keep the hard ceiling in every publication. Once under it, share
/// further trimming to the lower target across subsequent publications.
/// Equal limits leave no further trimming to do.
pub fn evict_entries(
    rw: &mut RwTxn<'_>,
    tables: &Tables,
    dir: &Path,
    effective_limit: u64,
    effective_target: u64,
    now_us: i64,
    contended: bool,
) -> Result<Removals> {
    let learning = crate::retain::enabled();
    evict_entries_by(
        rw,
        tables,
        dir,
        effective_limit,
        effective_target,
        now_us,
        contended,
        learning,
    )
}

/// The oldest window alone, as before records were scored by their worth
/// and as wherever none can be scored.
#[cfg(test)]
fn evict_oldest(
    rw: &mut RwTxn<'_>,
    tables: &Tables,
    dir: &Path,
    effective_limit: u64,
    effective_target: u64,
    now_us: i64,
    contended: bool,
) -> Result<Removals> {
    evict_entries_by(
        rw,
        tables,
        dir,
        effective_limit,
        effective_target,
        now_us,
        contended,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
fn evict_entries_by(
    rw: &mut RwTxn<'_>,
    tables: &Tables,
    dir: &Path,
    effective_limit: u64,
    effective_target: u64,
    now_us: i64,
    contended: bool,
    learning: bool,
) -> Result<Removals> {
    const PENDING: &[u8] = b"capacity_trim_limit";
    const NEXT: &[u8] = b"capacity_trim_next";
    const PACE: &[u8] = b"capacity_trim_progress";
    let started = Instant::now();
    let mut result = Removals::default();
    let mut used = usage_rw(rw, tables)?;
    let pending = get_u64_setting_rw(rw, tables, PENDING)?;
    let saved = compact_prefix(rw, tables, effective_limit, now_us)?;
    let continuing = pending == Some(effective_limit) && effective_target < effective_limit;
    if used <= effective_limit && (!continuing || used <= effective_target) {
        if pending.is_some() {
            rw.del(tables.settings, PENDING)?;
            rw.del(tables.settings, NEXT)?;
            rw.del(tables.settings, PACE)?;
        }
        result.elapsed = started.elapsed();
        return Ok(result);
    }
    // Always honor the hard limit and filesystem headroom.
    // A change in the limit starts a new cycle. While building a large
    // cushion under contention, yield at most every other publication.
    let cushion = effective_limit.saturating_sub(effective_target);
    let margin = (cushion / 4).max(64 << 20);
    let mut effective_target = effective_target;
    let mut paced = false;
    if continuing {
        if let Some(state) = rw.get(tables.settings, PACE)?.filter(|s| s.len() == 9) {
            let left = u64::from_le_bytes(state[..8].try_into().unwrap());
            let can_yield = state[8] == 1;
            // Count removals toward a fixed goal even when queued
            // publishers add new files. Still leave at least half
            // of the usual cushion after a burst of large writes.
            let highest = effective_target + cushion / 2;
            effective_target = effective_target.max(used.saturating_sub(left).min(highest));
            paced = true;
            if contended && can_yield && effective_limit.saturating_sub(used) >= margin {
                // Preserve the scan cursor. The next publisher will
                // resume removal even if the queue never empties.
                let mut paused = [0; 9];
                paused[..8].copy_from_slice(&left.to_le_bytes());
                rw.put(tables.settings, PACE, &paused)?;
                result.pending = true;
                result.evict_deferred = 1;
                result.elapsed = started.elapsed();
                return Ok(result);
            }
        }
        result.evict_next = rw
            .get(tables.settings, NEXT)?
            .and_then(|k| k.try_into().ok());
    }
    let before = used;
    let mut prefix = saved;
    let mut samples = 0;
    while used > effective_target {
        let previous = result.evict_next;
        // Give up what is worth least for the room it takes. Where
        // nothing can be scored, as when every record was used within
        // the last minute, the oldest window still honors the limit.
        let scored = if learning {
            crate::retain::candidates(rw, tables, now_us, EVICT_BATCH)?
        } else {
            crate::retain::Batch::default()
        };
        let weights = scored.weights();
        let window = if !scored.victims.is_empty() {
            EvictionCandidate::scored(&scored)
        } else if cushion == 0 {
            scan_eviction_batch(rw, tables, now_us, &mut result, &mut None)?
        } else {
            scan_eviction_batch(rw, tables, now_us, &mut result, &mut prefix)?
        };
        // A saturated scan has somewhere to continue. Once the hard
        // limit holds, avoid spending the optional batch on tiny rows.
        // At EOF or without forward progress take the ordinary victims.
        let advancing = result.evict_next > previous;
        let mut removed_any = false;
        for candidate in window {
            if advancing && used <= effective_limit && candidate.compact {
                continue;
            }
            removed_any |= candidate.evict(
                rw,
                tables,
                dir,
                now_us,
                learning.then_some(&weights),
                &mut result,
            )?;
            used = usage_rw(rw, tables)?;
            // One compiler session can own hundreds of files. After a
            // contested acquisition share that work with later writers.
            // An idle cache can avoid rescanning the same eviction window.
            let spent = result.entries >= EVICT_BATCH as u64
                || (contended && result.unlinks >= EVICT_UNLINKS);
            if used <= effective_target || (used <= effective_limit && spent) {
                break;
            }
        }
        if learning {
            crate::retain::settle(rw, tables, &scored, now_us)?;
        }
        // Only the worst few of a sample are taken. Where they did not
        // make the room this publication owes, score a few samples more.
        let owed = used > effective_target
            && result.entries < EVICT_BATCH as u64
            && !(contended && result.unlinks >= EVICT_UNLINKS);
        if removed_any && owed && !scored.victims.is_empty() && samples < 8 {
            samples += 1;
            continue;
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
    if result.pending && (contended || paced) && cushion >= margin {
        let mut progress = [0; 9];
        progress[..8].copy_from_slice(&(used - effective_target).to_le_bytes());
        progress[8] = u8::from(contended);
        rw.put(tables.settings, PACE, &progress)?;
    } else if pending.is_some() {
        rw.del(tables.settings, PACE)?;
    }
    if result.pending
        && let Some(next) = result.evict_next
    {
        rw.put(tables.settings, NEXT, &next)?;
    } else if pending.is_some() {
        rw.del(tables.settings, NEXT)?;
    }
    if prefix != saved {
        if let Some(end) = prefix {
            let mut value = [0; 32];
            value[..16].copy_from_slice(&end);
            value[16..24].copy_from_slice(&effective_limit.to_le_bytes());
            value[24..].copy_from_slice(&now_us.to_le_bytes());
            rw.put(tables.settings, COMPACT_PREFIX, &value)?;
        } else {
            rw.del(tables.settings, COMPACT_PREFIX)?;
        }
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

pub fn until_target_sweep(
    ro: &RoTxn<'_>,
    tables: &Tables,
    target: &Path,
    interval: Duration,
) -> Duration {
    if interval.is_zero() {
        return Duration::ZERO;
    }
    let Some(key) = encode_target_path(target) else {
        return Duration::ZERO;
    };
    let Ok(Some(val)) = ro.get(tables.targets, &key) else {
        return Duration::ZERO;
    };
    if val.len() != 32 {
        return Duration::ZERO;
    }
    let last_sweep = i64::from_le_bytes(val[24..32].try_into().unwrap());
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let due = last_sweep.saturating_add(interval.as_secs() as i64);
    Duration::from_secs(due.saturating_sub(now_secs).max(0) as u64)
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

/// A test selection uses one of two representations. An older list of
/// files must not take precedence over a newer bit set for the same key.
pub(crate) fn clear_other_selection(
    rw: &mut RwTxn<'_>,
    tables: &Tables,
    key: &Digest,
    keep: Option<u8>,
) -> Result<()> {
    let mut full = [0; 33];
    full[1..].copy_from_slice(key);
    for kind in [AUX_KIND_TEST_FILES, AUX_KIND_TEST_MARKERS] {
        if keep != Some(kind) {
            full[0] = kind;
            rw.del(tables.aux, &full)?;
        }
    }
    Ok(())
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
        let mut probes = Vec::new();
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
                match k.first() {
                    Some(&AUX_KIND_TEST_FILES) => selections.push((at, k)),
                    Some(&AUX_KIND_PROBE) => probes.push((at, k)),
                    _ => entries.push((at, k)),
                }
                item = cur.next()?;
            }
        }
        for (mut protected, keep) in [(selections, KEEP_TEST_SELECTIONS), (probes, KEEP_PROBES)] {
            if protected.len() > keep {
                protected.select_nth_unstable_by_key(keep, |(at, _)| std::cmp::Reverse(*at));
                entries.extend(protected.into_iter().skip(keep));
            }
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

    #[cfg(target_os = "linux")]
    #[test]
    fn committed_units_keep_the_writer_through_worker_sync() -> Result<()> {
        use std::sync::mpsc;
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let (env, tables) = open_index(dir)?;
        let stamps = crate::stamps::StampCache::open(dir)?;
        let (send, receive) = mpsc::sync_channel::<Box<PendingSync>>(1);
        let (paused, reached) = mpsc::channel();
        let (resume, wait) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            if let Ok(task) = receive.recv() {
                paused.send(()).unwrap();
                let _ = wait.recv_timeout(Duration::from_secs(10));
                task.run();
            }
        });
        let worker = SyncWorker {
            state: std::sync::Mutex::new(SyncState::Running(send, thread)),
            after_cargo: Default::default(),
        };
        let mut unit = WriteGuard::begin(&env, dir, "publish")?;
        stamps.sync_at(true, || Duration::ZERO, |_| true);
        set_u64_setting(&mut unit.tx, &tables, b"example", 17)?;
        let mut confirmed = false;
        unit.finish_unit(&env, &stamps, false, Some(&worker), || confirmed = true)?;
        assert!(confirmed);
        reached.recv_timeout(Duration::from_secs(10))?;
        assert_eq!(
            get_u64_setting(&env.begin_ro()?, &tables, b"example")?,
            Some(17)
        );
        assert!(WriteGuard::try_begin(&env, dir, "publish")?.is_none());
        assert!(
            !stamps
                .read_counters()
                .iter()
                .any(|(k, _)| *k == "index_syncs")
        );
        resume.send(())?;
        worker.close();
        let next = WriteGuard::try_begin(&env, dir, "publish")?.unwrap();
        // Even after a supervisor joins its recorders, a later local
        // commit can still fall due. The closed worker must run it inline.
        stamps.sync_at(true, || Duration::ZERO, |_| true);
        next.finish_unit(&env, &stamps, false, Some(&worker), || {})?;
        assert!(stamps.read_counters().contains(&("index_elapsed_syncs", 2)));
        Ok(())
    }

    #[test]
    fn replacing_an_entry_with_the_same_objects_can_sync_on_the_worker() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let (env, tables) = open_index(dir)?;
        let stamps = crate::stamps::StampCache::open(dir)?;
        let worker = SyncWorker::default();
        let recipe = [42; 32];
        let object = [7; 32];
        let path = object_path(dir, &object, false);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(&path, [7; 512])?;
        for i in 1..=2 {
            let mut writer = WriteGuard::begin(&env, dir, "publish")?;
            let rw = &mut writer.tx;
            let key = [i; 32];
            let id = insert_entry(rw, &tables, &key, &recipe, i64::from(i), 1, &[], &[])?;
            let mut new = NewObjects::default();
            if i == 1 {
                new.insert(rw, &tables, &object, 512, 512, false)?;
            }
            let links = new.link_entry_outputs(rw, &tables, id, &object)?.unwrap();
            let trimmed = links.trim_recipe_variants(rw, &tables, dir, &recipe, 1, None)?;
            assert_eq!(trimmed.entries, u64::from(i - 1));
            assert_eq!(trimmed.unlinks, 0);
            assert_eq!(
                ObjectRow::lookup(rw, &tables, &object)?.unwrap().refcount,
                1
            );
            writer.record_removals(trimmed, Removals::default());
            if i == 1 {
                writer.commit_synced(&env, &stamps)?;
            } else {
                stamps.sync_at(true, || Duration::ZERO, |_| true);
                writer.finish_unit(&env, &stamps, false, Some(&worker), || {})?;
            }
        }
        {
            let ro = env.begin_ro()?;
            assert!(ro.get(tables.entries, &[1; 32])?.is_none());
            assert!(ro.get(tables.entries, &[2; 32])?.is_some());
            assert_eq!(fs::read(&path)?, [7; 512]);
        }
        // The lock goes with the last reference to the worker. A
        // publisher cannot reclaim the name while its removal waits.
        let mut writer = WriteGuard::begin(&env, dir, "publish")?;
        let last = Removals::retire(&mut writer.tx, &tables, dir, &[2; 32])?;
        assert_eq!(last.unlinks, 1);
        writer.record_removals(last, Removals::default());
        stamps.sync_at(true, || Duration::ZERO, |_| true);
        worker.close();
        assert!(stamps.read_counters().contains(&("index_worker_syncs", 1)));
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        let paused = SyncWorker {
            state: std::sync::Mutex::new(SyncState::Running(send, std::thread::spawn(|| {}))),
            after_cargo: Default::default(),
        };
        writer.finish_unit(&env, &stamps, false, Some(&paused), || {})?;
        let task = receive.try_recv()?;
        assert!(env.begin_ro()?.get(tables.objects, &object)?.is_none());
        assert_eq!(fs::read(&path)?, [7; 512]);
        assert!(WriteGuard::try_begin(&env, dir, "publish")?.is_none());
        task.run();
        assert!(!path.try_exists()?);
        let next = WriteGuard::try_begin(&env, dir, "publish")?.unwrap();
        fs::write(&path, b"new")?;
        drop(next);
        paused.close();
        assert_eq!(fs::read(path)?, b"new");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_trims_that_can_finish_on_one_lease_go_to_the_sync_worker() -> Result<()> {
        let small = EVICT_UNLINKS - 1;
        for (variants, capacity, busy, expect_worker) in [
            (small, small, false, true),
            (small, small, true, true),
            (1, EVICT_UNLINKS, false, false),
            (EVICT_UNLINKS, 1, false, false),
        ] {
            let tmp = tempfile::tempdir()?;
            let dir = tmp.path();
            let (env, _) = open_index(dir)?;
            let stamps = crate::stamps::StampCache::open(dir)?;
            // Without a slot, the worker must be able to finish both
            // batches under the writer lock it received at commit.
            let mut slots = Vec::new();
            if busy {
                for name in [10, 20] {
                    let (slot, _) = IndexLock::lock(dir)?;
                    assert!(slot.defer(&[[name; 33]; 8], &[]));
                    slots.push(slot);
                }
            }
            let worker = SyncWorker::default();
            let mut writer = WriteGuard::begin(&env, dir, "publish")?;
            let batch = |count: u64, packed| -> Result<Removals> {
                let mut files = PendingUnlinks {
                    dir: dir.to_owned(),
                    ..Default::default()
                };
                for n in 0..count {
                    let key = trim_key(n);
                    let path = object_path(dir, &key, packed);
                    fs::create_dir_all(path.parent().unwrap())?;
                    fs::write(path, b"old")?;
                    files.push(&key, packed)?;
                }
                Ok(Removals {
                    entries: 1,
                    unlinks: count,
                    files: Some(Box::new(files)),
                    ..Default::default()
                })
            };
            writer.record_removals(batch(variants, false)?, batch(capacity, true)?);
            stamps.sync_at(true, || Duration::ZERO, |_| true);
            writer.finish_unit(&env, &stamps, false, Some(&worker), || {})?;
            assert_eq!(
                matches!(*worker.state.lock().unwrap(), SyncState::Running(..)),
                expect_worker
            );
            worker.close();
            drop(slots);
            let counts: HashMap<_, _> = stamps.read_counters().into_iter().collect();
            assert_eq!(counts["index_unlinks"], variants + capacity);
            assert_eq!(
                counts.get("index_deferred_unlinks").copied().unwrap_or(0),
                if busy { 0 } else { variants + capacity }
            );
            assert_eq!(stamps.index_writers()["retire"].writes, 0);
            for (count, packed) in [(variants, false), (capacity, true)] {
                for n in 0..count {
                    assert!(!object_path(dir, &trim_key(n), packed).try_exists()?);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn forced_and_retried_syncs_stay_with_the_writer() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let (env, _) = open_index(dir)?;
        let stamps = crate::stamps::StampCache::open(dir)?;
        let worker = SyncWorker::default();
        for force in [true, false] {
            let writer = WriteGuard::begin(&env, dir, "publish")?;
            if !force {
                stamps.sync_at(true, || Duration::ZERO, |_| false);
            }
            writer.finish_unit(&env, &stamps, force, Some(&worker), || {})?;
            assert!(matches!(*worker.state.lock().unwrap(), SyncState::Idle));
        }
        let counts = stamps.read_counters();
        assert!(counts.contains(&("index_forced_syncs", 1)));
        assert!(counts.contains(&("index_sync_retries", 1)));
        Ok(())
    }

    #[test]
    fn cargo_sync_worker_finishes_steady_commits_before_returning() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let (env, _) = open_index(dir)?;
        let stamps = crate::stamps::StampCache::open(dir)?;
        let worker = SyncWorker::default();
        for _ in 0..3 {
            let writer = WriteGuard::begin(&env, dir, "publish")?;
            stamps.sync_at(true, || Duration::ZERO, |_| true);
            writer.finish_unit(&env, &stamps, false, Some(&worker), || {})?;
        }
        worker.close();
        let counts = stamps.read_counters();
        assert!(counts.contains(&("index_worker_syncs", 3)));
        assert!(counts.contains(&("index_elapsed_syncs", 3)));
        Ok(())
    }

    #[test]
    fn deferred_build_commit_is_visible_without_steady_sync_and_honors_force() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let (env, tables) = open_index(dir)?;
        let stamps = crate::stamps::StampCache::open(dir)?;
        // Make a steady sync immediately due via elapsed time.
        stamps.sync_at(true, || Duration::ZERO, |_| true);
        let mut wg = WriteGuard::begin(&env, dir, "publish")?;
        wg.tx.put(tables.settings, b"deferred-key", b"visible")?;
        crate::stamps::SYNC_TIME.set(Some(Duration::from_secs(6)));
        wg.commit_deferred(&env, &stamps)?;
        crate::stamps::SYNC_TIME.set(None);
        // Visible immediately in a fresh read transaction with zero syncs.
        let ro = env.begin_ro()?;
        assert_eq!(
            ro.get(tables.settings, b"deferred-key")?,
            Some(b"visible".as_slice())
        );
        drop(ro);
        let counts = stamps.read_counters();
        assert!(!counts.iter().any(|(k, _)| *k == "index_elapsed_syncs"));
        assert!(!counts.iter().any(|(k, _)| *k == "index_forced_syncs"));
        // A subsequent regular unit commit picks up the overdue sync on its worker.
        let worker = SyncWorker::default();
        let wg = WriteGuard::begin(&env, dir, "publish")?;
        wg.finish_unit(&env, &stamps, false, Some(&worker), || {})?;
        worker.close();
        let counts = stamps.read_counters();
        assert!(counts.contains(&("index_worker_syncs", 1)));
        assert!(counts.contains(&("index_elapsed_syncs", 1)));
        // Force still syncs immediately under DeferSteady.
        let wg = WriteGuard::begin(&env, dir, "publish")?;
        wg.finish_with_policy(&env, &stamps, true, SyncPolicy::DeferSteady, || {})?;
        let counts = stamps.read_counters();
        assert!(counts.contains(&("index_forced_syncs", 1)));
        Ok(())
    }

    #[test]
    fn grouped_variant_trims_check_all_names_and_bound_the_scan() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let (env, _) = open_index(dir)?;
        let mut wg = WriteGuard::begin(&env, dir, "publish")?;
        for i in 0u8..3 {
            assert!(wg.can_claim(&[[222; 32]]));
            let mut pending = PendingUnlinks {
                dir: dir.to_path_buf(),
                ..Default::default()
            };
            for n in 0..16 {
                pending.push(&[16 * i + n; 32], n % 2 == 0)?;
            }
            let mut totals = crate::stamps::RemovalTotals::default();
            let kind = if i == 0 {
                "build script"
            } else {
                "Rust compiler"
            };
            totals.record(&[crate::stamps::producer_code(kind)], 100 + u64::from(i));
            wg.record_removals(
                Removals {
                    by_kind: Some(Box::new(totals)),
                    entries: 1,
                    unlinks: 16,
                    max_entry_unlinks: 16,
                    files: Some(Box::new(pending)),
                    ..Default::default()
                },
                Default::default(),
            );
            assert!(!wg.can_claim(&[[0; 32]]));
            assert!(!wg.can_claim(&[[222; 32], [16 * i + 15; 32]]));
        }
        assert!(!wg.can_append());
        let (variants, _) = wg.timing.removals.as_ref().unwrap();
        assert_eq!(
            (
                variants.entries,
                variants.unlinks,
                variants.max_entry_unlinks
            ),
            (3, 48, 16)
        );
        assert_eq!(variants.files.as_ref().unwrap().records.len(), 48);
        let stamps = crate::stamps::StampCache::open(dir)?;
        wg.commit_synced(&env, &stamps)?;
        let kinds = stamps.churn();
        let scripts = &kinds["build script"];
        let units = &kinds["Rust compiler"];
        assert_eq!((scripts.superseded, scripts.superseded_bytes), (1, 100));
        assert_eq!((units.superseded, units.superseded_bytes), (2, 203));
        assert_eq!((units.evicted, units.retired), (0, 0));
        Ok(())
    }

    #[test]
    fn contested_optional_trimming_keeps_the_hard_limit_and_makes_progress() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let (env, tables) = open_index(dir)?;
        let mut rw = env.begin_rw()?;
        // Charge large files without writing their payloads. One removal
        // reaches the per-lease file budget on a contested publication.
        let size = 2 << 20;
        let cost = ENTRY_OVERHEAD + EVICT_UNLINKS * size;
        for i in 0..32u64 {
            let key = [i as u8; 32];
            let id = insert_entry(&mut rw, &tables, &key, &key, i as i64, 1, &[], &[])?;
            let mut files = Vec::new();
            let mut new = NewObjects::default();
            for j in 0..EVICT_UNLINKS {
                let d = *blake3::hash(&(i * EVICT_UNLINKS + j).to_le_bytes()).as_bytes();
                new.insert(&mut rw, &tables, &d, size, size, false)?;
                files.push(d);
            }
            let linked = new
                .link_entry_outputs(&mut rw, &tables, id, files.as_flattened())?
                .unwrap();
            assert_eq!(
                linked
                    .trim_recipe_variants(&mut rw, &tables, dir, &key, 1, None)?
                    .entries,
                0
            );
        }
        let total = 32 * cost;
        add_counter(&mut rw, &tables, b"bytes", total as i64)?;
        let hard = total - cost;
        let target = hard - 8 * cost;
        let now = 100_000_000;

        // While room is tight, progress on every publication even
        // when the time doesn't advance at all.
        let batches = 3;
        for _ in 0..batches {
            let trim = evict_entries(&mut rw, &tables, dir, hard, target, now, true)?;
            assert_eq!(trim.entries, 1);
            assert!(trim.pending);
        }
        let progress = b"capacity_trim_progress";
        assert!(rw.exists(tables.settings, progress)?);
        {
            let idle = evict_entries(&mut rw, &tables, dir, hard, target, now, true)?;
            assert_eq!(
                idle.entries, 0,
                "a queued writer started another optional batch"
            );
            assert!(idle.pending);
            assert_eq!(idle.evict_rows, 0);
            assert_eq!(idle.evict_deferred, 1);
        }
        // A contested publication follows even when time never advances.
        let next = evict_entries(&mut rw, &tables, dir, hard, target, now, true)?;
        assert_eq!(next.entries, 1);
        assert!(next.pending);
        // A new charge during the pause must not prolong the cycle.
        add_counter(&mut rw, &tables, b"bytes", cost as i64)?;
        let paused = evict_entries(&mut rw, &tables, dir, hard, target, now, true)?;
        assert_eq!(paused.evict_deferred, 1);
        let quiet = evict_entries(&mut rw, &tables, dir, hard, target, now, false)?;
        assert_eq!(quiet.entries, 8 - batches);
        assert!(!quiet.pending);
        assert!(quiet.force_sync);
        assert_eq!(usage_rw(&rw, &tables)?, target + cost);
        assert!(!rw.exists(tables.settings, progress)?);
        // A burst must restore the hard limit and leave a minimum
        // cushion when the next idle writer finishes the cycle.
        let hard = target;
        let target = hard - 8 * cost;
        for _ in 0..batches {
            assert_eq!(
                evict_entries(&mut rw, &tables, dir, hard, target, now, true)?.entries,
                1
            );
        }
        let skip = evict_entries(&mut rw, &tables, dir, hard, target, now, true)?;
        assert_eq!(skip.evict_deferred, 1);
        let next = evict_entries(&mut rw, &tables, dir, hard, target, now, true)?;
        assert_eq!(next.entries, 1);
        add_counter(&mut rw, &tables, b"bytes", ((batches + 2) * cost) as i64)?;
        let forced = evict_entries(&mut rw, &tables, dir, hard, target, now, true)?;
        assert_eq!(forced.entries, 2);
        assert_eq!(usage_rw(&rw, &tables)?, hard);
        assert!(forced.pending);
        let finish = evict_entries(&mut rw, &tables, dir, hard, target, now, false)?;
        assert_eq!(finish.entries, 4);
        assert!(!finish.pending);
        assert_eq!(usage_rw(&rw, &tables)?, target + 4 * cost);
        let lower = target - 1;
        let manual = evict_entries(&mut rw, &tables, dir, lower, lower, now, true)?;
        assert!(!manual.pending);
        assert!(usage_rw(&rw, &tables)? <= lower);
        Ok(())
    }

    #[test]
    fn optional_trimming_yields_after_retiring_a_file_batch() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let (env, tables) = open_index(dir)?;
        let mut rw = env.begin_rw()?;
        let shared = [255; 32];
        let cost = ENTRY_OVERHEAD + EVICT_UNLINKS * 8;
        for i in 0u64..8 {
            let key = [i as u8; 32];
            let id = insert_entry(&mut rw, &tables, &key, &key, i as i64, 1, &[], &[])?;
            let mut files = vec![shared];
            let mut new = NewObjects::default();
            if i == 0 {
                new.insert(&mut rw, &tables, &shared, 8, 8, false)?;
            }
            for n in 0..EVICT_UNLINKS {
                let digest = *blake3::hash(&(i * EVICT_UNLINKS + n).to_le_bytes()).as_bytes();
                new.insert(&mut rw, &tables, &digest, 8, 8, false)?;
                files.push(digest);
            }
            let links = new
                .link_entry_outputs(&mut rw, &tables, id, files.as_flattened())?
                .unwrap();
            assert_eq!(
                links
                    .trim_recipe_variants(&mut rw, &tables, dir, &key, 1, None)?
                    .entries,
                0
            );
        }
        let total = cost * 8 + 8;
        add_counter(&mut rw, &tables, b"bytes", total as i64)?;
        let hard = total - 1;
        let target = total - 3 * cost;
        for round in 1..=3 {
            let trim = evict_entries(&mut rw, &tables, dir, hard, target, 10, true)?;
            assert_eq!((trim.entries, trim.unlinks), (1, EVICT_UNLINKS));
            assert_eq!(usage_rw(&rw, &tables)?, total - round * cost);
            assert_eq!(trim.pending, round < 3);
            assert_eq!(trim.force_sync, round == 3);
            assert!(rw.exists(tables.objects, &shared)?);
        }
        // With no queue a single trim can finish the lower target.
        let trim = evict_entries(
            &mut rw,
            &tables,
            dir,
            target - 1,
            target - 2 * cost,
            10,
            false,
        )?;
        assert_eq!((trim.entries, trim.unlinks), (2, 2 * EVICT_UNLINKS));
        assert_eq!(trim.max_entry_unlinks, EVICT_UNLINKS);
        assert!(!trim.pending);
        // Reducing the budget still requires two complete entries now.
        let trim = evict_entries(&mut rw, &tables, dir, cost + 8, 0, 11, true)?;
        assert_eq!((trim.entries, trim.unlinks), (2, 2 * EVICT_UNLINKS));
        assert_eq!(trim.max_entry_unlinks, EVICT_UNLINKS);
        assert!(trim.pending);
        assert_eq!(usage_rw(&rw, &tables)?, cost + 8);
        // A zero limit also releases the shared file.
        let trim = evict_entries(&mut rw, &tables, dir, 0, 0, 12, true)?;
        assert_eq!((trim.entries, trim.unlinks), (1, EVICT_UNLINKS + 1));
        assert_eq!(trim.max_entry_unlinks, EVICT_UNLINKS + 1);
        assert!(!trim.pending);
        assert_eq!(usage_rw(&rw, &tables)?, 0);
        assert_eq!(rw.entries(tables.objects)?, 0);
        Ok(())
    }

    #[test]
    fn large_tagged_compiler_entries_are_scored_by_their_stored_bytes() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (env, tables) = open_index(tmp.path())?;
        let mut rw = env.begin_rw()?;
        // 1 s of compilation for 64 MiB is less valuable per byte than
        // 64 ms for 1 MiB. A legacy build of the same shape still needs
        // the metadata estimate. A modern build already has that charge.
        for (i, kind, bytes, ms) in [
            (1, Some("Rust compiler"), 64 << 20, 1024),
            (2, Some("native tool"), 1 << 20, 64),
            (3, None, 64 << 20, 1024),
            (4, Some("whole build"), 4096, 1024),
            (5, Some("saved state"), 64 << 20, 0),
        ] {
            let key = [i; 32];
            let id = insert_entry(&mut rw, &tables, &key, &key, 1, ms, &[], &[])?;
            let mut outputs = Vec::new();
            for n in 0..if i == 2 { 1 } else { 64 } {
                outputs.extend_from_slice(&[n; 32]);
            }
            if let Some(kind) = kind {
                outputs.push(crate::stamps::producer_code(kind));
            }
            rw.put(tables.entry_outputs, &id.to_be_bytes(), &outputs)?;
            set_entry_lru_bytes(&mut rw, &tables, id, &key, &key, 1, ms, bytes)?;
            touch_entry(&mut rw, &tables, &key, 2)?;
        }
        let batch = eviction_batch(&rw, &tables, 60_000_003)?;
        let order: Vec<_> = batch.iter().map(|(key, _)| key[0]).collect();
        assert_eq!(order, [5, 1, 2, 3, 4]);
        Ok(())
    }

    #[test]
    fn eviction_matches_the_full_window_across_ties_and_late_candidates() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (env, tables) = open_index(tmp.path())?;
        let mut rw = env.begin_rw()?;
        let mut expected = Vec::new();
        // Insert out of LRU order. Scores use the same timestamp unit as
        // the index. One MiB gives a second per millisecond, with costs floored at one.
        for id in 1u64..=2100 {
            let n = id * 31 % 2100;
            let used = (n as i64 / 8 + 1) * 1_000_000;
            let cost = if n < 64 { 15 } else { (n * 73 % 37) as i64 };
            let key = *blake3::hash(&id.to_le_bytes()).as_bytes();
            let recipe = [42; 32];
            rw.put(
                tables.entries_by_lru,
                &lru_idx_key(used, id),
                &lru_idx_val(&key, &recipe, cost, 1 << 20),
            )?;
            expected.push((used, id, cost, key, recipe));
        }
        expected.sort_unstable();
        expected.truncate(2048);
        expected.sort_unstable_by_key(|&(used, id, cost, ..)| (used + cost.max(1) * 1_000_000, id));
        let chosen = eviction_batch(&rw, &tables, 1_000_000_000)?;
        assert_eq!(
            chosen,
            expected
                .into_iter()
                .take(EVICT_BATCH)
                .map(|(_, _, _, key, recipe)| (key, recipe))
                .collect::<Vec<_>>()
        );
        Ok(())
    }

    #[test]
    fn eviction_stops_only_after_ties_and_respects_the_window_limit() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (env, tables) = open_index(tmp.path())?;
        let mut rw = env.begin_rw()?;
        let put = |rw: &mut RwTxn<'_>, id, used, ms, bytes| {
            rw.put(
                tables.entries_by_lru,
                &lru_idx_key(used, id),
                &lru_idx_val(&[id as u8; 32], &[0; 32], ms, bytes),
            )
        };
        let ids = |rw: &RwTxn<'_>| -> Result<Vec<_>> {
            Ok(eviction_batch(rw, &tables, 100_000_000)?
                .into_iter()
                .map(|(key, _)| key[0])
                .collect())
        };
        // The first 64 scores tie at two seconds. A later zero-bonus
        // entry ties that score but wins on its smaller id.
        for id in 2..=65 {
            put(&mut rw, id, 1_000_000, 1, 1 << 20)?;
        }
        put(&mut rw, 1, 2_000_000, 1, 2 << 20)?;
        assert_eq!(ids(&rw)?, (1..=64).collect::<Vec<_>>());

        // Give all 2048 in-window entries the same bonus. The cheaper
        // 2049th entry must wait for another batch.
        for id in 1..=2048 {
            let used = match id {
                1 => 2_000_000,
                2..=65 => 1_000_000,
                _ => 3_000_000,
            };
            put(&mut rw, id, used, 100, 1 << 20)?;
        }
        put(&mut rw, 2049, 3_000_000, 1, 1 << 20)?;
        assert_eq!(ids(&rw)?, (2..=65).collect::<Vec<_>>());
        Ok(())
    }

    #[test]
    fn an_extended_scan_counts_only_entries_actually_evicted() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let (env, tables) = open_index(dir)?;
        let mut rw = env.begin_rw()?;
        let object_bytes = 96 << 20;
        let key = |i: u64| *blake3::hash(&i.to_be_bytes()).as_bytes();
        for i in 0..2051 {
            let digest = key(i);
            let used = if i == 2050 { 99_000_000 } else { 1 };
            let id = insert_entry(&mut rw, &tables, &digest, &digest, used, 1, &[], &[])?;
            if i >= 2048 {
                let mut new = NewObjects::default();
                new.insert(&mut rw, &tables, &digest, object_bytes, object_bytes, false)?;
                let links = new
                    .link_entry_outputs(&mut rw, &tables, id, &digest)?
                    .unwrap();
                assert_eq!(
                    links
                        .trim_recipe_variants(&mut rw, &tables, dir, &digest, 1, None)?
                        .entries,
                    0
                );
                set_entry_lru_bytes(
                    &mut rw,
                    &tables,
                    id,
                    &digest,
                    &digest,
                    used,
                    1,
                    object_bytes,
                )?;
            }
        }
        let total = 2051 * ENTRY_OVERHEAD + 3 * object_bytes;
        add_counter(&mut rw, &tables, b"bytes", total as i64)?;
        let limit = total - 1;
        let trim = evict_oldest(&mut rw, &tables, dir, limit, limit, 100_000_000, true)?;
        assert_eq!(
            (trim.entries, trim.evict_extra_entries, trim.evict_extended),
            (1, 1, 1)
        );
        assert_eq!((trim.evict_rows, trim.evict_extra_rows), (2050, 2));
        assert_eq!(trim.max_entry_unlinks, 1);
        assert_eq!(
            usage_rw(&rw, &tables)?,
            total - ENTRY_OVERHEAD - object_bytes
        );
        assert!(rw.exists(tables.entries, &key(0))?);
        assert!(!rw.exists(tables.entries, &key(2048))?);
        assert!(rw.exists(tables.entries, &key(2049))?);
        assert!(rw.exists(tables.entries, &key(2050))?);
        Ok(())
    }

    pub(super) fn trim_key(n: u64) -> Digest {
        *blake3::hash(&n.to_be_bytes()).as_bytes()
    }

    // Exercise real index rows, references and charges without writing the payloads.
    pub(super) fn charge_entries(
        rw: &mut RwTxn<'_>,
        tables: &Tables,
        dir: &Path,
        ids: std::ops::Range<u64>,
        used: i64,
        bytes: u64,
    ) -> Result<()> {
        let charge = (ids.end - ids.start) * (ENTRY_OVERHEAD + bytes);
        for n in ids {
            let key = trim_key(n);
            let id = insert_entry(rw, tables, &key, &key, used, 10, &[], &[])?;
            if bytes > 0 {
                let mut new = NewObjects::default();
                new.insert(rw, tables, &key, bytes, bytes, false)?;
                let links = new.link_entry_outputs(rw, tables, id, &key)?.unwrap();
                assert_eq!(
                    links
                        .trim_recipe_variants(rw, tables, dir, &key, 1, None)?
                        .entries,
                    0
                );
                set_entry_lru_bytes(rw, tables, id, &key, &key, used, 10, bytes)?;
            }
        }
        add_counter(rw, tables, b"bytes", charge as i64)?;
        Ok(())
    }

    #[test]
    fn a_long_run_of_compact_entries_cannot_starve_later_eviction_candidates() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let (env, tables) = open_index(dir)?;
        let mut rw = env.begin_rw()?;
        charge_entries(&mut rw, &tables, dir, 0..12_800, 1, 0)?;
        charge_entries(&mut rw, &tables, dir, 12_800..12_832, 2, 32 << 20)?;
        let total = usage_rw(&rw, &tables)?;
        let limit = total - 1;
        let target = total - (1 << 20);
        let mut previous = None;
        // One mandatory removal, one strictly advancing search, one large victim.
        for (round, expected) in [1, 0, 1].into_iter().enumerate() {
            let trim = evict_oldest(&mut rw, &tables, dir, limit, target, 100_000_000, true)?;
            assert_eq!(trim.entries, expected);
            assert_eq!(trim.pending, round < 2);
            assert_eq!(trim.evict_resumed, u64::from(round > 0));
            assert!(trim.evict_rows <= 8192);
            assert!(usage_rw(&rw, &tables)? <= limit);
            assert_eq!(
                rw.exists(tables.settings, b"capacity_trim_next")?,
                trim.pending
            );
            if trim.pending {
                assert!(trim.evict_next > previous);
                previous = trim.evict_next;
                rw.commit()?;
                rw = env.begin_rw()?;
            }
        }
        assert!(usage_rw(&rw, &tables)? <= target);
        assert!(!rw.exists(tables.entries, &trim_key(0))?);
        assert!(rw.exists(tables.entries, &trim_key(1))?);
        assert!(!rw.exists(tables.entries, &trim_key(12_800))?);
        assert_eq!(get_counter_rw(&rw, &tables, b"evicted")?, 2);
        assert!(!take_evicted_key_within(
            &mut rw,
            &tables,
            &trim_key(1),
            100_000_001,
            5
        )?);
        Ok(())
    }

    #[test]
    fn repeated_trims_can_seek_past_a_verified_compact_prefix() -> Result<()> {
        fn exercise(small: u64, keep_hint: bool) -> Result<(u64, u64, u64)> {
            let tmp = tempfile::tempdir()?;
            let dir = tmp.path();
            let (env, tables) = open_index(dir)?;
            let mut rw = env.begin_rw()?;
            let large = 32 << 20;
            charge_entries(&mut rw, &tables, dir, 0..small, 1, 0)?;
            charge_entries(&mut rw, &tables, dir, small..small + 64, 2, large)?;
            let limit = usage_rw(&rw, &tables)? - 1;
            let target = limit - limit / 10;
            let mut scanned = 0;
            let mut tiny = 0;
            let mut reclaimed = 0;
            for round in 0..4 {
                let now = 100_000_000 + round as i64;
                if round > 0 {
                    // Replace seven evicted objects and overshoot by another 4 MiB.
                    let start = small + 64 + 7 * (round - 1);
                    charge_entries(&mut rw, &tables, dir, start..start + 6, now, large)?;
                    charge_entries(
                        &mut rw,
                        &tables,
                        dir,
                        start + 6..start + 7,
                        now,
                        large + (4 << 20),
                    )?;
                }
                let before = usage_rw(&rw, &tables)?;
                assert!(before > limit);
                let mut previous = None;
                loop {
                    if !keep_hint {
                        // Keep NEXT and all other policy identical.
                        rw.del(tables.settings, COMPACT_PREFIX)?;
                    }
                    let trim = evict_oldest(&mut rw, &tables, dir, limit, target, now, false)?;
                    assert!(usage_rw(&rw, &tables)? <= limit);
                    assert!(trim.evict_rows <= 8192 * trim.entries.div_ceil(64).max(1));
                    assert!(trim.entries > 0 || trim.evict_next > previous);
                    previous = trim.evict_next;
                    scanned += trim.evict_rows;
                    tiny += trim.entries - trim.unlinks;
                    if round > 0 && keep_hint {
                        assert_eq!(trim.evict_resumed, 1);
                        assert!(trim.evict_rows <= 4096 + 65);
                        assert!(!trim.pending);
                    }
                    rw.commit()?;
                    rw = env.begin_rw()?;
                    if !trim.pending {
                        break;
                    }
                }
                let after = usage_rw(&rw, &tables)?;
                assert!(after <= target);
                assert_eq!((before - after) / large, 7);
                reclaimed += before - after;
            }
            Ok((scanned, tiny, reclaimed))
        }
        for small in [16_384, 24_576] {
            let skip = exercise(small, false)?;
            let seek = exercise(small, true)?;
            eprintln!("compact={small} (rows, tiny, bytes) skip={skip:?} seek={seek:?}");
            assert!(seek.0 * skip.2 < skip.0 * seek.2);
            assert_eq!(seek.1, 1);
            assert!(seek.1 < skip.1);
        }
        Ok(())
    }

    #[test]
    fn a_compact_prefix_must_still_match_the_limit_clock_and_index() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let (env, tables) = open_index(dir)?;
        let mut rw = env.begin_rw()?;
        let now = 100_000_000;
        charge_entries(&mut rw, &tables, dir, 0..10_000, 1, 0)?;
        charge_entries(&mut rw, &tables, dir, 10_000..10_032, 2, 32 << 20)?;
        let limit = usage_rw(&rw, &tables)? - 1;
        let target = limit - (1 << 20);
        let trim = |rw: &mut RwTxn<'_>| evict_oldest(rw, &tables, dir, limit, target, now, false);
        assert!(trim(&mut rw)?.pending);
        assert!(!trim(&mut rw)?.pending);
        let end = lru_idx_key(1, 10_000);
        assert_eq!(compact_prefix(&mut rw, &tables, limit, now)?, Some(end));
        rw.commit()?;

        // Each dropped transaction must also roll back its hint changes.
        for (budget, time) in [
            (limit + 1, now),
            (limit, now - 1),
            (limit, now + PREFIX_LIFETIME_US),
        ] {
            let mut rw = env.begin_rw()?;
            assert!(rw.exists(tables.settings, COMPACT_PREFIX)?);
            assert_eq!(
                evict_oldest(&mut rw, &tables, dir, budget, target, time, false)?.evict_rows,
                0
            );
            assert!(!rw.exists(tables.settings, COMPACT_PREFIX)?);
        }
        for change in ["touch", "insert", "refresh"] {
            let mut rw = env.begin_rw()?;
            assert!(rw.exists(tables.settings, COMPACT_PREFIX)?);
            match change {
                "touch" => touch_entry(&mut rw, &tables, &trim_key(10_001), 0)?,
                "insert" => charge_entries(&mut rw, &tables, dir, 12_000..12_001, 0, COMPACT)?,
                _ => refresh_record(
                    &mut rw,
                    &tables,
                    &trim_key(6000),
                    &[],
                    &vec![0; COMPACT as usize],
                    10,
                    true,
                )?,
            }
            assert!(!rw.exists(tables.settings, COMPACT_PREFIX)?);
        }
        for change in ["moved", "large", "legacy", "behind"] {
            let mut rw = env.begin_rw()?;
            let mut prefix = compact_prefix(&mut rw, &tables, limit, now)?;
            let value = lru_idx_val(&trim_key(3), &trim_key(3), 10, COMPACT);
            match change {
                "moved" => touch_entry(&mut rw, &tables, &trim_key(9999), now)?,
                "large" => rw.put(tables.entries_by_lru, &lru_idx_key(1, 4), &value)?,
                "legacy" => rw.put(tables.entries_by_lru, &lru_idx_key(1, 4), &value[..72])?,
                _ => prefix = Some(lru_idx_key(1, 10)),
            }
            let mut stats = Removals::default();
            let batch = scan_eviction_batch(&rw, &tables, now, &mut stats, &mut prefix)?;
            assert_eq!(stats.evict_resumed, 0);
            assert_eq!(stats.evict_rows, 8192);
            assert!(batch.iter().all(|row| row.key != trim_key(10_001)));
            if matches!(change, "large" | "legacy") {
                assert!(prefix.is_none());
            } else {
                assert_eq!(prefix, Some(lru_idx_key(1, 8193)));
            }
        }
        // A trim to the hard limit still uses the original scan, even
        // when an ordinary publication could seek to the large entries.
        let mut rw = env.begin_rw()?;
        charge_entries(
            &mut rw,
            &tables,
            dir,
            12_000..12_001,
            now,
            (32 << 20) + ENTRY_OVERHEAD,
        )?;
        let trimmed = evict_oldest(&mut rw, &tables, dir, limit, limit, now, false)?;
        assert_eq!(
            (trimmed.entries, trimmed.evict_resumed, trimmed.pending),
            (1, 0, false)
        );
        assert_eq!(usage_rw(&rw, &tables)?, limit - ENTRY_OVERHEAD + 1);
        Ok(())
    }

    #[test]
    fn compact_skips_require_progress_and_account_for_shared_objects() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let (env, tables) = open_index(dir)?;
        let mut rw = env.begin_rw()?;
        let now = 100_000_000;
        charge_entries(&mut rw, &tables, dir, 0..8300, 1, 0)?;
        let small = usage_rw(&rw, &tables)?;
        rw.commit()?;
        {
            let mut rw = env.begin_rw()?;
            let trim = evict_oldest(&mut rw, &tables, dir, small - 1, small / 2, now, false)?;
            assert_eq!((trim.entries, trim.evict_rows), (64, 2048));
            assert!(trim.evict_next.is_none());
        }
        let mut rw = env.begin_rw()?;
        // The first large victim shares every byte with a fresh entry.
        // A 72-byte legacy row after the first tiny victim has no size tag.
        charge_entries(&mut rw, &tables, dir, 8300..8301, 0, 1 << 30)?;
        let legacy = lru_idx_val(&trim_key(1), &trim_key(1), 10, 0);
        rw.put(tables.entries_by_lru, &lru_idx_key(1, 2), &legacy[..72])?;
        let shared = trim_key(8300);
        let fresh = trim_key(8301);
        let id = insert_entry(&mut rw, &tables, &fresh, &fresh, now, 10, &[], &[])?;
        let links = NewObjects::default()
            .link_entry_outputs(&mut rw, &tables, id, &shared)?
            .unwrap();
        assert_eq!(
            links
                .trim_recipe_variants(&mut rw, &tables, dir, &fresh, 1, None)?
                .entries,
            0
        );
        set_entry_lru_bytes(&mut rw, &tables, id, &fresh, &fresh, now, 10, 1 << 30)?;
        add_counter(&mut rw, &tables, b"bytes", ENTRY_OVERHEAD as i64)?;
        let limit = usage_rw(&rw, &tables)? - 2 * ENTRY_OVERHEAD;
        let target = limit - (1 << 20);
        let trim = evict_oldest(&mut rw, &tables, dir, limit, target, now, false)?;
        assert_eq!((trim.entries, trim.unlinks, trim.evict_rows), (3, 0, 8192));
        assert!(trim.pending && trim.evict_next.is_some());
        assert_eq!(usage_rw(&rw, &tables)?, limit - ENTRY_OVERHEAD);
        assert!(!rw.exists(tables.entries, &shared)?);
        assert!(!rw.exists(tables.entries, &trim_key(0))?);
        assert!(!rw.exists(tables.entries, &trim_key(1))?);
        assert!(rw.exists(tables.entries, &trim_key(2))?);
        assert!(rw.exists(tables.entries, &fresh)?);
        // No more forward cursor at EOF. Resume normal eviction to
        // build the cushion even when every remaining old row is small.
        let trim = evict_oldest(&mut rw, &tables, dir, limit, target, now, false)?;
        assert_eq!((trim.entries, trim.evict_resumed), (64, 1));
        assert!(trim.evict_next.is_none());
        assert!(rw.exists(tables.entries, &fresh)?);
        Ok(())
    }

    #[test]
    fn a_headroom_deficit_still_trims_through_compact_rows() -> Result<()> {
        // Use the actual publisher with an isolated free-space requirement.
        const RESERVE: &str = "1000000TiB";
        if std::env::var("JATO_MIN_FREE").as_deref() != Ok(RESERVE) {
            let out = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "index::tests::a_headroom_deficit_still_trims_through_compact_rows",
                ])
                .env("JATO_MIN_FREE", RESERVE)
                .output()?;
            assert!(out.status.success(), "{out:?}");
            assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
            return Ok(());
        }
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let mut store = crate::cas::Store::at(dir.to_owned())?;
        store.set_budget(4 << 30);
        let (env, tables) = open_index(dir)?;
        let mut rw = env.begin_rw()?;
        charge_entries(&mut rw, &tables, dir, 0..10_000, 1, 0)?;
        charge_entries(&mut rw, &tables, dir, 10_000..10_064, 2, 32 << 20)?;
        rw.commit()?;
        let detail = crate::command::encode_detail(0, &[], &[]);
        let manifest = crate::manifest::Manifest {
            detail: *blake3::hash(&detail).as_bytes(),
            ..Default::default()
        };
        assert!(
            store
                .commit("compiler", &[42; 32], &manifest, &detail, 1, &mut [])?
                .is_some()
        );
        let stats = store.stats()?;
        assert!(stats.stored_bytes <= 1 << 30);
        // Reaching `trim_target(1 GiB)` (`921.6 MiB`) with `32 MiB` objects
        // leaves at least `28 * 32 MiB` (`896 MiB`) while keeping all 10,000
        // compact rows intact under retention scoring instead of burning the
        // 64-entry batch limit on compact rows.
        assert!(
            stats.object_stored_bytes >= 28 * (32 << 20),
            "over-evicted below trim_target: {} bytes ({} entries left)",
            stats.object_stored_bytes,
            stats.entries
        );
        if crate::retain::enabled() {
            assert!(
                stats.entries >= 10_000,
                "compact entries should survive when large entries satisfy trim: {}",
                stats.entries
            );
        }
        Ok(())
    }

    #[test]
    fn a_saved_position_never_skips_the_oldest_window_or_selects_fresh_entries() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (env, tables) = open_index(tmp.path())?;
        let mut rw = env.begin_rw()?;
        let put = |rw: &mut RwTxn<'_>, id: u64, used: i64, bytes: u64| {
            let key = *blake3::hash(&id.to_be_bytes()).as_bytes();
            rw.put(
                tables.entries_by_lru,
                &lru_idx_key(used, id),
                &lru_idx_val(&key, &[0; 32], 100, bytes),
            )?;
            Ok::<_, anyhow::Error>(key)
        };
        for id in 0..8192 {
            put(&mut rw, id, 1, 8192)?;
        }
        add_counter(&mut rw, &tables, b"_entry_count", 8194)?;
        add_counter(&mut rw, &tables, b"bytes", 2 << 30)?;
        let old = put(&mut rw, 16, 1, 4 << 20)?;
        let later = put(&mut rw, 8193, 2, 16 << 20)?;
        let fresh = put(&mut rw, 8194, 40_000_000, 32 << 20)?;
        // A stale hint may point behind the scan, into a gap or
        // beyond the last key. The oldest results still compete and
        // nothing touched in the last minute jumps ahead of them.
        for (hint, resumed, find_later) in [
            (lru_idx_key(1, 10), false, false),
            (lru_idx_key(2, 8192), true, true),
            (lru_idx_key(3, 0), true, false),
            ([0xff; 16], true, false),
        ] {
            let mut stats = Removals {
                evict_next: Some(hint),
                ..Default::default()
            };
            let batch = scan_eviction_batch(&rw, &tables, 100_000_000, &mut stats, &mut None)?;
            assert_eq!(batch.len(), EVICT_BATCH);
            assert!(batch.iter().any(|row| row.key == old));
            assert!(!batch.iter().any(|row| row.key == fresh));
            assert_eq!(batch.iter().any(|row| row.key == later), find_later);
            assert_eq!(stats.evict_resumed, u64::from(resumed));
            assert_eq!(
                batch
                    .iter()
                    .map(|row| row.key)
                    .collect::<std::collections::HashSet<_>>()
                    .len(),
                EVICT_BATCH
            );
        }
        // Raising the budget cancels both the pending trim and its hint.
        set_u64_setting(&mut rw, &tables, b"capacity_trim_limit", 2 << 30)?;
        rw.put(tables.settings, b"capacity_trim_next", &[0xff; 16])?;
        let trim = evict_entries(
            &mut rw,
            &tables,
            tmp.path(),
            3 << 30,
            1 << 30,
            100_000_000,
            true,
        )?;
        assert_eq!(trim.evict_rows, 0);
        assert!(!rw.exists(tables.settings, b"capacity_trim_next")?);
        assert!(!rw.exists(tables.settings, b"capacity_trim_limit")?);
        Ok(())
    }

    #[test]
    fn a_compact_eviction_batch_competes_beyond_the_first_window_but_stays_bounded() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (env, tables) = open_index(tmp.path())?;
        let mut rw = env.begin_rw()?;
        let put = |rw: &mut RwTxn<'_>, id: u64, used, bytes| {
            let key = *blake3::hash(&id.to_be_bytes()).as_bytes();
            rw.put(
                tables.entries_by_lru,
                &lru_idx_key(used, id),
                &lru_idx_val(&key, &[0; 32], 100, bytes),
            )?;
            Ok::<_, anyhow::Error>(key)
        };
        let batch = |rw: &RwTxn<'_>| -> Result<Vec<_>> {
            Ok(eviction_batch(rw, &tables, 100_000_000)?
                .into_iter()
                .map(|(key, _)| key)
                .collect())
        };
        let mut first = vec![];
        for id in 0..8192 {
            let key = put(&mut rw, id, 1, 8192)?;
            if id < 64 {
                first.push(key);
            }
        }
        put(&mut rw, 8192, 2, 16 << 20)?;
        assert_eq!(batch(&rw)?, first);
        let last = put(&mut rw, 8191, 1, 8 << 20)?;
        add_counter(&mut rw, &tables, b"_entry_count", 8193)?;
        add_counter(&mut rw, &tables, b"bytes", 88 << 20)?;
        // The key at the end of the fourth window competes only
        // if the rest of the cache is large enough to warrant a scan.
        assert_eq!(batch(&rw)?, first);
        add_counter(&mut rw, &tables, b"bytes", 1 << 30)?;
        first.pop();
        first.insert(0, last);
        assert_eq!(batch(&rw)?, first);
        let mut stats = Removals::default();
        let scanned = scan_eviction_batch(&rw, &tables, 100_000_000, &mut stats, &mut None)?;
        assert!(scanned[0].extra);
        assert!(scanned[1..].iter().all(|row| !row.extra));
        assert_eq!(
            (
                stats.evict_rows,
                stats.evict_extra_rows,
                stats.evict_extended
            ),
            (8192, 6144, 1)
        );
        let second = put(&mut rw, 3000, 1, 16 << 20)?;
        first.pop();
        first.insert(0, second);
        assert_eq!(batch(&rw)?, first);
        // Enough larger candidates in the second window let us
        // stop even when there are still seven compact results.
        let middle = (3001..=3056)
            .map(|id| put(&mut rw, id, 1, 16 << 20))
            .collect::<Result<Vec<_>>>()?;
        let chosen = batch(&rw)?;
        assert_eq!(chosen[0], second);
        assert_eq!(&chosen[1..57], &middle);
        assert_eq!(&chosen[57..], &first[2..9]);
        assert!(!chosen.contains(&last));
        let mut stats = Removals::default();
        let scanned = scan_eviction_batch(&rw, &tables, 100_000_000, &mut stats, &mut None)?;
        assert_eq!(scanned.iter().filter(|row| row.extra).count(), 57);
        assert_eq!(
            (
                stats.evict_rows,
                stats.evict_extra_rows,
                stats.evict_extended
            ),
            (4096, 2048, 1)
        );

        // Ignore the 65th expensive output-list probe and anything
        // beyond it. These large entries cost more than the compact ones.
        for id in 2048..=2112 {
            rw.put(
                tables.entries_by_lru,
                &lru_idx_key(1, id),
                &lru_idx_val(&[0xff; 32], &[0; 32], i64::MAX, 128 << 20),
            )?;
        }
        let chosen = batch(&rw)?;
        assert_eq!(&chosen[..62], &first[2..]);
        assert!(!chosen.contains(&second));
        Ok(())
    }

    #[test]
    fn an_eviction_window_crossing_the_fresh_cutoff_keeps_the_same_order() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (env, tables) = open_index(tmp.path())?;
        let mut rw = env.begin_rw()?;
        // The older entry gets the maximum density bonus. The fresh
        // entries share a timestamp and follow in entry id order.
        for i in 0..100u8 {
            let key = [i; 32];
            let (time, cost) = if i == 99 { (1, 10_000) } else { (2, 1) };
            insert_entry(&mut rw, &tables, &key, &key, time, cost, &[], &[])?;
        }
        let batch = eviction_batch(&rw, &tables, 60_000_002)?;
        let order: Vec<_> = batch.iter().map(|(key, _)| key[0]).collect();
        assert_eq!(order, std::iter::once(99).chain(0..63).collect::<Vec<_>>());
        // A moment later, all candidates compete on density.
        let batch = eviction_batch(&rw, &tables, 60_000_003)?;
        let order: Vec<_> = batch.iter().map(|(key, _)| key[0]).collect();
        assert_eq!(order, (0..64).collect::<Vec<_>>());
        Ok(())
    }

    #[test]
    fn a_replacement_inherits_each_shared_object_reference_only_once() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let (env, tables) = open_index(dir)?;
        let mut rw = env.begin_rw()?;
        let a = [1; 32];
        let b = [2; 32];
        let c = [3; 32];
        let publish = |rw: &mut RwTxn<'_>,
                       key: u8,
                       recipe: u8,
                       time,
                       digests: &[Digest],
                       keep|
         -> Result<_> {
            let recipe = [recipe; 32];
            let id = insert_entry(rw, &tables, &[key; 32], &recipe, time, 1, &[], &[])?;
            let mut new = NewObjects::default();
            for digest in digests {
                if !rw.exists(tables.objects, digest)? {
                    new.insert(rw, &tables, digest, 42, 23, true)?;
                }
            }
            add_counter(rw, &tables, b"bytes", ENTRY_OVERHEAD as i64 + new.stored)?;
            let links = new
                .link_entry_outputs(rw, &tables, id, digests.as_flattened())?
                .unwrap();
            assert_eq!(links.stored, 23 * digests.len() as u64);
            links.trim_recipe_variants(rw, &tables, dir, &recipe, keep, None)
        };
        let refs = |rw: &RwTxn<'_>| {
            [a, b, c].map(|digest| {
                rw.get(tables.objects, &digest)
                    .unwrap()
                    .and_then(ObjectRow::decode)
                    .map_or(0, |row| row.refcount)
            })
        };
        assert_eq!(publish(&mut rw, 10, 8, 1, &[a, c], 1)?.entries, 0);
        assert_eq!(publish(&mut rw, 11, 9, 2, &[a, b], 2)?.entries, 0);
        assert_eq!(publish(&mut rw, 12, 9, 3, &[a, b], 2)?.entries, 0);
        assert_eq!(refs(&rw), [3, 2, 1]);
        // Two outgoing entries both own A and B. Only A is carried
        // over, B becomes an orphan, and C gains a second reference.
        let trim = publish(&mut rw, 13, 9, 4, &[a, c], 1)?;
        assert_eq!((trim.entries, trim.transferred, trim.unlinks), (2, 1, 1));
        assert_eq!(refs(&rw), [2, 0, 2]);
        // With a clock step, the new entry may itself be the victim.
        let trim = publish(&mut rw, 14, 9, 1, &[a, c], 1)?;
        assert_eq!((trim.entries, trim.transferred, trim.unlinks), (1, 2, 0));
        assert!(!rw.exists(tables.entries, &[14; 32])?);
        assert_eq!(refs(&rw), [2, 0, 2]);
        // A capacity trim in this very transaction must see the final counts.
        let removed = evict_entries(&mut rw, &tables, dir, 0, 0, 5, false)?;
        assert_eq!((removed.entries, removed.unlinks), (2, 2));
        assert_eq!(refs(&rw), [0, 0, 0]);
        assert_eq!(usage_rw(&rw, &tables)?, 0);
        Ok(())
    }

    #[test]
    fn references_over_the_buffer_limit_still_balance_after_replacement() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (env, tables) = open_index(dir.path())?;
        let mut rw = env.begin_rw()?;
        let recipe = [5; 32];
        let digests: Vec<Digest> = (0..=MAX_PENDING_LINKS)
            .map(|n| {
                let mut d = [0; 32];
                d[..8].copy_from_slice(&(n as u64).to_be_bytes());
                d
            })
            .collect();
        for i in [1, 2] {
            let id = insert_entry(&mut rw, &tables, &[i; 32], &recipe, i.into(), 1, &[], &[])?;
            let mut objects = NewObjects::default();
            if i == 1 {
                for digest in &digests {
                    objects.insert(&mut rw, &tables, digest, 8, 8, false)?;
                }
            }
            add_counter(
                &mut rw,
                &tables,
                b"bytes",
                ENTRY_OVERHEAD as i64 + objects.stored,
            )?;
            let links = objects
                .link_entry_outputs(&mut rw, &tables, id, digests.as_flattened())?
                .unwrap();
            let trimmed =
                links.trim_recipe_variants(&mut rw, &tables, dir.path(), &recipe, 1, None)?;
            assert_eq!(
                trimmed.transferred,
                if i == 1 { 0 } else { MAX_PENDING_LINKS as u64 }
            );
            assert_eq!(trimmed.unlinks, 0);
        }
        for d in [&digests[0], digests.last().unwrap()] {
            let row = rw
                .get(tables.objects, d)?
                .and_then(ObjectRow::decode)
                .unwrap();
            assert_eq!(row.refcount, 1);
        }
        Ok(())
    }

    #[test]
    fn legacy_auxiliary_rows_leave_room_for_recent_compiler_probes() -> Result<()> {
        const LEGACY_KIND: u8 = 3;
        let tmp = tempfile::tempdir()?;
        let (env, tables) = open_index(tmp.path())?;
        let mut rw = env.begin_rw()?;
        let n = KEEP_PROBES as u64 + 8;
        for i in 0..n {
            aux_put(
                &mut rw,
                &tables,
                AUX_KIND_PROBE,
                &i.to_le_bytes(),
                i as i64,
                b"yes",
            )?;
        }
        for i in 0..(2 * AUX_MAX_ENTRIES) {
            aux_put(
                &mut rw,
                &tables,
                LEGACY_KIND,
                &i.to_le_bytes(),
                (n + i) as i64,
                &[9; 96],
            )?;
        }
        assert!(rw.entries(tables.aux)? <= AUX_MAX_ENTRIES);
        rw.commit()?;
        let ro = env.begin_ro()?;
        for i in 0..n {
            let value = aux_get(&ro, &tables, AUX_KIND_PROBE, &i.to_le_bytes());
            assert_eq!(value.is_some(), i >= 8, "probe {i}");
        }
        Ok(())
    }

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
        let opened = crate::target_cleanup::Target::open(dir.path())
            .unwrap()
            .directory(dir.path())
            .unwrap();
        let mut deferred = DeferredClose::default();
        for _ in 0..80 {
            fs::write(&path, b"old").unwrap();
            deferred.unlink(&opened, &path);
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

    #[cfg(target_os = "linux")]
    #[test]
    fn a_full_retirement_batch_keeps_one_reservation_across_all_four_partitions() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let (env, _) = open_index(dir)?;
        let stamps = crate::stamps::StampCache::open(dir)?;
        let mut names = Vec::new();
        let mut files = PendingUnlinks {
            dir: dir.to_owned(),
            ..Default::default()
        };
        for n in 0..RETIRE_BATCH {
            let mut key = *blake3::hash(&n.to_le_bytes()).as_bytes();
            key[0] = 1;
            let packed = n % 2 == 1;
            let name = object_path(dir, &key, packed);
            if n == 0 {
                fs::create_dir_all(name.parent().unwrap())?;
            }
            // Exercise the first and last name of each worker's share.
            let quarter = RETIRE_BATCH / 4;
            if n.is_multiple_of(quarter) || n % quarter == quarter - 1 {
                fs::write(&name, b"old")?;
                names.push(name);
            }
            files.push(&key, packed)?;
        }
        files.resume(&env, &stamps);
        assert_eq!(stamps.index_writers()["retire"].writes, 1);
        for path in &names {
            assert!(!path.exists());
            fs::write(path, b"new")?;
        }
        for path in names {
            assert_eq!(fs::read(path)?, b"new");
        }
        Ok(())
    }

    #[test]
    fn a_short_retirement_skips_readopted_objects_and_finishes_under_one_lease() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let (env, tables) = open_index(dir)?;
        let stamps = crate::stamps::StampCache::open(dir)?;
        fs::create_dir_all(dir.join("objects/01"))?;
        let mut files = PendingUnlinks {
            dir: dir.to_owned(),
            ..Default::default()
        };
        let mut writer = WriteGuard::begin(&env, dir, "publish")?;
        let mut names = Vec::new();
        // Two names were taken back after the trim. The remaining 129
        // leave a short final range on a machine with four workers.
        for n in 0..131u8 {
            let mut key = [1; 32];
            key[1] = n;
            let packed = n % 2 == 1;
            let path = object_path(dir, &key, packed);
            files.push(&key, packed)?;
            if n == 33 || n == 98 {
                let row = ObjectRow {
                    size: 4,
                    stored: 4,
                    refcount: 1,
                    packed,
                };
                writer.tx.put(tables.objects, &key, &row.encode())?;
                fs::write(&path, b"kept")?;
                names.push((path, true));
            } else if matches!(n, 0 | 32 | 34 | 66 | 67 | 100 | 101 | 130) {
                fs::write(&path, b"old")?;
                names.push((path, false));
            }
        }
        writer.commit_synced(&env, &stamps)?;
        files.resume(&env, &stamps);
        assert_eq!(stamps.index_writers()["retire"].writes, 1);
        let counters: HashMap<_, _> = stamps.read_counters().into_iter().collect();
        assert_eq!(counters["index_unlinks"], 129);
        for (path, kept) in &names {
            if *kept {
                assert_eq!(fs::read(path)?, b"kept");
            } else {
                assert!(!path.exists());
                fs::write(path, b"kept")?;
            }
        }
        for (path, _) in names {
            assert_eq!(fs::read(path)?, b"kept");
        }
        Ok(())
    }

    #[test]
    fn reserved_unlinks_join_workers_before_reusing_names() -> Result<()> {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        fs::create_dir_all(root.join("objects/01"))?;
        fs::create_dir_all(root.join("objects/02"))?;
        fs::create_dir(root.join("external"))?;
        symlink(root.join("external"), root.join("objects/03"))?;
        let objects = Directory::in_cache(root, "objects")?;
        let mut records = Vec::new();
        let mut names = Vec::new();
        // Split both shards across workers, using both encodings, a
        // final short group and a shard that must never be followed.
        for i in 0..2051u32 {
            let mut key = [1; 32];
            key[0] = match i {
                0..=999 => 1,
                1000..=2049 => 2,
                _ => 3,
            };
            key[1..5].copy_from_slice(&i.to_le_bytes());
            let packed = i % 2 == 1;
            let mut record = [0; 33];
            record[..32].copy_from_slice(&key);
            record[32] = u8::from(packed);
            records.push(record);
            if i % 511 < 3 || i >= 2047 {
                let name = object_path(root, &key, packed);
                fs::write(&name, b"before")?;
                names.push(name);
            }
        }
        let linked = names.pop().unwrap();
        let mut pins = DeferredClose::default();
        PendingUnlinks::unlink_sorted(&objects, &records, &mut pins, 4);
        assert!(pins.files.len() <= 64);
        assert_eq!(fs::read(&linked)?, b"before");
        for name in &names {
            assert!(!name.exists());
            fs::write(name, b"replacement")?;
        }
        drop(pins);
        for name in names {
            assert_eq!(fs::read(name)?, b"replacement");
        }
        Ok(())
    }

    #[test]
    fn capacity_unlinks_skip_linked_shards_and_keep_normal_shards_working() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let external = dir.path().join("external");
        fs::create_dir_all(cache.join("objects/02")).unwrap();
        fs::create_dir_all(external.join("01")).unwrap();
        symlink(external.join("01"), cache.join("objects/01")).unwrap();
        let alias = dir.path().join("configured-link");
        symlink(&cache, &alias).unwrap();
        for packed in [false, true] {
            let mut files = PendingUnlinks {
                dir: alias.clone(),
                ..Default::default()
            };
            let normal = object_path(&cache, &[2; 32], packed);
            let linked = object_path(&cache, &[1; 32], packed);
            fs::write(&normal, b"discard").unwrap();
            fs::write(&linked, b"keep").unwrap();
            files.push(&[1; 32], packed).unwrap();
            files.push(&[2; 32], packed).unwrap();
            files.unlink(&mut DeferredClose::default(), false);
            assert!(!normal.exists());
            assert_eq!(fs::read(&linked).unwrap(), b"keep");
        }
        fs::rename(cache.join("objects"), cache.join("old")).unwrap();
        symlink(&external, cache.join("objects")).unwrap();
        let mut files = PendingUnlinks {
            dir: alias,
            ..Default::default()
        };
        files.push(&[1; 32], false).unwrap();
        files.unlink(&mut DeferredClose::default(), false);
        assert!(object_path(&cache, &[1; 32], false).exists());
    }

    #[test]
    fn oversized_publications_recheck_names_under_separate_leases() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let (env, tables) = open_index(dir)?;
        let stamps = crate::stamps::StampCache::open(dir)?;
        fs::create_dir_all(dir.join("objects/01"))?;
        let mut files = PendingUnlinks {
            dir: dir.to_owned(),
            ..Default::default()
        };
        let key = |n: usize| {
            let mut digest = [1; 32];
            digest[1..9].copy_from_slice(&(n as u64).to_le_bytes());
            digest
        };
        for n in 0..=UNLINK_BATCH {
            files.push(&key(n), n % 2 == 1)?;
        }
        for n in [0, 1, UNLINK_BATCH - 1, UNLINK_BATCH] {
            fs::write(object_path(dir, &key(n), n % 2 == 1), b"retired")?;
        }
        // Simulate an intervening publisher reclaiming one raw and
        // one packed name in separate blocks of the checked spill.
        let mut writer = WriteGuard::begin(&env, dir, "publish")?;
        for n in [0, UNLINK_BATCH - 1] {
            let name = key(n);
            let packed = n % 2 == 1;
            let row = ObjectRow {
                size: 7,
                stored: 7,
                refcount: 1,
                packed,
            };
            writer.tx.put(tables.objects, &name, &row.encode())?;
            fs::write(object_path(dir, &name, packed), b"adopted")?;
        }
        writer.commit_synced(&env, &stamps)?;
        files.resume(&env, &stamps);
        assert_eq!(fs::read(object_path(dir, &key(0), false))?, b"adopted");
        assert_eq!(
            fs::read(object_path(dir, &key(UNLINK_BATCH - 1), true))?,
            b"adopted"
        );
        assert!(!object_path(dir, &key(1), true).exists());
        assert!(!object_path(dir, &key(UNLINK_BATCH), false).exists());
        let stats = stamps.index_writers();
        assert_eq!(stats["publish"].writes, 1);
        assert_eq!(stats["retire"].writes, 9);
        let counts: HashMap<_, _> = stamps.read_counters().into_iter().collect();
        assert_eq!(counts["index_writes"], 1);
        assert_eq!(counts["index_unlinks"], UNLINK_BATCH as u64 - 1);
        Ok(())
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_publication_cannot_hold_the_writer_for_an_entire_unreserved_batch() -> Result<()> {
        // Exercise both a large replacement and a single contested trim.
        for (count, leases, deferred) in [(2049, 3, 2048), (EVICT_UNLINKS, 1, EVICT_UNLINKS)] {
            let tmp = tempfile::tempdir()?;
            let dir = tmp.path();
            let (env, _) = open_index(dir)?;
            let stamps = crate::stamps::StampCache::open(dir)?;
            // Both slots for overlapping removals are in use by older
            // publications. An ordinary commit must still get a turn.
            let (one, _) = IndexLock::lock(dir)?;
            assert!(one.defer(&[[10; 33]; 8], &[]));
            let (two, _) = IndexLock::lock(dir)?;
            assert!(two.defer(&[[20; 33]; 8], &[]));
            let name = object_path(dir, &[1; 32], false);
            fs::create_dir_all(name.parent().unwrap())?;
            fs::write(&name, b"retire")?;
            let mut files = PendingUnlinks {
                dir: dir.to_owned(),
                ..Default::default()
            };
            for n in 1..count {
                files.push(blake3::hash(&n.to_le_bytes()).as_bytes(), false)?;
            }
            files.push(&[1; 32], false)?;
            let mut writer = WriteGuard::begin(&env, dir, "publish")?;
            writer.record_removals(
                Removals {
                    entries: 1,
                    unlinks: count,
                    files: Some(Box::new(files)),
                    ..Default::default()
                },
                Removals::default(),
            );
            writer.commit_synced(&env, &stamps)?;
            assert!(!name.exists());
            let stats = stamps.index_writers();
            assert_eq!(stats["retire"].writes, leases);
            let counts: HashMap<_, _> = stamps.read_counters().into_iter().collect();
            assert_eq!(counts["index_writes"], 1);
            assert_eq!(counts["index_unlinks"], count);
            // Resumed batches reserve their names even with both ordinary
            // slots taken. A lone trailing deletion runs under its lease.
            assert_eq!(counts["index_deferred_unlinks"], deferred);
        }
        Ok(())
    }

    #[test]
    fn retirement_groups_shards_before_splitting_a_verified_spill() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut files = PendingUnlinks {
            dir: tmp.path().to_owned(),
            ..Default::default()
        };
        let n = UNLINK_BATCH + RETIRE_BATCH * 2;
        for i in 0..n {
            let mut digest = [0; 32];
            digest[..8].copy_from_slice(&(i as u64).to_le_bytes());
            files.push(&digest, i % 2 != 0)?;
        }
        let mut seen = vec![false; n];
        let mut groups = 0;
        files.batches(|records| {
            for chunk in records.chunks(RETIRE_BATCH) {
                groups += chunk.chunk_by(|a, b| a[0] == b[0]).count();
                for record in chunk {
                    let i = u64::from_le_bytes(record[..8].try_into().unwrap()) as usize;
                    assert!(!std::mem::replace(&mut seen[i], true));
                    assert_eq!(record[32], (i % 2) as u8);
                }
            }
        });
        assert!(seen.into_iter().all(|used| used));
        // Both verified buffers visit each shard once with this layout.
        assert_eq!(groups, 2 * 256);
        Ok(())
    }

    #[test]
    fn writer_totals_include_cleanup_outside_the_longest_lease() {
        let mut peaks = WriterPeaks::default();
        let now = Instant::now();
        for (operation, wait, held, count, unlink, close) in [
            ("publish", 1, 52, 20, 11, 4),
            ("retire", 8, 2, 41, 57, 8),
            ("retire", 3, 4, 0, 0, 7),
        ] {
            let mut sample = WriterTiming::new(operation, now, now, now, true);
            if operation == "retire" && count != 0 {
                sample.retire_slot_wait = Some(Duration::from_micros(6));
            }
            sample.deferred_unlinks = count;
            sample.deferred_time = Duration::from_micros(unlink);
            sample.close_time = Duration::from_micros(close);
            peaks.observe(
                &sample,
                Duration::from_micros(wait),
                Duration::from_micros(held),
            );
        }
        assert_eq!(peaks.retire_slot_wait_us, 6);
        assert_eq!((peaks.holder, peaks.waiter), ("publish", "retire"));
        assert_eq!(
            (peaks.leases, peaks.total_wait_us, peaks.total_held_us),
            (3, 12, 58)
        );
        assert_eq!(
            (
                peaks.retire_leases,
                peaks.retire_wait_us,
                peaks.retire_held_us
            ),
            (2, 11, 6)
        );
        assert_eq!(
            (
                peaks.deferred_unlinks,
                peaks.deferred_unlink_us,
                peaks.close_us
            ),
            (61, 68, 19)
        );
    }

    #[test]
    fn only_committed_spills_retire_objects_in_batches() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let (env, _) = open_index(dir)?;
        let stamps = crate::stamps::StampCache::open(dir)?;
        fs::create_dir_all(dir.join("objects/01"))?;
        let name = object_path(dir, &[1; 32], false);
        for commit in [false, true] {
            let mut writer = WriteGuard::begin(&env, dir, "publish")?;
            let mut files = PendingUnlinks {
                dir: dir.to_owned(),
                ..Default::default()
            };
            for n in 0..UNLINK_BATCH {
                files.push(blake3::hash(&n.to_le_bytes()).as_bytes(), false)?;
            }
            files.push(&[1; 32], false)?;
            fs::write(&name, b"original")?;
            writer.record_removals(
                Removals::default(),
                Removals {
                    entries: 1,
                    unlinks: UNLINK_BATCH as u64 + 1,
                    files: Some(Box::new(files)),
                    ..Default::default()
                },
            );
            if commit {
                writer.commit_synced(&env, &stamps)?;
                assert!(!name.exists());
                assert_eq!(stamps.index_writers()["retire"].writes, 9);
            } else {
                drop(writer);
                assert_eq!(fs::read(&name)?, b"original");
                assert_eq!(stamps.index_writers()["retire"].writes, 0);
            }
        }
        Ok(())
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
                files.unlink(&mut DeferredClose::default(), false),
                if corrupt { 1 } else { UNLINK_BATCH as u64 + 1 }
            );
            assert_eq!(first.exists(), corrupt);
            assert!(!last.exists());
        }
    }
}
