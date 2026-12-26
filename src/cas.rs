//! The cache: a zero-copy `libmdbx` index and fixed-size lock-free `mmap`
//! stamp cache beside content-addressed object files.
//!
//! An object holds the bytes of one output. On a filesystem that
//! shares extents (Btrfs, XFS), clone large files in both directions so
//! the cache and target directories share disk space. Small objects can
//! come straight from an inspection buffer. Use compressed storage when
//! a copy would exceed the budget for uncompressed objects.
//!
//! Only complete objects may appear at a vacant digest path. Adoption,
//! replacement and removal are serialized under the index writer lock.
use crate::index::{self, ENTRY_OVERHEAD, Tables, WriteGuard};
use crate::manifest::{Encoding, Manifest};
use crate::mdbx::Env;
use crate::observe::Stamp;
use crate::roots::Roots;
use crate::scan::{self, Digest};
use crate::stamps::{StampCache, stamp_at_rest};
use crate::storage;
use crate::target_cleanup::{Directory, Unlinks};
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Zstd compression level for packed cache objects on non-cloning filesystems.
/// Negative levels (--fast=5) compress ~40% faster and decompress ~33% faster
/// than level 1 while still shrinking debug build artifacts by ~2.5-3x.
const PACK_LEVEL: i32 = -5;
/// Level for the large outputs that are packed where files can be cloned.
/// On debug archives it is as fast as level -5 and packs them half as large
/// again: 5.8 against 3.6 times on one of 867 MB.
const LARGE_PACK_LEVEL: i32 = 1;
/// Where files can be cloned, an output of this size or more is stored
/// packed if it shrinks to half. Btrfs keeps a file it compresses in
/// pieces of 128 KiB. A clone of a large one adds a reference to each of
/// thousands, and each has to go again when the cache gives the clone up.
/// Packed, the same archive is a few pieces and a fifth of the room.
const PACK_FLOOR: u64 = 4 << 20;
/// Compressed objects at or below this uncompressed size are decompressed in
/// one bulk call instead of streaming frame by frame.
const BULK_DECOMPRESS_LIMIT: u64 = 4 << 20;

type InflightGate = Arc<(Mutex<bool>, Condvar)>;

/// Process-wide in-memory stamp cache shared across pooled `Store` instances
/// inside one supervisor session, with per-inode singleflight deduplication so
/// dozens of concurrent crates never redundantly hash the same newly-built
/// large `.rlib` or binary.
#[derive(Default)]
pub struct SharedStamps {
    map: RwLock<HashMap<(u64, u64), (Stamp, Digest)>>,
    inflight: Mutex<HashMap<(u64, u64), InflightGate>>,
    #[cfg(target_os = "linux")]
    waiting_plans: Mutex<Vec<Option<PlanBatch>>>,
    #[cfg(target_os = "linux")]
    pub(crate) hit_plans: HitPlans,
    waiting_units: Mutex<Vec<Option<Batch<JointWrite>>>>,
    sync_worker: Option<index::SyncWorker>,
}

impl SharedStamps {
    /// A plan or script may have reached the writer queue first. Allow
    /// one publication behind it and keep the usual publisher groups
    /// for further arrivals. Never hold both queue mutexes together.
    fn enroll_publication(
        &self,
        env: &Env,
        bytes: usize,
        mut offer: impl FnMut() -> JointWrite,
    ) -> Option<Waiting<'_, JointWrite>> {
        #[cfg(target_os = "linux")]
        if Batch::join(
            &mut self.waiting_plans.lock().unwrap_or_else(|e| e.into_inner()),
            env,
            bytes,
            |b| {
                !b.joined
                    .iter()
                    .any(|w| matches!(w, JointWrite::Publish { .. }))
            },
            &mut offer,
        ) {
            return None;
        }
        Batch::enroll(&self.waiting_units, env, bytes, &mut offer)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn for_cargo() -> Self {
        Self {
            sync_worker: std::env::var_os("JATO_ASYNC_RECORD")
                .is_none_or(|v| v != "0")
                .then(index::SyncWorker::default),
            ..Self::default()
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn cargo_exited(&self) {
        if let Some(worker) = &self.sync_worker {
            worker.cargo_exited();
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn join_sync(&self) {
        if let Some(worker) = &self.sync_worker {
            worker.close();
        }
    }

    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, stamp: &Stamp) -> Option<Digest> {
        let guard = self.map.read().unwrap_or_else(|e| e.into_inner());
        guard
            .get(&(stamp.dev, stamp.ino))
            .filter(|(k, _)| k == stamp)
            .map(|(_, d)| *d)
    }

    pub fn put(&self, stamp: Stamp, digest: Digest) {
        if !stamp_at_rest(stamp) {
            return;
        }
        let mut guard = self.map.write().unwrap_or_else(|e| e.into_inner());
        guard.insert((stamp.dev, stamp.ino), (stamp, digest));
    }

    /// Return a cached digest for `stamp`, or serialize concurrent hashers of
    /// the same large inode so only one thread computes it while peers wait.
    pub fn get_or_hash(
        &self,
        stamp: &Stamp,
        compute: impl FnOnce() -> io::Result<CheckDigest>,
    ) -> io::Result<CheckDigest> {
        // A peer could never use the answer during the same clock tick.
        // Don't serialize large-file reads on a digest we cannot share.
        if !stamp_at_rest(*stamp) {
            let (digest, _, bytes) = compute()?;
            return Ok((digest, None, bytes));
        }
        if let Some(d) = self.get(stamp) {
            return Ok((d, None, 0));
        }
        // Only singleflight files >= 512 KiB (such as `.rlib`s and binaries)
        // where redundant hashing across concurrent workers is expensive.
        if stamp.size < 512 * 1024 {
            let res = compute()?;
            if let Some((s, d)) = res.1 {
                self.put(s, d);
            }
            return Ok(res);
        }
        let key = (stamp.dev, stamp.ino);
        loop {
            let existing = {
                let mut inflight = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(d) = self.get(stamp) {
                    return Ok((d, None, 0));
                }
                if let Some(gate) = inflight.get(&key) {
                    Some(gate.clone())
                } else {
                    let gate = Arc::new((Mutex::new(false), Condvar::new()));
                    inflight.insert(key, gate);
                    None
                }
            };
            match existing {
                None => break,
                Some(gate) => {
                    let mut done = gate.0.lock().unwrap_or_else(|e| e.into_inner());
                    while !*done {
                        done = gate.1.wait(done).unwrap_or_else(|e| e.into_inner());
                    }
                    if let Some(d) = self.get(stamp) {
                        return Ok((d, None, 0));
                    }
                }
            }
        }
        struct Guard<'a> {
            shared: &'a SharedStamps,
            key: (u64, u64),
        }
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                let gate = self
                    .shared
                    .inflight
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&self.key);
                if let Some(gate) = gate {
                    let mut done = gate.0.lock().unwrap_or_else(|e| e.into_inner());
                    *done = true;
                    gate.1.notify_all();
                }
            }
        }
        let _guard = Guard { shared: self, key };
        let res = compute()?;
        if let Some((s, d)) = res.1 {
            self.put(s, d);
        }
        Ok(res)
    }
}

/// Session-independent digest bit set on `Stamp.dev` for incremental `.rlib`
/// archives so they never collide with raw file digests in `stamps`.
pub const RLIB_STAMP_BIT: u64 = 1 << 62;

/// Floor below which filesystem headroom protection will not evict the cache.
const HEADROOM_MIN_KEEP: u64 = 1 << 30;
/// Default age grace (seconds) before inline stray-object cleanup unlinks an
/// unreferenced file under `objects/`, protecting in-flight writers or upgrades.
const DEFAULT_STRAY_GRACE_SECS: u64 = 600;

/// Baseline results kept for one command line before learning adjusts it.
/// Older source states of a crate under edit fall out of the cache first.
const VARIANTS: usize = 24;
/// Upper bound on results kept (and read on lookup) for a command line whose
/// evicted variants are repeatedly made again.
const MAX_VARIANTS: usize = 96;
/// Minimum results kept for a command line when learning scales it down.
const MIN_VARIANTS: usize = 2;

/// Size-, capacity-, and learning-aware per-recipe variant cap: keep
/// `VARIANTS` (24) for compact crates at `scale = 1.0` and scale large crates
/// up to ~1% of `cache_limit`. Learned regret/reuse `scale` in `[0.5, 4.0]`
/// expands both the variant count (up to `MAX_VARIANTS = 96`) and the
/// per-recipe byte budget (up to 4% of `cache_limit`) for command lines whose
/// evicted variants are repeatedly made again, and halves sustained one-off
/// churn streams down to 0.5x (`MIN_VARIANTS = 2`).
fn variants_for_bytes_scaled(stored_bytes: u64, cache_limit: u64, scale: f64) -> usize {
    let scale = if scale.is_finite() {
        scale.clamp(0.5, (MAX_VARIANTS / VARIANTS) as f64)
    } else {
        1.0
    };
    let cap = ((VARIANTS as f64) * scale)
        .round()
        .clamp(MIN_VARIANTS as f64, MAX_VARIANTS as f64) as usize;
    let budget = ((cache_limit / 100) as f64 * scale).max(0.0);
    let by_budget = if stored_bytes == 0 {
        cap
    } else {
        (budget / stored_bytes as f64).min(cap as f64) as usize
    };
    let floor = if stored_bytes >= 1 << 30 {
        2
    } else if stored_bytes >= 512 << 20 {
        3
    } else if stored_bytes >= 128 << 20 {
        6
    } else if stored_bytes >= 32 << 20 {
        12
    } else {
        return if scale <= 1.0 {
            cap
        } else {
            by_budget.clamp(VARIANTS, cap)
        };
    };
    let scaled_floor = if scale < 1.0 {
        ((floor as f64) * scale)
            .round()
            .clamp(MIN_VARIANTS as f64, floor as f64) as usize
    } else {
        floor
    };
    by_budget.clamp(scaled_floor, cap)
}

#[cfg(test)]
fn variants_for_bytes(stored_bytes: u64, cache_limit: u64) -> usize {
    variants_for_bytes_scaled(stored_bytes, cache_limit, 1.0)
}

/// A whole build pinned to one checkout can share almost all of its
/// objects with the other checkouts. When the additional charge fits in
/// the recipe budget, keep a few more such manifests. Bound the extra
/// work on a cold lookup even for tiny differences. Capacity eviction
/// still accounts for every byte and every reference.
fn variants_for_record<'a>(
    record: impl Into<storage::Record<'a>>,
    linked: u64,
    charge: u64,
    limit: u64,
    scale: f64,
) -> usize {
    let record = record.into();
    const PINNED_HISTORY: usize = 16;
    let ordinary = variants_for_bytes_scaled(linked, limit, scale);
    if ordinary >= PINNED_HISTORY || !record.pinned || !record.build {
        return ordinary;
    }
    let scale = if scale.is_finite() {
        scale.clamp(0.5, (MAX_VARIANTS / VARIANTS) as f64)
    } else {
        1.0
    };
    let budget = ((limit / 100) as f64 * scale).max(0.0);
    let affordable = (budget / charge.max(1) as f64).min(PINNED_HISTORY as f64) as usize;
    ordinary.max(affordable)
}

/// Refresh an entry's LRU timestamp on hit once it is older than 5 minutes so
/// hot shared dependencies stay fresh even under high turnover, while still
/// keeping >99% of hits strictly read-only.
const LRU_TOUCH_INTERVAL_US: i64 = index::TOUCH_INTERVAL_US;
/// Outputs up to this size are read whole to see whether they are text that
/// names a root.
const TEXT_LIMIT: u64 = 1 << 20;
/// Below this, sharing extents saves nothing.
const CLONE_FLOOR: u64 = 16 << 10;
/// Bound extra writes on a cloning filesystem. Larger objects share extents.
const BUFFERED_COPY_LIMIT: u64 = 256 << 10;

pub fn cache_dir() -> Result<PathBuf> {
    let dir = env::var_os("JATO_CACHE_DIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("XDG_CACHE_HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .map(|p| p.join("jato"))
        })
        .or_else(|| env::var_os("HOME").map(|p| PathBuf::from(p).join(".cache/jato")))
        .context("set JATO_CACHE_DIR to a private local directory")?;
    Ok(without_going_up(&env::current_dir()?.join(dir)))
}

/// `dir` by a name that nowhere goes up again. What a program did in the
/// cache is told from what else it did by the names the kernel has for the
/// files, and none of them holds a `..`: with one in the cache's own name
/// every compiler seemed to change files it had read, and nothing was kept.
fn without_going_up(dir: &Path) -> PathBuf {
    use std::path::Component;
    let mut plain = PathBuf::new();
    for part in dir.components() {
        match part {
            Component::CurDir => (),
            Component::ParentDir => {
                // The way up from a link starts where the link leads. What
                // is not there yet is no link.
                if fs::symlink_metadata(&plain).is_ok_and(|m| m.is_symlink())
                    && let Ok(real) = fs::canonicalize(&plain)
                {
                    plain = real;
                }
                plain.pop();
            }
            other => plain.push(other),
        }
    }
    plain
}

/// The first command that needs the cache directory makes it. It gets a
/// Btrfs subvolume where that is possible: every compiler that stores a
/// result makes files there, whichever checkout it runs for.
pub(crate) fn make_cache_dir(dir: &Path) -> io::Result<()> {
    if fs::symlink_metadata(dir).is_ok() {
        return Ok(());
    }
    if let Some(parent) = dir.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {
            #[cfg(target_os = "linux")]
            if !crate::scratch::is_scratch(dir) {
                crate::own_tree::settle(dir);
            }
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

pub fn parse_size(s: &str) -> Result<u64> {
    let s = s.trim();
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let multiplier: u64 = match s[split..].trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kib" => 1 << 10,
        "m" | "mib" => 1 << 20,
        "g" | "gib" => 1 << 30,
        "t" | "tib" => 1 << 40,
        _ => bail!("invalid cache size {s:?}, use bytes, KiB, MiB, GiB or TiB"),
    };
    s[..split]
        .parse::<u64>()?
        .checked_mul(multiplier)
        .filter(|n| *n <= i64::MAX as u64)
        .context("cache size too large")
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as i64
}

/// The latest time that anything written to this filesystem from now on is
/// certain to be newer than, as the filesystem itself tells time.
///
/// A file gets the time of the kernel's last clock tick when it is
/// written, which can be a millisecond behind the clock a program reads,
/// or the time of a server. Files given the time by this program's clock
/// could be newer than a source edited right afterwards, and Cargo would
/// take them for up to date.
pub fn just_before_now(beside: &Path) -> Option<libc::timespec> {
    use std::os::unix::fs::MetadataExt;
    let dir = beside.parent()?;
    // Linux gives Btrfs files at least the coarse realtime tick, with
    // nanosecond granularity. A multigrain timestamp can be later. Ask
    // about the destination mount, which may differ from the cache.
    #[cfg(target_os = "linux")]
    if filesystem(dir).is_some_and(|s| s.f_type == libc::BTRFS_SUPER_MAGIC)
        && let Some(time) = just_before_tick()
    {
        return Some(time);
    }
    let written = tempfile::tempfile_in(dir).ok()?.metadata().ok()?;
    preceding_nanosecond(libc::timespec {
        tv_sec: written.mtime() as _,
        tv_nsec: written.mtime_nsec() as _,
    })
}

pub fn just_before_tick() -> Option<libc::timespec> {
    let mut now: libc::timespec = unsafe { std::mem::zeroed() };
    // SAFETY: now is writable for the duration of the call.
    if unsafe { libc::clock_gettime(libc::CLOCK_REALTIME_COARSE, &raw mut now) } != 0 {
        return None;
    }
    preceding_nanosecond(now)
}

// A source edited in the same tick may get exactly this timestamp.
fn preceding_nanosecond(mut time: libc::timespec) -> Option<libc::timespec> {
    if time.tv_nsec == 0 {
        time.tv_sec = time.tv_sec.checked_sub(1)?;
        time.tv_nsec = 999_999_999;
    } else {
        time.tv_nsec -= 1;
    }
    Some(time)
}

/// Publication data prepared without occupying the index writer. A group
/// shares one transaction but has independent manifests and secondary keys.
#[derive(Clone)]
struct PreparedEntry {
    key: Digest,
    recipe: Digest,
    cost_ms: u64,
    limit: u64,
    manifest: Arc<Vec<u8>>,
    linked: Vec<u8>,
    unique: HashMap<Digest, usize>,
    private: Vec<usize>,
    prepared: Vec<PreparedObject>,
    recheck: bool,
    checkout: &'static str,
    markers: Option<(u8, Vec<u8>)>,
    launch: Option<Vec<u8>>,
}

/// A record in the form the index stores, and the key it has there.
#[derive(Clone)]
pub(crate) struct Encoded {
    pub key: Digest,
    record: Arc<Vec<u8>>,
}

impl Encoded {
    pub fn new(record: &Manifest, recipe: &Digest) -> Result<Self> {
        let (key, record) = record.encode_with_key(recipe)?;
        Ok(Self {
            key,
            record: Arc::new(record),
        })
    }
}

/// What a build's record has beside it under a key of its own, bound to
/// it: which tests were selected, and what to launch.
type BesideBuild = (Option<(u8, Vec<u8>)>, Option<Vec<u8>>);

fn beside_build(key: &Digest, record: &Manifest, secondary: RecordIndex<'_>) -> BesideBuild {
    let RecordIndex::Build { selected, exec, .. } = secondary else {
        return (None, None);
    };
    let selection = selected.map(|selection| {
        let (kind, payload) = match selection {
            TestSelection::Files(files) => (index::AUX_KIND_TEST_FILES, files.as_slice()),
            TestSelection::Bits(bits) => (index::AUX_KIND_TEST_MARKERS, bits.as_slice()),
        };
        let stamp = blake3::keyed_hash(key, payload);
        (kind, [payload, stamp.as_bytes()].concat())
    });
    let launch = exec.map(|bytes| crate::direct_exec::seal(key, record, bytes));
    (selection, launch)
}

/// A queued writer can only claim prepared hardlinks or use existing
/// objects. The owner keeps every private name until the commit succeeds.
#[derive(Clone, Copy)]
struct OfferedFile {
    digest: Digest,
    size: u64,
    packed: bool,
    stored: u64,
    private: bool,
}

impl From<&Staged> for OfferedFile {
    fn from(file: &Staged) -> Self {
        Self {
            digest: file.digest,
            size: file.size,
            packed: file.packed,
            stored: file.stored,
            private: file.has_temp(),
        }
    }
}

enum Files<'a> {
    Local(&'a mut [Staged]),
    Offered(&'a [OfferedFile]),
}

impl Files<'_> {
    fn info(&self, i: usize) -> OfferedFile {
        match self {
            Self::Local(files) => OfferedFile::from(&files[i]),
            Self::Offered(files) => files[i],
        }
    }

    fn owner(&mut self, i: usize) -> Result<&mut Staged> {
        match self {
            Self::Local(files) => Ok(&mut files[i]),
            Self::Offered(_) => bail!("queued publication needs a private file"),
        }
    }
}

struct Submission<'a> {
    producer: &'a str,
    detail: &'a [u8],
    record: storage::Record<'a>,
    entry: &'a PreparedEntry,
    secondary: RecordIndex<'a>,
    files: Files<'a>,
    counts: &'a BTreeMap<String, i64>,
    used: &'a [Digest],
    noted: &'a [Digest],
}

enum Publication {
    Declined(CommitOutcome),
    Refreshed,
    New {
        reasked: bool,
        sweep: Option<InlineSweep>,
        force: bool,
        /// The cache had held this record and given it up.
        given_up: Option<crate::retain::Regret>,
    },
}

impl Publication {
    fn force(&self) -> bool {
        matches!(self, Self::New { force: true, .. })
    }
}

type JoinedWrite = Box<
    dyn FnOnce(&Store, &mut WriteGuard<'_>, &mut CommitGuard<'_>) -> Result<Option<Publication>>
        + Send,
>;
enum JointWrite {
    Publish {
        limit: u64,
        apply: JoinedWrite,
        reply: std::sync::mpsc::Sender<Publication>,
    },
    #[cfg(target_os = "linux")]
    Refresh(Arc<PlanRefresh>, std::sync::mpsc::Sender<()>),
}

impl Submission<'_> {
    fn batch_size(&self) -> Option<usize> {
        let entry = self.entry;
        let Files::Local(staged) = &self.files else {
            return None;
        };
        let files = staged
            .len()
            .max(self.record.outputs.len() + self.record.saved.len());
        let state = matches!(self.secondary, RecordIndex::State { .. });
        let limit = if state { 256 } else { 32 };
        if entry.recheck
            || self.record.build
            || entry.linked.len() > limit * 32 + 1
            || files > limit
            || self.noted.len() + self.used.len() > 256
            || self.counts.len() > 256
        {
            return None;
        }
        let extra = match self.secondary {
            RecordIndex::Plans(plans) if plans.len() <= 2 => PlanWrite::size(plans),
            #[cfg(target_os = "linux")]
            RecordIndex::Script { .. } => 172,
            // Saved sessions often produce the same objects concurrently.
            // A collision can require installing the recorder's private
            // copy while a peer's link is still unindexed. Keep that case
            // out of the group so one file cannot abort every sibling.
            RecordIndex::State { replace, origin }
                if replace.len() <= VARIANTS && entry.prepared.len() == entry.private.len() =>
            {
                std::mem::size_of_val(replace)
                    .saturating_add(origin.map_or(0, |path| path.as_os_str().len()))
            }
            _ => return None,
        };
        // Each of the sixteen slots allows up to 32 files.
        // Charge larger sessions against the metadata budget as well,
        // so all sixteen together add at most 256 more files.
        let excess = files.saturating_sub(32) * (Batch::<JointWrite>::MAX_BYTES / 256);
        let bytes = self
            .detail
            .len()
            .saturating_add(entry.manifest.len())
            .saturating_add(extra)
            .saturating_add(excess);
        (bytes <= Batch::<JointWrite>::MAX_BYTES).then_some(bytes)
    }

    fn offer(&self) -> JoinedWrite {
        let entry = self.entry.clone();
        let producer = self.producer.to_owned();
        let detail = self.detail.to_vec();
        let (outputs, saved) = (self.record.outputs.to_vec(), self.record.saved.to_vec());
        let (build, pinned) = (self.record.build, self.record.pinned);
        let counts = self.counts.clone();
        let used = self.used.to_vec();
        let noted = self.noted.to_vec();
        let Files::Local(files) = &self.files else {
            unreachable!()
        };
        let staged: Vec<_> = files.iter().map(OfferedFile::from).collect();
        // Only the queued metadata crosses threads. A state recorder
        // still owns its files until it sees the transaction's result.
        enum OfferedIndex {
            Plans(Vec<PlanWrite>),
            #[cfg(target_os = "linux")]
            Script {
                out: Digest,
                stdout: Digest,
                program: Digest,
            },
            State {
                replace: Vec<Candidate>,
                origin: Option<PathBuf>,
            },
        }
        let index = match self.secondary {
            RecordIndex::Plans(plans) => OfferedIndex::Plans(plans.to_vec()),
            #[cfg(target_os = "linux")]
            RecordIndex::Script {
                out,
                stdout,
                program,
            } => OfferedIndex::Script {
                out,
                stdout,
                program,
            },
            RecordIndex::State { replace, origin } => OfferedIndex::State {
                replace: replace.to_vec(),
                origin: origin.map(Path::to_owned),
            },
            RecordIndex::Build { .. } => unreachable!(),
        };
        Box::new(move |store, wg, guard| {
            // Check every reference, including objects supplied by a
            // previous result instead of a private staging file.
            if !wg.can_claim(entry.linked.as_chunks::<32>().0) {
                return Ok(None);
            }
            let unit = Submission {
                producer: &producer,
                detail: &detail,
                record: storage::Record {
                    outputs: &outputs,
                    saved: &saved,
                    build,
                    pinned,
                    inputs: [0; 16],
                },
                entry: &entry,
                files: Files::Offered(&staged),
                secondary: match &index {
                    OfferedIndex::Plans(plans) => RecordIndex::Plans(plans),
                    #[cfg(target_os = "linux")]
                    OfferedIndex::Script {
                        out,
                        stdout,
                        program,
                    } => RecordIndex::Script {
                        program: *program,
                        out: *out,
                        stdout: *stdout,
                    },
                    OfferedIndex::State { replace, origin } => RecordIndex::State {
                        replace,
                        origin: origin.as_deref(),
                    },
                },
                counts: &counts,
                used: &used,
                noted: &noted,
            };
            store.insert_submission(wg, guard, unit).map(Some)
        })
    }
}

pub enum CommitOutcome {
    Stored(Digest),
    TooLarge,
    Missing(Vec<Digest>),
}

// Recording and retry cleanup have many independent files.
// Allow only one batch per process to recruit helpers at a time. Other
// batches and small jobs do the work inline without waiting. The
// caller drains the same queue, including if no thread could be started.
pub(crate) fn process_files<T: Send>(
    count: usize,
    op: impl Fn(usize) -> T + Sync,
) -> (usize, Vec<T>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static HELPERS: Mutex<()> = Mutex::new(());
    let inline = || (1, (0..count).map(&op).collect());
    if count < 32 {
        return inline();
    }
    let Ok(_permit) = HELPERS.try_lock() else {
        return inline();
    };
    let limit = std::thread::available_parallelism().map_or(1, |n| n.get().min(4));
    let next = AtomicUsize::new(0);
    let work = || {
        let mut done = Vec::new();
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            if i >= count {
                return done;
            }
            done.push(op(i));
        }
    };
    std::thread::scope(|scope| {
        let mut helpers = Vec::new();
        for _ in 1..limit {
            let Ok(handle) = std::thread::Builder::new().spawn_scoped(scope, work) else {
                break;
            };
            helpers.push(handle);
        }
        let workers = 1 + helpers.len();
        let mut done = work();
        for helper in helpers {
            done.extend(helper.join().unwrap());
        }
        (workers, done)
    })
}

/// Resolve only the final cache name under a held, non-link shard.
/// Neither the pre-publication link nor the writer's fallback rename
/// may follow a shard that has become a symlink.
fn in_object_shard<T>(
    objects: &Directory,
    path: &Path,
    create: bool,
    f: impl FnOnce(&Path) -> io::Result<T>,
) -> io::Result<T> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "invalid object path");
    let shard = path
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .ok_or_else(invalid)?;
    let name = path.file_name().ok_or_else(invalid)?;
    let dir = if create {
        objects.child_or_create(shard)?
    } else {
        objects.child(shard)?
    };
    f(&dir.anchored().join(name))
}

/// An immutable staging file may be linked into a vacant digest path
/// without blocking other writers. Keep its private name until the caller
/// drops Staged, so a sweep or eviction cannot take away the only copy.
#[derive(Clone)]
struct PreparedObject {
    digest: Digest,
    packed: bool,
    path: PathBuf,
    identity: (u64, u64),
}

impl PreparedObject {
    fn link(objects: &Directory, dir: &Path, output: &Staged) -> io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let temp = output
            .temp
            .as_ref()
            .ok_or_else(|| io::Error::other("missing staged object"))?;
        let path = object_path(dir, &output.digest, output.packed);
        let meta = fs::symlink_metadata(temp)?;
        if !meta.is_file() {
            return Err(io::Error::other("missing staged object"));
        }
        // A collision, unsupported hard links, or any other error leaves
        // the ordinary locked rename available.
        in_object_shard(objects, &path, true, |dest| {
            if let Err(e) = fs::hard_link(temp, dest) {
                if e.kind() == io::ErrorKind::AlreadyExists {
                    // A truncated file can still have a live index row.
                    // Only a matching length can take the normal collision
                    // path. Recheck any doubt under the writer before refill.
                    let existing = fs::symlink_metadata(dest)?;
                    if !existing.is_file() || existing.len() != output.stored {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "object requires a size check",
                        ));
                    }
                }
                return Err(e);
            }
            Ok(())
        })?;
        Ok(Self {
            digest: output.digest,
            packed: output.packed,
            path,
            identity: (meta.dev(), meta.ino()),
        })
    }

    /// Under the writer, take responsibility only for our own, still
    /// unindexed links. A concurrent publisher can already have adopted
    /// one, or stored the same digest in the other representation.
    fn claim(
        &self,
        rw: &crate::mdbx::RwTxn<'_>,
        tables: &Tables,
        guard: &mut CommitGuard,
    ) -> Result<bool> {
        use std::os::unix::fs::MetadataExt;
        let indexed = rw.get(tables.objects, &self.digest)?;
        if let Some(row) = indexed
            && index::ObjectRow::decode(row)
                .context("invalid object row")?
                .packed
                == self.packed
        {
            return Ok(false);
        }
        if !guard
            .objects
            .read_object(&self.path)
            .and_then(|file| file.metadata())
            .is_ok_and(|m| (m.dev(), m.ino()) == self.identity)
        {
            return Ok(false);
        }
        if indexed.is_some() {
            let _ = in_object_shard(guard.objects, &self.path, false, |path| {
                fs::remove_file(path)
            });
            return Ok(false);
        }
        guard.track(self.path.clone(), self.identity);
        Ok(true)
    }
}

fn unlink_identity(objects: &Directory, path: &Path, identity: (u64, u64)) {
    use std::os::unix::fs::MetadataExt;
    let _ = in_object_shard(objects, path, false, |dest| {
        let m = fs::symlink_metadata(dest)?;
        if (m.dev(), m.ino()) == identity {
            fs::remove_file(dest)?;
        }
        Ok(())
    });
}

/// Remove unclaimed, unindexed pre-publication hard links outside the index
/// writer lock if publication declines or aborts before committing.
struct PreparedCleanup<'a> {
    env: &'a Env,
    tables: &'a Tables,
    objects: &'a Directory,
    prepared: &'a [PreparedObject],
    active: bool,
}

impl Drop for PreparedCleanup<'_> {
    fn drop(&mut self) {
        if !self.active || self.prepared.is_empty() {
            return;
        }
        // Never unlink a prepared link that validly refilled a live indexed
        // object row with the same encoding. Keep read snapshots short and
        // drop them before unlinking files.
        let mut unindexed = Vec::new();
        for (base, chunk) in self.prepared.chunks(1024).enumerate() {
            let Ok(ro) = self.env.begin_ro() else {
                return;
            };
            for (offset, obj) in chunk.iter().enumerate() {
                let stale = match ro.get(self.tables.objects, &obj.digest) {
                    Ok(Some(bytes)) => {
                        index::ObjectRow::decode(bytes).is_some_and(|row| row.packed != obj.packed)
                    }
                    Ok(None) => true,
                    Err(_) => false,
                };
                if stale {
                    unindexed.push(base * 1024 + offset);
                }
            }
        }
        if unindexed.is_empty() {
            return;
        }
        if std::thread::panicking() {
            for i in unindexed {
                let obj = &self.prepared[i];
                unlink_identity(self.objects, &obj.path, obj.identity);
            }
        } else {
            let _ = process_files(unindexed.len(), |pos| {
                let obj = &self.prepared[unindexed[pos]];
                unlink_identity(self.objects, &obj.path, obj.identity);
            });
        }
    }
}

/// Remove newly moved object files if a commit transaction rolls back before
/// publishing them in `libmdbx`, preventing orphaned files under `objects/`.
struct CommitGuard<'a> {
    objects: &'a Directory,
    moved: Vec<(PathBuf, (u64, u64))>,
    committed: bool,
}

impl<'a> CommitGuard<'a> {
    fn new(objects: &'a Directory) -> Self {
        Self {
            objects,
            moved: Vec::new(),
            committed: false,
        }
    }

    fn track(&mut self, path: PathBuf, identity: (u64, u64)) {
        self.moved.push((path, identity));
    }

    fn install(&mut self, source: &Path, path: PathBuf) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::symlink_metadata(source)?;
        if !meta.is_file() {
            return Err(io::Error::other("missing staged object"));
        }
        in_object_shard(self.objects, &path, true, |dest| fs::rename(source, dest))?;
        self.track(path, (meta.dev(), meta.ino()));
        Ok(())
    }

    fn install_remote(&mut self, source: tempfile::TempPath, path: PathBuf) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::symlink_metadata(&source)?;
        if !meta.is_file() {
            return Err(io::Error::other("missing remote object"));
        }
        in_object_shard(self.objects, &path, true, |dest| {
            source.persist(dest).map_err(|e| e.error)
        })?;
        self.track(path, (meta.dev(), meta.ino()));
        Ok(())
    }

    fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for CommitGuard<'_> {
    fn drop(&mut self) {
        if !self.committed && !self.moved.is_empty() {
            if std::thread::panicking() {
                for (path, identity) in &self.moved {
                    unlink_identity(self.objects, path, *identity);
                }
            } else {
                let _ = process_files(self.moved.len(), |i| {
                    let (path, identity) = &self.moved[i];
                    unlink_identity(self.objects, path, *identity);
                });
            }
        }
    }
}

/// One filesystem snapshot under the index writer supplies both the
/// default reserve and available space. A zero reserve needs no syscall.
fn headroom_deficit(configured: Option<u64>, space: impl FnOnce() -> Option<(u64, u64)>) -> u64 {
    const GIB: u64 = 1 << 30;
    if configured == Some(0) {
        return 0;
    }
    let Some((total, available)) = space() else {
        return 0;
    };
    let reserve = configured.unwrap_or_else(|| {
        if total < 40 * GIB {
            0
        } else {
            (total / 20).clamp(2 * GIB, 50 * GIB)
        }
    });
    reserve.saturating_sub(available)
}

/// Whether the configured free space is still available on this
/// filesystem. Keep an unknown reading distinct from a zero deficit.
#[allow(clippy::unnecessary_cast)]
pub(crate) fn filesystem_deficit(dir: &Path) -> Option<u64> {
    let configured = env::var("JATO_MIN_FREE")
        .ok()
        .and_then(|raw| parse_size(&raw).ok());
    if configured == Some(0) {
        return Some(0);
    }
    let info = filesystem(dir)?;
    let block = info.f_bsize as u64;
    Some(headroom_deficit(configured, || {
        Some((
            (info.f_blocks as u64).saturating_mul(block),
            (info.f_bavail as u64).saturating_mul(block),
        ))
    }))
}

/// How long the attic's results of one command line are gone through: a
/// fiftieth of what the dearest of them took to make.
fn look_no_longer_than(cost_ms: u64) -> Duration {
    Duration::from_millis((cost_ms / 50).clamp(30, 500))
}

/// A managed generation replaces only its own target. Apply the same
/// restriction to local records and to everything imported from elsewhere.
/// Ordinary remote results may also produce files in the workspace.
pub(crate) fn invalid_destination(manifest: &Manifest, target_only: bool) -> Option<&Path> {
    manifest
        .outputs
        .iter()
        .chain(&manifest.saved)
        .map(|o| (o.root, o.path.as_path()))
        .chain(manifest.removed.iter().map(|(r, p)| (*r, p.as_path())))
        .find_map(|(root, path)| {
            let allowed =
                root == crate::roots::TARGET || (!target_only && root == crate::roots::WORK);
            (!allowed
                || path.as_os_str().is_empty()
                || path
                    .components()
                    .any(|c| !matches!(c, std::path::Component::Normal(_))))
            .then_some(path)
        })
}

/// Where results can be had that this cache doesn't hold.
struct Source<'a> {
    remote: crate::remote::Remote,
    attic: Option<&'a crate::attic::Attic>,
    /// What the results are adopted as.
    producer: &'static str,
}

/// How much room a directory's filesystem has in all, and how much is free.
#[allow(clippy::unnecessary_cast)]
pub(crate) fn filesystem_room(dir: &Path) -> Option<(u64, u64)> {
    let info = filesystem(dir)?;
    let block = info.f_bsize as u64;
    Some((
        (info.f_blocks as u64).saturating_mul(block),
        (info.f_bavail as u64).saturating_mul(block),
    ))
}

fn stray_grace_secs() -> u64 {
    env::var("JATO_STRAY_GRACE_SECS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(DEFAULT_STRAY_GRACE_SECS)
}

fn filesystem(dir: &Path) -> Option<libc::statfs> {
    let name = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    let mut info: libc::statfs = unsafe { std::mem::zeroed() };
    (unsafe { libc::statfs(name.as_ptr(), &raw mut info) } == 0).then_some(info)
}

/// A tenth of the filesystem, between 10 and 100 GiB. Clones share their
/// data with the target directories they came from, so most of this is not
/// extra disk space.
fn default_budget(dir: &Path) -> u64 {
    const GIB: u64 = 1 << 30;
    // The field types differ between platforms.
    #[allow(clippy::unnecessary_cast)]
    let total = filesystem(dir).map_or(0, |info| {
        (info.f_blocks as u64).saturating_mul(info.f_bsize as u64)
    });
    (total / 10).clamp(10 * GIB, 100 * GIB)
}

#[derive(Serialize)]
pub struct TargetIncremental {
    pub path: String,
    pub dirs: u64,
    pub bytes: u64,
    pub updated_unix_seconds: u64,
}

pub struct PruneReport {
    pub evicted: u64,
    pub earlier_bytes: u64,
    pub damaged_bytes: u64,
    pub stamps_removed: u64,
    pub ra_sweep: crate::sweep::SweepSummary,
}

/// Both notes must come from one snapshot, including for a busy cache.
pub struct BuildNotes {
    pub unrecorded: Option<(u64, String)>,
    pub only_there: Option<(u64, String)>,
}

/// What the results of one kind of command hold in the cache.
#[derive(Serialize, Default)]
pub struct Holding {
    pub producer: &'static str,
    pub entries: u64,
    /// What the results are charged against the budget.
    pub charged_bytes: u64,
    /// How long the commands took whose results these are.
    pub cost_ms: u64,
    /// Stored content any of these results refers to.
    pub referenced_bytes: u64,
    /// Stored content only results of this kind refer to.
    pub exclusive_bytes: u64,
    /// Stored content exactly one result refers to, which is of this kind.
    pub sole_bytes: u64,
    /// The same by how long ago a result was last used.
    pub idle: [Idle; Holdings::IDLE.len() + 1],
}

#[derive(Serialize, Default, Clone, Copy)]
pub struct Idle {
    pub entries: u64,
    pub charged_bytes: u64,
    pub sole_bytes: u64,
}

/// Stored content by the kinds of result that refer to it together.
#[derive(Serialize)]
pub struct Shared {
    pub producers: Vec<&'static str>,
    pub objects: u64,
    pub bytes: u64,
}

#[derive(Serialize)]
pub struct Holdings {
    pub entries: u64,
    pub objects: u64,
    pub stored_bytes: u64,
    pub unreferenced_objects: u64,
    pub unreferenced_bytes: u64,
    /// The upper bounds in seconds of all but the last idle class.
    pub idle_limits_seconds: [u64; 6],
    pub kinds: Vec<Holding>,
    pub shared: Vec<Shared>,
    /// The content only one whole build refers to, for the builds with
    /// the most of it: (rank, bytes).
    pub whole_build_sole: Vec<(u64, u64)>,
}

impl Holdings {
    pub const IDLE: [u64; 6] = [600, 3600, 6 * 3600, 24 * 3600, 3 * 86400, 7 * 86400];
}

#[derive(Serialize)]
pub struct Stats {
    pub permits: crate::jobs::PermitStats,
    pub directory: PathBuf,
    pub limit_bytes: u64,
    pub memory_bytes: u64,
    pub hot_bytes: u64,
    pub stored_bytes: u64,
    pub artifact_bytes: u64,
    pub object_stored_bytes: u64,
    pub filesystem_available_bytes: Option<u64>,
    pub disk_sample: Option<storage::DiskSample>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recent_storage: Option<storage::Recent>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub targets_incremental: Vec<TargetIncremental>,
    pub retired_dirs: u64,
    pub retired_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub targets_storage: Option<Vec<crate::sweep::TargetStorage>>,
    pub database_bytes: u64,
    /// Damaged indexes put aside (`damaged-*`) still sitting in the cache
    /// directory, and the total bytes they hold.
    pub damaged_indexes: u64,
    pub damaged_index_bytes: u64,
    /// The room the plans take in the index and the room they may take.
    pub plan_bytes: u64,
    pub plan_room: u64,
    /// Whether every plan an earlier Jato wrote has been given a time, so
    /// that the oldest can go.
    pub plans_seen: bool,
    pub entries: u64,
    pub objects: u64,
    pub remembered_files: u64,
    pub counters: BTreeMap<String, u64>,
    pub index_writers: BTreeMap<&'static str, crate::stamps::WriterStats>,
    pub churn: BTreeMap<&'static str, crate::stamps::Churn>,
    /// Why the latest build that ran under watch was not recorded as a
    /// whole, and how many seconds ago that was.
    pub unrecorded: Option<(u64, String)>,
    /// Why the latest build that was recorded is only put back in the
    /// target directory it was made in, if that is so.
    pub only_there: Option<(u64, String)>,
    /// Whether the filesystem the cache is on can clone files, so that
    /// results are stored and put back without being copied.
    pub clones: bool,
    /// Configured remote/shared cache URL, if any.
    pub remote: Option<String>,
    /// Where results go that the cache gives up, if anywhere.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attic: Option<AtticStats>,
}

#[derive(Serialize)]
pub struct AtticStats {
    pub directory: PathBuf,
    pub limit_bytes: u64,
    /// As it was last counted.
    pub stored_bytes: Option<u64>,
}

/// Encode the digest list once before queuing for the writer. Its
/// trailing producer code is local accounting, outside the manifest,
/// remote wire format, entry key and object reference counts.
fn entry_outputs(record: &Manifest, producer: &str) -> (HashSet<Digest>, Vec<u8>) {
    let count = record.outputs.len() + record.saved.len();
    let mut seen = HashSet::with_capacity(count);
    let mut encoded = Vec::with_capacity(count * 32 + 1);
    for output in record.outputs.iter().chain(&record.saved) {
        if seen.insert(output.digest) {
            encoded.extend_from_slice(&output.digest);
        }
    }
    // Whole builds can reference thousands of objects scattered across
    // the index. Visit nearby keys together when checking, linking and
    // eventually retiring them. Sort in place outside the writer, before
    // appending the tag. The manifest retains its original output order.
    if seen.len() >= 1024 {
        encoded.as_chunks_mut::<32>().0.sort_unstable();
    }
    encoded.push(crate::stamps::producer_code(producer));
    (seen, encoded)
}

/// Whether one file in `dir` can be made a clone of another.
fn clones(dir: &Path) -> bool {
    let made = (|| -> io::Result<()> {
        let mut from = tempfile::tempfile_in(dir)?;
        from.write_all(&[0u8; 4096])?;
        clone_file(&from, &tempfile::tempfile_in(dir)?)
    })();
    made.is_ok()
}

/// A record that may stand for a command, before it has been read.
#[derive(Clone)]
pub struct Candidate {
    pub key: Digest,
    pub used: i64,
    pub(crate) id: u64,
}

/// A failed lookup describes the generation seen by that reader. The
/// result key alone survives replacement, and a metadata refresh can
/// even keep the same object list and entry id.
pub(crate) struct Rejected {
    key: Digest,
    id: u64,
    detail: Option<Digest>,
}

/// Stands for the number the index gives an entry where the record is one
/// that the target directory kept and the index has none.
const KEPT_HERE: u64 = u64::MAX;

impl Candidate {
    /// The cache has given this record up. Only the target directory still
    /// has it, and the cache may hold none of its files.
    pub fn kept_here(&self) -> bool {
        self.id == KEPT_HERE
    }

    pub(crate) fn rejected(&self, detail: Option<Digest>) -> Rejected {
        Rejected {
            key: self.key,
            id: self.id,
            detail,
        }
    }
}

/// One output of a command, copied into the cache directory but not yet
/// part of the cache.
pub struct Staged {
    pub digest: Digest,
    pub size: u64,
    pub mode: u32,
    /// Whether and how the roots were replaced by marks in the stored bytes.
    pub encoding: Encoding,
    /// For each root spelling asked about, whether these bytes name it.
    pub names: Vec<bool>,
    temp: Option<PathBuf>,
    // The worker shares this handle across all its staged files.
    temp_dir: Option<Arc<Directory>>,
    packed: bool,
    stored: u64,
}

/// Claim the name before giving a caller responsibility for cleanup.
/// PID/serial pairs collide between containers sharing one cache.
fn staging_file(dir: &Path, prefix: &str) -> io::Result<(File, PathBuf)> {
    tempfile::Builder::new()
        .prefix(prefix)
        .rand_bytes(12)
        .tempfile_in(dir)?
        .keep()
        .map_err(|e| e.error)
}

impl Staged {
    fn create_temp(&mut self, scratch: &mut StageScratch<'_>) -> io::Result<File> {
        let (file, path) = staging_file(scratch.staging_dir()?, "tmp-unit-")?;
        self.temp_dir = scratch.staging.as_ref().map(|(dir, _)| Arc::clone(dir));
        self.temp = Some(path);
        Ok(file)
    }

    fn discard_temp(&mut self) {
        if let Some(path) = self.temp.take() {
            let _ = fs::remove_file(path);
        }
    }

    /// After the last commit attempt and outside the writer. Count only
    /// unlink calls for private names still owned by this batch.
    pub fn discard_temps(files: &mut [Self]) -> usize {
        let names: Vec<_> = files
            .iter_mut()
            .filter_map(|file| file.temp.take())
            .collect();
        process_files(names.len(), |i| {
            let _ = fs::remove_file(&names[i]);
        });
        names.len()
    }

    pub fn has_temp(&self) -> bool {
        self.temp.is_some()
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        self.discard_temp();
    }
}

#[derive(Default)]
pub(crate) struct RestoreFailure {
    pub damaged: bool,
    pub before_staging: bool,
}

pub struct Restored {
    /// Keep Cargo out until the caller has applied recorded removals too.
    _cargo_locks: crate::target_lock::CargoLocks,
    /// Existing borrowed programs and live tests kept through rebuild and retry.
    pub preserved_programs: HashSet<usize>,
    pub detail: Vec<u8>,
    pub cost_ms: u64,
    pub bytes: u64,
    /// How many files had to be written, and how long it took to see
    /// which, to write them beside where they belong, and to move them
    /// there and give them their time.
    pub files: usize,
    pub took: [std::time::Duration; 3],
    /// Time inside publication spent resetting file times, including
    /// recording fresh stamps for files that already had the right bytes.
    retouch: Duration,
    retouch_files: usize,
    unlinks: Option<Box<Unlinks>>,
}

impl Restored {
    /// All generated files are intact. At most Cargo's own top-level
    /// compiler cache was replaced to switch between check and Clippy.
    pub(crate) fn in_place(
        locks: crate::target_lock::CargoLocks,
        detail: Vec<u8>,
        cost_ms: u64,
        elapsed: Duration,
        (bytes, write): (u64, Duration),
    ) -> Self {
        Self {
            _cargo_locks: locks,
            preserved_programs: HashSet::new(),
            detail,
            cost_ms,
            bytes,
            files: usize::from(bytes != 0),
            took: [elapsed.saturating_sub(write), write, Duration::ZERO],
            retouch: Duration::ZERO,
            retouch_files: 0,
            unlinks: None,
        }
    }
    pub fn phases(&self, outputs: usize) -> String {
        let [prepare, write, publish] = self.took.map(|phase| phase.as_millis());
        let mut line = format!(
            "files={}/{} logical_bytes={} prepare_ms={prepare} write_ms={write} publish_ms={publish} retouch_files={} retouch_ms={}",
            self.files,
            outputs,
            self.bytes,
            self.retouch_files,
            self.retouch.as_millis()
        );
        self.unlinks
            .as_deref()
            .unwrap_or(&Unlinks::default())
            .report(self.took[2], &mut line);
        line
    }
}

pub(crate) type PlanEntry = (Vec<u8>, Vec<u8>);

/// One encoded plan can serve the workspace, repository and rmeta keys.
/// Compute it before taking the index writer. A linked unit produces at
/// most two families of plans, with disjoint key prefixes.
#[derive(Clone, Default)]
pub struct PlanWrite {
    pub keys: Vec<Vec<u8>>,
    pub encoded: Vec<u8>,
    pub deletes: Vec<Vec<u8>>,
}

#[cfg(target_os = "linux")]
impl PlanWrite {
    /// The same count and byte limits apply to a sequential refresh as
    /// to concurrent compiler hits. An oversized plan is always alone.
    pub fn fits_after(&self, pending: &[Self]) -> bool {
        pending.is_empty()
            || (pending.len() <= PlanBatch::MAX_JOINED
                && PlanWrite::size(pending)
                    .saturating_add(PlanWrite::size(std::slice::from_ref(self)))
                    <= PlanBatch::MAX_BYTES)
    }
}

#[cfg(target_os = "linux")]
type HitBatch = Batch<[PlanWrite; 2]>;

/// Owned by a single Cargo invocation. Only encoded plans of restored
/// Cargo units can wait. All file observations and restoration finish
/// before the compiler gets its reply.
#[derive(Default)]
pub(crate) struct HitPlans {
    #[cfg(target_os = "linux")]
    pending: Mutex<Option<HitBatch>>,
    /// Reserve the next write under `pending`, then release `pending`
    /// before doing I/O. An existing writer must never wait on either
    /// mutex. See take_for.
    #[cfg(target_os = "linux")]
    publishing: Mutex<()>,
}

#[cfg(target_os = "linux")]
impl HitPlans {
    #[cfg(test)]
    fn add(&self, store: &Store, plans: [PlanWrite; 2]) {
        self.on_hit(store, plans, || ());
    }

    /// If a new plan would exceed either limit, publish the previous
    /// batch on this thread. When the writer is busy, let Cargo start
    /// the next crate first. All target observations are already done.
    pub fn on_hit<T>(&self, store: &Store, plans: [PlanWrite; 2], reply: impl FnOnce() -> T) -> T {
        if plans
            .iter()
            .all(|p| p.keys.is_empty() && p.deletes.is_empty())
        {
            return reply();
        }
        let size = PlanWrite::size(&plans);
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if pending
            .as_ref()
            .is_some_and(|q| !q.env.same_index(&store.env))
        {
            drop(pending);
            store.refresh_unit_plans(plans);
            return reply();
        }
        // A newer plan can replace an older plan under the same key.
        // Do not let a second writer overtake the first, even for a
        // plan too large to batch. Only that plan needs its own write.
        if size > PlanBatch::MAX_BYTES {
            let order = self.publishing.lock().unwrap_or_else(|e| e.into_inner());
            let earlier = pending.take();
            drop(pending);
            if let Some(batch) = earlier {
                Self::publish(store, batch, None, false);
            }
            store.put_unit_plans(&plans);
            drop(order);
            return reply();
        }
        // The vector includes the first unit as well as all followers.
        let full = if pending.as_ref().is_some_and(|q| {
            q.joined.len() > PlanBatch::MAX_JOINED || size > PlanBatch::MAX_BYTES - q.bytes
        }) {
            let order = self.publishing.lock().unwrap_or_else(|e| e.into_inner());
            Some((pending.take().unwrap(), order))
        } else {
            None
        };
        let batch = pending.get_or_insert_with(|| Batch {
            env: store.env.clone(),
            bytes: 0,
            joined: Vec::new(),
        });
        batch.joined.push(plans);
        batch.bytes += size;
        drop(pending);
        if let Some((batch, _order)) = full {
            if let Ok(Some(writer)) = WriteGuard::try_begin(&store.env, &store.dir, "check_plans") {
                Self::publish(store, batch, Some(writer), false);
            } else {
                let result = reply();
                Self::publish(store, batch, None, false);
                return result;
            }
        }
        reply()
    }

    /// Called after the last request thread has joined.
    pub fn flush(&self, store: &Store) {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if pending
            .as_ref()
            .is_some_and(|q| q.env.same_index(&store.env))
        {
            let batch = pending.take().unwrap();
            drop(pending);
            Self::publish(store, batch, None, true);
        }
    }

    /// This caller already has the index writer. A full batch can be
    /// waiting for that writer while another request waits with the
    /// queue locked. Skip the optional join if either mutex is busy.
    /// Keep the reservation through any retry of the transaction.
    fn take_for(
        &self,
        writer: &Batch<JointWrite>,
    ) -> Option<(HitBatch, std::sync::MutexGuard<'_, ()>)> {
        let mut pending = self.pending.try_lock().ok()?;
        let order = self.publishing.try_lock().ok()?;
        let hits = pending.as_mut()?;
        if !hits.env.same_index(&writer.env) {
            return None;
        }
        let slots = PlanBatch::MAX_JOINED - writer.joined.len();
        let room = PlanBatch::MAX_BYTES - writer.bytes;
        if hits.joined.len() <= slots && hits.bytes <= room {
            return Some((pending.take()?, order));
        }
        // A full queue has sixteen units. Even a writer with no
        // followers can take only fifteen. Keep both plan families of
        // each unit together, and never pass an earlier replacement.
        let mut bytes = 0;
        let mut count = 0;
        for plans in hits.joined.iter().take(slots) {
            let size = PlanWrite::size(plans);
            if size > room - bytes {
                break;
            }
            bytes += size;
            count += 1;
        }
        if count == 0 {
            return None;
        }
        let batch = HitBatch {
            env: hits.env.clone(),
            bytes,
            joined: hits.joined.drain(..count).collect(),
        };
        hits.bytes -= bytes;
        Some((batch, order))
    }

    fn publish(store: &Store, batch: HitBatch, writer: Option<WriteGuard<'_>>, defer_sync: bool) {
        let count = batch.joined.len();
        let plans = batch.joined.as_flattened();
        let result = match writer {
            Some(writer) => store.commit_unit_plans(writer, plans, defer_sync),
            None => store.try_put_unit_plans_with(plans, defer_sync),
        };
        match result {
            Ok(()) => crate::command::log(
                "diag-rec",
                format_args!(
                    "refreshed hit plans for {count} unit{} in one write",
                    if count == 1 { "" } else { "s" }
                ),
            ),
            Err(err) => {
                crate::command::log("diag-rec", format_args!("hit plan refresh failed: {err:#}"));
                // An invalid plan must not keep other units from
                // publishing. Keep each compiler's two families atomic.
                if count > 1 {
                    for plans in batch.joined {
                        if defer_sync {
                            let _ = store.try_put_unit_plans_with(&plans, true);
                        } else {
                            store.put_unit_plans(&plans);
                        }
                    }
                }
            }
        }
    }
}

/// Script inputs are needed by later compilers in this same invocation.
/// Keep their updates and invalidations synchronous. A standalone or
/// nested compiler can also share a waiting writer.
#[cfg(target_os = "linux")]
enum PlanRefresh {
    Unit([PlanWrite; 2]),
    Script {
        out: Digest,
        value: Option<[u8; 128]>,
    },
}

#[cfg(target_os = "linux")]
impl PlanRefresh {
    fn size(&self) -> usize {
        match self {
            Self::Unit(plans) => PlanWrite::size(plans),
            // Include the aux table's kind byte and timestamp.
            Self::Script { .. } => 1 + 32 + 8 + 128,
        }
    }

    fn apply(&self, store: &Store, tx: &mut crate::mdbx::RwTxn<'_>) -> Result<()> {
        match self {
            Self::Unit(plans) => store.write_plans(tx, plans),
            Self::Script { out, value } => index::aux_put(
                tx,
                &store.tables,
                index::AUX_KIND_SCRIPT_INPUTS,
                out,
                now() / 1_000_000,
                value.as_ref().map_or(&[][..], |v| v.as_slice()),
            ),
        }
    }

    fn standalone(&self, store: &Store) {
        match self {
            Self::Unit(plans) => store.put_unit_plans(plans),
            Self::Script { out, value } => store.put_aux(
                index::AUX_KIND_SCRIPT_INPUTS,
                out,
                value.as_ref().map_or(&[][..], |v| v.as_slice()),
            ),
        }
    }
}

pub(crate) const COMPILER_MARK_BATCH: usize = 128;

fn aux_operation(kind: u8, empty: bool) -> &'static str {
    match kind {
        index::AUX_KIND_MARK => "compiler_mark",
        index::AUX_KIND_PROBE => "compiler_probe",
        index::AUX_KIND_SCRIPT_INPUTS if empty => "script_invalidate",
        index::AUX_KIND_SCRIPT_INPUTS => "script_inputs",
        _ => "aux",
    }
}

/// A supervisor may restore many compilers while a different process
/// owns the index writer. Let their plan updates join the first waiter,
/// but never wait to fill a batch. Each caller retains its own request
/// until commit so it can retry independently on failure.
#[cfg(target_os = "linux")]
type PlanBatch = Batch<JointWrite>;

pub(crate) const PUBLICATIONS_PER_BATCH: usize = 16;

struct Batch<T> {
    env: Env,
    bytes: usize,
    joined: Vec<T>,
}

impl<T> Batch<T> {
    const MAX_BYTES: usize = 1024 * 1024;
    const MAX_JOINED: usize = PUBLICATIONS_PER_BATCH - 1;

    fn accepts(&self, env: &Env, bytes: usize) -> bool {
        self.env.same_index(env)
            && self.joined.len() < Self::MAX_JOINED
            && bytes <= Self::MAX_BYTES - self.bytes
    }

    fn join(
        batches: &mut [Option<Self>],
        env: &Env,
        bytes: usize,
        eligible: impl Fn(&Self) -> bool,
        join: impl FnOnce() -> T,
    ) -> bool {
        let Some(batch) = batches
            .iter_mut()
            .flatten()
            .find(|b| b.accepts(env, bytes) && eligible(b))
        else {
            return false;
        };
        batch.joined.push(join());
        batch.bytes += bytes;
        true
    }

    fn enroll<'a>(
        queue: &'a Mutex<Vec<Option<Self>>>,
        env: &Env,
        bytes: usize,
        join: impl FnOnce() -> T,
    ) -> Option<Waiting<'a, T>> {
        let mut batches = queue.lock().unwrap_or_else(|e| e.into_inner());
        if Self::join(&mut batches, env, bytes, |_| true, join) {
            return None;
        }
        // Reuse holes. The queue is bounded by the number of active workers.
        let batch = Some(Batch {
            env: env.clone(),
            bytes,
            joined: Vec::new(),
        });
        let slot = if let Some(i) = batches.iter().position(Option::is_none) {
            batches[i] = batch;
            i
        } else {
            batches.push(batch);
            batches.len() - 1
        };
        Some(Waiting {
            queue,
            slot: Some(slot),
        })
    }
}

impl PlanWrite {
    fn size(plans: &[PlanWrite]) -> usize {
        plans
            .iter()
            .map(|plan| {
                let keys: usize = plan.keys.iter().chain(&plan.deletes).map(Vec::len).sum();
                keys.saturating_add(plan.encoded.len().saturating_mul(plan.keys.len().max(1)))
            })
            .fold(0, usize::saturating_add)
    }
}

/// Disconnect subscribers on unwind, including while acquiring the lock.
struct Waiting<'a, T> {
    queue: &'a Mutex<Vec<Option<Batch<T>>>>,
    slot: Option<usize>,
}

impl<T> Waiting<'_, T> {
    fn take(&mut self) -> Option<Batch<T>> {
        let slot = self.slot.take()?;
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        let batch = queue[slot].take();
        while matches!(queue.last(), Some(None)) {
            queue.pop();
        }
        batch
    }
}

impl<T> Drop for Waiting<'_, T> {
    fn drop(&mut self) {
        self.take();
    }
}

/// A small selection can outlive its build. For a larger one, keep
/// only the positions of selected markers in the original manifest.
pub enum TestSelection {
    Files(Vec<u8>),
    Bits(Vec<u8>),
}

/// Secondary lookups published atomically with a record. A build can
/// seed other commands, while an individual unit can supply compiler plans.
#[derive(Clone, Copy)]
pub enum RecordIndex<'a> {
    Plans(&'a [PlanWrite]),
    #[cfg(target_os = "linux")]
    Script {
        out: Digest,
        stdout: Digest,
        program: Digest,
    },
    Build {
        env_tag: Digest,
        kind: u8,
        selected: Option<&'a TestSelection>,
        exec: Option<&'a [u8]>,
        only_there: Option<&'a str>,
    },
    State {
        replace: &'a [Candidate],
        origin: Option<&'a Path>,
    },
}

/// A single run or test can open several short-lived stores. Keep only
/// the shared environment alive between them. Every Store still flushes
/// its own bookkeeping and releases all transactions and target locks.
#[derive(Default)]
pub struct CommandIndex(Option<Env>);

impl CommandIndex {
    pub fn retain(&mut self, store: &Store) {
        self.0 = Some(store.env.clone());
    }

    pub fn release(&mut self) {
        self.0 = None;
    }
}

#[derive(Default)]
pub(crate) struct FlushStats {
    pub pending: usize,
    pub batches: usize,
    pub wait: Duration,
    pub failed: usize,
    pub skipped: usize,
}

/// A measurement taken while the target is locked. Keep the complete old
/// row (including both activity times) to detect intervening publishers.
pub(crate) struct SweptTarget {
    key: Vec<u8>,
    previous: Option<[u8; 32]>,
    dirs: u64,
    bytes: u64,
    at: i64,
}

/// A sweep has already run. Only the accounting update still needs
/// the index writer. Carry the original time across retries so a busy
/// writer cannot extend the sweep interval.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TargetUsage<'a> {
    target: &'a Path,
    dirs: u64,
    bytes: u64,
    at: i64,
}

impl<'a> TargetUsage<'a> {
    pub fn new(target: &'a Path, dirs: u64, bytes: u64) -> Self {
        Self {
            target,
            dirs,
            bytes,
            at: now() / 1_000_000,
        }
    }

    fn defer(self, stamps: &StampCache) {
        if let Some(key) = crate::stamps::sweep_key(self.target) {
            let mut hint = [0; 32];
            hint[..8].copy_from_slice(&self.at.to_le_bytes());
            hint[8..16].copy_from_slice(&self.dirs.to_le_bytes());
            hint[16..24].copy_from_slice(&self.bytes.to_le_bytes());
            stamps.put(&key, hint);
        }
    }

    pub fn pending(target: &'a Path, stamps: &StampCache, interval: Duration) -> Option<Self> {
        if interval.is_zero() {
            return None;
        }
        let hint = stamps.get(&crate::stamps::sweep_key(target)?)?;
        let at = i64::from_le_bytes(hint[..8].try_into().unwrap());
        let age = (now() / 1_000_000).checked_sub(at)?;
        if at <= 0 || age < 0 || age as u64 >= interval.as_secs() {
            return None;
        }
        Some(Self {
            target,
            at,
            dirs: u64::from_le_bytes(hint[8..16].try_into().unwrap()),
            bytes: u64::from_le_bytes(hint[16..24].try_into().unwrap()),
        })
    }
}

/// The command report is current immediately. Only the optional hint
/// for a later miss on the same recipe waits for the worker pool.
struct UnitReason {
    recipe: Digest,
    at: i64,
    why: String,
}

const MAX_UNIT_REASONS: usize = 32;

/// Outcome of deciding whether to save compiler incremental state for a
/// saved-state recipe.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum StateSave {
    /// Save normally (insufficient history, state has been given, or retention off).
    Save,
    /// State has never been given, but this is the 1-in-8 probe save.
    Probe { stored: f32, attempt: u64 },
    /// State has never been given; decline this save.
    Decline { stored: f32, attempt: u64 },
}

pub struct Store {
    unit_reasons: Option<Vec<UnitReason>>,
    env: Env,
    tables: Tables,
    stamps: StampCache,
    pub dir: PathBuf,
    objects: Arc<Directory>,
    env_limit: Option<u64>,
    env_memory: Option<u64>,
    /// Whether restored bytes are read back and compared with their digest.
    verify: bool,
    /// Whether to try sharing extents with the files commands write.
    clone: bool,
    /// Whether `JATO_STORAGE=packed` explicitly disables uncompressed objects.
    force_packed: bool,
    /// Only a standalone compiler version query can opt out of queueing.
    standalone_probe: bool,
    shared: Option<Arc<SharedStamps>>,
    counts: BTreeMap<String, i64>,
    used: Vec<Digest>,
    noted: Vec<Digest>,
    /// Saved-state recipes that this `Store` has already given to a compiler,
    /// so `keep_state` never declines them even before `used` is flushed.
    state_given_recipes: HashSet<Digest>,
    /// The record this store published last had been given up before.
    given_up: Option<crate::retain::Regret>,
    /// The records that the target directory of this build keeps.
    kept: crate::kept::Shelf,
    /// Set while files are named for a record that stays there.
    name_only: bool,
    remote: Option<crate::remote::Remote>,
    attic: Option<crate::attic::Attic>,
    #[cfg(target_os = "linux")]
    scratch_lease: Option<Arc<crate::scratch::Lease>>,
}

/// Whether an error says the index file itself cannot be trusted.
pub fn damaged_index(error: &anyhow::Error) -> bool {
    crate::mdbx::is_corrupted_anyhow(error)
}

/// Move a damaged index out of the way. Its objects stay, to be collected
/// inline or adopted again as the same outputs are stored. Every record is
/// lost with it, so say why beside it: the index that takes its place
/// knows nothing of this one.
pub fn set_aside(dir: &Path, why: &anyhow::Error) {
    let stamp = now();
    let mut moved = false;
    for suffix in ["", "-lck"] {
        let from = dir.join(format!("index-v3.mdbx{suffix}"));
        let to = dir.join(format!("damaged-{stamp}{suffix}"));
        if fs::rename(&from, &to).is_ok() {
            moved = true;
            touch_path_now(&to);
        }
    }
    if moved {
        let _ = fs::write(
            dir.join(format!("damaged-{stamp}.why")),
            format!(
                "Jato {} put this index aside and started another: {why:#}\n",
                env!("CARGO_PKG_VERSION")
            ),
        );
        crate::command::log(
            "index",
            format_args!("put aside as damaged-{stamp}: {why:#}"),
        );
    }
}

pub(crate) fn clone_file(source: &File, dest: &File) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        if unsafe { libc::ioctl(dest.as_raw_fd(), libc::FICLONE as _, source.as_raw_fd()) } == 0 {
            return Ok(());
        }
        Err(io::Error::last_os_error())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (source, dest);
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

/// Borrow extents from a still-live checkout. Its name and timestamps are
/// only hints. Hash the reflink's own immutable image before accepting it;
/// an edited, vanished or foreign source falls back to the CAS object.
fn verified_table_clone(source: &Path, dest: &Path, output: &crate::manifest::Output) -> bool {
    let Ok(source) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(source)
    else {
        return false;
    };
    if !source
        .metadata()
        .is_ok_and(|m| m.is_file() && m.len() == output.size)
    {
        return false;
    }
    let Ok(mut copy) = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(output.mode & 0o777)
        .open(dest)
    else {
        return false;
    };
    if clone_file(&source, &copy).is_ok()
        && copy.metadata().is_ok_and(|m| m.len() == output.size)
        && crate::scan::digest_open(&mut copy, &[])
            .is_ok_and(|(digest, n, _)| n == output.size && digest == output.digest)
    {
        return true;
    }
    let _ = fs::remove_file(dest);
    false
}

/// Atomically copy an overlay file. Keep large extents shared where possible.
pub(crate) fn clone_or_copy_file(src: &Path, dst: &Path) -> io::Result<()> {
    let mut reader = File::open(src)?;
    stage_copy(&mut reader, dst, None)?
        .persist(dst)
        .map_err(|e| e.error)?;
    Ok(())
}

/// Keep the new bytes private until the caller has finished verifying
/// them. An expected length bounds the streaming fallback on a growing
/// source. A clone must satisfy the same length check.
fn stage_copy(
    reader: &mut File,
    dst: &Path,
    expected: Option<u64>,
) -> io::Result<tempfile::NamedTempFile> {
    let parent = dst.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::Builder::new()
        .prefix(".jato-clone-")
        .tempfile_in(parent)?;
    // Cloning a newly written file can wait for writeback even if all its
    // bytes are in the page cache. A kernel copy_file_range can do the
    // same thing. Use bounded reads and writes for small overlay files.
    let len = match expected {
        Some(len) => len,
        None => reader.metadata()?.len(),
    };
    if len <= 64 << 10 {
        let mut bytes = vec![0; len as usize];
        reader.read_exact(&mut bytes)?;
        if reader.read(&mut [0])? != 0 {
            return Err(io::Error::other("source grew during overlay copy"));
        }
        temp.as_file_mut().write_all(&bytes)?;
    } else if clone_file(reader, temp.as_file()).is_err() {
        match expected {
            Some(len) => io::copy(&mut reader.take(len), temp.as_file_mut())?,
            None => io::copy(reader, temp.as_file_mut())?,
        };
    }
    if let Some(len) = expected
        && temp.as_file().metadata()?.len() != len
    {
        return Err(io::Error::other("unexpected length for staged file"));
    }
    Ok(temp)
}

pub(crate) fn object_path(dir: &Path, digest: &Digest, packed: bool) -> PathBuf {
    let hex = blake3::Hash::from(*digest).to_hex();
    // Two digits name the shard. The rest name the file. Reserve both
    // separators and the optional extension before copying the cache root.
    let mut path =
        PathBuf::with_capacity(dir.as_os_str().len() + b"/objects//.zst".len() + hex.len());
    path.push(dir);
    path.push("objects");
    path.push(&hex[..2]);
    path.push(&hex[2..]);
    if packed {
        path.as_mut_os_string().push(".zst");
    }
    path
}

/// How a result's files are to be put in place.
#[derive(Default)]
pub struct Placing<'a> {
    /// A whole build's: files that already hold the right bytes are left,
    /// and the others are written on several threads.
    pub tree: bool,
    /// Ownership information deferred by an exact lookup.
    pub build_tail: Option<&'a [u8]>,
    /// Outputs to omit. In a populated target the restore also marks the
    /// freshness records of stale test executables it leaves available.
    pub leave: Option<&'a mut [bool]>,
    /// The time to give every file of a whole build.
    pub time: Option<libc::timespec>,
}

/// One output to put in place.
struct Work<'a> {
    /// Its place among the outputs.
    at: usize,
    output: &'a crate::manifest::Output,
    dest: &'a PathBuf,
    /// When restoring directly into a fresh sibling target directory, write
    /// straight here instead of staging beside `dest`.
    direct: Option<PathBuf>,
    /// Where the object is kept, and whether compressed.
    source: PathBuf,
    packed: bool,
}

struct RejectedObject {
    digest: Digest,
    size: u64,
    packed: bool,
    stamp: Stamp,
}

struct How<'a> {
    objects: &'a Directory,
    rejected: Mutex<Vec<RejectedObject>>,
    verify: bool,
    clone: bool,
    roots: &'a Roots,
    /// The time to give each file, if all of a build's get one.
    time: Option<libc::timespec>,
    /// Process umask, to skip redundant `fchmod` on freshly created files.
    umask: u32,
}

impl How<'_> {
    // Only failed size, decoding and digest checks qualify. Missing
    // roots or a failed write tell us nothing about the stored bytes.
    fn reject(&self, output: &crate::manifest::Output, packed: bool, stamp: Stamp) {
        self.rejected
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(RejectedObject {
                digest: output.digest,
                size: output.size,
                packed,
                stamp,
            });
    }

    // Forgetting one entry does not remove an object shared with other
    // commands. Vacate just the failed copy so a subsequent publication
    // can refill it. Keep the row and its references. Never remove a
    // concurrent replacement or an object from an inconsistent manifest.
    fn discard_rejected(&self, store: &Store) {
        let rejected = self.rejected.lock().unwrap_or_else(|e| e.into_inner());
        if rejected.is_empty() || store.standalone_probe {
            return;
        }
        let Ok(wg) = WriteGuard::begin(&store.env, &store.dir, "repair") else {
            return;
        };
        for bad in rejected.iter() {
            let Some(row) = wg
                .tx
                .get(store.tables.objects, &bad.digest)
                .ok()
                .flatten()
                .and_then(index::ObjectRow::decode)
            else {
                continue;
            };
            if row.packed != bad.packed || row.size != bad.size {
                continue;
            }
            let path = object_path(&store.dir, &bad.digest, bad.packed);
            let _ = in_object_shard(self.objects, &path, false, |path| {
                let meta = fs::symlink_metadata(path)?;
                if meta.is_file() && Stamp::of(&meta) == bad.stamp {
                    fs::remove_file(path)?;
                }
                Ok(())
            });
        }
    }
}

/// Reusable per-worker buffers and zstd decoders so restoring thousands of
/// files incurs zero per-file heap/mmap allocations or `ZSTD_DCtx` setups.
struct RestoreScratch {
    in_buf: Vec<u8>,
    out_buf: Vec<u8>,
    bulk: zstd::bulk::Decompressor<'static>,
    stream: zstd::stream::raw::Decoder<'static>,
}

impl RestoreScratch {
    fn new() -> io::Result<Self> {
        Ok(Self {
            in_buf: Vec::with_capacity(256 * 1024),
            out_buf: Vec::with_capacity(256 * 1024),
            bulk: zstd::bulk::Decompressor::new()?,
            stream: zstd::stream::raw::Decoder::new()?,
        })
    }

    // The caller bounds the expected size before asking to buffer it.
    fn verified(
        &mut self,
        source: &File,
        output: &crate::manifest::Output,
        packed: bool,
    ) -> io::Result<Option<&[u8]>> {
        let data = if packed {
            if !read_bounded(source, &mut self.in_buf, packed_size_limit(output.size))? {
                return Ok(None);
            }
            let want = output.size as usize;
            if self.out_buf.len() < want {
                self.out_buf.resize(want, 0);
            }
            let buf = &mut self.out_buf[..want];
            if !matches!(self.bulk.decompress_to_buffer(&self.in_buf, buf), Ok(n) if n == want) {
                return Ok(None);
            }
            &buf[..]
        } else {
            if !read_bounded(source, &mut self.in_buf, output.size)?
                || self.in_buf.len() as u64 != output.size
            {
                return Ok(None);
            }
            &self.in_buf[..]
        };
        if blake3::hash(data).as_bytes() != &output.digest {
            return Ok(None);
        }
        Ok(Some(data))
    }
}

/// Reusable per-worker buffers and zstd encoder for `stage_file` / `stage_many`.
struct StageScratch<'a> {
    /// A directory outside the target whose name cannot be marked.
    host_profile: Option<&'a [u8]>,
    /// Only learn what each file is. The record they are for stays where
    /// they are, and nothing is asked of the cache or copied to it.
    name_only: bool,
    /// Whether large outputs that shrink are packed instead of cloned.
    pack_large: bool,
    batch: Option<&'a Mutex<HashSet<Digest>>>,
    staging: Option<(Arc<Directory>, PathBuf)>,
    store: &'a Store,
    in_buf: Vec<u8>,
    out_buf: Vec<u8>,
    enc: zstd::stream::raw::Encoder<'static>,
}

impl<'a> StageScratch<'a> {
    // A single busy directory serializes creates and unlinks across all
    // builders. Pick a bucket per worker, independent of PID namespaces.
    // Keep private names out of the digest shards, even at zero GC grace.
    fn staging_dir(&mut self) -> io::Result<&Path> {
        use std::collections::hash_map::RandomState;
        use std::hash::BuildHasher;
        if self.staging.is_none() {
            let shard = RandomState::new().hash_one(()) as u8;
            let directory = self
                .store
                .objects
                .child_or_create(&format!("stage-{shard:02x}"))?;
            let path = directory.anchored();
            self.staging = Some((Arc::new(directory), path));
        }
        Ok(&self.staging.as_ref().unwrap().1)
    }

    // All workers publish together. Only one needs a private copy of a
    // digest, even for different modes or encodings. Each worker still
    // verifies its source and any failure invalidates the whole batch.
    fn claim(&self, digest: Digest) -> bool {
        !self.name_only
            && self.batch.is_none_or(|seen| {
                seen.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(digest)
            })
    }

    fn existing(&self, digest: &Digest, size: u64) -> Option<index::ObjectRow> {
        if self.name_only {
            return None;
        }
        self.store.reuse_object(digest, size)
    }

    fn new(store: &'a Store) -> io::Result<Self> {
        Ok(Self {
            store,
            host_profile: None,
            name_only: false,
            pack_large: pack_large_files(),
            batch: None,
            staging: None,
            in_buf: vec![0u8; 256 * 1024],
            out_buf: vec![0u8; 256 * 1024],
            enc: zstd::stream::raw::Encoder::new(PACK_LEVEL)?,
        })
    }
}

/// Cap parallel file-I/O worker threads so a low `RLIMIT_NOFILE` never causes
/// `EMFILE` when workers open source and destination files concurrently.
fn fd_thread_cap() -> usize {
    let mut limit: libc::rlimit = unsafe { std::mem::zeroed() };
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } == 0
        && limit.rlim_cur != libc::RLIM_INFINITY
    {
        return (limit.rlim_cur.saturating_sub(20) / 2).max(1) as usize;
    }
    usize::MAX
}

/// Match the allowance for a remote object, including zstd framing.
pub(crate) fn packed_size_limit(size: u64) -> u64 {
    size.saturating_add(size / 128).saturating_add(1 << 20)
}

/// Keep at most the requested bytes and one extra to detect overflow.
/// The size seen when the file was opened may already be out of date.
fn read_bounded(source: impl Read, bytes: &mut Vec<u8>, limit: u64) -> io::Result<bool> {
    bytes.clear();
    source.take(limit.saturating_add(1)).read_to_end(bytes)?;
    Ok(bytes.len() as u64 <= limit)
}

/// Unpack an output as one stream. Returns whether it is the one recorded.
fn unpack_stream(
    source: &mut File,
    out: &mut File,
    output: &crate::manifest::Output,
    scratch: &mut RestoreScratch,
) -> io::Result<bool> {
    use zstd::stream::raw::{InBuffer, Operation, OutBuffer};
    let mut source = source.take(packed_size_limit(output.size).saturating_add(1));
    scratch.stream.reinit()?;
    if scratch.in_buf.len() < 256 * 1024 {
        scratch.in_buf.resize(256 * 1024, 0);
    }
    if scratch.out_buf.len() < 256 * 1024 {
        scratch.out_buf.resize(256 * 1024, 0);
    }
    let mut hasher = blake3::Hasher::new();
    let mut written = 0u64;
    let mut eof = false;
    let mut frame_done = false;
    let mut in_pos = 0usize;
    let mut in_len = 0usize;
    loop {
        if in_pos == in_len && !eof {
            in_pos = 0;
            in_len = source.read(&mut scratch.in_buf[..256 * 1024])?;
            if source.limit() == 0 {
                return Ok(false);
            }
            if in_len == 0 {
                eof = true;
            } else {
                frame_done = false;
            }
        }
        if eof && in_pos == in_len && frame_done {
            break;
        }
        let mut ib = InBuffer::around(&scratch.in_buf[in_pos..in_len]);
        let mut ob = OutBuffer::around(&mut scratch.out_buf[..256 * 1024]);
        let status = match scratch.stream.run(&mut ib, &mut ob) {
            Ok(status) => status,
            Err(_) => return Ok(false),
        };
        in_pos += ib.pos();
        let produced = ob.pos();
        if produced > 0 {
            if produced as u64 > output.size - written {
                return Ok(false);
            }
            let chunk = &scratch.out_buf[..produced];
            hasher.update(chunk);
            out.write_all(chunk)?;
            written += produced as u64;
        }
        frame_done = status == 0;
        if eof && in_pos == in_len && produced == 0 {
            if !frame_done {
                return Ok(false);
            }
            break;
        }
    }
    Ok(written == output.size && hasher.finalize().as_bytes() == &output.digest)
}

/// Write one output either to a staging file beside its destination or
/// directly into a fresh staging target directory (`work.direct`). Returns
/// `(optional_staging_path, optional_direct_stamp, verdict)`.
fn place(
    work: Work<'_>,
    how: &How<'_>,
    scratch: &mut RestoreScratch,
) -> (Option<PathBuf>, Option<Stamp>, Result<Option<bool>>) {
    let Work {
        output,
        dest,
        direct,
        source,
        packed,
        ..
    } = work;
    if dest.file_name().is_none() {
        return (
            None,
            None,
            Err(anyhow::anyhow!("output without a file name")),
        );
    }
    let mut source = match how.objects.read_object(&source) {
        Ok(source) => source,
        Err(e)
            if matches!(
                e.raw_os_error(),
                Some(libc::ENOENT | libc::ELOOP | libc::ENOTDIR | libc::ENXIO | libc::ENODEV)
            ) =>
        {
            return (None, None, Ok(Some(false)));
        }
        Err(e) => return (None, None, Err(e.into())),
    };
    let observed = match source.metadata() {
        Ok(meta) if meta.is_file() => meta,
        Ok(_) => return (None, None, Ok(Some(false))),
        Err(e) => return (None, None, Err(e.into())),
    };
    if !packed && observed.len() != output.size {
        how.reject(output, packed, Stamp::of(&observed));
        return (None, None, Ok(Some(false)));
    }
    let is_direct = direct.is_some();
    let want_mode = output.mode & 0o777;
    let parent = direct.as_deref().unwrap_or(dest).parent().unwrap();
    // Never open an existing sibling for writing. It can be a project file
    // or a different publisher's staging file, even for the same PID.
    let open = || -> io::Result<(File, PathBuf)> {
        if let Some(path) = &direct {
            let file = OpenOptions::new()
                .read(!output.encoding.is_marked() && !packed && how.clone && how.verify)
                .write(true)
                .create_new(true)
                .mode(want_mode)
                .open(path)?;
            Ok((file, path.clone()))
        } else {
            staging_file(parent, ".jato-out-")
        }
    };
    let (mut out, target_path) = match open().or_else(|e| {
        if e.kind() != io::ErrorKind::NotFound {
            return Err(e);
        }
        fs::create_dir_all(parent)?;
        open()
    }) {
        Ok(f) => f,
        Err(e) => return (None, None, Err(e.into())),
    };
    let written = (|| -> Result<Option<Option<Stamp>>> {
        if output.encoding.is_marked() || (packed && output.size <= BULK_DECOMPRESS_LIMIT) {
            // An object is addressed by its stored bytes. A packed raw
            // file may contain exactly the marked bytes of another file.
            // Decode the representation before applying the output's roots.
            if output.encoding.is_marked() {
                ensure!(output.size <= TEXT_LIMIT * 4, "oversized marked object");
            }
            let Some(data) = scratch.verified(&source, output, packed)? else {
                return Ok(None);
            };
            let restored = match output.encoding {
                Encoding::Text => how.roots.unmark(data),
                Encoding::CargoDep => {
                    crate::roots::unmark_cargo_dep(data, how.roots).map(std::borrow::Cow::Owned)
                }
                Encoding::Raw => Some(std::borrow::Cow::Borrowed(data)),
            };
            let Some(restored) = restored else {
                return Err(anyhow::anyhow!("__jato_missing_root__"));
            };
            out.write_all(&restored)?;
        } else if packed {
            // What a linker writes is in few pieces, whatever its size.
            if output.size >= crate::own_tree::LARGE || output.mode & 0o111 != 0 {
                crate::own_tree::in_few_pieces(&out);
            }
            let whole = match unpack_in_pieces(&mut source, &out, output)? {
                Some(whole) => whole,
                None => unpack_stream(&mut source, &mut out, output, scratch)?,
            };
            if !whole {
                return Ok(None);
            }
        } else {
            let cloned = how.clone && clone_file(&source, &out).is_ok();
            if cloned {
                if how.verify {
                    use std::io::Seek;
                    out.rewind()?;
                    let (digest, length, _) =
                        scan::digest_open_with(&mut out, &[], &mut scratch.in_buf)?;
                    if length != output.size || digest != output.digest {
                        return Ok(None);
                    }
                }
            } else if how.verify {
                // Single-pass verified copy with reusable buffer.
                if scratch.in_buf.len() < 256 * 1024 {
                    scratch.in_buf.resize(256 * 1024, 0);
                }
                let mut hasher = blake3::Hasher::new();
                let mut written = 0u64;
                loop {
                    let n = source.read(&mut scratch.in_buf[..256 * 1024])?;
                    if n == 0 {
                        break;
                    }
                    if n as u64 > output.size - written {
                        return Ok(None);
                    }
                    let chunk = &scratch.in_buf[..n];
                    hasher.update(chunk);
                    out.write_all(chunk)?;
                    written += n as u64;
                }
                if written != output.size || hasher.finalize().as_bytes() != &output.digest {
                    return Ok(None);
                }
            } else {
                let copied = io::copy(&mut source.take(output.size.saturating_add(1)), &mut out)?;
                ensure!(copied == output.size, "short copy of a cached object");
            }
        }
        // Private staging files start at mode 0600. A direct file was
        // created with the desired mode subject to umask.
        if !is_direct || (want_mode & how.umask) != 0 {
            out.set_permissions(fs::Permissions::from_mode(want_mode))?;
        }
        if let Some(time) = how.time {
            let times = [
                libc::timespec {
                    tv_sec: 0,
                    tv_nsec: libc::UTIME_OMIT,
                },
                time,
            ];
            if unsafe { libc::futimens(out.as_raw_fd(), times.as_ptr()) } != 0 {
                return Err(io::Error::last_os_error().into());
            }
        }
        let stamp = if is_direct {
            out.metadata().ok().map(|m| Stamp::of(&m))
        } else {
            None
        };
        #[cfg(test)]
        if let Some(meanwhile) = tests::WHILE_WRITING.take() {
            meanwhile();
        }
        Ok(Some(stamp))
    })();
    let staging = (!is_direct).then_some(target_path);
    match written {
        Ok(Some(stamp)) => (staging, stamp, Ok(Some(true))),
        Ok(None) => {
            how.reject(output, packed, Stamp::of(&observed));
            (staging, None, Ok(Some(false)))
        }
        Err(e) if e.to_string() == "__jato_missing_root__" => (staging, None, Ok(None)),
        Err(e) => (staging, None, Err(e)),
    }
}

/// Waits until nobody has one of these programs open for writing. Nobody can
/// start it before then (`ETXTBSY`), and it isn't enough that Jato closed the
/// file it wrote: a process that another thread starts meanwhile, a compiler
/// that is asked for its options, has a copy of the descriptor until it runs
/// its own program, and where many wait for a processor that takes a while.
fn until_nobody_writes<'a>(programs: impl Iterator<Item = &'a Path>) {
    const PATIENCE: Duration = Duration::from_secs(5);
    let mut until = None;
    for program in programs {
        let Ok(file) = File::open(program) else {
            continue;
        };
        let mut pause = Duration::from_micros(50);
        while is_open_for_writing(&file) {
            let until = *until.get_or_insert_with(|| std::time::Instant::now() + PATIENCE);
            if std::time::Instant::now() >= until {
                return;
            }
            std::thread::sleep(pause);
            pause = (pause * 2).min(Duration::from_millis(5));
        }
    }
}

/// Whether somebody has this file open for writing: nobody can take a lease
/// to read it then. The lease goes back at once. Somebody who opens the file
/// for writing in between would have the kernel send this process a signal,
/// and unless it is told another one, one that ends the process.
#[cfg(target_os = "linux")]
fn is_open_for_writing(file: &File) -> bool {
    const F_SETSIG: libc::c_int = 10;
    let fd = file.as_raw_fd();
    unsafe {
        if libc::fcntl(fd, F_SETSIG, libc::SIGURG) != 0 {
            return false;
        }
        if libc::fcntl(fd, libc::F_SETLEASE, libc::F_RDLCK) == 0 {
            libc::fcntl(fd, libc::F_SETLEASE, libc::F_UNLCK);
            return false;
        }
    }
    io::Error::last_os_error().raw_os_error() == Some(libc::EAGAIN)
}

#[cfg(not(target_os = "linux"))]
fn is_open_for_writing(_: &File) -> bool {
    false
}

/// Link and rename can bump ctime while Cargo publishes an artifact.
/// Even an increased link count does not rule out a same-size rewrite
/// with a restored mtime. Verify the bytes on the same open descriptor.
fn verify_unchanged(
    source: &mut File,
    file: &Path,
    before: Stamp,
    expected: &Digest,
    buf: &mut Vec<u8>,
) -> Result<Stamp> {
    use std::io::Seek;
    let after = Stamp::of(&source.metadata()?);
    if before == after {
        return Ok(after);
    }
    if before.same_contents(&after) {
        source.rewind()?;
        let (digest2, length2, _) = scan::digest_open_with(source, &[], buf)?;
        if length2 == before.size && &digest2 == expected && Stamp::of(&source.metadata()?) == after
        {
            return Ok(after);
        }
    }
    bail!("{} changed while it was stored", file.display())
}

/// Pack already inspected bytes or feed the streaming scanner directly
/// into the same reusable encoder.
fn pack_output<T>(
    out: &mut File,
    scratch: &mut StageScratch<'_>,
    feed: impl FnOnce(&mut Vec<u8>, &mut dyn FnMut(&[u8]) -> io::Result<()>) -> io::Result<T>,
) -> io::Result<T> {
    use zstd::stream::raw::{InBuffer, Operation, OutBuffer};
    scratch.enc.reinit()?;
    let result = feed(&mut scratch.in_buf, &mut |chunk| {
        let mut ib = InBuffer::around(chunk);
        while ib.pos() < chunk.len() {
            let mut ob = OutBuffer::around(&mut scratch.out_buf[..]);
            scratch.enc.run(&mut ib, &mut ob)?;
            let produced = ob.pos();
            if produced > 0 {
                out.write_all(&scratch.out_buf[..produced])?;
            }
        }
        Ok(())
    })?;
    loop {
        let mut ob = OutBuffer::around(&mut scratch.out_buf[..]);
        let rem = scratch.enc.finish(&mut ob, true)?;
        let produced = ob.pos();
        if produced > 0 {
            out.write_all(&scratch.out_buf[..produced])?;
        }
        if rem == 0 {
            return Ok(result);
        }
    }
}

/// Pack a large output in pieces with a few workers, each piece a frame of
/// its own: a reader takes frames that follow one another for one stream.
fn pack_large(
    out: &mut File,
    source: &File,
    size: u64,
    needles: &[&[u8]],
    level: i32,
) -> io::Result<(Digest, u64, Vec<bool>)> {
    // Several files are often stored at once. One at a time gets help.
    static ACTIVE: Mutex<()> = Mutex::new(());
    let alone = ACTIVE.try_lock();
    scan::digest_in_pieces(
        source,
        size,
        needles,
        if alone.is_ok() { workers() } else { 1 },
        || zstd::bulk::Compressor::new(level),
        |enc, piece, packed| {
            packed.reserve(zstd::zstd_safe::compress_bound(piece.len()));
            enc.compress_to_buffer(piece, packed).map(drop)
        },
        |packed| out.write_all(packed),
    )
}

/// From this size on, a packed output is unpacked with a few workers.
const PARALLEL_UNPACK: u64 = 32 << 20;

/// Where each piece of an output packed by `pack_large` begins and ends.
/// None for one that was packed as a single stream.
fn packed_pieces(packed: &[u8], size: u64) -> Option<Vec<std::ops::Range<usize>>> {
    use zstd::zstd_safe::{find_frame_compressed_size, get_frame_content_size};
    let mut at = 0;
    let mut pieces = Vec::new();
    for i in 0..size.div_ceil(scan::PIECE) {
        let rest = packed.get(at..)?;
        let want = (size - i * scan::PIECE).min(scan::PIECE);
        if get_frame_content_size(rest).ok()? != Some(want) {
            return None;
        }
        let end = at.checked_add(find_frame_compressed_size(rest).ok()?)?;
        pieces.push(at..end);
        at = end;
    }
    (at == packed.len()).then_some(pieces)
}

/// Unpack a large output with a few workers. Returns whether it is the one
/// recorded, or None, with `source` at its beginning, where it has to be
/// read as one stream: it was packed as one, it is small, or another file
/// is being unpacked this way.
fn unpack_in_pieces(
    source: &mut File,
    out: &File,
    output: &crate::manifest::Output,
) -> io::Result<Option<bool>> {
    use std::io::Seek;
    // This holds the whole packed file in memory, so one at a time.
    static ACTIVE: Mutex<()> = Mutex::new(());
    if output.size < PARALLEL_UNPACK {
        return Ok(None);
    }
    let Ok(_turn) = ACTIVE.try_lock() else {
        return Ok(None);
    };
    let mut packed = Vec::new();
    if !read_bounded(&mut *source, &mut packed, packed_size_limit(output.size))? {
        return Ok(Some(false));
    }
    let Some(pieces) = packed_pieces(&packed, output.size) else {
        source.rewind()?;
        return Ok(None);
    };
    let damaged = || io::Error::from(io::ErrorKind::InvalidData);
    let written = scan::write_in_pieces(
        out,
        output.size,
        workers(),
        zstd::bulk::Decompressor::new,
        |unpack, at, piece| match unpack.decompress_to_buffer(&packed[pieces[at].clone()], piece) {
            Ok(length) if length == piece.len() => Ok(()),
            _ => Err(damaged()),
        },
    );
    match written {
        Ok(digest) => Ok(Some(digest == output.digest)),
        Err(e) if e.kind() == io::ErrorKind::InvalidData => Ok(Some(false)),
        Err(e) => Err(e),
    }
}

/// How many threads take the pieces of one large file.
fn workers() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get().min(4))
}

fn pack_large_files() -> bool {
    env::var_os("JATO_PACK_LARGE").is_none_or(|v| v != "0")
}

/// Whether a large output is worth packing: samples from all over it have
/// to shrink to half their length. What doesn't is cloned.
pub(crate) fn worth_packing(source: &File, size: u64) -> bool {
    use std::os::unix::fs::FileExt;
    const SAMPLES: u64 = 8;
    const SAMPLE: usize = 64 << 10;
    let mut bytes = vec![0; SAMPLE];
    let mut packed = Vec::with_capacity(zstd::zstd_safe::compress_bound(SAMPLE));
    let mut total = 0;
    let Ok(mut enc) = zstd::bulk::Compressor::new(LARGE_PACK_LEVEL) else {
        return false;
    };
    let step = size.saturating_sub(SAMPLE as u64) / (SAMPLES - 1);
    (0..SAMPLES).all(|i| {
        packed.clear();
        source.read_exact_at(&mut bytes, i * step).is_ok()
            && enc
                .compress_to_buffer(&bytes, &mut packed)
                .is_ok_and(|length| {
                    total += length;
                    total <= SAMPLES as usize * SAMPLE / 2
                })
    })
}

/// Read at most one extra byte. A concurrently growing output must
/// never grow the text inspection buffer beyond its size limit.
fn read_for_inspection(source: impl Read, size: u64, file: &Path) -> Result<Vec<u8>> {
    debug_assert!(size <= TEXT_LIMIT);
    let mut bytes = Vec::with_capacity(size as usize + 1);
    ensure!(
        read_bounded(source, &mut bytes, size)? && bytes.len() as u64 == size,
        "{} changed size",
        file.display()
    );
    Ok(bytes)
}

fn refresh_times() -> [libc::timespec; 2] {
    [
        libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT,
        },
        libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_NOW,
        },
    ]
}

/// Update the time of a private diagnostic file without following a
/// replacement link or changing the access time.
pub(crate) fn touch_path_now(path: &Path) {
    if let Ok(cpath) = std::ffi::CString::new(path.as_os_str().as_bytes()) {
        unsafe {
            libc::utimensat(
                libc::AT_FDCWD,
                cpath.as_ptr(),
                refresh_times().as_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            );
        }
    }
}

impl Store {
    // A private link may exist before publication, or survive a crash or
    // a replaced index. Only the committed row chooses the representation.
    fn object_row(&self, digest: &Digest) -> Result<Option<index::ObjectRow>> {
        self.env
            .begin_ro()?
            .get(self.tables.objects, digest)?
            .map(|bytes| index::ObjectRow::decode(bytes).context("invalid object row"))
            .transpose()
    }

    /// Called under the writer when a verified replacement is available.
    /// A valid existing encoding wins even if the current storage preference
    /// differs. A link or a transient I/O failure is never proof of damage.
    fn needs_refill(&self, digest: &Digest, row: &index::ObjectRow) -> Result<bool> {
        let path = object_path(&self.dir, digest, row.packed);
        match self.objects.read_object(&path).and_then(|f| f.metadata()) {
            Ok(meta) => {
                ensure!(meta.is_file(), "unexpected object type");
                Ok(meta.len() != row.stored)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
            Err(e) => Err(e.into()),
        }
    }

    /// Resolve in short snapshots. Never pin a transaction while probing
    /// the filesystem, copying, decompressing, or waiting for a remote.
    fn packed_objects<'a>(
        &self,
        digests: impl Iterator<Item = &'a Digest>,
    ) -> Result<Option<Vec<bool>>> {
        let mut digests = digests.peekable();
        let mut packed = Vec::with_capacity(digests.size_hint().0);
        while digests.peek().is_some() {
            let ro = self.env.begin_ro()?;
            for digest in digests.by_ref().take(256) {
                let Some(bytes) = ro.get(self.tables.objects, digest)? else {
                    return Ok(None);
                };
                packed.push(
                    index::ObjectRow::decode(bytes)
                        .context("invalid object row")?
                        .packed,
                );
            }
        }
        Ok(Some(packed))
    }

    /// Keep a reused object out of the stray sweep until the writer can
    /// claim it. Refresh only the regular file we opened in the store.
    fn reuse_object(&self, digest: &Digest, size: u64) -> Option<index::ObjectRow> {
        let row = self.object_row(digest).ok()??;
        if row.size != size {
            return None;
        }
        let path = object_path(&self.dir, digest, row.packed);
        let file = self.objects.read_object(&path).ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() || row.stored != meta.len() {
            return None;
        }
        // SAFETY: the file is still open and the array contains both times.
        if unsafe { libc::futimens(file.as_raw_fd(), refresh_times().as_ptr()) } != 0 {
            return None;
        }
        Some(row)
    }
}

/// Copy one output into the cache and learn its digest and
/// which of `roots`' spellings its bytes name; `clone` says whether to try
/// sharing its extents, `hot` says whether to store uncompressed in the hot
/// memory tier when cloning is unavailable, and `one_pass` skips the pre-check
/// read when the file is freshly generated and unlikely to be cached already.
fn stage_file(
    clone: bool,
    hot: bool,
    one_pass: bool,
    force_temp: bool,
    file: &Path,
    roots: &Roots,
    scratch: &mut StageScratch<'_>,
) -> Result<(Staged, Option<(Stamp, Digest)>)> {
    use std::os::unix::fs::MetadataExt;
    let spellings = roots.spellings();
    let needles: Vec<&[u8]> = spellings
        .iter()
        .map(|(_, s)| *s)
        .chain(scratch.host_profile)
        .collect();
    let mut source = File::open(file).with_context(|| format!("opening {}", file.display()))?;
    let meta = source.metadata()?;
    ensure!(meta.is_file(), "{} is not a regular file", file.display());
    let before = Stamp::of(&meta);
    let mode = meta.permissions().mode() & 0o777;
    let mut staged = Staged {
        digest: [0; 32],
        size: before.size,
        mode,
        encoding: Encoding::Raw,
        names: vec![false; needles.len()],
        temp: None,
        temp_dir: None,
        packed: false,
        stored: before.size,
    };
    // rustc links unchanged work products into its next session. When
    // ctime moved, hash those links before cloning or compressing a
    // speculative copy of an object that is probably already present.
    let precheck = !force_temp && (!one_pass || (needles.is_empty() && meta.nlink() > 1));
    let mut checked = None;
    // Opaque incremental work products have no roots to rewrite. Hash
    // them while cloning or packing instead of also reading for text.
    let inspect_text =
        before.size < CLONE_FLOOR || (before.size <= TEXT_LIMIT && !needles.is_empty());
    let mut buffered = None;
    if inspect_text {
        let bytes = read_for_inspection(&mut source, before.size, file)?;
        // Opaque output can store the next string directly after a
        // root. Match the streaming scanner. Keep path delimiters for
        // text, where marking must leave sibling names alone.
        let binary = !needles.is_empty() && memchr::memchr(0, &bytes).is_some();
        let mut names: Vec<bool> = needles
            .iter()
            .map(|n| {
                if binary {
                    memchr::memmem::find(&bytes, n).is_some()
                } else {
                    scan::names_path(&bytes, n)
                }
            })
            .collect();
        let has_root = names[..spellings.len()].contains(&true);
        let text = has_root && !binary;
        let cargo_dep = if !text
            && has_root
            && file
                .file_name()
                .is_some_and(|n| n.as_bytes().starts_with(b"dep-"))
        {
            crate::roots::mark_cargo_dep(&bytes, roots)
        } else {
            None
        };
        if text || cargo_dep.is_some() || before.size < CLONE_FLOOR {
            let (encoding, stored): (Encoding, std::borrow::Cow<'_, [u8]>) = if text {
                (Encoding::Text, roots.mark(&bytes))
            } else if let Some(marked) = cargo_dep {
                (Encoding::CargoDep, std::borrow::Cow::Owned(marked))
            } else {
                (Encoding::Raw, (&bytes[..]).into())
            };
            staged.digest = *blake3::hash(&stored).as_bytes();
            staged.size = stored.len() as u64;
            staged.stored = staged.size;
            if !force_temp && let Some(row) = scratch.existing(&staged.digest, staged.size) {
                staged.packed = row.packed;
                staged.stored = row.stored;
            } else if scratch.claim(staged.digest) {
                let mut out = staged.create_temp(scratch)?;
                out.write_all(&stored)?;
                out.set_permissions(fs::Permissions::from_mode(0o444))?;
            }
            staged.encoding = encoding;
            if encoding.is_marked() {
                // The roots can move in marked text. A host library
                // named in the same dep-info file still binds it here.
                names[..spellings.len()].fill(false);
            }
            staged.names = names;
            // The object holds marked bytes. Its source inode still
            // holds the original bytes, even for a different build.
            let digest = if encoding.is_marked() {
                *blake3::hash(&bytes).as_bytes()
            } else {
                staged.digest
            };
            let final_stamp =
                verify_unchanged(&mut source, file, before, &digest, &mut scratch.in_buf)?;
            return Ok((staged, Some((final_stamp, digest))));
        }
        // A binary was already scanned exactly as it would be during
        // streaming. Deduplicate it even for a freshly compiled unit.
        if binary || precheck {
            checked = Some((*blake3::hash(&bytes).as_bytes(), names));
            if binary {
                buffered = Some(bytes);
            }
        }
    } else if precheck {
        // Whole builds often adopt outputs already stored by their units.
        // Don't even create a staging file until both representations miss.
        let (digest, length, names) =
            scan::digest_whole(&mut source, before.size, &needles, &mut scratch.in_buf)?;
        ensure!(length == before.size, "{} changed size", file.display());
        checked = Some((digest, names));
    }
    let store = scratch.store;
    let existing = |digest: &Digest| {
        store
            .reuse_object(digest, before.size)
            .map(|row| (row.packed, row.stored))
    };
    if !force_temp && let Some((digest, names)) = checked.as_mut() {
        let ready = scratch
            .existing(digest, before.size)
            .map(|row| (row.packed, row.stored));
        if ready.is_some() || !scratch.claim(*digest) {
            let final_stamp =
                verify_unchanged(&mut source, file, before, digest, &mut scratch.in_buf)?;
            staged.digest = *digest;
            staged.names = std::mem::take(names);
            if let Some((packed, stored)) = ready {
                staged.packed = packed;
                staged.stored = stored;
            }
            return Ok((staged, Some((final_stamp, *digest))));
        }
    }
    if buffered.is_none() && (inspect_text || precheck) {
        use std::io::Seek;
        source.rewind()?;
    }
    let mut out = staged.create_temp(scratch)?;
    let large = buffered.is_none() && before.size >= PACK_FLOOR;
    let packs = clone && large && scratch.pack_large && worth_packing(&source, before.size);
    // A clone waits for the compiler's dirty pages to reach disk. Small
    // binaries are already in memory for root inspection. Use that same
    // verified buffer for new units and leave large files shared.
    let cloned = clone
        && !packs
        && !(one_pass && before.size <= BUFFERED_COPY_LIMIT && buffered.is_some())
        && clone_file(&source, &out).is_ok();
    let (digest, length, names) = if let Some(bytes) = &buffered {
        let (expected, names) = checked.take().expect("inspected binary");
        if cloned {
            // Verify the snapshot, which may differ from the first read.
            let (actual, length, _) = scan::digest_open_with(&mut out, &[], &mut scratch.in_buf)?;
            ensure!(
                actual == expected && length == before.size,
                "{} changed while it was stored",
                file.display()
            );
        } else if hot {
            out.write_all(bytes)?;
        } else {
            staged.packed = true;
            pack_output(&mut out, scratch, |_, emit| emit(bytes))?;
        }
        (expected, bytes.len() as u64, names)
    } else if cloned {
        scan::digest_whole(&mut out, before.size, &needles, &mut scratch.in_buf)?
    } else if packs || (large && !hot) {
        staged.packed = true;
        let level = if packs { LARGE_PACK_LEVEL } else { PACK_LEVEL };
        pack_large(&mut out, &source, before.size, &needles, level)?
    } else if hot {
        scan::digest_and_copy(&mut source, &needles, &mut scratch.in_buf, |bytes| {
            out.write_all(bytes)
        })?
    } else {
        staged.packed = true;
        pack_output(&mut out, scratch, |buf, emit| {
            scan::digest_and_copy(&mut source, &needles, buf, emit)
        })?
    };
    if staged.packed {
        staged.stored = out.metadata()?.len();
    }
    ensure!(length == before.size, "{} changed size", file.display());
    if let Some((expected, _)) = checked {
        ensure!(
            digest == expected,
            "{} changed while it was stored",
            file.display()
        );
    }
    staged.digest = digest;
    staged.names = names;
    let final_stamp = verify_unchanged(&mut source, file, before, &digest, &mut scratch.in_buf)?;
    if !cloned
        && buffered.is_none()
        && one_pass
        && !force_temp
        && let Some((packed, stored)) = existing(&digest)
    {
        drop(out);
        staged.discard_temp();
        staged.packed = packed;
        staged.stored = stored;
        return Ok((staged, Some((final_stamp, digest))));
    }
    out.set_permissions(fs::Permissions::from_mode(0o444))?;
    Ok((staged, Some((final_stamp, digest))))
}

impl Store {
    pub fn open() -> Result<Self> {
        Self::open_at(cache_dir()?)
    }

    pub fn open_at(dir: PathBuf) -> Result<Self> {
        let env_limit = env::var("JATO_MAX_SIZE")
            .ok()
            .map(|s| parse_size(&s))
            .transpose()?;
        let env_memory = env::var("JATO_MEMORY")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(|s| parse_size(&s))
            .transpose()?;
        let mut store = match Self::at(dir.clone()) {
            Err(e) if damaged_index(&e) => {
                // One process at a time, and only what is damaged still:
                // the index another process started in its place is whole.
                let _turn = crate::ofd_lock::OfdLock::lock(&dir, "aside", 0);
                match Self::at(dir.clone()) {
                    Err(e) if damaged_index(&e) => {
                        set_aside(&dir, &e);
                        Self::at(dir)?
                    }
                    other => other?,
                }
            }
            other => other?,
        };
        store.env_limit = env_limit;
        store.env_memory = env_memory;
        match env::var("JATO_STORAGE").as_deref() {
            Ok("packed") => {
                store.clone = false;
                store.force_packed = true;
            }
            Ok("auto") | Err(_) => (),
            Ok(other) => bail!("JATO_STORAGE must be auto or packed, not {other:?}"),
        }
        match env::var("JATO_VERIFY").as_deref() {
            Ok("1") => store.verify = true,
            Ok("0") => store.verify = false,
            _ => (),
        }
        store.remote = store.configured_remote();
        store.attic = store.configured_attic();
        Ok(store)
    }

    #[cfg(test)]
    pub(crate) fn index(&self) -> &Env {
        &self.env
    }

    #[cfg(test)]
    pub(crate) fn tables(&self) -> &Tables {
        &self.tables
    }

    pub fn at(dir: PathBuf) -> Result<Self> {
        make_cache_dir(&dir)?;
        for sub in ["objects", "locks"] {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir.join(sub))?;
        }
        let objects = Directory::in_cache(&dir, "objects")?;
        Directory::in_cache(&dir, "locks")?;
        #[cfg(target_os = "linux")]
        let scratch_lease = crate::scratch::lease(&dir)?;
        let (env, tables) = index::open_index(&dir)?;
        #[cfg(target_os = "linux")]
        let scratch_lease = scratch_lease.or_else(|| crate::scratch::register(&dir));
        let stamps = StampCache::open(&dir)?;
        // Btrfs checksums every block it returns. Elsewhere a damaged
        // object would go unnoticed unless its bytes are read back.
        const BTRFS: i64 = 0x9123_683e;
        #[allow(clippy::unnecessary_cast)]
        let verify = filesystem(&dir).is_none_or(|info| info.f_type as i64 != BTRFS);
        let mut store = Self {
            unit_reasons: None,
            env,
            tables,
            stamps,
            dir,
            objects: Arc::new(objects),
            env_limit: None,
            env_memory: None,
            verify,
            clone: true,
            force_packed: false,
            standalone_probe: false,
            shared: None,
            counts: BTreeMap::new(),
            used: Vec::new(),
            noted: Vec::new(),
            state_given_recipes: HashSet::new(),
            given_up: None,
            kept: Default::default(),
            name_only: false,
            remote: None,
            attic: None,
            #[cfg(target_os = "linux")]
            scratch_lease: scratch_lease.map(Arc::new),
        };
        let reopened = store.env.take_opened_again();
        if reopened > 0 {
            store.count("index_opened_again", u64::from(reopened));
            store.flush();
        }
        Ok(store)
    }

    /// Each compiler and build script has private pending updates. Keep
    /// the same open object directory and index handles for the entire
    /// build, including workers that outlive the Cargo process.
    pub(crate) fn for_worker(&self) -> Self {
        Self {
            unit_reasons: Some(Vec::new()),
            env: self.env.clone(),
            tables: self.tables,
            stamps: self.stamps.clone(),
            dir: self.dir.clone(),
            objects: self.objects.clone(),
            env_limit: self.env_limit,
            env_memory: self.env_memory,
            verify: self.verify,
            clone: self.clone,
            force_packed: self.force_packed,
            standalone_probe: false,
            shared: self.shared.clone(),
            counts: BTreeMap::new(),
            used: Vec::new(),
            noted: Vec::new(),
            state_given_recipes: HashSet::new(),
            given_up: None,
            kept: Default::default(),
            name_only: false,
            remote: self.remote.clone(),
            attic: self.attic.clone(),
            #[cfg(target_os = "linux")]
            scratch_lease: self.scratch_lease.clone(),
        }
    }

    /// This store belongs to a single wrapper process. A supervised
    /// build needs all of its observations and never sets this flag.
    pub fn standalone_version_probe(&mut self) {
        self.standalone_probe = true;
    }

    /// Check after lookup so that a hit stays read-only. This is a hint
    /// for avoiding observation work. A writer can still arrive while
    /// rustc runs, so publication itself must also try the lock.
    pub fn skip_probe_recording(&self) -> bool {
        self.standalone_probe && self.writer_busy()
    }

    pub(crate) fn writer_busy(&self) -> bool {
        matches!(
            crate::ofd_lock::OfdLock::try_lock(&self.dir, "index-writer", 0),
            Ok(None)
        )
    }

    pub fn stamps(&self) -> &StampCache {
        &self.stamps
    }

    pub fn get_aux(&self, kind: u8, key: &[u8]) -> Option<(i64, Vec<u8>)> {
        let ro = self.env.begin_ro().ok()?;
        index::aux_get(&ro, &self.tables, kind, key).or_else(|| {
            if !matches!(
                kind,
                index::AUX_KIND_TEST_FILES | index::AUX_KIND_TEST_MARKERS
            ) {
                return None;
            }
            let kept = self.kept_build(key.try_into().ok()?)?;
            let (its, payload) = kept.selection.as_ref()?;
            (*its == kind).then(|| (0, payload.clone()))
        })
    }

    pub fn put_aux(&self, kind: u8, key: &[u8], payload: &[u8]) {
        if kind == index::AUX_KIND_MARK {
            let _ = self.put_compiler_marks(&[(key, payload)]);
            return;
        }
        let operation = aux_operation(kind, payload.is_empty());
        let _ = (|| -> Result<()> {
            let mut wg = WriteGuard::begin(&self.env, &self.dir, operation)?;
            let now_secs = now() / 1_000_000;
            index::aux_put(&mut wg.tx, &self.tables, kind, key, now_secs, payload)?;
            wg.commit_synced(&self.env, &self.stamps)
        })();
    }

    /// Callers already have each compiler's verified mark. A busy
    /// or failed writer costs another probe on a later invocation.
    pub(crate) fn put_compiler_marks(&self, items: &[(&[u8], &[u8])]) -> Result<()> {
        for batch in items.chunks(COMPILER_MARK_BATCH) {
            let kind = index::AUX_KIND_MARK;
            let Some(mut wg) =
                WriteGuard::try_begin(&self.env, &self.dir, aux_operation(kind, false))?
            else {
                self.stamps.add_counter(
                    crate::stamps::counter_slot("compiler_mark_busy").unwrap(),
                    batch.len() as u64,
                );
                continue;
            };
            let at = now() / 1_000_000;
            for &(key, payload) in batch {
                index::aux_put(&mut wg.tx, &self.tables, kind, key, at, payload)?;
            }
            wg.commit_synced(&self.env, &self.stamps)?;
        }
        Ok(())
    }

    /// Use the same open file for its stamp and for materialization. Hash
    /// the private snapshot on a cold lookup and whenever restore
    /// verification is required, even with a cached source digest.
    pub(crate) fn restore_diag_metadata(
        &self,
        src: &Path,
        dst: &Path,
        size: u64,
        digest: Digest,
    ) -> Option<()> {
        self.restore_verified_file(src, dst, size, digest, None)
    }

    /// Verify an overlay file or its cached source without writing a
    /// copy. Even a hit that skips compilation must have intact inputs.
    pub(crate) fn verified_overlay_file(
        &self,
        path: &Path,
        size: u64,
        digest: Digest,
        mode: Option<u32>,
    ) -> Option<()> {
        use std::os::unix::fs::MetadataExt;
        let mut file = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file()
            || meta.len() != size
            || meta.nlink() != 1
            || mode.is_some_and(|m| meta.mode() & 0o7777 != m & 0o777)
        {
            return None;
        }
        let stamp = Stamp::of(&meta);
        let cached = self.stamps.get(&stamp);
        if cached.is_some_and(|got| got != digest) {
            return None;
        }
        if self.verify || cached.is_none() {
            let (actual, n, _) = scan::digest_open(&mut file, &[]).ok()?;
            if actual != digest || n != size {
                return None;
            }
            self.stamps.put(&stamp, digest);
        }
        let now = fs::symlink_metadata(path).ok()?;
        (now.is_file() && Stamp::of(&now) == stamp).then_some(())
    }

    /// Use one open description throughout. Another worktree can replace the
    /// cached directory while we restore a library and its metadata.
    pub(crate) fn restore_verified_file(
        &self,
        src: &Path,
        dst: &Path,
        expected_size: u64,
        digest: Digest,
        mode: Option<u32>,
    ) -> Option<()> {
        use std::io::Seek;
        let mut file = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(src)
            .ok()?;
        let st = file.metadata().ok()?;
        let size = st.len();
        if !st.is_file() || expected_size != size {
            return None;
        }
        let stamp = Stamp::of(&st);
        let cached = self.stamps.get(&stamp);
        if cached.is_some_and(|known| known != digest) {
            return None;
        }
        let mut temp = stage_copy(&mut file, dst, Some(size)).ok()?;
        if Stamp::of(&file.metadata().ok()?) != stamp {
            return None;
        }
        if self.verify || cached.is_none() {
            temp.as_file_mut().rewind().ok()?;
            let (actual, n, _) = scan::digest_open(temp.as_file_mut(), &[]).ok()?;
            if actual != digest || n != size {
                return None;
            }
            if cached.is_none() {
                self.stamps.put(&stamp, actual);
            }
        }
        if let Some(mode) = mode {
            temp.as_file()
                .set_permissions(fs::Permissions::from_mode(mode & 0o777))
                .ok()?;
        }
        let placed = temp.persist(dst).ok()?;
        // A test runner looks up the binary by its new inode. Let it reuse
        // the digest of the bytes we just verified.
        let written = Stamp::of(&placed.metadata().ok()?);
        self.stamps.put(&written, digest);
        if mode.is_some_and(|mode| mode & 0o111 != 0) {
            drop(placed);
            until_nobody_writes(std::iter::once(dst));
        }
        Some(())
    }

    /// What stamps a file this cache directory has to know again.
    pub fn secret(&self) -> Option<Digest> {
        self.kept.secret(&self.dir)
    }

    pub fn supports_clones(&self) -> bool {
        self.clone
    }

    fn write_plans(&self, tx: &mut crate::mdbx::RwTxn<'_>, plans: &[PlanWrite]) -> Result<()> {
        let at = (now() / 1_000_000) as u64;
        for plan in plans {
            for key in &plan.deletes {
                crate::plans::del(tx, &self.tables, key)?;
            }
            for key in &plan.keys {
                crate::plans::put(tx, &self.tables, key, &plan.encoded, at)?;
            }
        }
        Ok(())
    }

    /// A stretch of the plans, looked at before the writer is taken
    /// (`plans.rs`).
    fn look_at_plans(&self) -> Option<crate::plans::Seen> {
        let ro = self.env.begin_ro().ok()?;
        crate::plans::look(
            &ro,
            &self.tables,
            (now() / 1_000_000) as u64,
            crate::plans::WRITER_LOOK,
            crate::plans::WRITER_PATIENCE,
        )
        .ok()
    }

    fn plan_room(&self, limit: Option<u64>) -> u64 {
        crate::plans::room(
            limit
                .or(self.env_limit)
                .unwrap_or_else(|| default_budget(&self.dir)),
        )
    }

    /// What a writer of plans does for all of them while it is there: it
    /// keeps what the look found, and takes the oldest away where they are
    /// over their room or too old to be used.
    fn tend_plans(
        &self,
        tx: &mut crate::mdbx::RwTxn<'_>,
        seen: Option<crate::plans::Seen>,
        most: usize,
    ) -> Result<()> {
        if let Some(seen) = seen {
            crate::plans::note(tx, &self.tables, seen)?;
        }
        let room = self.plan_room(index::get_u64_setting_rw(tx, &self.tables, b"limit")?);
        let at = (now() / 1_000_000) as u64;
        let (plans, bytes) = crate::plans::trim(tx, &self.tables, room, at, most)?;
        if plans > 0 {
            crate::command::log(
                "plans",
                format_args!("took {plans} plans of {bytes} bytes away for room {room}"),
            );
        }
        Ok(())
    }

    /// Look through the plans an earlier Jato left, and take away what is
    /// over their room, a step at a time until there is nothing left to do
    /// or the build is over. One process of a cache does this at a time,
    /// and none where a writer of plans has nothing to catch up with.
    pub fn tend_plans_until(&self, stop: &std::sync::atomic::AtomicBool) {
        use std::sync::atomic::Ordering;
        if std::env::var_os("JATO_PLANS_TEND").is_some_and(|v| v == "0") {
            return;
        }
        let Ok(Some(_one)) = crate::ofd_lock::OfdLock::try_lock(&self.dir, "plans", 0) else {
            return;
        };
        let (mut steps, started) = (0u64, std::time::Instant::now());
        while !stop.load(Ordering::Acquire) {
            let step = (|| -> Result<bool> {
                let at = (now() / 1_000_000) as u64;
                let seen = {
                    let ro = self.env.begin_ro()?;
                    if crate::plans::seen_all(&ro, &self.tables)? {
                        let room =
                            self.plan_room(index::get_u64_setting(&ro, &self.tables, b"limit")?);
                        if !crate::plans::due(&ro, &self.tables, room, at)? {
                            return Ok(false);
                        }
                        None
                    } else {
                        Some(crate::plans::look(
                            &ro,
                            &self.tables,
                            at,
                            crate::plans::LOOK,
                            crate::plans::PATIENCE,
                        )?)
                    }
                };
                if stop.load(Ordering::Acquire) {
                    return Ok(false);
                }
                self.flush_ahead_of_sync();
                // Every other writer of the cache comes first, and the
                // end of the build is not kept waiting for one.
                let Some(mut wg) = WriteGuard::try_begin(&self.env, &self.dir, "bookkeeping")?
                else {
                    return Ok(true);
                };
                self.tend_plans(&mut wg.tx, seen, crate::plans::TRIM)?;
                wg.commit_synced(&self.env, &self.stamps)?;
                steps += 1;
                Ok(true)
            })();
            match step {
                Ok(true) => {}
                Ok(false) => break,
                Err(err) => {
                    crate::command::log("plans", format_args!("left as they are: {err:#}"));
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if steps > 0 {
            crate::command::log(
                "plans",
                format_args!("tended in {steps} steps over {:?}", started.elapsed()),
            );
        }
    }

    #[cfg(target_os = "linux")]
    pub fn refresh_unit_plans(&self, plans: [PlanWrite; 2]) {
        if plans
            .iter()
            .all(|p| p.keys.is_empty() && p.deletes.is_empty())
        {
            return;
        }
        self.refresh_plans(PlanRefresh::Unit(plans));
    }

    #[cfg(target_os = "linux")]
    pub fn refresh_script_inputs(&self, out: Digest, value: Option<[u8; 128]>) {
        self.refresh_plans(PlanRefresh::Script { out, value });
    }

    #[cfg(target_os = "linux")]
    fn refresh_plans(&self, update: PlanRefresh) {
        let bytes = update.size();
        let Some(shared) = self
            .shared
            .as_ref()
            .filter(|_| bytes <= PlanBatch::MAX_BYTES)
        else {
            return update.standalone(self);
        };
        let request = Arc::new(update);
        let mut completion = None;
        // A restored compiler or script can be blocked on the same
        // index as a completed compilation. Use a waiting publisher's
        // spare room before reserving a second place in the writer queue.
        // Drop the queue lock before waiting for its commit.
        let joined = Batch::join(
            &mut shared
                .waiting_units
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
            &self.env,
            bytes,
            |_| true,
            || {
                let (done, rx) = std::sync::mpsc::channel();
                completion = Some(rx);
                JointWrite::Refresh(request.clone(), done)
            },
        );
        if joined {
            if completion.unwrap().recv().is_ok() {
                self.stamps
                    .add_counter(crate::stamps::Counter::index_plan_joined as usize, 1);
                return;
            }
            // No part of an aborted transaction is visible. Retain this
            // request and retry with the other independent plan updates.
            self.stamps
                .add_counter(crate::stamps::Counter::index_plan_retry as usize, 1);
            completion = None;
        }
        let Some(mut waiting) = PlanBatch::enroll(&shared.waiting_plans, &self.env, bytes, || {
            let (done, rx) = std::sync::mpsc::channel();
            completion = Some(rx);
            JointWrite::Refresh(request.clone(), done)
        }) else {
            if completion.unwrap().recv().is_err() {
                request.standalone(self);
            }
            return;
        };
        let update = &*request;
        let operation = match update {
            PlanRefresh::Script { value, .. } => {
                aux_operation(index::AUX_KIND_SCRIPT_INPUTS, value.is_none())
            }
            PlanRefresh::Unit(_) => "check_plans",
        };
        let writer = WriteGuard::begin(&self.env, &self.dir, operation);
        // Close admission before the first mutation. No queue mutex is
        // held while waiting for the writer, publishing or notifying peers.
        let batch = waiting.take().unwrap();
        let retry = !batch.joined.is_empty();
        let count = 1 + batch
            .joined
            .iter()
            .filter(|w| matches!(w, JointWrite::Refresh(..)))
            .count();
        let result = writer.and_then(|mut wg| {
            update.apply(self, &mut wg.tx)?;
            self.group(wg, None, batch.joined, &[], &mut None)
        });
        match result {
            Ok(_) => {
                if count > 1 {
                    crate::command::log(
                        "diag-rec",
                        format_args!("refreshed plans for {count} units in one write"),
                    );
                }
            }
            Err(err) => {
                crate::command::log("diag-rec", format_args!("plan refresh failed: {err:#}"));
                if retry {
                    update.standalone(self);
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    pub fn put_unit_plans(&self, plans: &[PlanWrite]) {
        if let Err(err) = self.try_put_unit_plans(plans) {
            crate::command::log("diag-rec", format_args!("put_unit_plans failed: {err:#}"));
        }
    }

    #[cfg(target_os = "linux")]
    fn try_put_unit_plans(&self, plans: &[PlanWrite]) -> Result<()> {
        self.try_put_unit_plans_with(plans, false)
    }

    #[cfg(target_os = "linux")]
    fn try_put_unit_plans_with(&self, plans: &[PlanWrite], defer_sync: bool) -> Result<()> {
        if plans
            .iter()
            .all(|p| p.keys.is_empty() && p.deletes.is_empty())
        {
            return Ok(());
        }
        if !defer_sync {
            self.flush_ahead_of_sync();
        }
        let seen = self.look_at_plans();
        let mut wg = WriteGuard::begin(&self.env, &self.dir, "check_plans")?;
        self.tend_plans(&mut wg.tx, seen, crate::plans::WRITER_TRIM)?;
        self.commit_unit_plans(wg, plans, defer_sync)
    }

    #[cfg(target_os = "linux")]
    fn commit_unit_plans(
        &self,
        mut wg: WriteGuard<'_>,
        plans: &[PlanWrite],
        defer_sync: bool,
    ) -> Result<()> {
        self.write_plans(&mut wg.tx, plans)?;
        let policy = if defer_sync {
            index::SyncPolicy::DeferSteady
        } else {
            self.sync_worker()
                .map_or(index::SyncPolicy::Inline, index::SyncPolicy::Worker)
        };
        wg.finish_with_policy(&self.env, &self.stamps, false, policy, || {})
    }

    /// Fresh artifacts are independent units. A failed transaction
    /// should not cost the others their individual refreshes.
    #[cfg(target_os = "linux")]
    pub fn flush_fresh_plans(&self, plans: &mut Vec<PlanWrite>) {
        if plans.len() <= 1 {
            self.put_unit_plans(plans);
        } else if let Err(err) = self.try_put_unit_plans(plans) {
            crate::command::log(
                "diag-rec",
                format_args!("retrying fresh plans individually: {err:#}"),
            );
            for plan in plans.iter() {
                self.put_unit_plans(std::slice::from_ref(plan));
            }
        }
        plans.clear();
    }

    /// A steady sync writes out every page committed since the last one
    /// while it holds the writer, and every other writer of the cache waits
    /// behind it. Where one is due within the second, write the pages out
    /// first, holding nothing: the sync then has little left to write. One
    /// writer of the cache does that at a time, and a sync that falls due
    /// meanwhile is left for the next commit.
    fn flush_ahead_of_sync(&self) {
        if self
            .sync_worker()
            .is_some_and(index::SyncWorker::after_cargo)
            || std::env::var_os("JATO_INDEX_FLUSH").is_some_and(|v| v == "0")
            || !self.stamps.claim_flush()
        {
            return;
        }
        let started = std::time::Instant::now();
        let wrote = fs::File::open(self.dir.join("index-v3.mdbx")).and_then(|f| f.sync_data());
        // Done or not, nobody waits for it any longer.
        self.stamps.flush_done();
        self.stamps
            .add_counter(crate::stamps::Counter::index_flushes as usize, 1);
        let took = started.elapsed();
        if let Err(e) = &wrote {
            crate::command::log("index-flush", format_args!("failed: {e}"));
        } else if took >= Duration::from_secs(1) || std::env::var_os("JATO_LOG").is_some() {
            let detail = format!("flush_us={}", took.as_micros());
            crate::command::log("index-flush", &detail);
            if took >= Duration::from_secs(1)
                && std::env::var_os("JATO_SESSION").is_none()
                && std::env::var_os("JATO_SCRIPT_TARGET").is_none()
            {
                crate::why::event("index-flush", &detail);
            }
        }
    }

    pub fn put_check_plans(&self, items: &[(&[u8], &[u8])]) {
        self.put_check_plans_with_deletes(items, &[]);
    }

    pub fn put_check_plans_with_deletes(&self, items: &[(&[u8], &[u8])], deletes: &[&[u8]]) {
        if items.is_empty() && deletes.is_empty() {
            return;
        }
        self.flush_ahead_of_sync();
        let seen = self.look_at_plans();
        if let Err(err) = (|| -> Result<()> {
            let mut wg = WriteGuard::begin(&self.env, &self.dir, "check_plans")?;
            let at = (now() / 1_000_000) as u64;
            for &k in deletes {
                let _ = crate::plans::del(&mut wg.tx, &self.tables, k);
            }
            for &(k, v) in items {
                crate::plans::put(&mut wg.tx, &self.tables, k, v, at)?;
            }
            self.tend_plans(&mut wg.tx, seen, crate::plans::WRITER_TRIM)?;
            wg.commit_synced(&self.env, &self.stamps)
        })() {
            crate::command::log("diag-rec", format_args!("put_check_plans failed: {err:#}"));
        }
    }

    /// Read a single serialized entry from `check_plans` by exact key.
    pub fn get_check_plan(&self, key: &[u8]) -> Option<Vec<u8>> {
        let ro = self.env.begin_ro().ok()?;
        ro.get(self.tables.check_plans, key)
            .ok()
            .flatten()
            .map(<[u8]>::to_vec)
            .or_else(|| self.kept.launch(key))
    }

    /// Compare the serialized plan while its index page is still pinned.
    pub fn has_check_plan(&self, key: &[u8], encoded: &[u8]) -> bool {
        self.env
            .begin_ro()
            .is_ok_and(|ro| ro.get(self.tables.check_plans, key).ok().flatten() == Some(encoded))
    }

    /// A prefix probe needs only the first key, even if there are
    /// thousands of plans for the next workspace in the index.
    pub fn has_check_plan_prefix(&self, prefix: &[u8]) -> bool {
        let Ok(ro) = self.env.begin_ro() else {
            return false;
        };
        let Ok(mut cursor) = ro.cursor(self.tables.check_plans) else {
            return false;
        };
        matches!(cursor.set_range(prefix), Ok(Some((key, _))) if key.starts_with(prefix))
    }

    #[cfg(test)]
    pub fn list_check_plans(&self, prefix: &[u8]) -> Vec<Vec<u8>> {
        self.read_plans(prefix, None, |_, value| value.to_vec())
            .unwrap_or_default()
    }

    /// Keep the keys for record verification and migration.
    pub fn list_check_plan_entries(&self, prefix: &[u8]) -> Vec<PlanEntry> {
        self.try_list_check_plan_entries(prefix).unwrap_or_default()
    }

    pub fn try_list_check_plan_entries(&self, prefix: &[u8]) -> Result<Vec<PlanEntry>> {
        self.read_plans(prefix, None, |k, v| (k.to_vec(), v.to_vec()))
    }

    /// Choose which bytes to copy from each plan while the read snapshot is
    /// open. Callers must leave decoding and filesystem work until later.
    #[cfg(target_os = "linux")]
    pub(crate) fn copy_plan_records<T>(
        &self,
        prefix: &[u8],
        copy: impl Fn(&[u8], &[u8]) -> T,
    ) -> Result<Vec<T>> {
        self.read_plans(prefix, None, copy)
    }

    /// A replacement enriches its exact predecessor. Other variants
    /// need copying and decompressing only when a trim is due.
    #[cfg(target_os = "linux")]
    pub fn plan_variants_for_write(
        &self,
        prefix: &[u8],
        replacing: &[u8],
        keep: usize,
    ) -> Vec<PlanEntry> {
        self.read_plans(prefix, Some((replacing, keep)), |k, v| {
            (k.to_vec(), v.to_vec())
        })
        .unwrap_or_default()
    }

    fn read_plans<T>(
        &self,
        prefix: &[u8],
        replacement: Option<(&[u8], usize)>,
        copy: impl Fn(&[u8], &[u8]) -> T,
    ) -> Result<Vec<T>> {
        let ro = self.env.begin_ro()?;
        if replacement.is_none() {
            // A repository can have a hundred megabytes of plans.
            ro.cursor(self.tables.check_plans)?.ask_ahead(prefix)?;
        }
        let mut cur = ro.cursor(self.tables.check_plans)?;
        let mut out = Vec::new();
        let mut variants = Vec::new();
        let mut item = cur.set_range(prefix)?;
        while let Some((k, v)) = item {
            if !k.starts_with(prefix) {
                break;
            }
            if replacement.is_some_and(|(key, _)| key != k) {
                // Borrow from the read snapshot. Nothing here opens files
                // or decompresses records while holding the snapshot.
                variants.push((k, v));
            } else {
                out.push(copy(k, v));
            }
            item = cur.next()?;
        }
        if replacement.is_some_and(|(_, keep)| variants.len() >= keep) {
            out.extend(variants.into_iter().map(|(k, v)| copy(k, v)));
        }
        Ok(out)
    }

    /// Inspect a small recorded text file without publishing it. In
    /// particular a missing Cargo depfile may tell us whose output it was.
    pub(crate) fn recorded_text_starts_with(
        &self,
        output: &crate::manifest::Output,
        roots: &Roots,
        prefix: &[u8],
    ) -> Result<bool> {
        if output.encoding == Encoding::CargoDep {
            return Ok(false);
        }
        self.recorded_file(output, 256 * 1024, |bytes| {
            if output.encoding == Encoding::Text {
                bytes.starts_with(&roots.mark(prefix))
            } else {
                bytes.starts_with(prefix)
            }
        })
        .map(|found| found.unwrap_or(false))
    }

    /// What `look` says of a recorded file as the cache holds it, with
    /// marks for the roots where it names one. None where the cache doesn't
    /// hold it, or not as recorded, or where it is longer than `largest`.
    pub(crate) fn recorded_file<T>(
        &self,
        output: &crate::manifest::Output,
        largest: u64,
        look: impl FnOnce(&[u8]) -> T,
    ) -> Result<Option<T>> {
        if output.size > largest {
            return Ok(None);
        }
        let Some(row) = self.object_row(&output.digest)? else {
            return Ok(None);
        };
        if row.size != output.size {
            return Ok(None);
        }
        let path = object_path(&self.dir, &output.digest, row.packed);
        let source = self.objects.read_object(&path)?;
        let mut scratch = RestoreScratch::new()?;
        Ok(scratch.verified(&source, output, row.packed)?.map(look))
    }

    /// Whether an object's contents are known to be at `dest` already, by
    /// the stamp of the file there. Nothing is read.
    pub fn raw_object_stands(&self, digest: &Digest, size: u64, mode: u32, dest: &Path) -> bool {
        fs::symlink_metadata(dest).is_ok_and(|meta| {
            meta.is_file()
                && meta.len() == size
                && meta.permissions().mode() & 0o777 == mode & 0o777
                && self.stamps.get(&Stamp::of(&meta)) == Some(*digest)
        })
    }

    /// Materialize a single raw CAS object (`digest`, `size`, `mode`) to `dest`
    /// using extent cloning (`FICLONE`) or streaming zstd decompression,
    /// verifying BLAKE3 when required. Returns `Ok(true)` if placed or already
    /// present with matching size/digest, `Ok(false)` if missing/damaged in CAS.
    pub fn materialize_raw_object(
        &self,
        digest: &Digest,
        size: u64,
        mode: u32,
        dest: &Path,
    ) -> Result<bool> {
        if self.raw_object_stands(digest, size, mode, dest) {
            return Ok(true);
        }
        let indexed = self.object_row(digest)?;
        let encodings: &[bool] = match &indexed {
            Some(row) if row.size == size => std::slice::from_ref(&row.packed),
            Some(_) => return Ok(false),
            // A diagnostic plan can outlive the last entry referring to
            // an object. Neither name is authoritative in that case.
            // Try both, verifying even on a checksumming volume.
            None => &[false, true],
        };
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let out_spec = crate::manifest::Output {
            root: crate::roots::ABSOLUTE,
            path: dest.to_path_buf(),
            digest: *digest,
            size,
            mode: mode & 0o777,
            encoding: Encoding::Raw,
        };
        let roots = Roots::default();
        let how = How {
            rejected: Mutex::default(),
            objects: &self.objects,
            verify: self.verify || indexed.is_none(),
            clone: self.clone,
            roots: &roots,
            time: None,
            umask: crate::command::umask(),
        };
        let mut scratch = RestoreScratch::new()?;
        for &packed in encodings {
            let work = Work {
                at: 0,
                output: &out_spec,
                dest: &out_spec.path,
                direct: None,
                source: object_path(&self.dir, digest, packed),
                packed,
            };
            let (staging, _, verdict) = place(work, &how, &mut scratch);
            match (staging, verdict) {
                (Some(tmp), Ok(Some(true))) => {
                    if let Err(error) = fs::rename(&tmp, dest) {
                        let _ = fs::remove_file(tmp);
                        return Err(error.into());
                    }
                    if let Ok(meta) = fs::metadata(dest) {
                        let stamp = Stamp::of(&meta);
                        self.stamps.put(&stamp, *digest);
                    }
                    if mode & 0o111 != 0 {
                        until_nobody_writes(std::iter::once(dest));
                    }
                    return Ok(true);
                }
                (None, Ok(Some(true))) => return Ok(true),
                (staging, verdict) => {
                    if let Some(tmp) = staging {
                        let _ = fs::remove_file(tmp);
                    }
                    verdict?;
                    if indexed.is_some() {
                        how.discard_rejected(self);
                    }
                }
            }
        }
        Ok(false)
    }

    pub fn target_sweep_due(&self, target: &Path, interval: Duration) -> bool {
        self.until_target_sweep(target, interval).is_zero()
    }

    pub fn until_target_sweep(&self, target: &Path, interval: Duration) -> Duration {
        let Ok(ro) = self.env.begin_ro() else {
            return Duration::ZERO;
        };
        index::until_target_sweep(&ro, &self.tables, target, interval)
    }

    pub fn set_shared_stamps(&mut self, shared: Arc<SharedStamps>) {
        self.shared = Some(shared);
    }

    pub fn shared_stamps(&self) -> Option<&Arc<SharedStamps>> {
        self.shared.as_ref()
    }

    /// Whether results this cache does not have can be looked for in
    /// another place.
    pub fn has_remote(&self) -> bool {
        self.remote.is_some() || self.attic.is_some()
    }

    pub fn attic(&self) -> Option<&crate::attic::Attic> {
        self.attic.as_ref()
    }

    fn configured_attic(&self) -> Option<crate::attic::Attic> {
        let most = env::var("JATO_ATTIC_MAX")
            .ok()
            .and_then(|raw| parse_size(&raw).ok());
        let (dir, most) = match env::var("JATO_ATTIC") {
            Ok(dir) if matches!(dir.trim(), "" | "0") => return None,
            Ok(dir) => (dir, most),
            Err(_) => {
                let ro = self.env.begin_ro().ok()?;
                let dir = ro.get(self.tables.settings, b"attic").ok()??;
                let stored = index::get_u64_setting(&ro, &self.tables, b"attic_max").ok()?;
                (std::str::from_utf8(dir).ok()?.to_owned(), most.or(stored))
            }
        };
        match crate::attic::Attic::new(&dir, most, &self.dir) {
            Ok(attic) => Some(attic),
            Err(e) => {
                crate::command::log("attic", format_args!("not used: {e:#}"));
                None
            }
        }
    }

    /// Remember a directory for what this cache gives up, or none.
    pub fn set_attic(&mut self, attic: Option<(&str, Option<u64>)>) -> Result<()> {
        let next = if let Some((dir, most)) = attic {
            let attic = crate::attic::Attic::new(dir, most, &self.dir)?;
            attic.create()?;
            Some(attic)
        } else {
            None
        };
        let mut wg = WriteGuard::begin(&self.env, &self.dir, "set_remote")?;
        for name in [&b"attic"[..], b"attic_max"] {
            let _ = wg.tx.del(self.tables.settings, name)?;
        }
        if let Some(attic) = &next {
            let name = attic
                .directory()
                .to_str()
                .context("the directory's name must be UTF-8")?;
            wg.tx.put(self.tables.settings, b"attic", name.as_bytes())?;
            index::set_u64_setting(&mut wg.tx, &self.tables, b"attic_max", attic.most())?;
        }
        wg.commit_synced(&self.env, &self.stamps)?;
        self.attic = next;
        Ok(())
    }

    /// The results last used after this place in their order, or at it.
    pub fn attic_rows(&self, after: [u8; 16], most: usize) -> Result<Vec<crate::attic::Row>> {
        let ro = self.env.begin_ro()?;
        let mut cur = ro.cursor(self.tables.entries_by_lru)?;
        let mut rows = Vec::with_capacity(most);
        let mut item = cur.set_range(&after)?;
        while let Some((at, value)) = item
            && rows.len() < most
        {
            if let Ok(at) = <[u8; 16]>::try_from(at)
                && at != after
                && value.len() == 80
                && let Some(outputs) = ro.get(self.tables.entry_outputs, &at[8..])?
            {
                let (objects, tag) = outputs.as_chunks::<32>();
                rows.push(crate::attic::Row {
                    at,
                    key: value[..32].try_into().unwrap(),
                    recipe: value[32..64].try_into().unwrap(),
                    cost_ms: i64::from_le_bytes(value[64..72].try_into().unwrap()).max(0) as u64,
                    stored: u64::from_le_bytes(value[72..80].try_into().unwrap()),
                    producer: match tag {
                        [code] => {
                            crate::stamps::producer_names()[crate::stamps::producer_index(*code)]
                        }
                        _ => "unknown",
                    },
                    objects: objects.to_vec(),
                });
            }
            item = cur.next()?;
        }
        Ok(rows)
    }

    /// What a result says of itself, what its command printed, and which of
    /// its files are kept packed. None where it is gone, or where it is a
    /// first look that answers nobody.
    #[allow(clippy::type_complexity)]
    pub fn attic_entry(
        &self,
        row: &crate::attic::Row,
    ) -> Result<Option<(Vec<u8>, Vec<u8>, Vec<bool>)>> {
        let ro = self.env.begin_ro()?;
        let (Some(manifest), Some(detail)) = (
            ro.get(self.tables.entry_manifest, &row.key)?,
            ro.get(self.tables.entry_detail, &row.key)?,
        ) else {
            return Ok(None);
        };
        let (manifest, detail) = (manifest.to_vec(), detail.to_vec());
        drop(ro);
        if Manifest::decode_verified(&manifest, &row.recipe, &row.key)
            .is_ok_and(|manifest| manifest.is_first_look())
        {
            return Ok(None);
        }
        Ok(self
            .packed_objects(row.objects.iter())?
            .map(|packed| (manifest, detail, packed)))
    }

    pub fn has_entry(&self, key: &Digest) -> Result<bool> {
        self.env.begin_ro()?.exists(self.tables.entries, key)
    }

    pub fn open_object(&self, digest: &Digest, packed: bool) -> io::Result<fs::File> {
        self.objects
            .read_object(&object_path(&self.dir, digest, packed))
    }

    /// The time as results are given it.
    pub fn attic_time(&self) -> u64 {
        now().max(0) as u64
    }

    fn configured_remote(&self) -> Option<crate::remote::Remote> {
        if let Ok(val) = env::var("JATO_REMOTE") {
            let trimmed = val.trim();
            if trimmed.is_empty() || trimmed == "0" {
                return None;
            }
            return match crate::remote::Remote::parse(trimmed) {
                Ok(r) => Some(r),
                Err(e) => {
                    crate::command::log("remote", format_args!("ignoring JATO_REMOTE: {e:#}"));
                    None
                }
            };
        }
        let stored = self.remote_url().ok().flatten()?;
        crate::remote::Remote::parse(&stored).ok()
    }

    /// Configured remote cache URL (from `JATO_REMOTE` or stored setting).
    pub fn remote_url(&self) -> Result<Option<String>> {
        if let Ok(val) = env::var("JATO_REMOTE") {
            let trimmed = val.trim();
            if trimmed.is_empty() || trimmed == "0" {
                return Ok(None);
            }
            return Ok(Some(crate::remote::Remote::parse(trimmed)?.url));
        }
        let ro = self.env.begin_ro()?;
        Ok(ro
            .get(self.tables.settings, b"remote")?
            .and_then(|b| std::str::from_utf8(b).ok())
            .map(str::to_owned))
    }

    /// Persist or clear the remote cache URL in the local index.
    pub fn set_remote_url(&mut self, url: Option<&str>) -> Result<Option<String>> {
        let mut wg = WriteGuard::begin(&self.env, &self.dir, "set_remote")?;
        match url {
            Some(raw) => {
                let parsed = crate::remote::Remote::parse(raw)?;
                wg.tx
                    .put(self.tables.settings, b"remote", parsed.url.as_bytes())?;
                wg.commit_synced(&self.env, &self.stamps)?;
                self.remote = Some(parsed.clone());
                Ok(Some(parsed.url))
            }
            None => {
                let _ = wg.tx.del(self.tables.settings, b"remote")?;
                wg.commit_synced(&self.env, &self.stamps)?;
                self.remote = None;
                Ok(None)
            }
        }
    }

    /// Pull a matching entry for `recipe` from the configured remote cache,
    /// cryptographically verifying the manifest, detail, local inputs, and
    /// every downloaded object before committing it into the local store.
    /// Returns `true` if a matching verified entry was adopted locally.
    pub fn pull_remote(
        &mut self,
        recipe: &Digest,
        here: &mut crate::manifest::Here<'_>,
        roots: &Roots,
        check_placed: bool,
        producer: &'static str,
    ) -> bool {
        // Nobody keeps whole builds in the attic.
        if producer != "whole build"
            && let Some(attic) = self.attic.clone()
            && attic.check().is_ok()
        {
            let start = std::time::Instant::now();
            let source = Source {
                remote: attic.source(),
                attic: Some(&attic),
                producer,
            };
            let pulled = self.pull_from(&source, recipe, here, roots, check_placed);
            self.count("attic_ms", start.elapsed().as_millis() as u64);
            if let Some(cost_ms) = pulled {
                crate::command::log(
                    "attic",
                    format_args!(
                        "took back what took {cost_ms} ms to make in {} ms",
                        start.elapsed().as_millis()
                    ),
                );
                self.count("attic_hit", 1);
                self.count("attic_saved_ms", cost_ms);
                return true;
            }
        }
        let Some(remote) = self.remote.clone() else {
            return false;
        };
        let source = Source {
            remote,
            attic: None,
            producer: "remote fetch",
        };
        let pulled = self.pull_from(&source, recipe, here, roots, check_placed);
        if pulled.is_some() {
            self.count("remote_hit", 1);
        }
        pulled.is_some()
    }

    /// What the result took to make that was adopted, if one was.
    fn pull_from(
        &mut self,
        source: &Source<'_>,
        recipe: &Digest,
        here: &mut crate::manifest::Here<'_>,
        roots: &Roots,
        check_placed: bool,
    ) -> Option<u64> {
        let Source {
            remote,
            attic,
            producer,
        } = source;
        let keys = match remote.recipe_keys(recipe) {
            Ok(keys) if !keys.is_empty() => keys,
            Ok(_) => return None,
            Err(e) => {
                crate::command::log("remote", format_args!("recipe lookup failed: {e:#}"));
                return None;
            }
        };
        let local_keys: HashSet<Digest> = self
            .candidates(recipe)
            .unwrap_or_default()
            .into_iter()
            .map(|c| c.key)
            .collect();
        let dir = self.dir.clone();
        let prefer_packed = !self.clone && !self.use_hot_tier();
        let start = std::time::Instant::now();
        let mut looked = 0;
        let mut dearest_ms = 0;
        for key in keys {
            if local_keys.contains(&key) {
                continue;
            }
            // A crate somebody is editing leaves a version for every edit,
            // and nobody waits for all of them to be read.
            if attic.is_some() && looked >= 8 && start.elapsed() > look_no_longer_than(dearest_ms) {
                break;
            }
            looked += 1;
            let entry = match remote.fetch_entry(&key) {
                Ok(Some(e)) => e,
                Ok(None) => continue,
                Err(e) => {
                    crate::command::log("remote", format_args!("entry fetch failed: {e:#}"));
                    let Some(attic) = attic else {
                        return None;
                    };
                    attic.drop_entry(&key);
                    continue;
                }
            };
            dearest_ms = dearest_ms.max(entry.cost_ms);
            let Ok(manifest) = Manifest::decode_verified(&entry.manifest, recipe, &key) else {
                crate::command::log(
                    "remote",
                    "rejected remote entry: manifest verification failed",
                );
                if let Some(attic) = attic {
                    attic.drop_entry(&key);
                }
                continue;
            };
            if invalid_destination(&manifest, crate::managed::active()).is_some() {
                crate::command::log("remote", "rejected output outside the allowed directories");
                continue;
            }
            if blake3::hash(&entry.detail).as_bytes() != &manifest.detail {
                crate::command::log("remote", "rejected remote entry: detail digest mismatch");
                continue;
            }
            if check_placed && manifest.placed(roots).is_err() {
                continue;
            }
            if manifest.holds(here, self).is_err() {
                continue;
            }
            // Collect unique output/saved objects that are not already present locally.
            let mut unique: Vec<(Digest, u64, bool)> = Vec::new();
            let mut seen: HashSet<Digest> = HashSet::new();
            for out in manifest.outputs.iter().chain(&manifest.saved) {
                if !seen.insert(out.digest) {
                    continue;
                }
                let Ok(indexed) = self.object_row(&out.digest) else {
                    return None;
                };
                let have_local = indexed.is_some_and(|row| {
                    row.size == out.size
                        && self
                            .objects
                            .read_object(&object_path(&dir, &out.digest, row.packed))
                            .and_then(|f| f.metadata())
                            .is_ok_and(|m| m.is_file() && m.len() == row.stored)
                });
                if !have_local {
                    // A large file that packs well is kept packed here too,
                    // as if it had been stored by its own compiler.
                    let keep_packed = out.encoding == Encoding::Raw
                        && (prefer_packed && out.size >= CLONE_FLOOR
                            || attic.is_some_and(|attic| {
                                out.size >= PACK_FLOOR
                                    && pack_large_files()
                                    && attic.halves(&out.digest, out.size)
                            }));
                    unique.push((out.digest, out.size, keep_packed));
                }
            }
            // Fetch & verify missing objects in parallel into staging temp files.
            use crate::remote::FetchedObject;
            let fetched: Vec<FetchedObject> = if unique.is_empty() {
                Vec::new()
            } else {
                let threads = std::thread::available_parallelism()
                    .map_or(4, |n| n.get())
                    .clamp(1, 8)
                    .min(unique.len());
                let each = unique.len().div_ceil(threads);
                let failed = std::sync::atomic::AtomicBool::new(false);
                let lanes: Vec<Vec<FetchedObject>> = std::thread::scope(|scope| {
                    let handles: Vec<_> = unique
                        .chunks(each)
                        .map(|chunk| {
                            let failed = &failed;
                            let object_dir = self.objects.anchored();
                            scope.spawn(move || {
                                let mut got = Vec::with_capacity(chunk.len());
                                for &(digest, expected_size, keep_packed) in chunk {
                                    if failed.load(std::sync::atomic::Ordering::Relaxed) {
                                        return got;
                                    }
                                    match remote.fetch_object_to(
                                        &digest,
                                        &object_dir,
                                        expected_size,
                                        keep_packed,
                                    ) {
                                        Ok(Some(object)) => got.push(object),
                                        Ok(None) => {
                                            // Trimmed: the rest of it is of no use.
                                            if let Some(attic) = attic {
                                                attic.drop_entry(&key);
                                            }
                                            failed
                                                .store(true, std::sync::atomic::Ordering::Relaxed);
                                            return got;
                                        }
                                        Err(e) => {
                                            if let Some(attic) = attic {
                                                attic.drop_object(&digest);
                                            }
                                            crate::command::log(
                                                "remote",
                                                format_args!("object fetch failed: {e:#}"),
                                            );
                                            failed
                                                .store(true, std::sync::atomic::Ordering::Relaxed);
                                            return got;
                                        }
                                    }
                                }
                                got
                            })
                        })
                        .collect();
                    handles
                        .into_iter()
                        .map(|h| h.join().unwrap_or_default())
                        .collect()
                });
                let all: Vec<_> = lanes.into_iter().flatten().collect();
                if failed.load(std::sync::atomic::Ordering::Relaxed) || all.len() != unique.len() {
                    continue;
                }
                all
            };
            // Adopt verified objects and the entry in one index transaction.
            let adopted = self.adopt_remote_entry(
                recipe,
                &key,
                &manifest,
                &entry.manifest,
                &entry.detail,
                entry.cost_ms,
                fetched,
                producer,
            );
            if adopted.is_ok_and(|ok| ok) {
                return Some(entry.cost_ms);
            }
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    fn adopt_remote_entry(
        &mut self,
        recipe: &Digest,
        key: &Digest,
        record: &Manifest,
        manifest_bytes: &[u8],
        detail: &[u8],
        cost_ms: u64,
        fetched: Vec<crate::remote::FetchedObject>,
        producer: &str,
    ) -> Result<bool> {
        let limit = self.budget()?;
        let total = fetched.iter().fold(
            (manifest_bytes.len() + detail.len()) as u64,
            |total, file| total.saturating_add(file.stored),
        );
        if total > limit / 2 {
            return Ok(false);
        }
        let dir = self.dir.clone();
        let checkout = crate::why::admission_checkout(&dir);
        let (_, linked) = entry_outputs(record, producer);
        let mut wg = WriteGuard::begin(&self.env, &self.dir, "remote_publish")?;
        let time = now();
        if wg.tx.exists(self.tables.entries, key)? {
            wg.commit_synced(&self.env, &self.stamps)?;
            return Ok(true);
        }
        let entry_id = index::insert_entry(
            &mut wg.tx,
            &self.tables,
            key,
            recipe,
            time,
            cost_ms,
            manifest_bytes,
            detail,
        )?;
        let metadata = ENTRY_OVERHEAD + (manifest_bytes.len() + detail.len()) as u64;
        let mut charge = metadata;
        let mut inserted = index::NewObjects::default();
        let mut guard = CommitGuard::new(&self.objects);
        for file in fetched {
            let crate::remote::FetchedObject {
                digest,
                path,
                size,
                stored,
                packed,
            } = file;
            if let Some(row) = index::ObjectRow::lookup(&wg.tx, &self.tables, &digest)? {
                ensure!(row.size == size, "inconsistent remote object size");
                if !self.needs_refill(&digest, &row)? {
                    continue;
                }
                row.refill(&mut wg.tx, &self.tables, &digest, size, stored, packed)?;
            } else {
                wg.protect_new(&digest)?;
                inserted.insert(&mut wg.tx, &self.tables, &digest, size, stored, packed)?;
                charge += stored;
            }
            guard.install_remote(path, object_path(&dir, &digest, packed))?;
        }
        let Some(links) =
            inserted.link_entry_outputs(&mut wg.tx, &self.tables, entry_id, &linked)?
        else {
            anyhow::bail!("an output was evicted while adopting a remote entry");
        };
        let entry_stored_bytes = links.stored;
        let lru_bytes = if record.is_build_manifest() && !crate::retain::enabled() {
            metadata
        } else {
            entry_stored_bytes.max(metadata)
        };
        index::set_entry_lru_bytes(
            &mut wg.tx,
            &self.tables,
            entry_id,
            key,
            recipe,
            time,
            cost_ms,
            lru_bytes,
        )?;
        let scale = if crate::retain::enabled() {
            let named: storage::Record<'_> = record.into();
            crate::retain::published(
                &mut wg.tx,
                &self.tables,
                entry_id,
                key,
                recipe,
                &linked,
                &named.inputs,
                &storage::label(named),
                cost_ms,
                time,
                crate::retain::Origin::TakenBack,
            )?;
            crate::retain::variant_scale(
                &wg.tx,
                &self.tables,
                recipe,
                crate::retain::kind_of(&linked),
                time,
            )?
        } else {
            1.0
        };
        index::add_counter(&mut wg.tx, &self.tables, b"bytes", charge as i64)?;
        storage::note(
            &mut wg.tx,
            self.tables.storage_minutes,
            time,
            checkout,
            "remote fetch",
            metadata,
            record.into(),
            inserted.sizes,
        )?;
        let trimmed = links.remembering(time).trim_recipe_variants(
            &mut wg.tx,
            &self.tables,
            &dir,
            recipe,
            variants_for_record(record, entry_stored_bytes, charge, limit, scale),
            None,
        )?;
        let evicted = evict_with_headroom(
            &mut wg,
            &self.tables,
            &dir,
            limit,
            trim_target(limit),
            true,
            time,
        )?;
        let sweep = InlineSweep::reserve(&mut wg.tx, &self.tables, evicted.entries > 0);
        let force = evicted.force_sync;
        wg.record_removals(trimmed, evicted);
        #[cfg(target_os = "linux")]
        wg.offer_removals(&self.tables, &self.dir)?;
        wg.finish(&self.env, &self.stamps, force, move || guard.commit())?;
        self.stamps.note_publication("remote fetch", false);
        self.remember_build_location(key, record);
        self.run_inline_sweep(sweep);
        Ok(true)
    }

    /// Configured RAM budget for accelerating builds (uncompressed hot object
    /// storage on non-cloning filesystems; `libmdbx` already uses OS page cache).
    pub fn memory_budget(&self) -> Result<u64> {
        let ro = self.env.begin_ro()?;
        let stored = index::get_u64_setting(&ro, &self.tables, b"memory")?;
        Ok(self.env_memory.or(stored).unwrap_or(0))
    }

    pub fn set_memory_budget(&mut self, size: Option<u64>) -> Result<u64> {
        let mut wg = WriteGuard::begin(&self.env, &self.dir, "set_memory")?;
        match size {
            Some(size) if size > 0 => {
                index::set_u64_setting(&mut wg.tx, &self.tables, b"memory", size)?
            }
            _ => {
                let _ = wg.tx.del(self.tables.settings, b"memory")?;
            }
        }
        wg.commit_synced(&self.env, &self.stamps)?;
        self.memory_budget()
    }

    /// Whether newly staged objects on a non-cloning filesystem should be kept
    /// uncompressed in the hot memory tier (O(1) live aggregate check).
    fn use_hot_tier(&self) -> bool {
        if self.force_packed {
            return false;
        }
        let Ok(mem) = self.memory_budget() else {
            return false;
        };
        if mem == 0 {
            return false;
        }
        let current = self
            .env
            .begin_ro()
            .ok()
            .and_then(|ro| index::get_counter_ro(&ro, &self.tables, b"_raw_bytes").ok())
            .unwrap_or(0)
            .max(0) as u64;
        current < mem
    }

    /// Record the surviving incremental directory count and allocated bytes for
    /// a target directory so `jato stats` can report growth outside the cache.
    pub fn record_target_incremental(&mut self, target: &Path, dirs: u64, bytes: u64) {
        self.record_target_incremental_inner(target, dirs, bytes, false);
    }

    #[cfg(test)]
    pub fn record_target_swept(&mut self, target: &Path, dirs: u64, bytes: u64) {
        self.record_target_incremental_inner(target, dirs, bytes, true);
    }

    pub(crate) fn measure_swept_target(
        &self,
        canonical: &Path,
        dirs: u64,
        bytes: u64,
    ) -> Option<SweptTarget> {
        let key = canonical.as_os_str().as_encoded_bytes();
        if key.is_empty() || key.len() > index::MAX_TARGET_PATH_BYTES {
            return None;
        }
        let ro = self.env.begin_ro().ok()?;
        let previous = match ro.get(self.tables.targets, key).ok()? {
            Some(row) => Some(row.try_into().ok()?),
            None => None,
        };
        Some(SweptTarget {
            key: key.to_vec(),
            previous,
            dirs,
            bytes,
            at: now() / 1_000_000,
        })
    }

    pub(crate) fn record_swept_targets(&self, targets: &[SweptTarget]) {
        if targets.is_empty() {
            return;
        }
        if let Err(err) = (|| -> Result<()> {
            let mut wg = WriteGuard::begin(&self.env, &self.dir, "target_usage")?;
            for target in targets {
                // A build or another sweep can finish after we release the
                // profile and target locks. Keep its accounting intact.
                if wg.tx.get(self.tables.targets, &target.key)?
                    != target.previous.as_ref().map(|row| row.as_slice())
                {
                    continue;
                }
                index::record_target(
                    &mut wg.tx,
                    &self.tables,
                    &target.key,
                    target.dirs,
                    target.bytes,
                    target.at,
                    true,
                )?;
            }
            index::expire_targets(&mut wg.tx, &self.tables, now() / 1_000_000)?;
            wg.commit_synced(&self.env, &self.stamps)
        })() {
            crate::command::log("sweep", format_args!("could not record usage: {err:#}"));
        }
    }

    fn record_target_incremental_inner(
        &mut self,
        target: &Path,
        dirs: u64,
        bytes: u64,
        swept: bool,
    ) {
        let Some(key) = index::encode_target_path(target) else {
            return;
        };
        let _ = (|| -> Result<()> {
            let mut wg = WriteGuard::begin(&self.env, &self.dir, "target_usage")?;
            let now_secs = now() / 1_000_000;
            index::record_target(&mut wg.tx, &self.tables, &key, dirs, bytes, now_secs, swept)?;
            index::expire_targets(&mut wg.tx, &self.tables, now_secs)?;
            wg.commit_synced(&self.env, &self.stamps)
        })();
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn make_room_until(&self, stop: &std::sync::atomic::AtomicBool) {
        if env::var_os("JATO_TRIM_AHEAD").is_some_and(|v| v == "0") {
            return;
        }
        // Stay at the build's priority. A publisher can be waiting for
        // the writer or for a name we reserved before an unlink.
        index::room::Cache {
            env: &self.env,
            tables: &self.tables,
            dir: &self.dir,
            stamps: &self.stamps,
            objects: &self.objects,
            limit: self.env_limit.unwrap_or_else(|| default_budget(&self.dir)),
        }
        .tend(stop);
    }

    pub fn budget(&self) -> Result<u64> {
        let ro = self.env.begin_ro()?;
        let stored = index::get_u64_setting(&ro, &self.tables, b"limit")?;
        Ok(stored
            .or(self.env_limit)
            .unwrap_or_else(|| default_budget(&self.dir)))
    }

    pub fn set_budget(&mut self, size: Option<u64>) -> Result<u64> {
        let mut wg = WriteGuard::begin(&self.env, &self.dir, "set_budget")?;
        match size {
            Some(size) => index::set_u64_setting(&mut wg.tx, &self.tables, b"limit", size)?,
            None => {
                let _ = wg.tx.del(self.tables.settings, b"limit")?;
            }
        }
        wg.commit_synced(&self.env, &self.stamps)?;
        self.budget()
    }

    /// Count an event. Hot monotonic counters update lock-free atomics in
    /// `stamps-v3.cache` with zero `libmdbx` write locks; unknown counters fall
    /// back to `flush`.
    pub fn count(&mut self, name: &str, value: u64) {
        if let Some(slot) = crate::stamps::counter_slot(name) {
            self.stamps.add_counter(slot, value);
        } else {
            *self.counts.entry(name.to_owned()).or_default() += value as i64;
        }
    }

    /// As [`Store::count`], for a counter that has a place of its own,
    /// from whoever only looks at the store.
    pub fn count_now(&self, name: &str, value: u64) {
        if let Some(slot) = crate::stamps::counter_slot(name) {
            self.stamps.add_counter(slot, value);
        }
    }

    // ---- file contents ----------------------------------------------------

    /// The digest recorded for exactly this state of a file, if any.
    pub fn recall(&mut self, stamp: &Stamp) -> Option<Digest> {
        if let Some(shared) = &self.shared
            && let Some(digest) = shared.get(stamp)
        {
            return Some(digest);
        }
        let digest = self.stamps.get(stamp)?;
        if let Some(shared) = &self.shared {
            shared.put(*stamp, digest);
        }
        Some(digest)
    }

    /// Record that a file in this state has these contents directly into the
    /// shared lock-free mmap cache (immediately visible to all processes).
    pub fn remember(&mut self, stamp: Stamp, digest: Digest) {
        if let Some(shared) = &self.shared {
            shared.put(stamp, digest);
        }
        self.stamps.put(&stamp, digest);
    }

    /// Record a restored output's stamp, and for `.rlib` files in `TARGET`
    /// propagate any cached `raw_digest -> session-independent rlib_digest`
    /// mapping so cross-worktree restores avoid re-hashing `.rlib` archives.
    fn remember_output(&mut self, stamp: Stamp, out: &crate::manifest::Output) {
        if out.encoding.is_marked() {
            // The paths were expanded for this checkout at restore.
            return;
        }
        self.remember(stamp, out.digest);
        if out.root == crate::roots::TARGET
            && out.path.extension() == Some(std::ffi::OsStr::new("rlib"))
            && stamp.dev & RLIB_STAMP_BIT == 0
            && let Some(rlib_digest) = self
                .stamps
                .get(&crate::stamps::rlib_by_raw_key(&out.digest))
        {
            self.remember(
                Stamp {
                    dev: stamp.dev | RLIB_STAMP_BIT,
                    ..stamp
                },
                rlib_digest,
            );
        }
    }

    /// The contents of a regular file that was in state `stamp` when the
    /// caller looked. Unchanged files are not read again.
    pub fn digest_known(&mut self, path: &Path, stamp: Stamp) -> io::Result<Digest> {
        if let Some(digest) = self.recall(&stamp) {
            return Ok(digest);
        }
        let compute = || {
            let (digest, read, _) = scan::digest_file(path, &[])?;
            if !stamp.same_contents(&read) {
                return Err(io::Error::other("file changed while it was read"));
            }
            Ok((digest, Some((read, digest)), stamp.size))
        };
        let (digest, learned, hashed) = match self.shared.clone() {
            Some(shared) => shared.get_or_hash(&stamp, compute)?,
            None => compute()?,
        };
        if let Some((read, d)) = learned {
            self.remember(read, d);
        }
        if hashed > 0 {
            self.count("hashed_bytes", hashed);
        }
        Ok(digest)
    }

    /// What a command that examined this file can have learned about what
    /// is in it: its contents, or for a file that may not be read, which
    /// the command could not read either, what can be seen from outside.
    pub fn digest_seen(&mut self, path: &Path, stamp: Stamp) -> io::Result<Digest> {
        match self.digest_known(path, stamp) {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Ok(unreadable_digest(stamp)),
            digest => digest,
        }
    }

    /// What a command learned from a file it read inside one of its
    /// roots that the build itself may have written: a generated source
    /// file, something Cargo keeps about a build script, or a Rust library
    /// archive. Text and Cargo `dep-*` files that name a root are known by
    /// what they say with the roots' names taken out. Incremental `.rlib`
    /// archives are known by their symbol table, metadata, and object
    /// payloads without the per-compilation random CGU session suffix.
    pub fn digest_placed(
        &mut self,
        path: &Path,
        stamp: Stamp,
        roots: &Roots,
    ) -> io::Result<Digest> {
        // Incremental `.rlib` archives get a session-independent digest
        // cached under a distinct virtual device-id bit so it never
        // collides with the raw file digest used for object storage.
        if path.extension() == Some(std::ffi::OsStr::new("rlib")) && stamp.dev & RLIB_STAMP_BIT == 0
        {
            let tagged = Stamp {
                dev: stamp.dev | RLIB_STAMP_BIT,
                ..stamp
            };
            if let Some(digest) = self.recall(&tagged) {
                return Ok(digest);
            }
            if let Some(raw_digest) = self.recall(&stamp)
                && let Some(rlib_digest) = self
                    .stamps
                    .get(&crate::stamps::rlib_by_raw_key(&raw_digest))
            {
                self.remember(tagged, rlib_digest);
                return Ok(rlib_digest);
            }
            let compute = || -> io::Result<Option<CheckDigest>> {
                let Some((digest, read)) = scan::digest_rlib(path)? else {
                    return Ok(None);
                };
                if !stamp.same_contents(&read) {
                    return Err(io::Error::other("file changed while it was read"));
                }
                let learned = Stamp {
                    dev: read.dev | RLIB_STAMP_BIT,
                    ..read
                };
                Ok(Some((digest, Some((learned, digest)), stamp.size)))
            };
            if let Some(shared) = self.shared.clone() {
                // Singleflight incremental rlib hashing across concurrent units.
                let mut is_rlib = true;
                let res = shared.get_or_hash(&tagged, || match compute()? {
                    Some(v) => Ok(v),
                    None => {
                        is_rlib = false;
                        Ok(([0; 32], None, 0))
                    }
                })?;
                if is_rlib {
                    if let Some((s, d)) = res.1 {
                        self.remember(s, d);
                        if let Some(raw_digest) = self.recall(&stamp) {
                            self.stamps
                                .put(&crate::stamps::rlib_by_raw_key(&raw_digest), d);
                        }
                    }
                    if res.2 > 0 {
                        self.count("hashed_bytes", res.2);
                    }
                    return Ok(res.0);
                }
            } else if let Some((digest, learned, hashed)) = compute()? {
                if let Some((s, d)) = learned {
                    self.remember(s, d);
                    if let Some(raw_digest) = self.recall(&stamp) {
                        self.stamps
                            .put(&crate::stamps::rlib_by_raw_key(&raw_digest), d);
                    }
                }
                self.count("hashed_bytes", hashed);
                return Ok(digest);
            }
        }
        if stamp.size <= TEXT_LIMIT {
            let (digest, _, hashed) = digest_small_placed(
                path,
                stamp,
                roots,
                &self.stamps,
                self.shared.as_deref(),
                None,
            )?;
            if hashed > 0 {
                self.count("hashed_bytes", hashed);
            }
            return Ok(digest);
        }
        self.digest_seen(path, stamp)
    }
}

/// Result of a lock-free file digest check: the digest, an optional stamp to
/// remember, and the number of file bytes newly hashed.
pub type CheckDigest = (Digest, Option<(Stamp, Digest)>, u64);

/// Both callers limit the initial size. Do not follow a growing file
/// beyond it, or assign the bytes of a replacement to the earlier inode.
fn read_stamped_bytes(file: &File, stamp: Stamp) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(stamp.size as usize + 1);
    if !read_bounded(file, &mut bytes, stamp.size)?
        || bytes.len() as u64 != stamp.size
        || stamp != Stamp::of(&file.metadata()?)
    {
        return Err(io::Error::other("file changed while it was read"));
    }
    Ok(bytes)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutputScope {
    Other,
    Compiler,
    Tool,
}

/// One per build, including all of its observed child processes. These
/// counters never have to update the shared index or the stamp layout.
struct OutputSnapshots {
    // Low to high, remaining regular bytes (32), opens (16) and tool pages (16).
    remaining: AtomicU64,
    reads: AtomicU64,
    declined: AtomicU64,
    unsettled: AtomicU64,
    bytes: AtomicU64,
    nanos: AtomicU64,
    tool_bytes: AtomicU64,
    compiler_bytes: AtomicU64,
    other_bytes: AtomicU64,
    large_bytes: AtomicU64,
    declined_bytes: AtomicU64,
}

impl OutputSnapshots {
    // A build script's own Cargo that builds again in a populated target
    // replaces every object it has: one such build asked for 409 MB in
    // 3,690 files, read at 0.2 to 1.9 GB a second. Keep the same maximum
    // number of stopped opens as the former 32 MiB budget at 4 KiB each.
    const MAX_BYTES: u64 = 1 << 30;
    const MAX_ATTEMPTS: u64 = 8192;
    const PAGE: u64 = 4096;
    const RESERVE_BYTES: u64 = 16 << 20;
    const RESERVE_PAGES: u64 = Self::RESERVE_BYTES / Self::PAGE;
    const MAX_RESERVE_FILE: u64 = 2 << 20;

    fn new() -> Self {
        Self {
            remaining: AtomicU64::new(
                Self::MAX_BYTES | (Self::MAX_ATTEMPTS << 32) | (Self::RESERVE_PAGES << 48),
            ),
            reads: 0.into(),
            declined: 0.into(),
            unsettled: 0.into(),
            bytes: 0.into(),
            nanos: 0.into(),
            tool_bytes: 0.into(),
            compiler_bytes: 0.into(),
            other_bytes: 0.into(),
            large_bytes: 0.into(),
            declined_bytes: 0.into(),
        }
    }

    fn usage(&self) -> (u64, u64, u64) {
        let left = self.remaining.load(std::sync::atomic::Ordering::Relaxed);
        (
            Self::MAX_ATTEMPTS - u64::from((left >> 32) as u16),
            Self::MAX_BYTES - u64::from(left as u32),
            (Self::RESERVE_PAGES - (left >> 48)) * Self::PAGE,
        )
    }

    #[cfg(target_os = "linux")]
    fn reserve(&self, size: u64, scope: OutputScope, unsettled: bool) -> Result<(), &'static str> {
        use std::sync::atomic::Ordering::Relaxed;
        let charge = size.max(Self::PAGE);
        let mut left = self.remaining.load(Relaxed);
        loop {
            if (left >> 32) as u16 == 0 {
                return Err("output_attempt_limit");
            }
            // Always pay from one pool. Check each field before subtracting
            // so the debit cannot borrow from its neighbour, even on a retry.
            let (debit, charged) = if charge <= u64::from(left as u32) {
                (charge, charge)
            } else if scope == OutputScope::Tool && !unsettled && size <= Self::MAX_RESERVE_FILE {
                let pages = charge.div_ceil(Self::PAGE);
                if pages > left >> 48 {
                    return Err("budget");
                }
                (pages << 48, pages * Self::PAGE)
            } else {
                return Err("budget");
            };
            let next = left - (1 << 32) - debit;
            match self
                .remaining
                .compare_exchange_weak(left, next, Relaxed, Relaxed)
            {
                Ok(_) => {
                    let bytes = match scope {
                        OutputScope::Tool => &self.tool_bytes,
                        OutputScope::Compiler => &self.compiler_bytes,
                        OutputScope::Other => &self.other_bytes,
                    };
                    bytes.fetch_add(charged, Relaxed);
                    if size > Self::MAX_RESERVE_FILE {
                        self.large_bytes.fetch_add(charged, Relaxed);
                    }
                    return Ok(());
                }
                Err(current) => left = current,
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum UpdateScope {
    Script,
    Whole,
}

/// A path can appear in many script reports but is checked only once
/// in the final build. Only that final comparison can use the reserve
/// after the shared allowance runs low.
#[derive(Debug)]
pub(crate) struct UpdateBudget {
    #[cfg(target_os = "linux")]
    first: Mutex<HashMap<Stamp, Digest>>,
    shared: std::sync::atomic::AtomicUsize,
    // Of the shared allowance and the reserve.
    limits: (usize, usize),
    remaining: std::sync::atomic::AtomicUsize,
    overflow: std::sync::atomic::AtomicUsize,
    declined: std::sync::atomic::AtomicUsize,
}

impl UpdateBudget {
    // `zig cc` opens a list of the headers of each file it compiles for
    // update, 2 to 67 KB, whether or not it has anything to compile. One
    // workspace builds four programs for other hosts that way: 48 MiB
    // left 300 to 1,300 of its lists unlooked at, and with nothing to say
    // that they had stayed as they were all four build scripts ran again
    // in every command, for two to four minutes.
    const LIMIT: usize = 256 << 20;
    const OVERFLOW: usize = 64 << 20;

    fn limits() -> (usize, usize) {
        (std::env::var("JATO_TEST_UPDATE_LIMIT").ok())
            .and_then(|v| v.parse().ok())
            .map_or((Self::LIMIT, Self::OVERFLOW), |limit| (limit, limit / 2))
    }

    // Prepay both comparisons for small files, preserving the one-page
    // minimum per stopped open. For larger files charge each read just
    // before it starts, including attempts that fail.
    const PREPAID: u64 = 4096;

    // None denotes the initial read while the opener is stopped.
    fn claim(&self, stamp: Stamp, comparison: Option<UpdateScope>) -> Option<()> {
        if comparison.is_some() && stamp.size <= Self::PREPAID {
            return Some(());
        }
        let reads = if stamp.size <= Self::PREPAID { 3 } else { 1 };
        let charge = usize::try_from(stamp.size)
            .ok()?
            .checked_mul(reads)?
            .max(4096);
        self.reserve(charge, comparison)
    }

    fn reserve(&self, charge: usize, comparison: Option<UpdateScope>) -> Option<()> {
        // Never split an attempted read between pools. A smaller read
        // can still use the remainder of the shared allowance.
        if reserve_snapshot(&self.remaining, charge).is_some()
            || (matches!(comparison, Some(UpdateScope::Whole))
                && reserve_snapshot(&self.overflow, charge).is_some())
        {
            return Some(());
        }
        self.declined
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        None
    }

    pub(crate) fn verify(
        &self,
        scope: UpdateScope,
        stamps: &StampCache,
        path: &Path,
        stamp: Stamp,
        before: Digest,
    ) -> Result<(), &'static str> {
        self.claim(stamp, Some(scope)).ok_or("final_budget")?;
        let after = after_update(stamps, path, stamp).ok_or("open_or_stamp")?;
        if after != before {
            return Err("changed_bytes");
        }
        Ok(())
    }

    pub(crate) fn metrics(&self) -> Option<String> {
        use std::sync::atomic::Ordering::Relaxed;
        let (limit, reserve) = self.limits;
        let reserved = limit - self.remaining.load(Relaxed);
        let overflow = reserve - self.overflow.load(Relaxed);
        let declined = self.declined.load(Relaxed);
        let shared = self.shared.load(Relaxed);
        (reserved != 0 || overflow != 0 || declined != 0).then(|| {
            format!(
                "update checks reserved_bytes={reserved} limit_bytes={limit} declined_for_budget={declined} shared_initial={shared} overflow_bytes={overflow} overflow_limit_bytes={reserve}"
            )
        })
    }
}

fn reserve_snapshot(remaining: &std::sync::atomic::AtomicUsize, charge: usize) -> Option<()> {
    use std::sync::atomic::Ordering::Relaxed;
    let mut left = remaining.load(Relaxed);
    loop {
        let next = left.checked_sub(charge)?;
        match remaining.compare_exchange_weak(left, next, Relaxed, Relaxed) {
            Ok(_) => return Some(()),
            Err(available) => left = available,
        }
    }
}

/// Preserve the digest of a generated file at the last point where
/// its bytes are still accessible. The script is stopped on the syscall
/// that would overwrite or unlink it. Limit extra reads across all script
/// and compiler scopes of a single build, including failed attempts.
#[derive(Clone)]
pub(crate) struct Predecessors {
    #[cfg(target_os = "linux")]
    pub(crate) started: SystemTime,
    stamps: StampCache,
    pub(crate) updates: Arc<UpdateBudget>,
    outputs: Arc<OutputSnapshots>,
    #[cfg(target_os = "linux")]
    scope: OutputScope,
    #[cfg(target_os = "linux")]
    cargo: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(target_os = "linux")]
    cargo_reads: Arc<std::sync::atomic::AtomicUsize>,
}

impl Predecessors {
    /// What one build may read of the files a script's own Cargo removes
    /// before its compilers write them again, and as much again to compare
    /// what they wrote. A file Cargo gave a second name has another change
    /// time than the one a result was put back with, so nothing remembers
    /// its bytes and they are read. One workspace's scripts build four
    /// executables of 50 MB and six smaller ones that way, 273 MB together:
    /// at 128 MiB none of its builds in a built target was recorded, and
    /// every one of them had Cargo go through all of it again.
    pub(crate) const REPLACED_BY_CARGO: usize = 2 << 30;
    /// Dedicated reserve for small metadata files (such as fingerprints and
    /// `.rustc_info.json`) that a script's own Cargo reads before replacing,
    /// so gigabytes of unread binary/archive removals cannot starve them.
    pub(crate) const REPLACED_METADATA_BY_CARGO: usize = 32 << 20;
    pub(crate) const REPLACED_METADATA_FILE_LIMIT: u64 = 1 << 20;

    pub(crate) fn cargo_rewrite_limit() -> usize {
        std::env::var("JATO_TEST_CARGO_REWRITE_LIMIT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(Self::REPLACED_BY_CARGO)
    }

    pub(crate) fn cargo_metadata_limit() -> usize {
        std::env::var("JATO_TEST_CARGO_METADATA_LIMIT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(Self::REPLACED_METADATA_BY_CARGO)
    }

    pub(crate) fn new(stamps: &StampCache) -> Self {
        let (limit, reserve) = UpdateBudget::limits();
        Self {
            stamps: stamps.clone(),
            #[cfg(target_os = "linux")]
            started: SystemTime::now(),
            updates: Arc::new(UpdateBudget {
                #[cfg(target_os = "linux")]
                first: Mutex::default(),
                shared: std::sync::atomic::AtomicUsize::new(0),
                limits: (limit, reserve),
                remaining: std::sync::atomic::AtomicUsize::new(limit),
                overflow: std::sync::atomic::AtomicUsize::new(reserve),
                declined: std::sync::atomic::AtomicUsize::new(0),
            }),
            // A native library can have hundreds of object files.
            // Keep replacements separate from external index updates.
            outputs: Arc::new(OutputSnapshots::new()),
            #[cfg(target_os = "linux")]
            scope: OutputScope::Other,
            #[cfg(target_os = "linux")]
            cargo: Arc::new(std::sync::atomic::AtomicUsize::new(
                Self::cargo_rewrite_limit(),
            )),
            #[cfg(target_os = "linux")]
            cargo_reads: Arc::new(std::sync::atomic::AtomicUsize::new(
                Self::cargo_metadata_limit(),
            )),
        }
    }

    /// Only the caller classification is local. The build owns all budgets.
    #[cfg(target_os = "linux")]
    pub(crate) fn for_scope(&self, scope: OutputScope) -> Self {
        Self {
            scope,
            ..self.clone()
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn capture(
        &self,
        roots: &Roots,
        path: &Path,
        stamp: Stamp,
    ) -> Result<Digest, &'static str> {
        if !stamp_at_rest(stamp) {
            return Err("open_or_stamp");
        }
        let target = Self::output_target(roots, path, stamp)?;
        if let Some(digest) = self.stamps.get(&stamp) {
            return Ok(digest);
        }
        let digest = self.snapshot_output(stamp, false, || Self::open_output(target, path))?;
        // The enclosing script and the compiler can see the very same
        // replacement. Share the verified raw bytes under the old stamp.
        self.stamps.put(&stamp, digest);
        Ok(digest)
    }

    /// A metadata probe followed by replacement needs the old bytes
    /// only as a precondition. Read them with the writer stopped. The
    /// stamp may describe multiple versions, so neither consult nor
    /// populate any digest table keyed by it.
    #[cfg(target_os = "linux")]
    pub(crate) fn capture_probe(
        &self,
        roots: &Roots,
        path: &Path,
        stamp: Stamp,
        mode: u16,
    ) -> Result<Digest, &'static str> {
        use std::os::unix::fs::MetadataExt;
        let target = Self::output_target(roots, path, stamp)?;
        self.snapshot_output(stamp, true, || {
            let file = Self::open_output(target, path)?;
            let meta = file.metadata().ok()?;
            (meta.nlink() == 1 && crate::observe::file_mode(&meta) == mode).then_some(file)
        })
    }

    /// Count only attempts that reach the shared output budget. A hit
    /// in the existing digest table needs no such read.
    #[cfg(target_os = "linux")]
    fn snapshot_output(
        &self,
        stamp: Stamp,
        unsettled: bool,
        open: impl FnOnce() -> Option<File>,
    ) -> Result<Digest, &'static str> {
        use std::sync::atomic::Ordering::Relaxed;
        let started = std::time::Instant::now();
        let out = &self.outputs;
        let captured = out
            .reserve(stamp.size, self.scope, unsettled)
            .inspect_err(|_| {
                // Unfunded demand at the regular rate. Failed opens have
                // already been charged to their scope and remain charged.
                out.declined_bytes
                    .fetch_add(stamp.size.max(OutputSnapshots::PAGE), Relaxed);
            })
            .and_then(|()| self.snapshot(stamp, open));
        out.nanos
            .fetch_add(started.elapsed().as_nanos() as u64, Relaxed);
        if unsettled {
            out.unsettled.fetch_add(1, Relaxed);
        }
        if captured.is_ok() {
            out.reads.fetch_add(1, Relaxed);
            out.bytes.fetch_add(stamp.size, Relaxed);
        } else {
            out.declined.fetch_add(1, Relaxed);
        }
        captured
    }

    pub(crate) fn output_metrics(&self) -> Option<String> {
        use std::sync::atomic::Ordering::Relaxed;
        let out = &self.outputs;
        let reads = out.reads.load(Relaxed);
        let declined = out.declined.load(Relaxed);
        if reads == 0 && declined == 0 {
            return None;
        }
        // charged_bytes remains the regular pool charge. The three scope
        // totals together cover both pools, including any failed opens.
        let (attempts, charged_bytes, reserve_bytes) = out.usage();
        Some(format!(
            "generated output snapshots reads={reads} declined={declined} unsettled={} verified_bytes={} elapsed_us={} attempts={attempts} charged_bytes={charged_bytes} tool_bytes={} compiler_bytes={} other_bytes={} large_bytes={} reserve_bytes={reserve_bytes} reserve_limit_bytes={} declined_bytes={}",
            out.unsettled.load(Relaxed),
            out.bytes.load(Relaxed),
            out.nanos.load(Relaxed) / 1000,
            out.tool_bytes.load(Relaxed),
            out.compiler_bytes.load(Relaxed),
            out.other_bytes.load(Relaxed),
            out.large_bytes.load(Relaxed),
            OutputSnapshots::RESERVE_BYTES,
            out.declined_bytes.load(Relaxed),
        ))
    }

    #[cfg(target_os = "linux")]
    fn output_target<'a>(
        roots: &'a Roots,
        path: &Path,
        stamp: Stamp,
    ) -> Result<&'a Path, &'static str> {
        // A compiler can run inside OUT_DIR, with that directory as
        // its own working root. Its caller still needs the initial
        // digest when the compiler's observations return to the script.
        let target = roots.path(crate::roots::TARGET).ok_or("no_attempt")?;
        let rel = path.strip_prefix(target).map_err(|_| "no_attempt")?;
        if !Manifest::is_build_script_out_path(rel) {
            return Err("no_attempt");
        }
        if stamp.size > 16 << 20 {
            return Err("output_file_limit");
        }
        Ok(target)
    }

    #[cfg(target_os = "linux")]
    fn open_output(target: &Path, path: &Path) -> Option<File> {
        crate::target_cleanup::Target::open(target)
            .and_then(|root| root.open_predecessor(path))
            .ok()
    }

    /// Cargo started by a script may clear hundreds of compiler outputs.
    /// Consult the raw digest cache before stopping a process to read one.
    /// The second check after the build has a separate, matching budget.
    #[cfg(target_os = "linux")]
    pub(crate) fn capture_rewrite(
        &self,
        roots: &Roots,
        path: &Path,
        stamp: Stamp,
    ) -> Result<Digest, &'static str> {
        self.capture_rewrite_with_reserve(roots, path, stamp, false)
    }

    /// Capture a file that a script's own Cargo read before replacing. Small
    /// metadata files (fingerprints, `.rustc_info.json`) draw from a dedicated
    /// reserve first so large unread binary/archive removals cannot starve them.
    #[cfg(target_os = "linux")]
    pub(crate) fn capture_rewrite_read(
        &self,
        roots: &Roots,
        path: &Path,
        stamp: Stamp,
    ) -> Result<Digest, &'static str> {
        self.capture_rewrite_with_reserve(roots, path, stamp, true)
    }

    #[cfg(target_os = "linux")]
    fn capture_rewrite_with_reserve(
        &self,
        roots: &Roots,
        path: &Path,
        stamp: Stamp,
        prefer_read_reserve: bool,
    ) -> Result<Digest, &'static str> {
        let target = roots.path(crate::roots::TARGET).ok_or("no_attempt")?;
        path.strip_prefix(target).map_err(|_| "no_attempt")?;
        if let Some(digest) = self.stamps.get(&stamp) {
            return Ok(digest);
        }
        let size = usize::try_from(stamp.size).map_err(|_| "budget")?;
        let charge = size.max(4096);
        let reserved = if prefer_read_reserve && stamp.size <= Self::REPLACED_METADATA_FILE_LIMIT {
            reserve_snapshot(&self.cargo_reads, charge)
                .or_else(|| reserve_snapshot(&self.cargo, charge))
        } else {
            reserve_snapshot(&self.cargo, charge)
        };
        reserved.ok_or("budget")?;
        let digest = self.snapshot(stamp, || {
            crate::target_cleanup::Target::open(target)
                .and_then(|root| root.open_predecessor(path))
                .ok()
        })?;
        self.stamps.put(&stamp, digest);
        Ok(digest)
    }

    /// An existing file opened for update can stay an input. Inspect it
    /// while the tool is stopped, without following links or waiting for a
    /// pipe. Cover the initial read and the script and build checks
    /// with the same per-build budget.
    #[cfg(target_os = "linux")]
    pub(crate) fn capture_update(
        &self,
        roots: &Roots,
        path: &Path,
        stamp: Stamp,
    ) -> Option<Digest> {
        let (root, rel) = roots.split(path);
        if stamp.size > 128 * 1024
            || !stamp_at_rest(stamp)
            || (root == crate::roots::TARGET && !Manifest::is_build_script_out_path(rel))
            || !path.is_absolute()
        {
            return None;
        }
        // Sibling scripts can open the same settled index. Reopen it
        // without following links and check the exact inode and times.
        // Share only an initial read in this build. Every comparison
        // after a possible write still reads the bytes from the file.
        let share = stamp.size > UpdateBudget::PREPAID
            && crate::stamps::stamp_at_rest_by(stamp, self.started);
        let first = if share {
            self.updates.first.lock().ok()?.get(&stamp).copied()
        } else {
            None
        };
        if let Some(digest) = first {
            // Keep the bound on stopped opens even without a byte read.
            self.updates.reserve(4096, None)?;
            let meta = open_for_snapshot(path)?.metadata().ok()?;
            if !meta.is_file() || Stamp::of(&meta) != stamp {
                return None;
            }
            self.updates
                .shared
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return Some(digest);
        }
        self.updates.claim(stamp, None)?;
        let digest = hash_snapshot(&self.stamps, open_for_snapshot(path)?, stamp)?;
        if share {
            self.updates.first.lock().ok()?.insert(stamp, digest);
        }
        Some(digest)
    }

    #[cfg(target_os = "linux")]
    fn snapshot(
        &self,
        stamp: Stamp,
        open: impl FnOnce() -> Option<File>,
    ) -> Result<Digest, &'static str> {
        open()
            .and_then(|file| hash_snapshot(&self.stamps, file, stamp))
            .ok_or("open_or_stamp")
    }
}

#[cfg(target_os = "linux")]
fn open_for_snapshot(path: &Path) -> Option<File> {
    use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};
    match openat2(
        CWD,
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOATIME,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    ) {
        Ok(fd) => Some(File::from(fd)),
        Err(rustix::io::Errno::NOSYS) => crate::target_cleanup::Target::open(Path::new("/"))
            .and_then(|root| root.open_predecessor(path))
            .ok(),
        Err(_) => None,
    }
}

#[cfg(target_os = "linux")]
fn hash_snapshot(stamps: &StampCache, file: File, stamp: Stamp) -> Option<Digest> {
    let meta = file.metadata().ok()?;
    if !meta.is_file() || Stamp::of(&meta) != stamp {
        return None;
    }
    // Stream archives instead of allocating their full size on the observer.
    let mut hash = blake3::Hasher::new();
    hash.update_reader((&file).take(stamp.size.saturating_add(1)))
        .ok()?;
    if hash.count() != stamp.size || Stamp::of(&file.metadata().ok()?) != stamp {
        return None;
    }
    stamps.add_counter(crate::stamps::Counter::hashed_bytes as usize, stamp.size);
    Some(*hash.finalize().as_bytes())
}

/// The caller has reserved this read. Never accept a cached hash as
/// confirmation that a possible writer left the file alone.
#[cfg(target_os = "linux")]
pub(crate) fn after_update(stamps: &StampCache, path: &Path, stamp: Stamp) -> Option<Digest> {
    hash_snapshot(stamps, open_for_snapshot(path)?, stamp)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn after_update(_: &StampCache, _: &Path, _: Stamp) -> Option<Digest> {
    None
}

/// Both serial recording and parallel verification must use exactly the
/// same placement rules. Only the raw digest belongs to the inode stamp.
fn digest_small_placed(
    path: &Path,
    stamp: Stamp,
    roots: &Roots,
    stamps: &StampCache,
    shared: Option<&SharedStamps>,
    timing: Option<&CheckTimes>,
) -> io::Result<CheckDigest> {
    let dep = path
        .file_name()
        .is_some_and(|n| n.as_bytes().starts_with(b"dep-"));
    let key = |raw: &Digest| crate::stamps::placed_key(raw, roots, dep);
    if let Some(raw) = shared
        .and_then(|sh| sh.get(&stamp))
        .or_else(|| stamps.get(&stamp))
        && let Some(placed) = stamps.get(&key(&raw))
    {
        return Ok((placed, None, 0));
    }

    let read = timing.map(CheckTimes::reading);
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            return Ok((unreadable_digest(stamp), None, 0));
        }
        Err(e) => return Err(e),
    };
    let bytes = read_stamped_bytes(&file, stamp)?;
    let raw = *blake3::hash(&bytes).as_bytes();
    // The marks themselves are legal bytes in a binary input. An
    // include_bytes! of those literal bytes must differ from the text
    // that acquires the same marks when its paths are made portable.
    let placed = if memchr::memchr(0, &bytes).is_none() {
        match roots.mark(&bytes) {
            std::borrow::Cow::Borrowed(_) => raw,
            std::borrow::Cow::Owned(marked) => blake3::derive_key("jato placed text v1", &marked),
        }
    } else if dep && let Some(marked) = crate::roots::mark_cargo_dep(&bytes, roots) {
        blake3::derive_key("jato placed Cargo dep v1", &marked)
    } else {
        raw
    };
    drop(read);
    let writing = timing.map(CheckTimes::writing);
    stamps.put(&key(&raw), placed);
    stamps.put(&stamp, raw);
    drop(writing);
    if let Some(sh) = shared {
        sh.put(stamp, raw);
    }
    Ok((placed, Some((stamp, raw)), stamp.size))
}

/// Check the bytes after applying this build's path substitutions. No
/// stamp produced here is a raw digest or a generated-input digest.
fn holds_marked(
    output: &crate::manifest::Output,
    dest: &Path,
    stamp: Stamp,
    roots: &Roots,
    stamps: &StampCache,
) -> (Result<(), &'static str>, u64) {
    if stamp.size > TEXT_LIMIT * 4 {
        return (Err("marked_too_large"), 0);
    }
    let matches = |digest: Digest| {
        (digest == output.digest)
            .then_some(())
            .ok_or("marked_contents")
    };
    let key = crate::stamps::marked_output_key(stamp, roots, output.encoding);
    if let Some(digest) = key.and_then(|k| stamps.get(&k)) {
        return (matches(digest), 0);
    }
    let Ok(file) = File::open(dest) else {
        return (Err("marked_unreadable"), 0);
    };
    let Ok(bytes) = read_stamped_bytes(&file, stamp) else {
        return (Err("marked_unverified"), 0);
    };
    let digest = match output.encoding {
        Encoding::Text => {
            if memchr::memchr(0, &bytes).is_some() {
                return (Err("marked_format"), stamp.size);
            }
            *blake3::hash(&roots.mark(&bytes)).as_bytes()
        }
        Encoding::CargoDep => {
            let Some(marked) = crate::roots::mark_cargo_dep(&bytes, roots) else {
                return (Err("marked_format"), stamp.size);
            };
            *blake3::hash(&marked).as_bytes()
        }
        Encoding::Raw => unreachable!(),
    };
    // Another candidate, or the partial restore after this comparison,
    // can check the same file. Remember what we read even on a mismatch.
    if let Some(key) = key {
        stamps.put(&key, digest);
    }
    (matches(digest), stamp.size)
}

pub(crate) fn unreadable_digest(stamp: Stamp) -> Digest {
    let mut hash = blake3::Hasher::new_derive_key("jato file that may not be read v1");
    hash.update(&stamp.size.to_le_bytes());
    hash.update(&stamp.mtime.to_le_bytes());
    *hash.finalize().as_bytes()
}

/// Lock-free file digest lookup for parallel manifest checking. Probes the
/// shared memory-mapped `StampCache` (~30 ns) and optional in-process
/// `SharedStamps` first, and writes newly computed digests directly into
/// `stamps` so concurrent workers and other processes see them immediately.
pub fn digest_for_check(
    path: &Path,
    stamp: Stamp,
    in_target: bool,
    roots: &Roots,
    stamps: &StampCache,
    shared: Option<&SharedStamps>,
) -> io::Result<CheckDigest> {
    timed_digest_for_check(path, stamp, in_target, roots, stamps, shared, None)
}

// Time opening, reading and hashing separately from consulting and
// updating the stamp caches. A write to the mapped file can block.
#[derive(Default)]
pub struct CheckTimes {
    pub file: std::cell::Cell<Duration>,
    pub put: std::cell::Cell<Duration>,
}

impl CheckTimes {
    fn reading(&self) -> Elapsed<'_> {
        Elapsed(&self.file, std::time::Instant::now())
    }

    fn writing(&self) -> Elapsed<'_> {
        Elapsed(&self.put, std::time::Instant::now())
    }
}

struct Elapsed<'a>(&'a std::cell::Cell<Duration>, std::time::Instant);

impl Drop for Elapsed<'_> {
    fn drop(&mut self) {
        self.0.set(self.0.get() + self.1.elapsed());
    }
}

pub fn timed_digest_for_check(
    path: &Path,
    stamp: Stamp,
    in_target: bool,
    roots: &Roots,
    stamps: &StampCache,
    shared: Option<&SharedStamps>,
    timing: Option<&CheckTimes>,
) -> io::Result<CheckDigest> {
    let recall =
        |s: &Stamp| -> Option<Digest> { shared.and_then(|sh| sh.get(s)).or_else(|| stamps.get(s)) };
    let save = |s: Stamp, d: Digest| {
        if let Some(sh) = shared {
            sh.put(s, d);
        }
        let _writing = timing.map(CheckTimes::writing);
        stamps.put(&s, d);
    };
    if in_target {
        if path.extension() == Some(std::ffi::OsStr::new("rlib")) && stamp.dev & RLIB_STAMP_BIT == 0
        {
            let tagged = Stamp {
                dev: stamp.dev | RLIB_STAMP_BIT,
                ..stamp
            };
            if let Some(digest) = recall(&tagged) {
                return Ok((digest, None, 0));
            }
            if let Some(raw_digest) = recall(&stamp)
                && let Some(rlib_digest) = stamps.get(&crate::stamps::rlib_by_raw_key(&raw_digest))
            {
                save(tagged, rlib_digest);
                return Ok((rlib_digest, Some((tagged, rlib_digest)), 0));
            }
            let rlib = {
                let _read = timing.map(CheckTimes::reading);
                scan::digest_rlib(path)?
            };
            if let Some((digest, read)) = rlib {
                if !stamp.same_contents(&read) {
                    return Err(io::Error::other("file changed while it was read"));
                }
                let learned = Stamp {
                    dev: read.dev | RLIB_STAMP_BIT,
                    ..read
                };
                save(learned, digest);
                if let Some(raw_digest) = recall(&read).or_else(|| recall(&stamp)) {
                    let _writing = timing.map(CheckTimes::writing);
                    stamps.put(&crate::stamps::rlib_by_raw_key(&raw_digest), digest);
                }
                return Ok((digest, Some((learned, digest)), stamp.size));
            }
        }
        if stamp.size <= TEXT_LIMIT {
            return digest_small_placed(path, stamp, roots, stamps, shared, timing);
        }
    }
    if let Some(digest) = recall(&stamp) {
        return Ok((digest, None, 0));
    }
    let result = {
        let _read = timing.map(CheckTimes::reading);
        scan::digest_file(path, &[])
    };
    match result {
        Ok((digest, read, _)) => {
            if !stamp.same_contents(&read) {
                return Err(io::Error::other("file changed while it was read"));
            }
            save(read, digest);
            Ok((digest, Some((read, digest)), stamp.size))
        }
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            Ok((unreadable_digest(stamp), None, 0))
        }
        Err(e) => Err(e),
    }
}

impl Store {
    // ---- lookups ----------------------------------------------------------

    /// Short-lived MVCC reads in `libmdbx` are wait-free (~200 ns) and must
    /// never be held across long filesystem I/O so retired pages can be
    /// reclaimed immediately. These boundaries are therefore no-ops.
    fn entry_still_present(&self, key: &Digest) -> bool {
        self.env
            .begin_ro()
            .ok()
            .and_then(|ro| ro.exists(self.tables.entries, key).ok())
            .unwrap_or(true)
    }

    pub fn begin_read(&self) {}

    pub fn end_read(&self) {}

    pub fn read<T>(&mut self, f: impl FnOnce(&mut Store) -> Result<T>) -> Result<T> {
        f(self)
    }

    /// A hint can rule out a complete restore. It cannot authorize one.
    /// The exact entry key identifies the verified manifest, and losing
    /// the stamp just means reading that manifest in the normal way.
    fn remember_build_location(&self, key: &Digest, record: &Manifest) {
        if !record.pins.is_empty() && record.is_build_manifest() {
            let (root, path) = &record.pins[0];
            let mut hint = *blake3::hash(path.as_os_str().as_bytes()).as_bytes();
            hint[0] = *root;
            self.stamps
                .put(&crate::stamps::build_location_key(key), hint);
        }
    }

    /// Compare the first recorded pin, if available. A match only
    /// prioritizes a candidate. The manifest verifies every pin.
    pub(crate) fn pin_matches(&self, key: &Digest, roots: &Roots) -> Option<bool> {
        let hint = self.stamps.get(&crate::stamps::build_location_key(key))?;
        let path = roots.path(hint[0])?;
        Some(blake3::hash(path.as_os_str().as_bytes()).as_bytes()[1..] == hint[1..])
    }

    pub fn built_elsewhere(&self, key: &Digest, roots: &Roots) -> bool {
        self.pin_matches(key, roots) == Some(false)
    }

    /// Whether the record this store published last is one the cache had
    /// held and given up, asked for once.
    pub fn take_given_up(&mut self) -> Option<crate::retain::Regret> {
        self.given_up.take()
    }

    /// Earlier results for a command line, most recently used first, reading
    /// at most as many candidates as this command line keeps.
    pub fn candidates(&self, recipe: &Digest) -> Result<Vec<Candidate>> {
        let ro = self.env.begin_ro()?;
        let mut seek = [0u8; 48];
        seek[0..32].copy_from_slice(recipe);
        let mut cur = ro.cursor(self.tables.entries_by_recipe)?;
        let mut out = Vec::new();
        let mut item = cur.set_range(&seek)?;
        let mut cap = None;
        while let Some((k, v)) = item {
            if k.len() != 48 || &k[0..32] != recipe {
                break;
            }
            let limit = match cap {
                Some(limit) => limit,
                None => {
                    let computed = crate::retain::candidate_cap(
                        &ro,
                        &self.tables,
                        recipe,
                        VARIANTS,
                        MIN_VARIANTS,
                        MAX_VARIANTS,
                        now(),
                    )?;
                    cap = Some(computed);
                    computed
                }
            };
            if out.len() >= limit {
                break;
            }
            if v.len() == 40 {
                let key: Digest = v[0..32].try_into().unwrap();
                let used = i64::from_le_bytes(v[32..40].try_into().unwrap());
                let id = u64::from_be_bytes(k[40..48].try_into().unwrap());
                out.push(Candidate { key, used, id });
            }
            item = cur.next()?;
        }
        Ok(out)
    }

    /// Whether a ghost is still remembered for `recipe`, for an empty lookup
    /// to say that the cache held a result of this command line until recently.
    pub fn recipe_ghost(&self, recipe: &Digest) -> Option<crate::retain::RecipeGhost> {
        if !crate::retain::enabled() {
            return None;
        }
        let ro = self.env.begin_ro().ok()?;
        crate::retain::recipe_ghost(&ro, &self.tables, recipe, now()).ok()?
    }

    /// A candidate's record as it is stored, if it is still kept.
    pub fn record(&self, candidate: &Candidate) -> Option<Vec<u8>> {
        let ro = self.env.begin_ro().ok()?;
        ro.get(self.tables.entry_manifest, &candidate.key)
            .ok()?
            .map(<[u8]>::to_vec)
            .or_else(|| Some(self.kept_build(&candidate.key)?.record.clone()))
    }

    /// A candidate's stored detail payload (exit status + captured stdout/stderr)
    /// and recorded cost in milliseconds, read lock-free via MVCC without
    /// restoring any files.
    pub fn detail(&self, candidate: &Candidate) -> Option<(Vec<u8>, u64)> {
        self.indexed_detail(&candidate.key).ok()?.or_else(|| {
            let kept = self.kept_build(&candidate.key)?;
            Some((kept.detail.clone(), kept.cost_ms))
        })
    }

    fn indexed_detail(&self, key: &Digest) -> Result<Option<(Vec<u8>, u64)>> {
        let ro = self.env.begin_ro()?;
        Ok(
            match (
                ro.get(self.tables.entry_detail, key)?,
                ro.get(self.tables.entries, key)?
                    .and_then(index::EntryRow::decode),
            ) {
                (Some(detail), Some(row)) => Some((detail.to_vec(), row.cost_ms.max(0) as u64)),
                _ => None,
            },
        )
    }

    /// Whether what is recorded is for other machines as well.
    pub fn gives_to_others(&self) -> bool {
        self.remote.as_ref().is_some_and(|remote| !remote.readonly)
    }

    /// Use what this target directory keeps of the builds made in it, for
    /// those the cache has given up.
    pub fn look_in(&self, roots: &Roots) {
        self.kept.look_in(roots);
    }

    /// Asked for only where the index has no such record.
    fn kept_build(&self, key: &Digest) -> Option<Arc<crate::kept::Kept>> {
        self.kept
            .get(&self.dir, key, || self.count_now("kept_record_used", 1))
    }

    /// The record with this key of a build made in this target directory,
    /// from the cache or from the target directory itself.
    pub fn entry_here(&self, key: &Digest) -> Result<Option<Candidate>> {
        if let Some(entry) = self.entry(key)? {
            return Ok(Some(entry));
        }
        Ok(self.kept_build(key).map(|_| Candidate {
            key: *key,
            used: now(),
            id: KEPT_HERE,
        }))
    }

    /// Keep a build just recorded in the target directory that has its
    /// files. Whether it is there now.
    pub(crate) fn keep_new(
        &self,
        record: &Manifest,
        encoded: &Encoded,
        detail: &[u8],
        cost_ms: u64,
        secondary: RecordIndex<'_>,
    ) -> bool {
        if !crate::kept::enabled() {
            return false;
        }
        self.remember_build_location(&encoded.key, record);
        let (selection, launch) = beside_build(&encoded.key, record, secondary);
        let kept = crate::kept::Kept {
            cost_ms,
            record: encoded.record.to_vec(),
            detail: detail.to_vec(),
            launch,
            selection,
        };
        self.kept.put(&self.dir, &encoded.key, kept)
    }

    /// Keep what the index holds of a build in the target directory that
    /// has its files, where it is not kept there yet.
    pub fn keep_here(&self, key: &Digest) {
        if !crate::kept::enabled() || self.kept.has(key) {
            return;
        }
        let read = || {
            let ro = self.env.begin_ro().ok()?;
            let record = ro.get(self.tables.entry_manifest, key).ok()??.to_vec();
            let launch = ro
                .get(self.tables.check_plans, &crate::direct_exec::exec_key(key))
                .ok()?
                .map(<[u8]>::to_vec);
            let selection = [index::AUX_KIND_TEST_FILES, index::AUX_KIND_TEST_MARKERS]
                .into_iter()
                .find_map(|kind| {
                    let (_, payload) = index::aux_get(&ro, &self.tables, kind, key)?;
                    Some((kind, payload))
                });
            drop(ro);
            let (detail, cost_ms) = self.indexed_detail(key).ok()??;
            Some(crate::kept::Kept {
                cost_ms,
                record,
                detail,
                launch,
                selection,
            })
        };
        if let Some(kept) = read() {
            self.kept.put(&self.dir, key, kept);
        }
    }

    /// How long ago `key` was last noted, in seconds, and note it now.
    pub fn since_noted(&mut self, key: &Digest) -> Option<u64> {
        let since = self.seconds_since_note(key);
        self.note_now(key);
        since
    }

    pub fn seconds_since_note(&self, key: &Digest) -> Option<u64> {
        let ro = self.env.begin_ro().ok()?;
        let bytes = ro.get(self.tables.ran, key).ok()??;
        if bytes.len() != 8 {
            return None;
        }
        let at = i64::from_le_bytes(bytes.try_into().ok()?);
        Some((now() - at).max(0) as u64 / 1_000_000)
    }

    pub fn last_reason(&self, recipe: &Digest) -> Option<(u64, String)> {
        let (age, reason) = self.reason_age(recipe)?;
        Some((age.max(0) as u64 / 1_000_000, reason))
    }

    /// An empty local lookup is evidence of demand for the command,
    /// not proof that its old observations would still hold. In particular
    /// temporary names chosen by rustc can change on every compilation.
    pub fn miss_reason(&self, recipe: &Digest, producer: &str) -> Option<String> {
        let (age, reason) = self.reason_age(recipe)?;
        if (0..=3_600_000_000).contains(&age) && reason == index::CAPACITY_REASON {
            self.stamps.note_recipe_miss(producer);
        }
        Some(reason)
    }

    fn reason_age(&self, recipe: &Digest) -> Option<(i64, String)> {
        let ro = self.env.begin_ro().ok()?;
        let val = ro
            .get(self.tables.reasons, &index::reason_bucket_key(recipe))
            .ok()??;
        if val.len() < 40 || &val[0..32] != recipe {
            return None;
        }
        let at = i64::from_le_bytes(val[32..40].try_into().ok()?);
        let reason = std::str::from_utf8(&val[40..]).ok()?.to_owned();
        Some((now().saturating_sub(at), reason))
    }

    /// The current command has its own report. A cache-wide history hint
    /// must never queue behind more builds while this one holds the target.
    /// Dropping it also avoids a delayed note overwriting a newer one.
    fn explanation_writer(&self, operation: &'static str) -> Result<Option<WriteGuard<'_>>> {
        let writer = WriteGuard::try_begin(&self.env, &self.dir, operation)?;
        if writer.is_none() {
            self.stamps
                .add_counter(crate::stamps::Counter::index_reason_busy as usize, 1);
        }
        Ok(writer)
    }

    /// Hundreds of C probes from one build can each encounter a reason
    /// not to store their result. Keep the explanation in the command log
    /// and amortize the cache-wide hint. Test backoff and whole-build notes
    /// remain immediate.
    pub fn remember_unit_reason(&mut self, recipe: &Digest, why: &str) {
        let Some(batch) = &mut self.unit_reasons else {
            return self.remember_reason(recipe, why);
        };
        batch.push(UnitReason {
            recipe: *recipe,
            at: now(),
            why: crate::why::bounded(why, 512).to_owned(),
        });
        if batch.len() == MAX_UNIT_REASONS {
            // Only the optional explanations are full. Never wait to
            // flush unrelated run markers here.
            let committed = (|| -> Result<bool> {
                let Some(mut wg) = WriteGuard::try_begin(&self.env, &self.dir, "reason")? else {
                    return Ok(false);
                };
                self.write_unit_reasons(&mut wg.tx)?;
                wg.commit_synced(&self.env, &self.stamps)?;
                Ok(true)
            })();
            self.finish_unit_reasons(committed.unwrap_or(false));
        }
    }

    fn unit_reason_count(&self) -> usize {
        self.unit_reasons.as_ref().map_or(0, Vec::len)
    }

    fn write_unit_reasons(&self, tx: &mut crate::mdbx::RwTxn<'_>) -> Result<()> {
        if let Some(batch) = &self.unit_reasons {
            for reason in batch {
                index::put_pending_reason(
                    tx,
                    &self.tables,
                    &reason.recipe,
                    reason.at,
                    &reason.why,
                )?;
            }
        }
        Ok(())
    }

    fn finish_unit_reasons(&mut self, committed: bool) {
        if let Some(batch) = &mut self.unit_reasons
            && !batch.is_empty()
        {
            let counter = if committed {
                crate::stamps::Counter::index_reason_batched
            } else {
                crate::stamps::Counter::index_reason_busy
            };
            self.stamps
                .add_counter(counter as usize, batch.len() as u64);
            batch.clear();
        }
    }

    pub fn remember_reason(&self, recipe: &Digest, why: &str) {
        self.remember_reason_with_note(recipe, why, None);
    }

    /// Keep the recipe's explanation and the last unrecorded build in
    /// the same order even when other builds are committing concurrently.
    pub fn remember_reason_with_note(&self, recipe: &Digest, why: &str, unrecorded: Option<&str>) {
        let _ = (|| -> Result<()> {
            let Some(mut wg) = self.explanation_writer("reason")? else {
                return Ok(());
            };
            index::put_reason(&mut wg.tx, &self.tables, recipe, now(), why)?;
            if let Some(reason) = unrecorded {
                self.write_note(&mut wg.tx, b"unrecorded", Some(reason))?;
            }
            wg.commit_synced(&self.env, &self.stamps)
        })();
    }

    pub fn note_now(&mut self, key: &Digest) {
        self.noted.push(*key);
    }

    /// Changes monotonically whenever any process commits to the index.
    pub fn data_version(&self) -> u64 {
        self.env.recent_txnid()
    }

    /// The restore started with no target. Another process may have
    /// created one while we verified or staged the objects. Check it as
    /// an occupied target before creating any output or replacing a link.
    fn lock_new_target(
        &mut self,
        manifest: &Manifest,
        roots: &Roots,
        profiles: &crate::target_lock::Profiles,
        leave: Option<&[bool]>,
    ) -> Result<Option<crate::target_lock::CargoLocks>> {
        let Some(target) = roots.path(crate::roots::TARGET) else {
            return Ok(None);
        };
        match fs::symlink_metadata(target) {
            Ok(meta) if meta.is_dir() => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            _ => return Ok(None),
        }
        let locks = profiles.lock(target)?;
        if !manifest.target_outputs_avoid_symlinks(target)
            || !manifest.removals_hold(roots)
            || manifest.check_target(roots, self, leave, false).is_err()
        {
            return Ok(None);
        }
        Ok(Some(locks))
    }

    /// Write a result's files where they belong here and return what the
    /// command printed. None if an object is gone or damaged, or the result
    /// names a root this command lacks; nothing is left behind in that case
    /// and `damaged` says whether the result should be forgotten.
    ///
    /// With `tree`, files that already hold the right bytes are left alone,
    /// the others are written on several threads, and if any were written
    /// all are given one modification time, so that Cargo finds none of
    /// them newer than another.
    ///
    /// Leave out the marked outputs and remove the stale compiler files so
    /// Cargo rebuilds the selected units.
    /// Executables Cargo previously published for another selection stay live.
    pub fn restore(
        &mut self,
        candidate: &Candidate,
        manifest: &mut Manifest,
        roots: &Roots,
        how: Placing<'_>,
        damaged: &mut bool,
    ) -> Result<Option<Restored>> {
        let mut failure = RestoreFailure::default();
        let result = self.restore_with_failure(candidate, manifest, roots, how, &mut failure, None);
        *damaged |= failure.damaged;
        result
    }

    pub(crate) fn restore_with_failure(
        &mut self,
        candidate: &Candidate,
        manifest: &mut Manifest,
        roots: &Roots,
        how: Placing<'_>,
        failure: &mut RestoreFailure,
        omit_missing: Option<crate::command::BorrowedOmissions<'_>>,
    ) -> Result<Option<Restored>> {
        let _no_leftover_goes = crate::leftovers::putting_back();
        let damaged = &mut failure.damaged;
        failure.before_staging = true;
        let Placing {
            tree,
            build_tail,
            mut leave,
            time,
        } = how;
        let begun = std::time::Instant::now();
        // Report the first failed placement check even when no file
        // was written. The decision log only gets fixed labels, never the
        // path or value. The full log names the file.
        let partial = tree && leave.is_some();
        let decline = |reason: &'static str, mismatch: Option<(String, PathBuf)>| {
            if partial {
                let mut line = format!("partial restore skipped reason={reason}");
                let mut at = None;
                if let Some((input, path)) = mismatch {
                    line.push(' ');
                    line.push_str(&input);
                    at = Some(path);
                }
                crate::command::log(
                    "cargo",
                    match &at {
                        Some(path) => format!("{line} path={}", path.display()),
                        None => line.clone(),
                    },
                );
                crate::why::build_event("cargo", &line);
            }
            Ok(None)
        };
        let mut dests = Vec::with_capacity(manifest.outputs.len());
        for output in &manifest.outputs {
            match roots.join(output.root, &output.path) {
                Some(dest) => dests.push(dest),
                None => return decline("output_root", None),
            }
        }
        let most = std::thread::available_parallelism().map_or(8, |n| n.get());
        let target_root = roots.path(crate::roots::TARGET);
        let target_missing = tree
            && target_root.is_some_and(
                |t| matches!(fs::symlink_metadata(t), Err(e) if e.kind()==io::ErrorKind::NotFound),
            );
        if let Some(target) = target_root
            && let Err(rel) = crate::target_cleanup::check_parents(
                (!target_missing).then_some(target),
                manifest
                    .outputs
                    .iter()
                    .filter(|out| out.root == crate::roots::TARGET)
                    .map(|out| out.path.as_path()),
            )
        {
            crate::command::log(
                "restore",
                format_args!(
                    "leaving {} to Cargo because its output directory changed",
                    target.join(rel).display()
                ),
            );
            return decline("output_directory", None);
        }
        let profiles = tree.then(|| {
            let profiles = crate::target_lock::Profiles::manifest(manifest);
            match &leave {
                Some(leave) => profiles.filled_by(manifest, |i| leave[i]),
                None => profiles,
            }
        });
        let mut cargo_locks = crate::target_lock::CargoLocks::default();
        if !target_missing && let (Some(profiles), Some(target)) = (&profiles, target_root) {
            cargo_locks = profiles.lock(target)?;
            if let Err(mismatch) = manifest.check_target(roots, self, leave.as_deref(), false) {
                return decline("target_input", Some(manifest.names_mismatch(&mismatch)));
            }
        }
        if !manifest.removals_hold(roots) {
            return decline("removed_name", None);
        }
        let live_tests = match (leave.as_deref_mut(), target_root) {
            (Some(omit), Some(target)) if !target_missing => {
                crate::command::keep_live_tests(manifest, target, omit)
            }
            _ => HashSet::new(),
        };
        let left = |i: usize| leave.as_ref().is_some_and(|omit| omit[i]);
        let mut todo: Vec<usize> = if !tree {
            (0..dests.len()).filter(|&i| !left(i)).collect()
        } else if target_missing {
            let mut todo = Vec::with_capacity(dests.len());
            for (i, (output, dest)) in manifest.outputs.iter().zip(&dests).enumerate() {
                if left(i) {
                    continue;
                }
                if output.root == crate::roots::TARGET || !self.holds(output, dest, roots) {
                    todo.push(i);
                }
            }
            todo
        } else if dests.len() >= 128 {
            // Single-pass parallel `holds` check for existing targets using
            // lock-free mmap `StampCache` lookups (~30 ns/file, zero DB locks).
            let threads = most.clamp(2, 16);
            let each = dests.len().div_ceil(threads);
            let dests_ref = &dests;
            let outputs = &manifest.outputs;
            let stamps = &self.stamps;
            let local_shared = SharedStamps::new();
            let shared = self.shared.as_deref().unwrap_or(&local_shared);
            let lanes: Vec<(Vec<usize>, u64)> = std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(threads);
                for chunk_start in (0..dests_ref.len()).step_by(each) {
                    let chunk_end = (chunk_start + each).min(dests_ref.len());
                    handles.push(scope.spawn(move || {
                        let mut todo_local = Vec::new();
                        let mut hashed = 0u64;
                        for i in chunk_start..chunk_end {
                            if left(i) {
                                continue;
                            }
                            let (result, bytes) = holds_readonly(
                                &outputs[i],
                                &dests_ref[i],
                                None,
                                roots,
                                stamps,
                                Some(shared),
                            );
                            hashed += bytes;
                            if result.is_err() {
                                todo_local.push(i);
                            }
                        }
                        (todo_local, hashed)
                    }));
                }
                crate::parallel::join_all(handles)
            })
            .context("an output verification worker failed")?;
            let mut todo = Vec::new();
            let mut hashed_bytes = 0u64;
            for (t, h) in lanes {
                todo.extend(t);
                hashed_bytes += h;
            }
            if hashed_bytes > 0 {
                self.count("hashed_bytes", hashed_bytes);
            }
            todo
        } else {
            let mut todo = Vec::with_capacity(dests.len());
            for (i, (output, dest)) in manifest.outputs.iter().zip(&dests).enumerate() {
                if !left(i) && !self.holds(output, dest, roots) {
                    todo.push(i);
                }
            }
            todo
        };
        // A symlink cannot have passed the regular file check above.
        // Keep a newly installed link intact even if its referent is gone.
        if !target_missing
            && todo
                .iter()
                .copied()
                .chain((0..dests.len()).filter(|&i| left(i)))
                .any(|i| manifest.outputs[i].root == crate::roots::TARGET && dests[i].is_symlink())
        {
            return decline("output_symlink", None);
        }
        // No second walk over the tree. Recheck target inputs against
        // the new omissions before removing or staging a single file.
        if let Some(omit) = omit_missing
            && !target_missing
            && (1..=16).contains(&todo.len())
            && let Some(skip) = leave.as_deref_mut()
            && todo.iter().all(|&i| {
                manifest.outputs[i].root == crate::roots::TARGET
                    && matches!(dests[i].symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound)
            })
            && omit.apply(manifest, self, roots, &todo, skip)
        {
            if let Err(mismatch) = manifest.check_target(roots, self, Some(skip), false) {
                return decline("target_input", Some(manifest.names_mismatch(&mismatch)));
            }
            debug_assert!(todo.iter().all(|&i| skip[i]));
            let line = format!("unused files already missing count={}", todo.len());
            crate::command::log("cargo", &line);
            crate::why::build_event("cargo", &line);
            todo.clear();
        }
        let left = |i: usize| leave.as_ref().is_some_and(|omit| omit[i]);
        // A build can rest on what another command made in its target
        // directory under another umask. There those files are as Cargo
        // leaves them. Anywhere else a compiler would give them the modes
        // of this mask.
        let mask = crate::command::umask();
        if tree && todo.iter().any(|&i| !manifest.outputs[i].fits_umask(mask)) {
            if manifest.unparsed_build_tail {
                let Some(tail) = build_tail else {
                    return decline("missing_tail", None);
                };
                if manifest.decode_tail(tail).is_err() {
                    *damaged = true;
                    return decline("invalid_tail", None);
                }
            }
            let todo: HashSet<usize> = todo.iter().copied().collect();
            let odd = (manifest.parts.iter().flat_map(|part| &part.outputs))
                .map(|&at| at as usize)
                .find(|at| todo.contains(at) && !manifest.outputs[*at].fits_umask(mask));
            if let Some(at) = odd {
                let why = format!(
                    "not putting back what was made under another umask, {} first",
                    dests[at].display()
                );
                crate::command::log("cargo", &why);
                crate::why::event("cargo", &why);
                return decline("another_umask", None);
            }
        }
        // Consult ownership before unlinking a stale compiler output's Cargo
        // copy or replacing a live program with another selection's version.
        // Exact hits in fresh and already matching targets need only the core.
        let replaces_program = |&i: &usize| {
            let output = &manifest.outputs[i];
            output.root == crate::roots::TARGET
                && output.mode & 0o111 != 0
                && dests[i].symlink_metadata().is_ok()
        };
        let inspect_programs =
            tree && !target_missing && (leave.is_some() || todo.iter().any(replaces_program));
        let mut preserved_programs = if inspect_programs {
            if manifest.unparsed_build_tail {
                let Some(tail) = build_tail else {
                    return decline("missing_tail", None);
                };
                if manifest.decode_tail(tail).is_err() {
                    *damaged = true;
                    return decline("invalid_tail", None);
                }
            }
            manifest.existing_borrowed_programs(roots, false)
        } else {
            HashSet::new()
        };
        if let Some(&i) = todo.iter().find(|i| preserved_programs.contains(i)) {
            let why = format!(
                "keeping an existing executable from another build at {}",
                dests[i].display()
            );
            crate::command::log("cargo", &why);
            crate::why::event("cargo", &why);
            return decline("borrowed_program", None);
        }
        preserved_programs.extend(live_tests);
        let script_inputs = leave
            .as_deref()
            .map(|left| manifest.script_rerun_inputs(left))
            .unwrap_or_default();
        // Find every object before writing anything. Use only the name
        // the writer committed, regardless of this reader's storage policy.
        let Some(packed) =
            self.packed_objects(todo.iter().map(|&i| &manifest.outputs[i].digest))?
        else {
            *damaged |= self.entry_still_present(&candidate.key);
            return decline("object_index", None);
        };
        let find_obj =
            |dir: &Path, digest: &Digest, packed: bool| -> io::Result<Option<(PathBuf, bool)>> {
                let path = object_path(dir, digest, packed);
                match fs::symlink_metadata(&path) {
                    Ok(meta) => Ok(meta.is_file().then_some((path, packed))),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                    Err(e) => Err(e),
                }
            };
        let mut sources: Vec<Work<'_>> = Vec::with_capacity(todo.len());
        if tree && todo.len() >= 256 {
            // Remember the slot of each output once. Fill distinct slots
            // in place and move each path out on its last use. In a large
            // build most objects occur just once.
            struct Object<'a> {
                digest: &'a Digest,
                packed: bool,
                last: usize,
                found: Option<(PathBuf, bool)>,
            }
            let mut unique = Vec::with_capacity(todo.len());
            let mut slots = Vec::with_capacity(todo.len());
            {
                let mut seen = HashMap::with_capacity(todo.len());
                for (&i, &packed) in todo.iter().zip(&packed) {
                    let out = &manifest.outputs[i];
                    let slot = *seen.entry(&out.digest).or_insert_with(|| {
                        let slot = unique.len();
                        unique.push(Object {
                            digest: &out.digest,
                            packed,
                            last: i,
                            found: None,
                        });
                        slot
                    });
                    unique[slot].last = i;
                    slots.push(slot);
                }
            }
            let dir = &self.dir;
            let threads = most.clamp(2, 24).min(unique.len());
            let each = unique.len().div_ceil(threads);
            let complete = std::thread::scope(|scope| -> io::Result<bool> {
                let handles: Vec<_> = unique
                    .chunks_mut(each)
                    .map(|chunk| {
                        scope.spawn(move || -> io::Result<bool> {
                            for object in chunk {
                                object.found = find_obj(dir, object.digest, object.packed)?;
                                if object.found.is_none() {
                                    return Ok(false);
                                }
                            }
                            Ok(true)
                        })
                    })
                    .collect();
                let mut complete = true;
                for handle in handles {
                    complete &= handle
                        .join()
                        .map_err(|_| io::Error::other("object lookup failed"))??;
                }
                Ok(complete)
            })?;
            if !complete {
                if self.entry_still_present(&candidate.key) {
                    *damaged = true;
                }
                return decline("object_file", None);
            }
            for (&i, slot) in todo.iter().zip(slots) {
                let out = &manifest.outputs[i];
                let object = &mut unique[slot];
                let (source, packed) = if object.last == i {
                    object.found.take()
                } else {
                    object.found.clone()
                }
                .expect("every object located before placement");
                sources.push(Work {
                    at: i,
                    output: out,
                    dest: &dests[i],
                    direct: None,
                    source,
                    packed,
                });
            }
        } else {
            for (&i, packed) in todo.iter().zip(packed) {
                let out = &manifest.outputs[i];
                match find_obj(&self.dir, &out.digest, packed)? {
                    Some((source, packed)) => sources.push(Work {
                        at: i,
                        output: out,
                        dest: &dests[i],
                        direct: None,
                        source,
                        packed,
                    }),
                    None => {
                        if self.entry_still_present(&candidate.key) {
                            *damaged = true;
                        }
                        return decline("object_file", None);
                    }
                }
            }
        }
        let detail = match self.indexed_detail(&candidate.key)? {
            None => self.detail(candidate),
            found => found,
        };
        let Some((detail, cost_ms)) = detail else {
            return decline("entry_gone", None);
        };
        if blake3::hash(&detail).as_bytes() != &manifest.detail {
            *damaged = true;
            return decline("detail_digest", None);
        }
        // After this point a failed attempt can leave new directories or
        // affect file stamps. Never select a second partial restore then.
        failure.before_staging = false;
        // For the test of a source edited while a build is put back:
        // say that the sources have been looked at, and wait to be told
        // to go on.
        if tree && let Some(hold) = env::var_os("JATO_TEST_HOLD") {
            let hold = PathBuf::from(hold);
            let _ = fs::write(hold.with_extension("waiting"), "");
            for _ in 0..4000 {
                if hold.exists() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        // Deduplicate identical large raw outputs inside TARGET (such as
        // Cargo's hardlinked `deps/<bin>-<hash>` and `<bin>` pairs) so each
        // binary is decompressed, verified, and written once and hardlinked
        // to its duplicate destination paths — cutting restore I/O and target
        // disk footprint roughly in half.
        let bytes: u64 = sources.iter().map(|w| w.output.size).sum();
        let mut hardlinks: Vec<(usize, Work<'_>)> = Vec::new();
        if tree {
            let mut primary: HashMap<(Digest, u32), usize> = HashMap::new();
            let mut unique: Vec<Work<'_>> = Vec::with_capacity(sources.len());
            for work in sources {
                if work.output.root == crate::roots::TARGET
                    && !work.output.needs_single_link()
                    && !work.output.has_state_link()
                    && work.output.encoding == Encoding::Raw
                    && work.output.size >= 64 * 1024
                {
                    let key = (work.output.digest, work.output.mode & 0o777);
                    if let Some(&prim_at) = primary.get(&key) {
                        hardlinks.push((prim_at, work));
                        continue;
                    }
                    primary.insert(key, work.at);
                }
                unique.push(work);
            }
            sources = unique;
        }
        // Every file of a whole build gets one time, as if the build had
        // just ended before anyone looked at its sources: no source is
        // newer, and one edited from then on will be.
        let time = if tree { time } else { None };
        // When restoring into a brand-new target directory that does not yet
        // exist, write all TARGET outputs directly into a sibling staging
        // directory and atomically rename the whole directory into place once
        // every file has been verified. This replaces thousands of per-file
        // renames and post-rename `stat` calls with one `rename(2)` and
        // in-place `fstat(2)` on each open file descriptor.
        let staging_target: Option<PathBuf> = if target_missing
            && time.is_some()
            && let Some(target) = target_root
            && sources
                .iter()
                .any(|w| w.output.root == crate::roots::TARGET)
            && let (Some(parent), Some(base)) = (target.parent(), target.file_name())
        {
            static DIR_SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let serial = DIR_SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let mut name = base.to_owned();
            name.push(format!(".jato-{}-{serial}", std::process::id()));
            let staging_dir = parent.join(name);
            let created = fs::create_dir_all(parent).and_then(|()| {
                if crate::managed::active() {
                    // Its checkout already has a tree for all generations.
                    fs::create_dir(&staging_dir)
                } else {
                    crate::own_tree::create_dir(&staging_dir).map(|_| ())
                }
            });
            created.ok().map(|_| staging_dir)
        } else {
            None
        };
        if target_missing && let Some(profiles) = &profiles {
            cargo_locks = if let Some(stage) = &staging_target {
                match profiles.lock(stage) {
                    Ok(locks) => locks,
                    Err(e) => {
                        let _ = fs::remove_dir_all(stage);
                        return Err(e.into());
                    }
                }
            } else {
                let Some(locks) =
                    self.lock_new_target(manifest, roots, profiles, leave.as_deref())?
                else {
                    return decline("target_changed", None);
                };
                locks
            };
        }
        if let Some(staging_dir) = &staging_target {
            for work in &mut sources {
                if work.output.root == crate::roots::TARGET {
                    work.direct = Some(staging_dir.join(&work.output.path));
                }
            }
            for (_, work) in &mut hardlinks {
                work.direct = Some(staging_dir.join(&work.output.path));
            }
        }
        // Pre-create all unique parent directories in sorted order on one
        // thread: on ext4, concurrent `mkdir` calls into shared parents like
        // `debug/.fingerprint/` contend on the parent inode's `i_rwsem` and
        // run ~3x slower than sequential sorted creation.
        if sources.len() + hardlinks.len() >= 16 {
            let mut parents: Vec<&Path> = sources
                .iter()
                .chain(hardlinks.iter().map(|(_, w)| w))
                .filter_map(|work| {
                    work.direct
                        .as_deref()
                        .unwrap_or(work.dest.as_path())
                        .parent()
                })
                .collect();
            parents.sort_unstable();
            parents.dedup();
            for dir in parents {
                let _ = fs::create_dir_all(dir);
            }
        }
        let objects = Arc::clone(&self.objects);
        let how = How {
            rejected: Mutex::default(),
            objects: &objects,
            verify: self.verify,
            clone: self.clone,
            roots,
            time,
            umask: crate::command::umask(),
        };
        let write_bytes: u64 = sources.iter().map(|w| w.output.size).sum();
        let fd_cap = fd_thread_cap();
        let threads = if sources.len() <= 1 {
            1
        } else if tree {
            let max_thr = if write_bytes >= 64 << 20 { 32 } else { 24 };
            let want = if write_bytes >= 4 << 20 {
                sources.len()
            } else {
                sources.len() / 16 + 1
            };
            most.clamp(1, max_thr).min(want).min(fd_cap)
        } else if write_bytes >= 4 << 20 {
            most.clamp(1, 4).min(sources.len()).min(fd_cap)
        } else {
            1
        };
        let looked = begun.elapsed();
        // The largest first, each thread taking the next when it is done
        // with one: a build has a few files of hundreds of megabytes and
        // thousands of a few kilobytes.
        sources.sort_by_key(|work| std::cmp::Reverse(work.output.size));
        let queue = std::sync::Mutex::new(sources.into_iter());
        // A thread's staged files, direct stamps, and how it went.
        type Lane = (
            Vec<(PathBuf, usize)>,
            Vec<(usize, Stamp)>,
            Result<Option<bool>>,
        );
        fn run(
            queue: &std::sync::Mutex<std::vec::IntoIter<Work<'_>>>,
            failed: &std::sync::atomic::AtomicBool,
            how: &How<'_>,
        ) -> Lane {
            use std::sync::atomic::Ordering;
            let mut staged = Vec::new();
            let mut direct_stamps = Vec::new();
            let mut scratch = match RestoreScratch::new() {
                Ok(s) => s,
                Err(e) => {
                    failed.store(true, Ordering::Relaxed);
                    return (staged, direct_stamps, Err(e.into()));
                }
            };
            loop {
                if failed.load(Ordering::Relaxed) {
                    return (staged, direct_stamps, Ok(Some(true)));
                }
                let next = queue.lock().unwrap_or_else(|e| e.into_inner()).next();
                let Some(work) = next else {
                    return (staged, direct_stamps, Ok(Some(true)));
                };
                let at = work.at;
                let (staging, stamp, placed) = place(work, how, &mut scratch);
                staged.extend(staging.map(|s| (s, at)));
                if let Some(stamp) = stamp {
                    direct_stamps.push((at, stamp));
                }
                if !matches!(placed, Ok(Some(true))) {
                    failed.store(true, Ordering::Relaxed);
                    return (staged, direct_stamps, placed);
                }
            }
        }
        let failed = std::sync::atomic::AtomicBool::new(false);
        let results: Vec<Lane> = if threads == 1 {
            vec![run(&queue, &failed, &how)]
        } else {
            std::thread::scope(|scope| {
                let handles: Vec<_> = (0..threads)
                    .map(|_| scope.spawn(|| run(&queue, &failed, &how)))
                    .collect();
                handles
                    .into_iter()
                    .map(|h| {
                        h.join().unwrap_or_else(|_| {
                            (
                                Vec::new(),
                                Vec::new(),
                                Err(anyhow::anyhow!("a restore failed")),
                            )
                        })
                    })
                    .collect()
            })
        };
        let written = begun.elapsed();
        let mut staged: Vec<(PathBuf, usize)> = Vec::new();
        let mut known: Vec<(usize, Option<Stamp>)> = Vec::new();
        let mut verdict = Ok(Some(true));
        for (files, direct_stamps, result) in results {
            staged.extend(files);
            known.extend(direct_stamps.into_iter().map(|(at, s)| (at, Some(s))));
            if !matches!(result, Ok(Some(true))) {
                verdict = result;
            }
        }
        let give_up = |staged: &[(PathBuf, usize)], staging_target: &Option<PathBuf>| {
            for (staging, _) in staged {
                let _ = fs::remove_file(staging);
            }
            if let Some(dir) = staging_target {
                let _ = fs::remove_dir_all(dir);
            }
        };
        if !matches!(verdict, Ok(Some(true))) {
            give_up(&staged, &staging_target);
            how.discard_rejected(self);
            if matches!(verdict, Ok(Some(false))) && self.entry_still_present(&candidate.key) {
                *damaged = true;
            }
            return verdict.map(|_| None);
        }
        let mut unlinks = Unlinks::default();
        if !target_missing {
            // The mark of a directory that stays is not taken out of it.
            let marks: HashSet<usize> = if leave.is_some() {
                manifest.inner_marks().iter().map(|(at, _)| *at).collect()
            } else {
                HashSet::new()
            };
            for (i, dest) in dests.iter().enumerate() {
                // What is left out is taken out of the target directory, for
                // Cargo to find missing. A file anywhere else is the person's.
                if left(i)
                    && !script_inputs.contains(&i)
                    && !preserved_programs.contains(&i)
                    && manifest.outputs[i].root == crate::roots::TARGET
                    && crate::split_debug::unit_name(&manifest.outputs[i].path).is_none()
                    && !marks.contains(&i)
                    && let Err(e) = unlinks.remove_file(dest)
                    && e.kind() != io::ErrorKind::NotFound
                {
                    give_up(&staged, &staging_target);
                    return Err(e.into());
                }
            }
            if let (Some(left), Some(target)) = (leave.as_deref(), target_root) {
                let runs = |script: &crate::manifest::Script| left[script.program as usize];
                let there = crate::command::still_left(self, roots, manifest);
                let gone = manifest.replaced_and_gone(runs, &there, &[], &[]);
                if !gone.is_empty() {
                    // These are inputs. Their parents weren't checked
                    // with the destinations of the outputs.
                    let cleanup = crate::target_cleanup::Target::open(target)
                        .inspect_err(|_| give_up(&staged, &staging_target))?;
                    for replaced in gone {
                        if let Err(e) = unlinks.remove_from(&cleanup, &target.join(replaced))
                            && e.kind() != io::ErrorKind::NotFound
                        {
                            give_up(&staged, &staging_target);
                            return Err(e.into());
                        }
                    }
                }
            }
        }
        // Link deduplicated large TARGET outputs into `staging_target` before
        // moving the whole target directory into place.
        if let Some(staging_dir) = &staging_target
            && !hardlinks.is_empty()
        {
            let mut relinked: HashSet<usize> = HashSet::new();
            let mut fallback_scratch: Option<RestoreScratch> = None;
            for (primary_at, work) in hardlinks.drain(..) {
                let src = staging_dir.join(&manifest.outputs[primary_at].path);
                let dst = work
                    .direct
                    .clone()
                    .unwrap_or_else(|| staging_dir.join(&work.output.path));
                if let Some(p) = dst.parent() {
                    let _ = fs::create_dir_all(p);
                }
                if fs::hard_link(&src, &dst).is_ok() {
                    relinked.insert(primary_at);
                } else {
                    let dup_at = work.at;
                    let scratch = match &mut fallback_scratch {
                        Some(s) => s,
                        None => fallback_scratch.insert(RestoreScratch::new()?),
                    };
                    let (st, stamp, res) = place(work, &how, scratch);
                    if let Some(st) = st {
                        staged.push((st, dup_at));
                    }
                    if let Some(stamp) = stamp {
                        known.push((dup_at, Some(stamp)));
                    }
                    if !matches!(res, Ok(Some(true))) {
                        give_up(&staged, &staging_target);
                        how.discard_rejected(self);
                        if matches!(res, Ok(Some(false)))
                            && self.entry_still_present(&candidate.key)
                        {
                            *damaged = true;
                        }
                        return res.map(|_| None);
                    }
                }
            }
            for primary_at in relinked {
                let src = staging_dir.join(&manifest.outputs[primary_at].path);
                if let Ok(meta) = fs::metadata(&src) {
                    known.push((primary_at, Some(Stamp::of(&meta))));
                }
            }
        }
        // Atomically move the fresh target directory into place if used. If a
        // concurrent process created `target` in the meantime, move the files
        // into place individually and remove the temporary directory.
        if let (Some(staging_dir), Some(target)) = (&staging_target, target_root)
            && let Err(e) = fs::rename(staging_dir, target)
        {
            if matches!(e.raw_os_error(), Some(libc::ENOTEMPTY | libc::EEXIST)) {
                let profiles = profiles
                    .as_ref()
                    .expect("only tree restores stage a target");
                cargo_locks =
                    match self.lock_new_target(manifest, roots, profiles, leave.as_deref()) {
                        Ok(Some(locks)) => locks,
                        result => {
                            give_up(&staged, &staging_target);
                            return result.map(|_| None);
                        }
                    };
                let mut fallback_ok = true;
                for &at in &todo {
                    let out = &manifest.outputs[at];
                    if out.root != crate::roots::TARGET {
                        continue;
                    }
                    let src = staging_dir.join(&out.path);
                    let dst = &dests[at];
                    if let Some(p) = dst.parent() {
                        let _ = fs::create_dir_all(p);
                    }
                    if fs::rename(&src, dst).is_err() {
                        fallback_ok = false;
                        break;
                    }
                }
                let _ = fs::remove_dir_all(staging_dir);
                if !fallback_ok {
                    give_up(&staged, &None);
                    return Err(e.into());
                }
            } else {
                give_up(&staged, &staging_target);
                return Err(e.into());
            }
        }
        // Each remaining staged file goes to its place, and is known from then
        // on by what the filesystem says of it there.
        if !staged.is_empty() {
            type Known = Vec<(usize, Option<Stamp>)>;
            let dests_ref = &dests;
            let unlink_large = tree && !target_missing;
            let moved = |part: &[(PathBuf, usize)]| -> io::Result<(Known, Unlinks)> {
                let mut known = Vec::with_capacity(part.len());
                let mut removed = Unlinks::default();
                for (staging, at) in part {
                    // On ext4, renaming a newly-written large file over an
                    // existing non-empty file triggers `auto_da_alloc`
                    // synchronous block allocation/writeback (~40x slower on
                    // gigabytes of debug data). Only use the unlink shortcut
                    // for data files. An executable must be available by name.
                    if unlink_large
                        && manifest.outputs[*at].root == crate::roots::TARGET
                        && manifest.outputs[*at].mode & 0o111 == 0
                        && manifest.outputs[*at].size >= 1 << 20
                    {
                        let _ = removed.remove_file(&dests_ref[*at]);
                    }
                    fs::rename(staging, &dests_ref[*at])?;
                    let stamp = fs::metadata(&dests_ref[*at])
                        .ok()
                        .map(|meta| Stamp::of(&meta));
                    known.push((*at, stamp));
                }
                Ok((known, removed))
            };
            let move_threads = if staged.len() <= 1 {
                1
            } else if bytes >= 4 << 20 {
                most.clamp(1, 16).min(staged.len())
            } else {
                most.clamp(1, 16).min(staged.len() / 256 + 1)
            };
            let moves: Vec<_> = if move_threads == 1 {
                vec![moved(&staged)]
            } else {
                let each = staged.len().div_ceil(move_threads);
                std::thread::scope(|scope| {
                    let handles: Vec<_> = staged
                        .chunks(each)
                        .map(|part| scope.spawn(|| moved(part)))
                        .collect();
                    handles
                        .into_iter()
                        .map(|h| {
                            h.join()
                                .unwrap_or_else(|_| Err(io::Error::other("a restore failed")))
                        })
                        .collect()
                })
            };
            let mut failure = None;
            for part in moves {
                match part {
                    Ok((part, removed)) => {
                        known.extend(part);
                        unlinks.merge(removed);
                    }
                    Err(e) => failure = Some(e),
                }
            }
            if let Some(e) = failure {
                give_up(&staged, &None);
                return Err(e.into());
            }
        }
        // Publish duplicate paths atomically too. Stage the hardlink beside
        // an existing destination so a failed link leaves the old file live.
        let link = |src: &Path, dst: &Path| -> io::Result<()> {
            let parent = dst.parent().unwrap();
            fs::create_dir_all(parent)?;
            match fs::hard_link(src, dst) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    let staged = tempfile::Builder::new()
                        .prefix(".jato-link-")
                        .make_in(parent, |tmp| fs::hard_link(src, tmp))?;
                    fs::rename(staged.path(), dst)
                }
                result => result,
            }
        };
        if !hardlinks.is_empty() {
            let mut relinked: HashSet<usize> = HashSet::new();
            let mut fallbacks: Vec<Work<'_>> = Vec::new();
            if hardlinks.len() >= 4 {
                let link_threads = most.clamp(2, 16).min(hardlinks.len());
                let dests_ref = &dests;
                let items: Vec<(usize, PathBuf, PathBuf)> = hardlinks
                    .iter()
                    .map(|(primary_at, work)| {
                        (
                            *primary_at,
                            dests_ref[*primary_at].clone(),
                            dests_ref[work.at].clone(),
                        )
                    })
                    .collect();
                let each = items.len().div_ceil(link_threads);
                let ok_flags: Vec<bool> = std::thread::scope(|scope| {
                    let handles: Vec<_> = items
                        .chunks(each)
                        .map(|chunk| {
                            scope.spawn(move || {
                                let mut res = Vec::with_capacity(chunk.len());
                                for (_, src, dst) in chunk {
                                    res.push(link(src, dst).is_ok());
                                }
                                res
                            })
                        })
                        .collect();
                    crate::parallel::join_chunks(handles)
                })
                .context("a hardlink worker failed")?;
                for ((primary_at, work), ok) in hardlinks.into_iter().zip(ok_flags) {
                    if ok {
                        relinked.insert(primary_at);
                    } else {
                        fallbacks.push(work);
                    }
                }
            } else {
                for (primary_at, work) in hardlinks {
                    let src = &dests[primary_at];
                    let dst = &dests[work.at];
                    if link(src, dst).is_ok() {
                        relinked.insert(primary_at);
                    } else {
                        fallbacks.push(work);
                    }
                }
            }
            if !fallbacks.is_empty() {
                let mut fallback_scratch = RestoreScratch::new()?;
                for work in fallbacks {
                    let dup_at = work.at;
                    let (st, _, res) = place(work, &how, &mut fallback_scratch);
                    match (st, res) {
                        (Some(st), Ok(Some(true))) => {
                            fs::rename(&st, &dests[dup_at])?;
                            let stamp = fs::metadata(&dests[dup_at])
                                .ok()
                                .map(|meta| Stamp::of(&meta));
                            known.push((dup_at, stamp));
                        }
                        (st, res) => {
                            if let Some(st) = st {
                                let _ = fs::remove_file(st);
                            }
                            how.discard_rejected(self);
                            *damaged |= matches!(res, Ok(Some(false)));
                            return res.map(|_| None);
                        }
                    }
                }
            }
            for primary_at in relinked {
                if let Ok(meta) = fs::metadata(&dests[primary_at]) {
                    known.push((primary_at, Some(Stamp::of(&meta))));
                }
            }
        }
        // Restore a measured second name without populating rustc's own
        // sessions. If the filesystem cannot do so the downstream consumer
        // sees the changed link count and runs normally.
        if let Some(root) = target_root {
            for (at, known_stamp) in &mut known {
                let out = &manifest.outputs[*at];
                if out.has_state_link()
                    && let Some(profile) = out.metadata_profile()
                    && let Some(previous) = *known_stamp
                    && let Ok(stamp) = link_metadata(root, profile, &out.path, previous)
                {
                    *known_stamp = Some(stamp);
                }
            }
        }
        let mut retouch = Duration::ZERO;
        let mut retouch_files = 0;
        if tree && !todo.is_empty() && (!target_missing || time.is_none()) {
            let started = std::time::Instant::now();
            // Without a time taken before the sources were looked at, the
            // files get the one the filesystem has now.
            let late = match time {
                Some(_) => None,
                None => just_before_now(&dests[todo[0]]),
            };
            // Update untouched files' mtimes on a single thread (avoids ext4
            // journal lock contention across 16 threads, which is 2.5x slower
            // for pure metadata updates).
            if late.is_some() {
                known.clear();
            }
            for (i, dest) in dests.iter().enumerate() {
                let written_now = todo.binary_search(&i).is_ok();
                let Some(stamp) = late.or(time.filter(|_| !written_now)) else {
                    continue;
                };
                let source = manifest.outputs[i].root != crate::roots::TARGET && !written_now;
                if !source
                    && !left(i)
                    && !preserved_programs.contains(&i)
                    && let Ok(name) = std::ffi::CString::new(dest.as_os_str().as_bytes())
                {
                    let times = [
                        libc::timespec {
                            tv_sec: 0,
                            tv_nsec: libc::UTIME_OMIT,
                        },
                        stamp,
                    ];
                    retouch_files += 1;
                    unsafe { libc::utimensat(libc::AT_FDCWD, name.as_ptr(), times.as_ptr(), 0) };
                    if let Ok(meta) = fs::metadata(dest) {
                        self.remember_output(Stamp::of(&meta), &manifest.outputs[i]);
                    }
                }
            }
            retouch = started.elapsed();
        }
        for (at, stamp) in known {
            if let Some(stamp) = stamp {
                self.remember_output(stamp, &manifest.outputs[at]);
            }
        }
        until_nobody_writes(
            (todo.iter())
                .filter(|&&at| manifest.outputs[at].mode & 0o111 != 0)
                .map(|&at| dests[at].as_path()),
        );
        // No record holds the lock file Cargo keeps in a profile, and a
        // Cargo that a build script started has profiles of its own.
        if tree && let Some(target) = target_root {
            crate::target_lock::make_nested_locks(
                target,
                manifest
                    .outputs
                    .iter()
                    .enumerate()
                    .filter(|(i, out)| out.root == crate::roots::TARGET && !left(*i))
                    .map(|(_, out)| out.path.as_path()),
            );
        }
        // Which results were used lately decides what is evicted. Five minutes
        // keeps hot shared dependencies fresh even under high churn while
        // keeping repeated reuses read-only.
        if !candidate.kept_here()
            && (now() - candidate.used > LRU_TOUCH_INTERVAL_US || self.never_used(candidate))
        {
            self.used.push(candidate.key);
        }
        let publish = begun.elapsed() - written;
        Ok(Some(Restored {
            preserved_programs,
            _cargo_locks: cargo_locks,
            detail,
            cost_ms,
            bytes,
            files: todo.len(),
            took: [looked, written - looked, publish],
            retouch,
            retouch_files,
            unlinks: (publish >= Unlinks::SLOW).then(|| Box::new(unlinks)),
        }))
    }

    /// Fill a private staging directory. Only the caller publishes it, after
    /// verifying the compiler option mark and any split debug companions.
    pub fn stage_saved(
        &self,
        saved: &[crate::manifest::Output],
        roots: &Roots,
        directory: &Path,
        origin: Option<&Path>,
    ) -> Option<u64> {
        if saved.is_empty() {
            return None;
        }
        let dests: Vec<_> = saved
            .iter()
            .map(|o| Some(directory.join(o.path.file_name()?)))
            .collect::<Option<_>>()?;
        let mut cloned_bytes = 0_u64;
        let packed = self
            .packed_objects(saved.iter().map(|file| &file.digest))
            .ok()??;
        let mut works: Vec<Work<'_>> = Vec::with_capacity(saved.len());
        for (i, ((file, dest), packed)) in saved.iter().zip(&dests).zip(packed).enumerate() {
            if self.clone
                && file.size >= 256 << 10
                && file.path.extension().is_some_and(|e| e == "bin")
                && let Some(source) = origin.and_then(|dir| Some(dir.join(file.path.file_name()?)))
                && verified_table_clone(&source, dest, file)
            {
                cloned_bytes = cloned_bytes.saturating_add(file.size);
                continue;
            }
            let source = object_path(&self.dir, &file.digest, packed);
            works.push(Work {
                at: i,
                output: file,
                dest,
                direct: (!dest.exists()).then(|| dest.clone()),
                source,
                packed,
            });
        }
        let how = How {
            rejected: Mutex::default(),
            objects: &self.objects,
            verify: self.verify,
            clone: self.clone,
            roots,
            time: None,
            umask: crate::command::umask(),
        };
        works.sort_by_key(|w| std::cmp::Reverse(w.output.size));
        let most = std::thread::available_parallelism().map_or(4, |n| n.get());
        let threads = most
            .clamp(1, 4)
            .min(works.len() / 16 + 1)
            .min(fd_thread_cap());
        let queue = Mutex::new(works.into_iter());
        let failed = std::sync::atomic::AtomicBool::new(false);
        let run = || -> (Vec<PathBuf>, bool) {
            use std::sync::atomic::Ordering;
            let mut written = Vec::new();
            let Ok(mut scratch) = RestoreScratch::new() else {
                failed.store(true, Ordering::Relaxed);
                return (written, false);
            };
            loop {
                if failed.load(Ordering::Relaxed) {
                    return (written, false);
                }
                let next = queue.lock().unwrap_or_else(|e| e.into_inner()).next();
                let Some(work) = next else {
                    return (written, true);
                };
                let dest = work.dest.clone();
                match place(work, &how, &mut scratch) {
                    (None, _, Ok(Some(true))) => {
                        written.push(dest);
                    }
                    (Some(staging), _, Ok(Some(true))) if fs::rename(&staging, &dest).is_ok() => {
                        written.push(dest);
                    }
                    (staging, _, _) => {
                        if let Some(staging) = staging {
                            let _ = fs::remove_file(staging);
                        }
                        failed.store(true, Ordering::Relaxed);
                        return (written, false);
                    }
                }
            }
        };
        let results: Vec<(Vec<PathBuf>, bool)> = if threads == 1 {
            vec![run()]
        } else {
            std::thread::scope(|scope| {
                let handles: Vec<_> = (0..threads).map(|_| scope.spawn(run)).collect();
                handles
                    .into_iter()
                    .map(|h| h.join().unwrap_or((Vec::new(), false)))
                    .collect()
            })
        };
        let ok = results.iter().all(|(_, ok)| *ok);
        if !ok {
            how.discard_rejected(self);
            for (files, _) in results {
                for path in files {
                    let _ = fs::remove_file(path);
                }
            }
        }
        ok.then_some(cloned_bytes)
    }

    /// Recent whole builds recorded under the same toolchain/profile bucket
    /// as `env_tag`, excluding `exclude_recipe`.
    pub fn whole_builds(
        &self,
        env_tag: &Digest,
        exclude_recipe: &Digest,
    ) -> Result<Vec<(Digest, Candidate, u8, usize)>> {
        let ro = self.env.begin_ro()?;
        let mut seek = [0u8; 72];
        seek[0..32].copy_from_slice(env_tag);
        let mut cur = ro.cursor(self.tables.builds_by_tag)?;
        let mut out = Vec::new();
        let mut item = cur.set_range(&seek)?;
        while let Some((k, v)) = item {
            if k.len() != 72 || &k[0..32] != env_tag || out.len() >= 16 {
                break;
            }
            let recipe: Digest = k[40..72].try_into().unwrap();
            if &recipe != exclude_recipe && v.len() == 49 {
                let key: Digest = v[0..32].try_into().unwrap();
                let outputs = u64::from_le_bytes(v[32..40].try_into().unwrap()) as usize;
                let kind = v[40];
                if let Some(entry_row) = ro
                    .get(self.tables.entries, &key)?
                    .and_then(index::EntryRow::decode)
                {
                    out.push((
                        recipe,
                        Candidate {
                            key,
                            used: entry_row.used,
                            id: entry_row.id,
                        },
                        kind,
                        outputs,
                    ));
                }
            }
            item = cur.next()?;
        }
        Ok(out)
    }

    /// The record with this key, if it is kept.
    pub fn entry(&self, key: &Digest) -> Result<Option<Candidate>> {
        let ro = self.env.begin_ro()?;
        Ok(ro
            .get(self.tables.entries, key)?
            .and_then(index::EntryRow::decode)
            .map(|row| Candidate {
                key: *key,
                used: row.used,
                id: row.id,
            }))
    }

    /// Collect exact stamp matches before opening the index, then
    /// check the objects under short read transactions. A recorder must
    /// stage anything missing, including a previously evicted object.
    pub fn indexed_stamps<'a>(
        &mut self,
        stamps: impl Iterator<Item = &'a Stamp>,
    ) -> Vec<Option<Digest>> {
        let mut digests: Vec<_> = stamps.map(|stamp| self.recall(stamp)).collect();
        for batch in digests.chunks_mut(256) {
            if batch.iter().all(Option::is_none) {
                continue;
            }
            let Ok(ro) = self.env.begin_ro() else {
                batch.fill(None);
                continue;
            };
            for slot in batch {
                if let Some(digest) = slot
                    && !ro.exists(self.tables.objects, digest).unwrap_or(false)
                {
                    *slot = None;
                }
            }
        }
        digests
    }

    /// Filter an in-memory list against short index snapshots. Rows
    /// without a required object do not need a read transaction.
    #[cfg(target_os = "linux")]
    pub(crate) fn retain_indexed<T>(
        &self,
        items: &mut Vec<T>,
        required: impl Fn(&T) -> Option<&Digest>,
    ) {
        let mut snapshot = None;
        let mut remaining = 0;
        items.retain(|item| {
            let Some(digest) = required(item) else {
                return true;
            };
            if remaining == 0 {
                drop(snapshot.take());
                snapshot = self.env.begin_ro().ok();
                remaining = 256;
            }
            remaining -= 1;
            snapshot
                .as_ref()
                .is_some_and(|ro| ro.exists(self.tables.objects, digest).unwrap_or(false))
        });
    }

    /// Whether the cache index already holds an object with this digest.
    pub fn has_object(&self, digest: &Digest) -> bool {
        self.env
            .begin_ro()
            .ok()
            .and_then(|ro| ro.exists(self.tables.objects, digest).ok())
            .unwrap_or(false)
    }

    /// Whether the file at `dest` already is this output.
    pub fn holds(&mut self, output: &crate::manifest::Output, dest: &Path, roots: &Roots) -> bool {
        use std::os::unix::fs::MetadataExt;
        let Ok(meta) = fs::symlink_metadata(dest) else {
            return false;
        };
        if !meta.is_file()
            || meta.permissions().mode() & 0o777 != output.mode & 0o777
            || (output.needs_single_link() && meta.nlink() != 1)
        {
            return false;
        }
        if output.encoding.is_marked() {
            let (result, hashed) =
                holds_marked(output, dest, Stamp::of(&meta), roots, &self.stamps);
            if hashed != 0 {
                self.count("hashed_bytes", hashed);
            }
            return result.is_ok();
        }
        meta.len() == output.size
            && self
                .digest_known(dest, Stamp::of(&meta))
                .is_ok_and(|digest| digest == output.digest)
    }

    /// Check all retained files, reporting one observed mismatch and the
    /// bytes hashed. Do not probe the mismatched file a second time.
    pub fn holds_all_parallel(
        &mut self,
        outputs: &[crate::manifest::Output],
        skip: &[bool],
        roots: &Roots,
    ) -> (Option<OutputMismatch>, u64) {
        self.check_outputs(outputs, skip, roots, |_, _| false)
    }

    /// A caller may defer a file for a separate check by what is wrong
    /// with it: one that is missing, or a compiler's that holds other
    /// bytes. Whatever it does not take is the mismatch reported.
    pub(crate) fn check_outputs(
        &mut self,
        outputs: &[crate::manifest::Output],
        skip: &[bool],
        roots: &Roots,
        defer: impl Fn(usize, &'static str) -> bool + Sync,
    ) -> (Option<OutputMismatch>, u64) {
        let checks: Vec<_> = (0..outputs.len())
            .filter(|&i| !skip.get(i).copied().unwrap_or(false))
            .collect();
        // A pre-Cargo validation usually has no compiler session yet.
        // Share cold hashes of Cargo's large hard links within this check,
        // as we do during restore. Still check each name, mode and digest.
        let local = SharedStamps::new();
        let shared = self.shared.as_deref().unwrap_or(&local);
        let stamps = &self.stamps;
        let mismatch = std::sync::OnceLock::new();
        let verify = |chunk: &[usize]| {
            let mut hashed = 0;
            // Keep one path buffer per worker. An early failure can now
            // avoid even constructing most of the paths in a large build.
            let mut dest = PathBuf::new();
            for &i in chunk {
                if mismatch.get().is_some() {
                    break;
                }
                let output = &outputs[i];
                let (result, h) = if roots.join_into(output.root, &output.path, &mut dest) {
                    holds_readonly(output, &dest, None, roots, stamps, Some(shared))
                } else {
                    (Err("unmapped"), 0)
                };
                hashed += h;
                if let Err(change) = result {
                    if defer(i, change) {
                        continue;
                    }
                    let _ = mismatch.set(OutputMismatch {
                        index: Some(i),
                        change,
                    });
                    break;
                }
            }
            hashed
        };
        let total_hashed = if checks.len() < 128 {
            verify(&checks)
        } else {
            let most = std::thread::available_parallelism().map_or(8, |n| n.get());
            let threads = most.clamp(2, 16).min(checks.len() / 64 + 1);
            let each = checks.len().div_ceil(threads);
            std::thread::scope(|scope| {
                let handles: Vec<_> = checks
                    .chunks(each)
                    .map(|chunk| scope.spawn(|| verify(chunk)))
                    .collect();
                handles
                    .into_iter()
                    .map(|handle| {
                        handle.join().unwrap_or_else(|_| {
                            let _ = mismatch.set(OutputMismatch {
                                index: None,
                                change: "worker",
                            });
                            0
                        })
                    })
                    .sum()
            })
        };
        if total_hashed > 0 {
            self.count("hashed_bytes", total_hashed);
        }
        (mismatch.into_inner(), total_hashed)
    }

    /// A first use is always written: it is what says that records of
    /// this kind are used again, however soon after they were stored.
    fn never_used(&self, candidate: &Candidate) -> bool {
        crate::retain::enabled()
            && !self.used.contains(&candidate.key)
            && self
                .env
                .begin_ro()
                .ok()
                .and_then(|ro| crate::retain::unused(&ro, &self.tables, candidate.id).ok())
                .unwrap_or(false)
    }

    /// What the cache has learned to keep.
    pub fn retention(&self) -> Result<crate::retain::Summary> {
        let ro = self.env.begin_ro()?;
        crate::retain::summary(&ro, &self.tables, now())
    }

    /// The records that would be given up next for room, worst first.
    /// Nothing is changed: the transaction that scores them is dropped.
    pub fn next_victims(&self, all: bool) -> Result<Vec<crate::retain::Victim>> {
        let ro = self.env.begin_ro()?;
        crate::retain::preview(&ro, &self.tables, now(), all)
    }

    /// Count a record as used now, when the index is next written.
    pub fn touch(&mut self, key: &Digest) {
        self.used.push(*key);
    }

    /// Remember that a saved-state record for `recipe` was handed to a
    /// compiler in this run, so `keep_state` keeps saving for it even if the
    /// use has not been flushed to the index yet.
    pub fn note_state_given(&mut self, recipe: &Digest) {
        self.state_given_recipes.insert(*recipe);
    }

    /// Whether to save, probe (1 in 8), or decline compiler state for `recipe`
    /// based on whether its previously stored state has ever been given.
    pub fn state_save_decision(&self, recipe: &Digest) -> StateSave {
        if self.state_given_recipes.contains(recipe) {
            return StateSave::Save;
        }
        let Ok(ro) = self.env.begin_ro() else {
            return StateSave::Save;
        };
        let Ok(Some(stored)) = crate::retain::state_never_given(&ro, &self.tables, recipe, now())
        else {
            return StateSave::Save;
        };
        let attempt = self.stamps.next_state_probe(recipe);
        if attempt.is_multiple_of(crate::retain::STATE_PROBE_EVERY) {
            StateSave::Probe { stored, attempt }
        } else {
            StateSave::Decline { stored, attempt }
        }
    }

    /// Best-effort non-blocking touch of records (e.g. CAS saved state seeded
    /// by `jato diag` or direct test) without waiting behind a busy index
    /// writer or forcing a steady sync.
    pub fn touch_if_free(&self, keys: &[Digest]) {
        if keys.is_empty() {
            return;
        }
        let Ok(Some(mut wg)) = WriteGuard::try_begin(&self.env, &self.dir, "hit_usage") else {
            return;
        };
        let time = now();
        let empty = BTreeMap::new();
        if index::write_bookkeeping(&mut wg.tx, &self.tables, &empty, keys, &[], time).is_ok() {
            let _ = wg.commit_deferred(&self.env, &self.stamps);
        }
    }

    /// A concurrent publisher can replace an entry between the lookup
    /// and the first missing file. Never delete the replacement. Only
    /// failed readers pay for decoding the current record again.
    pub(crate) fn forget(&mut self, rejected: Rejected) {
        if rejected.id == KEPT_HERE {
            self.kept.remove(&rejected.key);
            return;
        }
        if let Ok(true) = self.retire_inner(&rejected.key, Some(&rejected)) {
            self.count("damaged", 1);
        }
    }

    #[cfg(test)]
    pub fn retire(&mut self, key: &Digest) {
        self.retire_inner(key, None).unwrap();
    }

    /// Takes away a record that was kept only until something else was
    /// known, and answered nobody meanwhile. Whether it was there.
    pub fn drop_record(&mut self, key: &Digest) -> bool {
        self.retire_inner(key, None).unwrap_or(false)
    }

    /// Stores `record` beside the record `kept` of the same command, with
    /// what that one's command said and cost: for a record that differs
    /// from the kept one in a condition and in no file, so that every
    /// object it names is there already. Returns its key, or `None` where
    /// the kept record is gone or one of its objects is.
    pub fn commit_beside(
        &mut self,
        producer: &str,
        recipe: &Digest,
        kept: &Digest,
        record: &Manifest,
    ) -> Result<Option<Digest>> {
        self.commit_beside_plans(producer, recipe, kept, record, RecordIndex::Plans(&[]))
    }

    /// As [`Self::commit_beside`], publishing `secondary` index entries (such
    /// as unit plans for `jato diag`) atomically with `record`.
    pub fn commit_beside_plans(
        &mut self,
        producer: &str,
        recipe: &Digest,
        kept: &Digest,
        record: &Manifest,
        secondary: RecordIndex<'_>,
    ) -> Result<Option<Digest>> {
        let (detail, cost) = {
            let ro = self.env.begin_ro()?;
            let Some(detail) = ro.get(self.tables.entry_detail, kept)?.map(<[u8]>::to_vec) else {
                return Ok(None);
            };
            let Some(row) = ro
                .get(self.tables.entries, kept)?
                .and_then(index::EntryRow::decode)
            else {
                return Ok(None);
            };
            (detail, row.cost_ms.max(0) as u64)
        };
        match self.commit_with_missing(
            producer,
            recipe,
            record,
            &detail,
            cost,
            &mut [],
            secondary,
        )? {
            CommitOutcome::Stored(key) => Ok(Some(key)),
            CommitOutcome::TooLarge | CommitOutcome::Missing(_) => Ok(None),
        }
    }

    fn retire_inner(&self, key: &Digest, rejected: Option<&Rejected>) -> Result<bool> {
        let current = if let Some(earlier) = rejected {
            let (recipe, raw) = {
                let ro = self.env.begin_ro()?;
                let Some(row) = ro
                    .get(self.tables.entries, key)?
                    .and_then(index::EntryRow::decode)
                else {
                    return Ok(false);
                };
                if row.id != earlier.id {
                    return Ok(false);
                }
                (
                    row.recipe,
                    ro.get(self.tables.entry_manifest, key)?.map(<[u8]>::to_vec),
                )
            };
            let detail = raw.as_deref().and_then(|bytes| {
                Manifest::decode_verified(bytes, &recipe, key)
                    .ok()
                    .map(|record| record.detail)
            });
            if earlier.detail != detail {
                return Ok(false);
            }
            raw
        } else {
            None
        };
        // Decoding stays outside the writer. Recheck both the generation
        // and the exact bytes under the same transaction as removal.
        let mut wg = WriteGuard::begin(&self.env, &self.dir, "retire")?;
        if let Some(earlier) = rejected
            && (wg
                .tx
                .get(self.tables.entries, key)?
                .and_then(index::EntryRow::decode)
                .is_none_or(|row| row.id != earlier.id)
                || wg.tx.get(self.tables.entry_manifest, key)? != current.as_deref())
        {
            return Ok(false);
        }
        let removed = index::Removals::retire(&mut wg.tx, &self.tables, &self.dir, key)?;
        let retired = removed.entries > 0;
        wg.record_removals(removed, Default::default());
        wg.commit_synced(&self.env, &self.stamps)?;
        Ok(retired)
    }

    // ---- publication ------------------------------------------------------

    /// Copy one output into the cache directory and learn its digest and
    /// which of `roots`' spellings its bytes name.
    #[cfg(test)]
    pub fn stage(&mut self, file: &Path, roots: &Roots) -> Result<Staged> {
        let hot = self.use_hot_tier();
        let mut scratch = StageScratch::new(self)?;
        let (staged, learned) =
            stage_file(self.clone, hot, true, false, file, roots, &mut scratch)?;
        if let Some((stamp, digest)) = learned {
            self.remember(stamp, digest);
        }
        Ok(staged)
    }

    /// The same for many files at once, on as many threads as there are
    /// processors: each file is read through, and a build's programs are
    /// gigabytes. Set `one_pass` when files are freshly generated (such as
    /// unit outputs or incremental state) to avoid a pre-check read pass.
    pub fn stage_many_with(
        &mut self,
        files: &[&Path],
        roots: &Roots,
        one_pass: bool,
    ) -> Vec<Result<Staged>> {
        self.stage_many_capped(files, roots, one_pass, 24)
    }

    pub fn stage_many_capped(
        &mut self,
        files: &[&Path],
        roots: &Roots,
        one_pass: bool,
        max_threads: usize,
    ) -> Vec<Result<Staged>> {
        let clone = self.clone;
        let hot = self.use_hot_tier();
        self.stage_many_inner(files, roots, None, clone, hot, one_pass, false, max_threads)
    }

    /// Stage a compiler's outputs and look for its host profile in the
    /// same pass. Its answer follows the roots in `Staged::names`.
    pub fn stage_with_host(
        &mut self,
        files: &[&Path],
        roots: &Roots,
        profile: &Path,
    ) -> Vec<Result<Staged>> {
        let hot = self.use_hot_tier();
        self.stage_many_inner(
            files,
            roots,
            Some(profile),
            self.clone,
            hot,
            true,
            false,
            24,
        )
    }

    /// Learn what each of these files is, as staging does, for a record
    /// that stays in the target directory they are in. The cache gets no
    /// copy and is not asked for one.
    pub fn name_many(&mut self, files: &[&Path], roots: &Roots) -> Vec<Result<Staged>> {
        self.name_only = true;
        let named = self.stage_many_inner(files, roots, None, false, false, false, false, 24);
        self.name_only = false;
        named
    }

    /// Re-stage specific outputs unconditionally into fresh temporary object
    /// files (never skipping on `existing.is_file()`), used to recover from a
    /// concurrent capacity eviction while a build was being recorded.
    pub fn restage_many(&mut self, files: &[&Path], roots: &Roots) -> Vec<Result<Staged>> {
        let clone = self.clone;
        let hot = self.use_hot_tier();
        self.stage_many_inner(files, roots, None, clone, hot, true, true, 16)
    }

    /// Stage files always zstd-compressed (even on cloning filesystems), used
    /// for large compressible incremental state tables (`dep-graph.bin`,
    /// `query-cache.bin`) that otherwise dominate Btrfs cache footprint.
    pub fn stage_many_packed(
        &mut self,
        files: &[&Path],
        roots: &Roots,
        max_threads: usize,
    ) -> Vec<Result<Staged>> {
        self.stage_many_inner(files, roots, None, false, false, true, false, max_threads)
    }

    #[allow(clippy::too_many_arguments)]
    fn stage_many_inner(
        &mut self,
        files: &[&Path],
        roots: &Roots,
        host_profile: Option<&Path>,
        clone: bool,
        hot: bool,
        one_pass: bool,
        force_temp: bool,
        max_threads: usize,
    ) -> Vec<Result<Staged>> {
        type Done = Result<(Staged, Option<(Stamp, Digest)>)>;
        if files.is_empty() {
            return Vec::new();
        }
        let most = std::thread::available_parallelism().map_or(4, |n| n.get());
        let threads = most
            .clamp(1, max_threads.max(1))
            .min(files.len() / 4 + 1)
            .min(fd_thread_cap());
        // Recovery requests need an independent private copy at every
        // requested position. Regular staging prefers any private copy
        // of a digest at commit, regardless of completion order.
        let batch = (!force_temp && files.len() > 1).then(|| Mutex::new(HashSet::new()));
        let next = std::sync::atomic::AtomicUsize::new(0);
        let store: &Store = self;
        let work = || -> Vec<(usize, Done)> {
            let mut done = Vec::new();
            let mut scratch = match StageScratch::new(store) {
                Ok(s) => s,
                Err(e) => {
                    let at = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if at < files.len() {
                        done.push((at, Err(e.into())));
                    }
                    return done;
                }
            };
            scratch.batch = batch.as_ref();
            scratch.name_only = store.name_only;
            scratch.host_profile = host_profile.map(|path| path.as_os_str().as_bytes());
            loop {
                let at = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some(file) = files.get(at) else {
                    return done;
                };
                done.push((
                    at,
                    stage_file(clone, hot, one_pass, force_temp, file, roots, &mut scratch),
                ));
            }
        };
        let mut all: Vec<(usize, Done)> = if threads == 1 {
            work()
        } else {
            std::thread::scope(|scope| {
                let handles: Vec<_> = (0..threads).map(|_| scope.spawn(work)).collect();
                handles
                    .into_iter()
                    .flat_map(|h| h.join().unwrap_or_default())
                    .collect()
            })
        };
        all.sort_by_key(|(at, _)| *at);
        let mut staged: Vec<Result<Staged>> = Vec::with_capacity(files.len());
        for (at, done) in all {
            // A thread that failed outright left its files unread.
            while staged.len() < at {
                staged.push(Err(anyhow::anyhow!("a file could not be stored")));
            }
            staged.push(done.map(|(staged, learned)| {
                if let Some((stamp, digest)) = learned {
                    self.remember(stamp, digest);
                    if files
                        .get(at)
                        .is_some_and(|p| p.extension() == Some(std::ffi::OsStr::new("rlib")))
                        && stamp.dev & RLIB_STAMP_BIT == 0
                        && let Some(rlib_digest) = self.recall(&Stamp {
                            dev: stamp.dev | RLIB_STAMP_BIT,
                            ..stamp
                        })
                    {
                        self.stamps
                            .put(&crate::stamps::rlib_by_raw_key(&digest), rlib_digest);
                    }
                }
                staged
            }));
        }
        while staged.len() < files.len() {
            staged.push(Err(anyhow::anyhow!("a file could not be stored")));
        }
        staged
    }

    /// Make a finished command part of the cache. Returns the committed key,
    /// or `None` if the entry does not fit in half the cache budget.
    pub fn commit(
        &mut self,
        producer: &str,
        recipe: &Digest,
        record: &Manifest,
        detail: &[u8],
        cost_ms: u64,
        staged: &mut [Staged],
    ) -> Result<Option<Digest>> {
        match self.commit_with_missing(
            producer,
            recipe,
            record,
            detail,
            cost_ms,
            staged,
            RecordIndex::Plans(&[]),
        )? {
            CommitOutcome::Stored(key) => Ok(Some(key)),
            CommitOutcome::TooLarge => Ok(None),
            CommitOutcome::Missing(_) => {
                anyhow::bail!("an output was evicted while it was being recorded")
            }
        }
    }

    /// Like [`Store::commit`], but if a concurrent capacity eviction removed an
    /// object referenced by `record` or `staged` before the write transaction
    /// began, aborts cleanly while retaining all temporary files and returns
    /// `CommitOutcome::Missing(digests)` so the caller can re-stage them from
    /// disk and retry.
    /// Secondary indexes share the successful publication,
    /// including when a peer already stored the same key.
    #[allow(clippy::too_many_arguments)]
    pub fn commit_with_missing(
        &mut self,
        producer: &str,
        recipe: &Digest,
        record: &Manifest,
        detail: &[u8],
        cost_ms: u64,
        staged: &mut [Staged],
        secondary: RecordIndex<'_>,
    ) -> Result<CommitOutcome> {
        self.commit_queued(
            producer, recipe, record, detail, cost_ms, staged, secondary, &mut None,
        )
    }

    /// A compiler holding the recipe queue can let go as soon as the
    /// index names the result. Leave it held on any refusal or rollback
    /// so the same caller can recover and restage missing objects.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn commit_queued(
        &mut self,
        producer: &str,
        recipe: &Digest,
        record: &Manifest,
        detail: &[u8],
        cost_ms: u64,
        staged: &mut [Staged],
        secondary: RecordIndex<'_>,
        queue: &mut Option<crate::ofd_lock::OfdLock>,
    ) -> Result<CommitOutcome> {
        let encoded = Encoded::new(record, recipe)?;
        self.commit_encoded(
            producer, recipe, record, &encoded, detail, cost_ms, staged, secondary, queue,
        )
    }

    /// The same for a record that is encoded already. A build's takes a
    /// while, and may be offered several times.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn commit_encoded(
        &mut self,
        producer: &str,
        recipe: &Digest,
        record: &Manifest,
        encoded: &Encoded,
        detail: &[u8],
        cost_ms: u64,
        staged: &mut [Staged],
        secondary: RecordIndex<'_>,
        queue: &mut Option<crate::ofd_lock::OfdLock>,
    ) -> Result<CommitOutcome> {
        let key = encoded.key;
        let manifest = Arc::clone(&encoded.record);
        let limit = self.budget()?;
        let metadata_bytes = (manifest.len() + detail.len()) as u64;
        if metadata_bytes > limit / 2 {
            return Ok(CommitOutcome::TooLarge);
        }
        let dir = self.dir.clone();
        let (linked_set, linked) = entry_outputs(record, producer);
        // Prefer a private copy when two outputs have the same digest
        // and one of them depends on an object that could be evicted.
        let mut unique = HashMap::with_capacity(staged.len());
        let mut outputs: Vec<_> = staged
            .iter()
            .enumerate()
            .filter(|(_, s)| s.has_temp())
            .chain(staged.iter().enumerate().filter(|(_, s)| !s.has_temp()))
            .filter(|(_, s)| linked_set.contains(&s.digest))
            .filter_map(|(i, s)| {
                if let std::collections::hash_map::Entry::Vacant(slot) = unique.entry(s.digest) {
                    slot.insert(i);
                    Some(i)
                } else {
                    None
                }
            })
            .collect();
        // Reject oversized entries and already-evicted borrowed outputs before
        // linking any files or waiting on the index writer. A private copy can
        // already have been published by another command.
        let object_limit = limit / 2 - metadata_bytes;
        let private_count = outputs.partition_point(|&i| staged[i].has_temp());
        let private = &outputs[..private_count];
        let staged_bytes = private
            .iter()
            .fold(0u64, |sum, &i| sum.saturating_add(staged[i].stored));
        let need_missing_precheck = private_count < linked_set.len();
        if staged_bytes > object_limit || need_missing_precheck {
            let ro = self.env.begin_ro()?;
            if staged_bytes > object_limit {
                let mut bytes = 0u64;
                for &i in private {
                    let output = &staged[i];
                    if !ro.exists(self.tables.objects, &output.digest)? {
                        bytes = bytes.saturating_add(output.stored);
                        if bytes > object_limit {
                            return Ok(CommitOutcome::TooLarge);
                        }
                    }
                }
            }
            if need_missing_precheck && !ro.exists(self.tables.entries, &key)? {
                let mut missing = Vec::new();
                for digest in linked.as_chunks::<32>().0 {
                    if !unique.get(digest).is_some_and(|&i| staged[i].has_temp())
                        && !ro.exists(self.tables.objects, digest)?
                    {
                        missing.push(*digest);
                    }
                }
                if !missing.is_empty() {
                    return Ok(CommitOutcome::Missing(missing));
                }
            }
        }
        let objects = &self.objects;
        // An existing file or a successful link accounts for this
        // spelling. On filesystems without hardlinks also recheck
        // missing objects in the ordinary rename path.
        let recheck = std::sync::atomic::AtomicBool::new(false);
        let link = |&i: &usize| match PreparedObject::link(objects, &dir, &staged[i]) {
            Ok(link) => Some(link),
            Err(e) => {
                if e.kind() != io::ErrorKind::AlreadyExists {
                    recheck.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                None
            }
        };
        let started = matches!(secondary, RecordIndex::State { .. }).then(std::time::Instant::now);
        let (workers, links) = process_files(private.len(), |i| link(&private[i]));
        let prepared: Vec<_> = links.into_iter().flatten().collect();
        if let Some(started) = started
            && env::var_os("JATO_LOG").is_some()
        {
            crate::command::log(
                "state-links",
                format_args!(
                    "temps={} linked={} workers={workers} link_us={}",
                    private.len(),
                    prepared.len(),
                    started.elapsed().as_micros()
                ),
            );
        }
        // Authenticate the selection against the final manifest key before
        // taking the writer. No separate publication can race eviction.
        let (markers, launch) = beside_build(&key, record, secondary);
        outputs.truncate(private_count);
        let entry = PreparedEntry {
            key,
            recipe: *recipe,
            cost_ms,
            limit,
            manifest,
            linked,
            unique,
            private: outputs,
            prepared,
            recheck: recheck.into_inner(),
            checkout: crate::why::admission_checkout(&dir),
            markers,
            launch,
        };
        let mut prepared_cleanup = PreparedCleanup {
            env: &self.env,
            tables: &self.tables,
            objects: &self.objects,
            prepared: &entry.prepared,
            active: true,
        };
        let item = Submission {
            entry: &entry,
            producer,
            record: record.into(),
            detail,
            secondary,
            files: Files::Local(staged),
            counts: &self.counts,
            used: &self.used,
            noted: &self.noted,
        };
        let result = self.submit(item, queue)?;
        if let Publication::Declined(outcome) = result {
            return Ok(outcome);
        }
        prepared_cleanup.active = false;
        drop(prepared_cleanup);
        self.counts.clear();
        self.used.clear();
        self.noted.clear();
        let Publication::New {
            reasked: reasked_1h,
            sweep,
            given_up,
            ..
        } = result
        else {
            return Ok(CommitOutcome::Stored(key));
        };
        self.given_up = given_up;
        self.stamps.note_publication(producer, reasked_1h);
        self.remember_build_location(&key, record);
        self.run_inline_sweep(sweep);
        if reasked_1h {
            self.count(
                if record.is_build_manifest() {
                    "build_evicted_reasked_1h"
                } else {
                    "evicted_reasked_1h"
                },
                1,
            );
        }
        if let Some(remote) = self.remote.clone()
            && !remote.readonly
            && !record.is_first_look()
        {
            let digests = entry.linked.as_chunks::<32>().0;
            let push = || {
                let packed = self
                    .packed_objects(digests.iter())?
                    .context("objects evicted before upload")?;
                let files: Vec<_> = digests.iter().zip(packed).collect();
                remote.push_entry(&dir, recipe, &key, &entry.manifest, detail, cost_ms, &files)
            };
            match push() {
                Ok(()) => self.count("remote_push", 1),
                Err(e) => crate::command::log("remote", format_args!("push failed: {e:#}")),
            }
        }
        Ok(CommitOutcome::Stored(key))
    }

    /// An uncontended caller proceeds immediately. Peers in the same
    /// session can join only until the writer arrives. No worker hands
    /// over a private file, or returns to Cargo before a committed result.
    fn sync_worker(&self) -> Option<&index::SyncWorker> {
        if self.standalone_probe {
            return None;
        }
        self.shared.as_ref()?.sync_worker.as_ref()
    }

    fn submit(
        &self,
        item: Submission<'_>,
        queue: &mut Option<crate::ofd_lock::OfdLock>,
    ) -> Result<Publication> {
        let mut others = Vec::new();
        #[cfg(target_os = "linux")]
        let mut hits = None;
        let mut writer = None;
        if !self.standalone_probe
            && let Some(shared) = &self.shared
            && let Some(bytes) = item.batch_size()
        {
            let mut completion = None;
            match shared.enroll_publication(&self.env, bytes, || {
                let (reply, rx) = std::sync::mpsc::channel();
                completion = Some(rx);
                JointWrite::Publish {
                    limit: item.entry.limit,
                    apply: item.offer(),
                    reply,
                }
            }) {
                None => {
                    if let Ok(result) = completion.unwrap().recv() {
                        // Joined replies are sent only after commit.
                        drop(queue.take());
                        self.stamps
                            .add_counter(crate::stamps::Counter::index_publish_joined as usize, 1);
                        return Ok(result);
                    }
                    self.stamps
                        .add_counter(crate::stamps::Counter::index_publish_retry as usize, 1);
                }
                Some(mut waiting) => {
                    self.flush_ahead_of_sync();
                    writer = Some(WriteGuard::begin(&self.env, &self.dir, "publish")?);
                    let batch = waiting.take().unwrap();
                    #[cfg(target_os = "linux")]
                    {
                        hits = shared.hit_plans.take_for(&batch);
                    }
                    others = batch.joined;
                }
            }
        }
        #[cfg(target_os = "linux")]
        let plans = hits
            .as_ref()
            .map_or(&[][..], |(b, _)| b.joined.as_flattened());
        #[cfg(not(target_os = "linux"))]
        let plans = &[];
        if !others.is_empty() || !plans.is_empty() {
            let Files::Local(files) = &item.files else {
                unreachable!()
            };
            let staged: Vec<_> = files.iter().map(OfferedFile::from).collect();
            let attempt = Submission {
                files: Files::Offered(&staged),
                ..item
            };
            let result = self
                .group(writer.take().unwrap(), Some(attempt), others, plans, queue)
                .map(|first| first.expect("publisher led the batch"));
            #[cfg(target_os = "linux")]
            if let Some((hits, _order)) = hits {
                // The transaction and its rollback guard have both finished.
                // A refused or aborted publication cannot lose a valid hit.
                let count = hits.joined.len() as u64;
                let counter = if result
                    .as_ref()
                    .is_ok_and(|r| !matches!(r, Publication::Declined(_)))
                {
                    crate::stamps::Counter::index_plan_joined
                } else {
                    HitPlans::publish(self, hits, None, false);
                    crate::stamps::Counter::index_plan_retry
                };
                self.stamps.add_counter(counter as usize, count);
            }
            match result {
                Ok(result) => return Ok(result),
                Err(e) => {
                    self.stamps
                        .add_counter(crate::stamps::Counter::index_publish_retry as usize, 1);
                    crate::command::log(
                        "index-writer",
                        format_args!("retrying publications separately: {e:#}"),
                    );
                }
            }
        }
        let is_build = matches!(item.secondary, RecordIndex::Build { .. });
        let mut wg = if let Some(wg) = writer {
            wg
        } else if self.standalone_probe {
            WriteGuard::try_begin(&self.env, &self.dir, "publish")?
                .context("index writer busy during compiler version query")?
        } else {
            if !is_build {
                self.flush_ahead_of_sync();
            }
            WriteGuard::begin(&self.env, &self.dir, "publish")?
        };
        let mut guard = CommitGuard::new(&self.objects);
        // Unit publishers overlap steady sync with Cargo on the sync worker.
        // Whole-build publications happen after Cargo exits: defer non-forced
        // steady syncs so the command does not stall behind `fdatasync`, while
        // keeping forced trims synced immediately.
        let policy = if is_build {
            index::SyncPolicy::DeferSteady
        } else {
            self.sync_worker()
                .map_or(index::SyncPolicy::Inline, index::SyncPolicy::Worker)
        };
        let result = self.insert_submission(&mut wg, &mut guard, item)?;
        if !matches!(result, Publication::Declined(_)) {
            #[cfg(target_os = "linux")]
            wg.offer_removals(&self.tables, &self.dir)?;
            wg.finish_with_policy(&self.env, &self.stamps, result.force(), policy, move || {
                guard.commit();
                drop(queue.take());
            })?;
        }
        Ok(result)
    }

    /// A refresh leader has already applied its own update. In either
    /// direction, apply followers in order under one rollback guard.
    fn group(
        &self,
        wg: WriteGuard<'_>,
        leader: Option<Submission<'_>>,
        others: Vec<JointWrite>,
        restored: &[PlanWrite],
        queue: &mut Option<crate::ofd_lock::OfdLock>,
    ) -> Result<Option<Publication>> {
        // Keep follower reply senders outliving `wg` and `guard` so any
        // rollback unlinks claimed/installed files under the writer lock
        // before waking followers to retry.
        let mut replies = Vec::new();
        #[cfg(target_os = "linux")]
        let mut refreshed = Vec::new();
        let mut abandoned = Vec::new();
        let mut remaining = others;
        remaining.reverse();
        let mut wg = wg;
        let mut guard = CommitGuard::new(&self.objects);
        let mut limit = leader.as_ref().map(|item| item.entry.limit);
        // Only plans, scripts and saved state can join a group.
        let sync = self.sync_worker();
        let mut first = leader
            .map(|item| self.insert_submission(&mut wg, &mut guard, item))
            .transpose()?;
        if matches!(first, Some(Publication::Declined(_))) {
            return Ok(first);
        }
        while let Some(queued) = remaining.pop() {
            let (budget, apply) = match queued {
                JointWrite::Publish {
                    limit,
                    apply,
                    reply,
                } => {
                    abandoned.push(reply);
                    (limit, apply)
                }
                #[cfg(target_os = "linux")]
                JointWrite::Refresh(update, done) => {
                    refreshed.push(done);
                    update.apply(self, &mut wg.tx)?;
                    continue;
                }
            };
            // The writer may have retired a few unrelated variants.
            // Keep the scan bounded. A worker needing a retired object
            // must retry after this writer has closed.
            // Stop at the first hard capacity breach. Even then we only
            // need to recover headroom once for the whole transaction.
            let group_limit = *limit.get_or_insert(budget);
            if !wg.can_append() || index::usage_rw(&wg.tx, &self.tables)? > group_limit {
                break;
            }
            // A different limit or a claim for an object that is leaving
            // this transaction disqualifies just this publication. Both
            // checks precede any mutation by that worker. Keep checking
            // its siblings under the same size and retirement bounds.
            if budget != group_limit {
                continue;
            }
            wg.begin_next_publication();
            let Some(result) = apply(self, &mut wg, &mut guard)? else {
                continue;
            };
            ensure!(
                !matches!(result, Publication::Declined(_)),
                "queued item lost an object or exceeded the budget"
            );
            let reply = abandoned.pop().expect("reply pushed before apply");
            replies.push((reply, result));
        }
        self.write_plans(&mut wg.tx, restored)?;
        // Delaying the capacity trim lets every entry claim its objects
        // before we schedule any eviction unlinks. If all entries already
        // existed, a refresh alone does not start maintenance.
        let mut force = false;
        if let Some(Publication::New { sweep, .. }) = first
            .iter_mut()
            .chain(replies.iter_mut().map(|(_, result)| result))
            .find(|p| matches!(p, Publication::New { .. }))
        {
            let limit = limit.expect("new publication has a budget");
            let evicted = evict_with_headroom(
                &mut wg,
                &self.tables,
                &self.dir,
                limit,
                trim_target(limit),
                true,
                now(),
            )?;
            *sweep = InlineSweep::reserve(&mut wg.tx, &self.tables, evicted.entries > 0);
            force = evicted.force_sync;
            wg.record_group_eviction(evicted);
        }
        #[cfg(target_os = "linux")]
        wg.offer_removals(&self.tables, &self.dir)?;
        wg.finish_unit(&self.env, &self.stamps, force, sync, || {
            guard.commit();
            drop(queue.take());
            // The rows are visible and no rollback can touch the files.
            // Wake joined workers before the periodic sync and cleanup.
            // On an aborted commit, `guard` drops here under the writer lock
            // while `replies` and `refreshed` drop only after `wg` releases it.
            for (reply, result) in replies.drain(..) {
                let _ = reply.send(result);
            }
            #[cfg(target_os = "linux")]
            for done in refreshed.drain(..) {
                let _ = done.send(());
            }
        })?;
        Ok(first)
    }

    fn insert_submission(
        &self,
        wg: &mut WriteGuard<'_>,
        guard: &mut CommitGuard<'_>,
        item: Submission<'_>,
    ) -> Result<Publication> {
        let Submission {
            entry,
            producer,
            record,
            detail,
            secondary,
            mut files,
            counts,
            used,
            noted,
        } = item;
        let key = entry.key;
        let recipe = &entry.recipe;
        let cost_ms = entry.cost_ms;
        let dir = &self.dir;
        let checkout = entry.checkout;
        let limit = entry.limit;
        let manifest = &entry.manifest;
        let linked = &entry.linked;
        let digests = linked.as_chunks::<32>().0;
        let private = &entry.private;
        let unique = &entry.unique;
        let metadata_bytes = (manifest.len() + detail.len()) as u64;
        let object_limit = limit / 2 - metadata_bytes;
        let recheck = entry.recheck;
        let launch = &entry.launch;
        let markers = &entry.markers;
        let write_secondary = |tx: &mut crate::mdbx::RwTxn<'_>| match secondary {
            RecordIndex::Plans(plans) => self.write_plans(tx, plans),
            #[cfg(target_os = "linux")]
            RecordIndex::Script {
                out,
                stdout,
                program,
            } => {
                if tx.exists(self.tables.entries, &key)? {
                    let value =
                        crate::scripts_cache::plan_input_value(&stdout, recipe, &key, &program);
                    index::aux_put(
                        tx,
                        &self.tables,
                        index::AUX_KIND_SCRIPT_INPUTS,
                        &out,
                        now() / 1_000_000,
                        &value,
                    )?;
                }
                Ok(())
            }
            RecordIndex::State { origin, .. } => {
                if let Some(path) = origin
                    && tx.exists(self.tables.entries, &key)?
                {
                    index::aux_put(
                        tx,
                        &self.tables,
                        index::AUX_KIND_STATE_ORIGIN,
                        &key,
                        now() / 1_000_000,
                        path.as_os_str().as_bytes(),
                    )?;
                }
                Ok(())
            }
            RecordIndex::Build {
                env_tag,
                kind,
                only_there,
                ..
            } => {
                // These describe the last publication, even when it was
                // immediately evicted. A later writer must not race them.
                self.write_note(tx, b"unrecorded", None)?;
                self.write_note(tx, b"only_there", only_there)?;
                // Capacity eviction can retire this very entry. Never
                // replace a usable seed with a reference to a missing key.
                if tx.exists(self.tables.entries, &key)? {
                    index::note_build(
                        tx,
                        &self.tables,
                        recipe,
                        &key,
                        record.outputs.len(),
                        &env_tag,
                        kind,
                        now(),
                    )?;
                    let launch_key = crate::direct_exec::exec_key(&key);
                    if let Some(value) = launch {
                        let at = (now() / 1_000_000) as u64;
                        crate::plans::put(tx, &self.tables, &launch_key, value, at)?;
                    } else {
                        // Republishing without a launch must retire any
                        // earlier capture, even if the binary is unchanged.
                        crate::plans::del(tx, &self.tables, &launch_key)?;
                    }
                    index::clear_other_selection(
                        tx,
                        &self.tables,
                        &key,
                        markers.as_ref().map(|(kind, _)| *kind),
                    )?;
                    if let Some((kind, payload)) = markers {
                        index::aux_put(tx, &self.tables, *kind, &key, now() / 1_000_000, payload)?;
                    }
                }
                Ok(())
            }
        };
        // Charge only the net change before enforcing capacity. Keep
        // sessions a concurrent publisher added while this one staged.
        let replace_state = match secondary {
            RecordIndex::State { replace, .. } if !replace.is_empty() => Some((&key, replace)),
            _ => None,
        };
        // The writer queue can outlast the entire eviction protection
        // interval. Start the entry's age only once we can publish it.
        let time = now();
        // A newly supplied path may repair the very object a failing
        // reader is about to retire. Give a repair a fresh entry ID even
        // if every byte of the recorded result is unchanged.
        let supplied = recheck || !entry.prepared.is_empty();
        // A key covers the observations, not the files this invocation
        // wrote. Cargo can refresh .rustc_info.json under the same key.
        // If just the metadata changed, leave the object references alone.
        // A change that could exceed the budget still goes through eviction.
        let prior = wg
            .tx
            .get(self.tables.entries, &key)?
            .and_then(index::EntryRow::decode);
        let previous = prior.is_some();
        let exact =
            previous && wg.tx.get(self.tables.entry_manifest, &key)? == Some(manifest.as_slice());
        let existing = !supplied
            && (exact
                || if let Some(row) = prior {
                    let growth = metadata_bytes.saturating_sub(row.meta_len);
                    (growth == 0
                        || (growth <= 4096
                            && index::get_counter_rw(&wg.tx, &self.tables, b"bytes")?.max(0)
                                as u64
                                <= limit.saturating_sub(growth)))
                        && wg
                            .tx
                            .get(self.tables.entry_outputs, &row.id.to_be_bytes())?
                            == Some(linked.as_slice())
                } else {
                    false
                });
        // Check for concurrently evicted borrowed outputs and oversized new
        // payloads before claiming prepared links. Declining early avoids
        // statting or tracking prepared objects under the writer lock;
        // `PreparedCleanup` unlinks unindexed links in parallel after `wg`
        // drops.
        if !existing {
            let mut missing = Vec::new();
            let mut new_bytes = 0u64;
            for digest in digests {
                if !wg.tx.exists(self.tables.objects, digest)? {
                    if let Some(&i) = unique.get(digest)
                        && files.info(i).private
                    {
                        new_bytes = new_bytes.saturating_add(files.info(i).stored);
                    } else {
                        missing.push(*digest);
                    }
                }
            }
            if !missing.is_empty() {
                wg.mark(|p| &mut p.check);
                return Ok(Publication::Declined(CommitOutcome::Missing(missing)));
            }
            if new_bytes > object_limit {
                wg.mark(|p| &mut p.check);
                return Ok(Publication::Declined(CommitOutcome::TooLarge));
            }
        }
        let mut placed = HashSet::with_capacity(entry.prepared.len());
        for object in &entry.prepared {
            let digest = object.digest;
            // Check before validating our unindexed link. A retiring
            // writer can still be unlinking that name after commit.
            wg.protect_new(&digest)?;
            if object.claim(&wg.tx, &self.tables, guard)? {
                placed.insert(digest);
            }
        }
        wg.mark(|p| &mut p.claim);
        // Decide which objects need index rows before consuming any
        // temporary files. On a miss, roll back the prepared links and
        // retain the temporary names for the retry.
        let mut insert = Vec::new();
        let mut refills = Vec::new();
        let mut missing = Vec::new();
        let mut new_bytes = 0u64;
        let mut inserted = index::NewObjects::default();
        let mut check = |digest: &Digest| -> Result<()> {
            // A successfully claimed link was absent from this very
            // transaction. No object rows have been inserted since.
            if !placed.contains(digest)
                && let Some(mut row) = index::ObjectRow::lookup(&wg.tx, &self.tables, digest)?
            {
                // An intact row can still be shared by other commands
                // after a failed restore removed its damaged file. A
                // matching hard link already fills a vacant path. For
                // other encodings install our verified copy below.
                if let Some(&i) = unique.get(digest) {
                    let out = files.info(i);
                    if out.private
                        && (recheck || row.packed != out.packed || row.stored != out.stored)
                        && self.needs_refill(digest, &row)?
                    {
                        new_bytes = new_bytes.saturating_add(out.stored.saturating_sub(row.stored));
                        row = row.refill(
                            &mut wg.tx,
                            &self.tables,
                            digest,
                            out.size,
                            out.stored,
                            out.packed,
                        )?;
                        refills.push(i);
                    }
                }
                if !existing {
                    inserted.retain(digest, row);
                }
                return Ok(());
            }
            ensure!(!existing, "missing object row for existing entry");
            let Some(&i) = unique.get(digest) else {
                missing.push(*digest);
                return Ok(());
            };
            let output = files.info(i);
            // No row remains for a file reused at staging. A file now
            // bearing that name could belong to an uncommitted writer.
            // Restage from the actual output outside this transaction.
            if !output.private {
                missing.push(*digest);
            } else {
                // Indexed digests are never in a pending batch. Only
                // protect unindexed files we are about to install and
                // have not already claimed above.
                if !placed.contains(digest) {
                    wg.protect_new(digest)?;
                }
                // Eviction since the read snapshot can change the charge.
                new_bytes = new_bytes.saturating_add(output.stored);
                insert.push(i);
            }
            Ok(())
        };
        if existing {
            // A concurrent or repeated publication can be the first to
            // supply a replacement. Repair those objects without adding
            // references or revisiting the rest of the existing manifest.
            for &i in private {
                check(&files.info(i).digest)?;
            }
        } else {
            for digest in digests {
                check(digest)?;
            }
        }
        if !missing.is_empty() {
            return Ok(Publication::Declined(CommitOutcome::Missing(missing)));
        }
        if new_bytes > object_limit {
            return Ok(Publication::Declined(CommitOutcome::TooLarge));
        }
        wg.mark(|p| &mut p.check);
        for i in refills {
            let out = files.owner(i)?;
            let temp = out.temp.as_ref().context("missing staged refill")?;
            guard.install(temp, object_path(dir, &out.digest, out.packed))?;
        }
        if existing {
            // Coalesce bursts at the head of one recipe. Avoid dirtying
            // both order indexes for each duplicate while preserving
            // subsecond order between distinct variants.
            let recent = if let Some(row) = prior
                && (0..1_000_000).contains(&time.saturating_sub(row.used))
            {
                let mut cursor = wg.tx.scan(self.tables.entries_by_recipe)?;
                cursor
                    .set_range(recipe)?
                    .is_some_and(|(_, value)| value.get(..32) == Some(&key))
            } else {
                false
            };
            if !recent {
                index::touch_entry(&mut wg.tx, &self.tables, &key, time)?;
            }
            if !exact {
                index::refresh_record(
                    &mut wg.tx,
                    &self.tables,
                    &key,
                    manifest,
                    detail,
                    cost_ms,
                    record.build,
                )?;
            }
            index::write_bookkeeping(&mut wg.tx, &self.tables, counts, used, noted, time)?;
            let mut replaced = index::Removals::default();
            if let Some(replace) = replace_state {
                replaced.replace_state(
                    &mut wg.tx,
                    &self.tables,
                    dir,
                    recipe,
                    replace,
                    &mut HashMap::new(),
                )?;
            }
            if replaced.entries > 0 {
                wg.record_removals(replaced, Default::default());
            }
            write_secondary(&mut wg.tx)?;
            return Ok(Publication::Refreshed);
        }
        let entry_id = index::next_entry_id(&mut wg.tx, &self.tables)?;
        let metadata = ENTRY_OVERHEAD + metadata_bytes;
        let mut charge = metadata;
        for i in insert {
            let output = files.info(i);
            if !placed.contains(&output.digest)
                && let Some(temp) = files.owner(i)?.temp.take()
            {
                let path = object_path(dir, &output.digest, output.packed);
                let moved = guard.install(&temp, path);
                if let Err(e) = moved {
                    let _ = fs::remove_file(&temp);
                    return Err(e.into());
                }
            }
            inserted.insert(
                &mut wg.tx,
                &self.tables,
                &output.digest,
                output.size,
                output.stored,
                output.packed,
            )?;
            charge += output.stored;
        }
        wg.mark(|p| &mut p.insert);
        let Some(mut links) =
            inserted.link_entry_outputs(&mut wg.tx, &self.tables, entry_id, linked)?
        else {
            anyhow::bail!("an output was evicted while it was being recorded");
        };
        if previous {
            links.retire_previous(&mut wg.tx, &self.tables, dir, &key, &inserted)?;
        }
        index::write_entry(
            &mut wg.tx,
            &self.tables,
            entry_id,
            &key,
            recipe,
            time,
            cost_ms,
            manifest,
            detail,
        )?;
        wg.mark(|p| &mut p.link);
        let entry_stored_bytes = links.stored;
        // A recorded build is weighed by the files only it holds when it
        // is considered (`retain.rs`). This row is what a Jato from before
        // that reads: everything the build names, never its metadata
        // alone, which kept every build for a day whatever it held.
        let lru_bytes = if record.build && !crate::retain::enabled() {
            metadata
        } else {
            entry_stored_bytes.max(metadata)
        };
        index::set_entry_lru_bytes(
            &mut wg.tx,
            &self.tables,
            entry_id,
            &key,
            recipe,
            time,
            cost_ms,
            lru_bytes,
        )?;
        let (given_up, scale) = if crate::retain::enabled() {
            let given_up = crate::retain::published(
                &mut wg.tx,
                &self.tables,
                entry_id,
                &key,
                recipe,
                linked,
                &record.inputs,
                &storage::label(record),
                cost_ms,
                time,
                crate::retain::Origin::Made,
            )?;
            let scale = crate::retain::variant_scale(
                &wg.tx,
                &self.tables,
                recipe,
                crate::retain::kind_of(linked),
                time,
            )?;
            (given_up, scale)
        } else {
            (None, 1.0)
        };
        index::add_counter(&mut wg.tx, &self.tables, b"bytes", charge as i64)?;
        storage::note(
            &mut wg.tx,
            self.tables.storage_minutes,
            time,
            checkout,
            producer,
            metadata,
            record,
            inserted.sizes,
        )?;
        wg.mark(|p| &mut p.storage);
        // Keep a size- and learning-aware bounded history for each command line.
        let variants = variants_for_record(record, entry_stored_bytes, charge, limit, scale);
        let variants = if producer == crate::incremental::PRODUCER {
            variants.min(crate::incremental::VARIANTS)
        } else {
            variants
        };
        let trimmed = links.remembering(time).trim_recipe_variants(
            &mut wg.tx,
            &self.tables,
            dir,
            recipe,
            variants,
            replace_state,
        )?;
        let reasked_1h =
            index::take_evicted_key_within(&mut wg.tx, &self.tables, &key, time, 3_600_000_000)?;
        // Offered files belong to a group whose writer handles capacity
        // and reserves the periodic sweep after the last insertion.
        let grouped = matches!(files, Files::Offered(_));
        let evicted = if grouped {
            index::Removals::default()
        } else {
            evict_with_headroom(wg, &self.tables, dir, limit, trim_target(limit), true, time)?
        };
        index::expire_old_ran(&mut wg.tx, &self.tables, time - index::RAN_MAX_AGE_US, 64)?;
        let sweep = if grouped || self.standalone_probe && evicted.entries == 0 {
            // Leave the periodic stray scan due for a storing build.
            None
        } else {
            InlineSweep::reserve(&mut wg.tx, &self.tables, evicted.entries > 0)
        };
        let force = evicted.force_sync;
        wg.record_removals(trimmed, evicted);
        index::write_bookkeeping(&mut wg.tx, &self.tables, counts, used, noted, time)?;
        write_secondary(&mut wg.tx)?;
        Ok(Publication::New {
            reasked: reasked_1h,
            sweep,
            force,
            given_up,
        })
    }

    // ---- bookkeeping ------------------------------------------------------

    /// Publish pending bookkeeping. `libmdbx` recycles retired pages and syncs
    /// automatically under `SAFE_NOSYNC` (zero WAL checkpoints needed).
    pub fn settle(&mut self) {
        self.flush();
    }

    /// A completed command can defer recency and sweep hints when the
    /// writer is busy. A counter or run marker requires a commit. Include
    /// any usage update in that same transaction and retry bookkeeping on
    /// drop if the commit fails. Return whether we skipped optional work.
    pub fn settle_build(&mut self, usage: Option<TargetUsage<'_>>) -> bool {
        let usage = usage.and_then(|u| Some((index::encode_target_path(u.target)?, u)));
        if usage.is_none() && self.pending_updates() == 0 {
            return false;
        }
        let required = self.requires_commit();
        let result = (|| -> Result<bool> {
            let mut wg = if required {
                WriteGuard::begin(&self.env, &self.dir, "bookkeeping")?
            } else {
                let Some(writer) = WriteGuard::try_begin(&self.env, &self.dir, "hit_usage")? else {
                    if let Some((_, usage)) = usage {
                        usage.defer(&self.stamps);
                    }
                    return Ok(true);
                };
                writer
            };
            let time = now();
            index::write_bookkeeping(
                &mut wg.tx,
                &self.tables,
                &self.counts,
                &self.used,
                &self.noted,
                time,
            )?;
            self.write_unit_reasons(&mut wg.tx)?;
            if let Some((key, usage)) = usage {
                index::record_target(
                    &mut wg.tx,
                    &self.tables,
                    &key,
                    usage.dirs,
                    usage.bytes,
                    usage.at,
                    true,
                )?;
                index::expire_targets(&mut wg.tx, &self.tables, time / 1_000_000)?;
            }
            wg.commit_deferred(&self.env, &self.stamps)?;
            Ok(false)
        })();
        // Never retry an optional update in Drop. Doing so would silently
        // queue for the very writer we stepped around.
        if !required || result.is_ok() {
            self.finish_unit_reasons(matches!(result, Ok(false)));
            self.counts.clear();
            self.noted.clear();
            self.used.clear();
        }
        result.unwrap_or_else(|e| {
            crate::command::log("cache", format_args!("could not settle build: {e:#}"));
            false
        })
    }

    fn pending_updates(&self) -> usize {
        self.counts.len() + self.used.len() + self.noted.len() + self.unit_reason_count()
    }

    fn requires_commit(&self) -> bool {
        !self.counts.is_empty() || !self.noted.is_empty()
    }

    /// Parallel test binaries can share recency writes at the end of
    /// the run. Bound the pending updates per worker, and still commit
    /// run markers and required counters before taking another request.
    #[cfg(target_os = "linux")]
    pub(crate) fn flush_test_updates_if_needed(&mut self) {
        if self.requires_commit() || self.pending_updates() >= 64 {
            self.flush();
        }
    }

    pub fn flush(&mut self) {
        Self::flush_pool(std::slice::from_mut(self));
    }

    /// Compiler stores used by one Cargo command share the same index. At
    /// shutdown, avoid a separate trip through the global writer queue for
    /// each one. Never combine different environments or grow a transaction
    /// without bound. An oversized store still flushes on its own as before.
    pub(crate) fn flush_pool(mut stores: &mut [Self]) -> FlushStats {
        const MAX_UPDATES: usize = 1024;
        const MAX_STORES: usize = 64;
        let mut stats = FlushStats::default();
        while let Some(start) = stores.iter().position(|s| s.pending_updates() != 0) {
            let remaining = &mut stores[start..];
            let first = &remaining[0];
            let mut updates = first.pending_updates();
            let mut len = 1;
            stats.pending += 1;
            for next in remaining.iter().take(MAX_STORES).skip(1) {
                let n = next.pending_updates();
                if updates + n > MAX_UPDATES || !first.env.same_index(&next.env) {
                    break;
                }
                stats.pending += usize::from(n != 0);
                updates += n;
                len += 1;
            }
            let (batch, rest) = remaining.split_at_mut(len);
            stats.batches += 1;
            if let Err(e) = Self::flush_batch(batch, &mut stats) {
                // No store has been cleared. Drop will retry each one alone.
                stats.failed += 1;
                crate::command::log("cache", format_args!("could not flush bookkeeping: {e:#}"));
            }
            stores = rest;
        }
        stats
    }

    fn flush_batch(stores: &mut [Self], stats: &mut FlushStats) -> Result<()> {
        let first = &stores[0];
        let requested = std::time::Instant::now();
        let writer = if stores.iter().any(Self::requires_commit) {
            WriteGuard::begin(&first.env, &first.dir, "bookkeeping").map(Some)
        } else {
            let operation = if stores.iter().all(|s| s.used.is_empty()) {
                "reason"
            } else {
                "hit_usage"
            };
            WriteGuard::try_begin(&first.env, &first.dir, operation)
        };
        stats.wait += requested.elapsed();
        let Some(mut wg) = writer? else {
            // Do not retry optional work when the stores close.
            stats.skipped += usize::from(stores.iter().any(|s| !s.used.is_empty()));
            for store in stores {
                store.finish_unit_reasons(false);
                store.used.clear();
            }
            return Ok(());
        };
        let time = now();
        for store in stores.iter() {
            store.write_unit_reasons(&mut wg.tx)?;
            index::write_bookkeeping(
                &mut wg.tx,
                &first.tables,
                &store.counts,
                &store.used,
                &store.noted,
                time,
            )?;
        }
        wg.commit_deferred(&first.env, &first.stamps)?;
        for store in stores {
            store.finish_unit_reasons(true);
            store.counts.clear();
            store.used.clear();
            store.noted.clear();
        }
        Ok(())
    }

    /// Evict down to `requested` bytes (or to the budget) and sweep any strays,
    /// RA targets, and earlier cache formats on demand. Normal operation never
    /// requires calling this because eviction, stamp replacement, page
    /// recycling, and shard stray sweeps all happen inline as you go.
    pub fn prune(&mut self, requested: Option<u64>) -> Result<PruneReport> {
        let limit = match requested {
            Some(limit) => limit,
            None => self.budget()?,
        };
        let dir = self.dir.clone();
        let evicted = {
            let mut wg = WriteGuard::begin(&self.env, &self.dir, "prune")?;
            // Sweep against the committed view. After trimming, an old
            // object could look stray even though an abort still needs it.
            sweep_strays(&wg.tx, &self.tables, &dir)?;
            let time = now();
            let evicted =
                evict_with_headroom(&mut wg, &self.tables, &dir, limit, limit, false, time)?;
            index::expire_old_ran(
                &mut wg.tx,
                &self.tables,
                time - index::RAN_MAX_AGE_US,
                usize::MAX,
            )?;
            let count = evicted.entries;
            wg.record_removals(Default::default(), evicted);
            wg.commit_and_sync_now(&self.env, &self.stamps)?;
            count
        };
        let ra_sweep = crate::sweep::sweep_ra_targets(&dir, &HashSet::new());
        #[cfg(target_os = "linux")]
        {
            crate::diag::OVERLAYS.prune(&dir, None);
            crate::direct_test::overlays().prune(&dir, None);
        }
        if limit == 0 {
            // Whoever clears the cache means all it knew, wherever it is.
            crate::kept::forget_all(&dir)?;
            // A local budget of zero is not a request to clear another disk.
            if requested == Some(0)
                && let Some(attic) = &self.attic
            {
                attic.clear()?;
            }
        }
        if limit == 0
            && let Ok(pool) = Directory::in_cache(&dir, "direct-test")
        {
            let _ = fs::remove_dir_all(pool.anchored().join("shared"));
        }
        let damaged_bytes = remove_damaged_indexes(&dir, (limit > 0).then(damaged_max_age_secs));
        Ok(PruneReport {
            evicted,
            earlier_bytes: remove_earlier_formats(&dir, None),
            damaged_bytes,
            stamps_removed: 0,
            ra_sweep,
        })
    }

    pub fn measure_disk(&self, helper: &[std::ffi::OsString]) -> Result<()> {
        #[allow(clippy::unnecessary_cast)]
        let btrfs = filesystem(&self.dir).is_some_and(|info| info.f_type as i64 == 0x9123_683e);
        let sample = storage::sample(&self.dir, btrfs, helper)?;
        let encoded = serde_json::to_string(&sample)?;
        let mut wg = WriteGuard::begin(&self.env, &self.dir, "disk_sample")?;
        wg.tx
            .put(self.tables.settings, b"disk_sample", encoded.as_bytes())?;
        wg.commit_synced(&self.env, &self.stamps)?;
        Ok(())
    }

    fn target_records(
        &self,
        ro: &crate::mdbx::RoTxn<'_>,
        target: Option<&Path>,
    ) -> Result<Vec<TargetIncremental>> {
        let mut rows = Vec::new();
        let mut add = |key: &[u8], value: &[u8]| {
            if value.len() == 32
                && let Ok(path) = std::str::from_utf8(key)
            {
                rows.push(TargetIncremental {
                    path: path.to_owned(),
                    dirs: u64::from_le_bytes(value[0..8].try_into().unwrap()),
                    bytes: u64::from_le_bytes(value[8..16].try_into().unwrap()),
                    updated_unix_seconds: i64::from_le_bytes(value[16..24].try_into().unwrap())
                        .max(0) as u64,
                });
            }
        };
        if let Some(target) = target {
            // The caller canonicalized this path before opening the snapshot.
            let key = target.as_os_str().as_encoded_bytes();
            if key.len() <= index::MAX_TARGET_PATH_BYTES
                && let Some(value) = ro.get(self.tables.targets, key)?
            {
                add(key, value);
            }
        } else {
            let mut cur = ro.cursor(self.tables.targets)?;
            let mut item = cur.first()?;
            while let Some((key, value)) = item {
                add(key, value);
                item = cur.next()?;
            }
        }
        Ok(rows)
    }

    /// Existing tracked target directories plus shared analyzer targets,
    /// deduplicated by canonical path. Release the snapshot before any walk.
    pub fn tracked_target_paths(&self) -> Result<Vec<PathBuf>> {
        let records = self.target_records(&self.env.begin_ro()?, None)?;
        Ok(self.existing_targets(&records))
    }

    fn existing_targets(&self, records: &[TargetIncremental]) -> Vec<PathBuf> {
        let ra_root = crate::sweep::ra_target_root(&self.dir);
        let ra_root_canon = fs::canonicalize(&ra_root).unwrap_or_else(|_| ra_root.clone());
        let mut seen: HashSet<PathBuf> = HashSet::new();
        let mut out: Vec<PathBuf> = Vec::new();
        let mut push_if_new = |p: PathBuf| {
            if !p.is_dir() {
                return;
            }
            let canon = fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
            if canon == ra_root_canon || p == ra_root {
                return;
            }
            if seen.insert(canon) {
                out.push(p);
            }
        };
        for row in records {
            push_if_new(PathBuf::from(&row.path));
        }
        if let Ok(entries) = fs::read_dir(&ra_root) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() && !p.is_symlink() {
                    push_if_new(p);
                }
            }
        }
        out.sort();
        out
    }

    /// The workspace report needs only these two keys. In particular, do
    /// not wait for compiler admission while explaining a stalled build.
    pub fn build_notes(&self) -> Result<BuildNotes> {
        Ok(self.notes_in(&self.env.begin_ro()?))
    }

    fn notes_in(&self, ro: &crate::mdbx::RoTxn<'_>) -> BuildNotes {
        BuildNotes {
            unrecorded: noted_in(ro, &self.tables, b"unrecorded"),
            only_there: noted_in(ro, &self.tables, b"only_there"),
        }
    }

    #[cfg(test)]
    pub fn stats(&self, recent: bool) -> Result<Stats> {
        self.stats_with_target(recent, None)
    }

    /// What the cache holds, by the kind of command that produced each
    /// result and by how long ago it was last used: how many results, what
    /// they are charged, and how much of the stored content nothing else
    /// refers to. Read from one snapshot of the index.
    pub fn holdings(&self) -> Result<Holdings> {
        struct Object {
            stored: u64,
            kinds: u16,
            refs: u32,
            owner: u64,
        }
        let ro = self.env.begin_ro()?;
        let now = now();
        let mut objects: HashMap<Digest, Object> = HashMap::new();
        {
            let mut cur = ro.cursor(self.tables.objects)?;
            let mut item = cur.first()?;
            while let Some((k, v)) = item {
                if let (Ok(digest), Some(row)) = (Digest::try_from(k), index::ObjectRow::decode(v))
                {
                    objects.insert(
                        digest,
                        Object {
                            stored: row.stored,
                            kinds: 0,
                            refs: 0,
                            owner: 0,
                        },
                    );
                }
                item = cur.next()?;
            }
        }
        // id -> (kind, idle bucket, charged bytes, cost)
        let mut entries: HashMap<u64, (usize, usize, u64, u64)> = HashMap::new();
        {
            let mut cur = ro.cursor(self.tables.entries_by_lru)?;
            let mut item = cur.first()?;
            while let Some((k, v)) = item {
                if k.len() == 16 && (v.len() == 72 || v.len() == 80) {
                    let used =
                        u64::from_be_bytes(k[0..8].try_into().unwrap()).min(i64::MAX as u64) as i64;
                    let id = u64::from_be_bytes(k[8..16].try_into().unwrap());
                    let cost = i64::from_le_bytes(v[64..72].try_into().unwrap()).max(0) as u64;
                    let outputs = ro
                        .get(self.tables.entry_outputs, &id.to_be_bytes())?
                        .unwrap_or_default();
                    let (digests, tag) = outputs.split_at(outputs.len() - outputs.len() % 32);
                    let kind = match tag {
                        [code] => crate::stamps::producer_index(*code),
                        _ if digests.len() >= 64 * 32 => {
                            crate::stamps::producer_code("whole build") as usize
                        }
                        _ => 0,
                    };
                    let charged = if v.len() == 80 {
                        u64::from_le_bytes(v[72..80].try_into().unwrap())
                    } else {
                        0
                    };
                    let idle = now.saturating_sub(used).max(0) as u64 / 1_000_000;
                    let bucket = Holdings::IDLE
                        .iter()
                        .position(|&limit| idle < limit)
                        .unwrap_or(Holdings::IDLE.len());
                    entries.insert(id, (kind, bucket, charged, cost));
                    for digest in digests.as_chunks::<32>().0 {
                        if let Some(object) = objects.get_mut(digest) {
                            object.kinds |= 1 << kind;
                            if object.refs == 0 {
                                object.owner = id;
                            }
                            object.refs += 1;
                        }
                    }
                }
                item = cur.next()?;
            }
        }
        drop(ro);
        let names = crate::stamps::producer_names();
        let mut kinds: Vec<Holding> = names
            .iter()
            .map(|name| Holding {
                producer: name,
                ..Holding::default()
            })
            .collect();
        for (kind, bucket, charged, cost) in entries.values() {
            let holding = &mut kinds[*kind];
            holding.entries += 1;
            holding.charged_bytes += charged;
            holding.cost_ms += cost;
            holding.idle[*bucket].entries += 1;
            holding.idle[*bucket].charged_bytes += charged;
        }
        let mut combinations: BTreeMap<u16, (u64, u64)> = BTreeMap::new();
        let mut unreferenced = (0u64, 0u64);
        let mut sole: HashMap<u64, u64> = HashMap::new();
        for object in objects.values() {
            if object.refs == 0 {
                unreferenced.0 += 1;
                unreferenced.1 += object.stored;
                continue;
            }
            let combination = combinations.entry(object.kinds).or_default();
            combination.0 += 1;
            combination.1 += object.stored;
            for (kind, holding) in kinds.iter_mut().enumerate() {
                if object.kinds & (1 << kind) != 0 {
                    holding.referenced_bytes += object.stored;
                    if object.kinds == 1 << kind {
                        holding.exclusive_bytes += object.stored;
                    }
                }
            }
            if object.refs == 1 {
                *sole.entry(object.owner).or_default() += object.stored;
            }
        }
        let mut largest: Vec<(u64, u64)> = Vec::new();
        for (id, bytes) in &sole {
            if let Some((kind, bucket, ..)) = entries.get(id) {
                kinds[*kind].sole_bytes += bytes;
                kinds[*kind].idle[*bucket].sole_bytes += bytes;
                if names[*kind] == "whole build" {
                    largest.push((*bytes, *id));
                }
            }
        }
        largest.sort_unstable_by(|a, b| b.cmp(a));
        let whole_build_sole = [0, 1, 10, 100, 1000]
            .iter()
            .filter_map(|&at| largest.get(at).map(|(bytes, _)| (at as u64, *bytes)))
            .collect();
        kinds.retain(|holding| holding.entries > 0);
        Ok(Holdings {
            entries: entries.len() as u64,
            objects: objects.len() as u64,
            stored_bytes: objects.values().map(|object| object.stored).sum(),
            unreferenced_objects: unreferenced.0,
            unreferenced_bytes: unreferenced.1,
            idle_limits_seconds: Holdings::IDLE,
            kinds,
            shared: combinations
                .into_iter()
                .map(|(mask, (count, bytes))| Shared {
                    producers: names
                        .iter()
                        .enumerate()
                        .filter(|(kind, _)| mask & (1 << kind) != 0)
                        .map(|(_, name)| *name)
                        .collect(),
                    objects: count,
                    bytes,
                })
                .collect(),
            whole_build_sole,
        })
    }

    pub fn stats_with_target(&self, recent: bool, target: Option<&Path>) -> Result<Stats> {
        let recent = recent || target.is_some();
        let ro = self.env.begin_ro()?;
        let mut counters = BTreeMap::new();
        let mut object_stored_bytes = 0u64;
        let mut artifact_bytes = 0u64;
        let mut hot_bytes = 0u64;
        let mut objects = 0u64;
        let mut entries = 0u64;
        {
            let mut cur = ro.cursor(self.tables.counters)?;
            let mut item = cur.first()?;
            while let Some((k, v)) = item {
                if v.len() == 8
                    && let Ok(name) = std::str::from_utf8(k)
                {
                    let val = i64::from_le_bytes(v.try_into().unwrap()).max(0) as u64;
                    match name {
                        "_stored_bytes" => object_stored_bytes = val,
                        "_logical_bytes" => artifact_bytes = val,
                        "_raw_bytes" => hot_bytes = val,
                        "_object_count" => objects = val,
                        "_entry_count" => entries = val,
                        _ => {
                            counters.insert(name.to_owned(), val);
                        }
                    }
                }
                item = cur.next()?;
            }
        }
        let mut targets_incremental = self.target_records(&ro, target)?;
        let disk_sample: Option<storage::DiskSample> = ro
            .get(self.tables.settings, b"disk_sample")?
            .and_then(|b| serde_json::from_slice(b).ok());
        let limit = index::get_u64_setting(&ro, &self.tables, b"limit")?.or(self.env_limit);
        let (plan_bytes, plans_seen) = crate::plans::size(&ro, &self.tables)?;
        let memory_bytes = index::get_u64_setting(&ro, &self.tables, b"memory")?
            .or(self.env_memory)
            .unwrap_or(0);
        let recent_storage = recent
            .then(|| {
                storage::recent(
                    &ro,
                    self.tables.settings,
                    self.tables.storage_minutes,
                    now(),
                )
            })
            .transpose()?;
        let BuildNotes {
            unrecorded,
            only_there,
        } = self.notes_in(&ro);
        drop(ro);

        // A slow filesystem or btrfs subprocess must not pin old index pages
        // while other builds are publishing results.
        let limit_bytes = limit.unwrap_or_else(|| default_budget(&self.dir));
        for name in crate::stamps::counter_names() {
            counters.entry(name.to_owned()).or_insert(0);
        }
        // Read related counters together. Sampling the filesystem and the
        // compiler queue can otherwise separate them by many commits.
        let index_writers = self.stamps.index_writers();
        let churn = self.stamps.churn();
        for (name, val) in self.stamps.read_counters() {
            *counters.entry(name.to_owned()).or_default() += val;
        }
        let mdbx_bytes = fs::metadata(self.dir.join("index-v3.mdbx")).map_or(0, |m| m.len());
        let database_bytes = mdbx_bytes.saturating_add(self.stamps.disk_bytes(&self.dir));
        let (damaged_indexes, damaged_index_bytes) = damaged_index_summary(&self.dir);
        let remembered_files = self.stamps.approx_entries();

        let ra_root = crate::sweep::ra_target_root(&self.dir);
        let targets_storage = if let Some(path) = target {
            let measured = crate::sweep::measure_target_storage(path)
                .with_context(|| format!("cannot measure target directory {}", path.display()))?;
            Some(vec![measured])
        } else if recent {
            let paths = self.existing_targets(&targets_incremental);
            Some(crate::sweep::measure_targets_storage(&paths))
        } else {
            None
        };
        let mut retired_dirs = 0u64;
        let mut retired_bytes = 0u64;
        for row in &targets_incremental {
            let (dirs, bytes) = crate::sweep::reclaimable(Path::new(&row.path));
            retired_dirs += dirs;
            retired_bytes = retired_bytes.saturating_add(bytes);
        }
        targets_incremental.retain(|row| {
            let path = Path::new(&row.path);
            (row.dirs > 0 || row.bytes > 0) && path != ra_root && path.is_dir()
        });
        targets_incremental.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));

        Ok(Stats {
            permits: crate::jobs::stats(&self.dir),
            directory: self.dir.clone(),
            limit_bytes,
            memory_bytes,
            hot_bytes,
            object_stored_bytes,
            disk_sample,
            recent_storage,
            targets_incremental,
            retired_dirs,
            retired_bytes,
            targets_storage,
            #[allow(clippy::unnecessary_cast)]
            filesystem_available_bytes: filesystem(&self.dir)
                .map(|s| (s.f_bavail as u64).saturating_mul(s.f_bsize as u64)),
            stored_bytes: counters.remove("bytes").unwrap_or(0),
            artifact_bytes,
            database_bytes,
            damaged_indexes,
            damaged_index_bytes,
            plan_bytes,
            plan_room: self.plan_room(Some(limit_bytes)),
            plans_seen,
            entries,
            objects,
            remembered_files,
            counters,
            index_writers,
            churn,
            unrecorded,
            only_there,
            clones: self.clone && clones(&self.dir.join("objects")),
            remote: self.remote.as_ref().map(|r| r.url.clone()),
            attic: self.attic.as_ref().map(|attic| AtticStats {
                directory: attic.directory().to_owned(),
                limit_bytes: attic.most(),
                stored_bytes: attic.size(),
            }),
        })
    }

    fn write_note(
        &self,
        tx: &mut crate::mdbx::RwTxn<'_>,
        name: &[u8],
        why: Option<&str>,
    ) -> Result<()> {
        if let Some(why) = why {
            let text = format!("{}\t{why}", now() / 1_000_000);
            tx.put(self.tables.settings, name, text.as_bytes())?;
        } else {
            tx.del(self.tables.settings, name)?;
        }
        Ok(())
    }

    /// An overlapping Cargo run can prevent recording before we have
    /// a result or a recipe failure to publish alongside this note.
    pub fn note_unrecorded(&self, why: &str) {
        let _ = (|| -> Result<()> {
            let Some(mut wg) = self.explanation_writer("build_note")? else {
                return Ok(());
            };
            self.write_note(&mut wg.tx, b"unrecorded", Some(why))?;
            wg.commit_synced(&self.env, &self.stamps)
        })();
    }
}

fn noted_in(ro: &crate::mdbx::RoTxn<'_>, tables: &Tables, name: &[u8]) -> Option<(u64, String)> {
    let raw = ro.get(tables.settings, name).ok()??;
    let noted = std::str::from_utf8(raw).ok()?;
    let (at, why) = noted.split_once('\t')?;
    let ago = (now() / 1_000_000 - at.parse::<i64>().ok()?).max(0);
    Some((ago as u64, why.to_owned()))
}

impl Drop for Store {
    fn drop(&mut self) {
        if self.standalone_probe {
            self.settle_build(None);
        } else {
            self.flush();
        }
        #[cfg(target_os = "linux")]
        // Remembering totals tries to upgrade the file lock. Only the
        // last user of this open file description may do so.
        if let Some(lease) = self.scratch_lease.take().and_then(Arc::into_inner) {
            lease.remember(&self.env, &self.tables);
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct OutputMismatch {
    pub index: Option<usize>,
    pub change: &'static str,
}

/// Lock-free mirror of `Store::holds` for parallel existing-target restore
/// checks (`fresh` and `undo`). Probes `StampCache` directly (~30 ns/lookup)
/// and writes newly hashed digests directly into `stamps`.
pub(crate) fn holds_readonly(
    output: &crate::manifest::Output,
    dest: &Path,
    pre_meta: Option<&fs::Metadata>,
    roots: &Roots,
    stamps: &StampCache,
    shared: Option<&SharedStamps>,
) -> (Result<(), &'static str>, u64) {
    use std::os::unix::fs::MetadataExt;
    let owned_meta;
    let meta = match pre_meta {
        Some(m) => m,
        None => match fs::symlink_metadata(dest) {
            Ok(m) => {
                owned_meta = m;
                &owned_meta
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return (Err("missing"), 0),
            Err(_) => return (Err("unreadable"), 0),
        },
    };
    if !meta.is_file() {
        return (Err("type"), 0);
    }
    if meta.permissions().mode() & 0o777 != output.mode & 0o777 {
        return (Err("permissions"), 0);
    }
    if output.needs_single_link() && meta.nlink() != 1 {
        return (Err("hard_links"), 0);
    }
    if output.encoding.is_marked() {
        return holds_marked(output, dest, Stamp::of(meta), roots, stamps);
    }
    if meta.len() != output.size {
        return (Err("size"), 0);
    }
    let matches = |digest: Digest| (digest == output.digest).then_some(()).ok_or("contents");
    let stamp = Stamp::of(meta);
    if let Some(d) = shared
        .and_then(|sh| sh.get(&stamp))
        .or_else(|| stamps.get(&stamp))
    {
        return (matches(d), 0);
    }
    let compute = || -> io::Result<CheckDigest> {
        let (digest, read, _) = scan::digest_file(dest, &[])?;
        if !stamp.same_contents(&read) {
            return Err(io::Error::other("file changed while it was read"));
        }
        stamps.put(&read, digest);
        Ok((digest, Some((read, digest)), stamp.size))
    };
    let res = match shared {
        Some(sh) => sh.get_or_hash(&stamp, compute),
        None => compute(),
    };
    match res {
        Ok((digest, _, hashed)) => (matches(digest), hashed),
        Err(_) => (Err("unverified"), 0),
    }
}

/// Target cache size when trimming a full cache: keep a 10% cushion on small
/// caches up to 1 GiB, then 2% capped at 8 GiB on large caches so a 450 GiB
/// cache trims ~8 GiB (to 442 GiB) instead of sawing off 45 GiB at once.
pub(crate) fn trim_target(limit: u64) -> u64 {
    let tenth = limit / 10;
    let cushion = (limit / 50).min(8 << 30).max(tenth.min(1 << 30)).min(tenth);
    limit.saturating_sub(cushion)
}

fn evict_with_headroom(
    wg: &mut WriteGuard<'_>,
    tables: &Tables,
    dir: &Path,
    limit: u64,
    target: u64,
    enforce_headroom: bool,
    now_us: i64,
) -> Result<index::Removals> {
    let contended = wg.contended();
    let rw = &mut wg.tx;
    let used = index::usage_rw(rw, tables)?;
    let mut effective_limit = limit;
    let mut effective_target = target;
    let mut headroom = None;
    if enforce_headroom && used > HEADROOM_MIN_KEEP {
        let deficit = filesystem_deficit(dir);
        headroom = Some(deficit == Some(0));
        if let Some(deficit) = deficit.filter(|d| *d > 0) {
            let headroom_limit = used.saturating_sub(deficit).max(HEADROOM_MIN_KEEP);
            if headroom_limit < effective_limit {
                effective_limit = headroom_limit;
                effective_target = effective_target.min(trim_target(effective_limit));
            }
        }
    }
    let mut evicted = index::evict_entries(
        rw,
        tables,
        dir,
        effective_limit,
        effective_target,
        now_us,
        contended,
    )?;
    evicted.headroom = headroom;
    Ok(evicted)
}

fn entry_older_than(entry: &fs::DirEntry, age_secs: u64, now: SystemTime) -> bool {
    if age_secs == 0 {
        return true;
    }
    entry
        .metadata()
        .and_then(|m| m.modified())
        .is_ok_and(|t| now.duration_since(t).unwrap_or_default() >= Duration::from_secs(age_secs))
}

fn temp_pid_dead(name: &str) -> bool {
    let rest = name
        .strip_prefix("tmp-clone-")
        .or_else(|| name.strip_prefix("tmp-"))
        .or_else(|| name.strip_prefix("remote-"))
        .or_else(|| name.strip_prefix("probe-"));
    rest.and_then(|s| s.split('-').next())
        .and_then(|p| p.parse::<u32>().ok())
        .is_some_and(|pid| !crate::sweep::pid_alive(pid))
}

const META_ALIASES: &str = ".jato.metadata";

/// A real compiler replaced a restored artifact. Release the old backing
/// file only after it has lost the other name. No session is ever opened.
pub(crate) fn drop_metadata_link(root: &Path, profile: &Path, rel: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let target = crate::target_cleanup::Target::open(root)?;
    let aliases = target.directory(&root.join(profile).join("incremental").join(META_ALIASES))?;
    let key = blake3::hash(rel.as_os_str().as_bytes()).to_hex();
    let meta = fs::symlink_metadata(aliases.anchored().join(key.as_str()))?;
    if meta.is_file() && meta.nlink() == 1 {
        aliases.remove_file(Path::new(key.as_str()))?;
    }
    Ok(())
}

/// Use one private name per target-relative metadata output. It follows
/// Cargo's clean and is never part of a compiler session. Resolve both
/// sides below held directories, including on a reused target.
fn link_metadata(root: &Path, profile: &Path, rel: &Path, verified: Stamp) -> io::Result<Stamp> {
    use std::os::unix::fs::MetadataExt;
    let target = crate::target_cleanup::Target::open(root)?;
    let dir = target.directory(&root.join(rel.parent().unwrap()))?;
    let source = dir.anchored().join(rel.file_name().unwrap());
    let meta = fs::symlink_metadata(&source)?;
    if !meta.is_file() || meta.nlink() != 1 || Stamp::of(&meta) != verified {
        return Err(io::Error::other("unexpected restored metadata"));
    }
    let aliases = target
        .directory(&root.join(profile))?
        .child_or_create("incremental")?
        .child_or_create(META_ALIASES)?;
    let key = blake3::hash(rel.as_os_str().as_bytes());
    let name = aliases.anchored().join(key.to_hex().as_str());
    match fs::hard_link(&source, &name) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let old = fs::symlink_metadata(&name)?;
            if !old.is_file() || old.nlink() != 1 {
                return Err(e);
            }
            let tmp = tempfile::Builder::new()
                .prefix(".new-")
                .make_in(aliases.anchored(), |p| fs::hard_link(&source, p))?;
            fs::rename(tmp.path(), &name)?;
        }
        result => result?,
    }
    let linked = fs::symlink_metadata(&source)?;
    if !Stamp::of(&meta).same_contents(&Stamp::of(&linked)) || linked.nlink() != 2 {
        return Err(io::Error::other("metadata changed during restore"));
    }
    Ok(Stamp::of(&linked))
}

#[cfg(test)]
fn staging_shard(dir: &Path, shard: u8) -> PathBuf {
    dir.join("objects").join(format!("stage-{shard:02x}"))
}

// Private names have no PID. Keep the same two-hour crash grace as
// unsharded staging, independent of the grace for unindexed objects.
fn sweep_staging_shard(dir: &Path, shard: u8) {
    let Ok(staging) = Directory::in_cache(dir, "objects")
        .and_then(|objects| objects.child(&format!("stage-{shard:02x}")))
    else {
        return;
    };
    let now = SystemTime::now();
    for file in staging.entries().into_iter().flatten().flatten() {
        if file.file_name().as_bytes().starts_with(b"tmp-unit-")
            && entry_older_than(&file, 7200, now)
        {
            let _ = staging.remove_file(&file.path());
        }
    }
}

/// Remove orphaned staging temp files (`tmp-*`, `remote-*`) directly under
/// `objects/`.
fn sweep_temp_objects(dir: &Path, grace_secs: Option<u64>) {
    let now = SystemTime::now();
    let dead_age = grace_secs.unwrap_or(3600).min(3600);
    // A publisher can still be staging even with zero orphan grace.
    // Keep the age fallback for stale names with a reused PID.
    let any_age = 7200;
    let Ok(objects) = Directory::in_cache(dir, "objects") else {
        return;
    };
    for entry in objects.entries().into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if (name.starts_with("tmp-") || name.starts_with("remote-"))
            && (entry_older_than(&entry, any_age, now)
                || (entry_older_than(&entry, dead_age, now) && temp_pid_dead(&name)))
        {
            let _ = objects.remove_file(&entry.path());
        }
    }
}

/// Remove legacy per-key lock files left over from pre-0.21 versions under
/// `locks/` without disturbing active OFD pool files or `jobs/`.
/// Returns `true` if any legacy lock entries remain (e.g., still within grace
/// period or capped by `max_removals`).
fn sweep_legacy_locks(dir: &Path, min_age_secs: Option<u64>, max_removals: Option<usize>) -> bool {
    let now = SystemTime::now();
    let mut removed = 0usize;
    let mut remaining = false;
    let Ok(locks) = Directory::in_cache(dir, "locks") else {
        return true;
    };
    for entry in locks.entries().into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // Keep active OFD pool files (`*.lock`) and `jobs/`.
        if name == "jobs" || name.ends_with(".lock") {
            continue;
        }
        if let Some(cap) = max_removals
            && removed >= cap
        {
            remaining = true;
            break;
        }
        let age = min_age_secs.unwrap_or(0);
        if name.starts_with("probe-") {
            if entry_older_than(&entry, age.max(3600), now) && temp_pid_dead(&name)
                || (min_age_secs == Some(0) && temp_pid_dead(&name))
                || entry_older_than(&entry, 86_400, now)
            {
                let _ = fs::remove_dir_all(entry.path());
                removed += 1;
            } else {
                remaining = true;
            }
        } else if name.starts_with("mark-")
            || name.starts_with("sweep-")
            || name.starts_with("target-")
            || name.starts_with("turn-")
            || name.starts_with("maps-")
            || name.starts_with("held-")
            || name == "maintain.stamp"
            || (name.len() == 40 && name.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            if entry_older_than(&entry, age, now) {
                let _ = locks.remove_file(&entry.path());
                removed += 1;
            } else {
                remaining = true;
            }
        }
    }
    remaining
}

fn shard_object(shard: u32, file: &fs::DirEntry) -> Option<(Digest, bool)> {
    let name = file.file_name();
    let text = name.to_str()?;
    let packed = text
        .get(62..)
        .is_some_and(|ext| ext.eq_ignore_ascii_case(".zst"));
    let text = if packed { &text[..62] } else { text };
    if text.len() != 62 || !text.is_ascii() {
        return None;
    }
    let mut digest = [0; 32];
    digest[0] = shard as u8;
    for (i, byte) in digest[1..].iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok()?;
    }
    Some((digest, packed))
}

// The other encoding can be a link left by an interrupted publisher.
// Retain both when the index cannot say which one was committed.
fn object_in_use<'a>(
    object: Option<(Digest, bool)>,
    get: impl FnOnce(&Digest) -> Result<Option<&'a [u8]>>,
) -> Result<bool> {
    let Some((digest, packed)) = object else {
        return Ok(false);
    };
    Ok(get(&digest)?.is_some_and(|bytes| {
        index::ObjectRow::decode(bytes).is_none_or(|row| row.packed == packed)
    }))
}

struct Stray {
    // One shared handle per shard, at most four per inline sweep.
    directory: Arc<Directory>,
    file: fs::DirEntry,
    object: Option<(Digest, bool)>,
}

impl Stray {
    fn remove_if_still_stray(
        &self,
        rw: &crate::mdbx::RwTxn<'_>,
        tables: &Tables,
        grace: u64,
    ) -> Result<()> {
        if object_in_use(self.object, |digest| rw.get(tables.objects, digest))? {
            return Ok(());
        }
        if entry_older_than(&self.file, grace, SystemTime::now()) {
            let _ = self.directory.remove_file(&self.file.path());
        }
        Ok(())
    }
}

struct InlineSweep {
    start: u32,
    count: u32,
    grace: u64,
    legacy_pending: bool,
}

impl InlineSweep {
    /// Claim the next shards transactionally, once per second across the
    /// cache. A crashed publisher skips one turn until the cursor wraps.
    fn reserve(rw: &mut crate::mdbx::RwTxn<'_>, tables: &Tables, evicted: bool) -> Option<Self> {
        Self::reserve_at(
            rw,
            tables,
            evicted,
            stray_grace_secs(),
            now().max(0) as u64 / 1_000_000,
        )
    }

    fn reserve_at(
        rw: &mut crate::mdbx::RwTxn<'_>,
        tables: &Tables,
        evicted: bool,
        grace: u64,
        second: u64,
    ) -> Option<Self> {
        if grace != 0
            && index::get_u64_setting_rw(rw, tables, b"sweep_second").ok()? == Some(second)
        {
            return None;
        }
        let start = (index::get_u64_setting_rw(rw, tables, b"sweep_shard")
            .ok()?
            .unwrap_or(0)
            % 256) as u32;
        let count = if evicted { 4 } else { 1 };
        let legacy_pending = index::get_u64_setting_rw(rw, tables, b"legacy_cleaned")
            .ok()?
            .unwrap_or(0)
            < 3;
        index::set_u64_setting(rw, tables, b"sweep_shard", u64::from((start + count) % 256))
            .ok()?;
        index::set_u64_setting(rw, tables, b"sweep_second", second).ok()?;
        Some(Self {
            start,
            count,
            grace,
            legacy_pending,
        })
    }

    fn candidates(&self, store: &Store) -> Result<Vec<Stray>> {
        let now = SystemTime::now();
        let mut candidates = Vec::new();
        let Ok(objects) = Directory::in_cache(&store.dir, "objects") else {
            return Ok(candidates);
        };
        for offset in 0..self.count {
            let shard = (self.start + offset) % 256;
            let Ok(directory) = objects.child(&format!("{shard:02x}")).map(Arc::new) else {
                continue;
            };
            let mut entries = directory.entries().into_iter().flatten().flatten();
            let mut batch = Vec::with_capacity(256);
            loop {
                batch.extend(
                    entries
                        .by_ref()
                        .take(256)
                        .map(|file| (shard_object(shard, &file), Some(file))),
                );
                if batch.is_empty() {
                    break;
                }
                // Neither directory iteration nor slow metadata reads
                // should keep pages pinned while other builders publish.
                let read = store.env.begin_ro()?;
                for (object, file) in &mut batch {
                    if object_in_use(*object, |digest| read.get(store.tables.objects, digest))? {
                        *file = None;
                    }
                }
                drop(read);
                for (object, file) in batch.drain(..) {
                    if let Some(file) = file
                        && entry_older_than(&file, self.grace, now)
                    {
                        candidates.push(Stray {
                            directory: Arc::clone(&directory),
                            file,
                            object,
                        });
                        if candidates.len() == 64 {
                            return Ok(candidates);
                        }
                    }
                }
            }
        }
        Ok(candidates)
    }

    fn run(self, store: &Store) -> Result<()> {
        for offset in 0..self.count {
            sweep_staging_shard(&store.dir, (self.start + offset) as u8);
        }
        let wrapped = self.start == 0 || self.start + self.count >= 256;
        if wrapped || self.grace == 0 {
            sweep_temp_objects(&store.dir, Some(self.grace));
            let _ = remove_damaged_indexes(&store.dir, Some(damaged_max_age_secs()));
        }
        let mut cleaned = false;
        if wrapped || self.grace == 0 || self.legacy_pending {
            let locks_remain = sweep_legacy_locks(&store.dir, Some(self.grace), Some(512));
            let (_, formats_remain) = remove_earlier_formats_checked(&store.dir, Some(self.grace));
            cleaned = self.legacy_pending && !locks_remain && !formats_remain;
        }
        let candidates = self.candidates(store)?;
        if candidates.is_empty() && !cleaned {
            return Ok(());
        }
        // A publication or a staging touch may have rescued a candidate
        // since the read snapshot. Validate both again under the writer.
        let Some(mut wg) = WriteGuard::try_begin(&store.env, &store.dir, "strays")? else {
            // Another publication already has the writer. Leave these files
            // for the next rotation instead of adding a maintenance waiter.
            return Ok(());
        };
        for candidate in candidates {
            candidate.remove_if_still_stray(&wg.tx, &store.tables, self.grace)?;
        }
        if cleaned {
            index::set_u64_setting(&mut wg.tx, &store.tables, b"legacy_cleaned", 3)?;
        }
        // The publisher may have just left the sync for another build.
        // Its own sweep must follow the same rule.
        wg.finish_unit(&store.env, &store.stamps, false, store.sync_worker(), || {})
    }
}

impl Store {
    fn run_inline_sweep(&self, sweep: Option<InlineSweep>) {
        if let Some(sweep) = sweep
            && let Err(error) = sweep.run(self)
        {
            crate::command::log("sweep", format_args!("skipped inline cleanup: {error:#}"));
        }
    }
}

/// Remove what interrupted commands left: object files the index does not
/// know, dead temp staging files, and any legacy pre-0.21 lock files.
fn sweep_strays(rw: &crate::mdbx::RwTxn<'_>, tables: &Tables, dir: &Path) -> Result<()> {
    let grace = stray_grace_secs().min(60);
    let _ = sweep_legacy_locks(dir, Some(0), None);
    sweep_temp_objects(dir, Some(grace));
    let Ok(objects) = Directory::in_cache(dir, "objects") else {
        return Ok(());
    };
    for shard in 0..256 {
        sweep_staging_shard(dir, shard as u8);
        let Ok(directory) = objects.child(&format!("{shard:02x}")).map(Arc::new) else {
            continue;
        };
        for file in directory.entries().into_iter().flatten().flatten() {
            Stray {
                directory: Arc::clone(&directory),
                object: shard_object(shard, &file),
                file,
            }
            .remove_if_still_stray(rw, tables, grace)?;
        }
    }
    Ok(())
}

/// Remove the files of cache formats before `index-v3.mdbx` (v1 and v2 SQLite
/// indexes), respecting an optional minimum idle age so concurrent processes
/// finishing an upgrade are never disturbed. Returns the bytes they held.
fn remove_earlier_formats(dir: &Path, min_age_secs: Option<u64>) -> u64 {
    remove_earlier_formats_checked(dir, min_age_secs).0
}

fn remove_earlier_formats_checked(dir: &Path, min_age_secs: Option<u64>) -> (u64, bool) {
    fn size(path: &Path) -> u64 {
        match fs::symlink_metadata(path) {
            Ok(m) if m.is_dir() => fs::read_dir(path)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| size(&e.path()))
                .sum(),
            Ok(m) => m.len(),
            Err(_) => 0,
        }
    }
    let now = SystemTime::now();
    let old_enough = |path: &Path| -> bool {
        let Some(min_age) = min_age_secs else {
            return true;
        };
        if min_age == 0 {
            return true;
        }
        fs::metadata(path)
            .and_then(|m| m.modified())
            .is_ok_and(|t| {
                now.duration_since(t).unwrap_or_default() >= Duration::from_secs(min_age)
            })
    };
    let mut freed = 0;
    let mut remaining = false;
    for name in [
        "artifacts-v1.sqlite3",
        "artifacts-v1.sqlite3-wal",
        "artifacts-v1.sqlite3-shm",
        "schema.lock",
        "index-v2.sqlite3",
        "index-v2.sqlite3-wal",
        "index-v2.sqlite3-shm",
        "stamps-v1.sqlite3",
        "stamps-v1.sqlite3-wal",
        "stamps-v1.sqlite3-shm",
        "stamps-v2.cache",
        "init.lock",
        "index-writer.lock",
        "stamps-writer.lock",
        "stamps-init.lock",
    ] {
        let p = dir.join(name);
        if p.exists() {
            if old_enough(&p) {
                freed += size(&p);
                let _ = fs::remove_file(&p);
            } else {
                remaining = true;
            }
        }
    }
    for name in ["objects-v1", "frames-v1", ".jato-staging-v1"] {
        let p = dir.join(name);
        if p.exists() {
            if old_enough(&p) {
                freed += size(&p);
                let _ = fs::remove_dir_all(&p);
            } else {
                remaining = true;
            }
        }
    }
    // Reclaim orphaned pre-v2 pack stores (`store/ROOT` starting with `JATOROOT `).
    let legacy_store = dir.join("store");
    let legacy_root = legacy_store.join("ROOT");
    if legacy_store.is_dir()
        && legacy_root.is_file()
        && fs::read(&legacy_root).is_ok_and(|raw| raw.starts_with(b"JATOROOT "))
    {
        if old_enough(&legacy_store) && old_enough(&legacy_root) {
            freed += size(&legacy_store);
            let _ = fs::remove_dir_all(&legacy_store);
        } else {
            remaining = true;
        }
    }
    (freed, remaining)
}

/// How long a `damaged-*` index put aside by `set_aside` is kept for
/// inspection before inline sweeps and `jato gc` reclaim its space (7 days).
const DAMAGED_MAX_AGE_SECS: u64 = 7 * 24 * 60 * 60;

fn damaged_max_age_secs() -> u64 {
    env::var("JATO_DAMAGED_MAX_AGE_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DAMAGED_MAX_AGE_SECS)
}

fn damaged_index_groups(dir: &Path) -> BTreeMap<String, Vec<(PathBuf, u64, Option<SystemTime>)>> {
    let mut groups: BTreeMap<String, Vec<(PathBuf, u64, Option<SystemTime>)>> = BTreeMap::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return groups;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(rest) = name.strip_prefix("damaged-") else {
            continue;
        };
        let stem = rest
            .strip_suffix("-lck")
            .or_else(|| rest.strip_suffix(".why"))
            .unwrap_or(rest);
        if stem.is_empty() {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        groups
            .entry(stem.to_owned())
            .or_default()
            .push((path, meta.len(), meta.modified().ok()));
    }
    groups
}

fn damaged_index_summary(dir: &Path) -> (u64, u64) {
    let groups = damaged_index_groups(dir);
    let bytes = groups
        .values()
        .flat_map(|files| files.iter())
        .map(|(_, len, _)| *len)
        .sum();
    (groups.len() as u64, bytes)
}

/// Remove `damaged-*` index file groups (`damaged-<stamp>`, `-lck`, `.why`)
/// once every sibling in the group is at least `min_age_secs` old (or
/// immediately when `min_age_secs` is `None` or `Some(0)`). Returns the total
/// bytes removed.
fn remove_damaged_indexes(dir: &Path, min_age_secs: Option<u64>) -> u64 {
    let now = SystemTime::now();
    let mut freed = 0u64;
    for (stem, files) in damaged_index_groups(dir) {
        let eligible = match min_age_secs {
            None | Some(0) => true,
            Some(min_age) => {
                let threshold = Duration::from_secs(min_age);
                files.iter().all(|(_, _, modified)| {
                    modified.is_some_and(|t| now.duration_since(t).unwrap_or_default() >= threshold)
                })
            }
        };
        if !eligible {
            continue;
        }
        let mut group_freed = 0u64;
        for (path, len, _) in files {
            if fs::remove_file(&path).is_ok() {
                group_freed = group_freed.saturating_add(len);
            }
        }
        if group_freed > 0 {
            crate::command::log(
                "index",
                format_args!("removed aged damaged-{stem} ({group_freed} bytes)"),
            );
            freed = freed.saturating_add(group_freed);
        }
    }
    freed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stamps::COARSE_TEST;

    #[test]
    fn managed_records_only_affect_relative_names_in_the_target() {
        use crate::roots::{ABSOLUTE, TARGET, WORK};
        for (root, path, ordinary, managed) in [
            (TARGET, "debug/app", true, true),
            (WORK, "Cargo.lock", true, false),
            (ABSOLUTE, "/tmp/app", false, false),
            (TARGET, "/tmp/app", false, false),
            (TARGET, "", false, false),
            (TARGET, "debug/../../outside", false, false),
        ] {
            let output = crate::manifest::Output {
                root,
                path: path.into(),
                digest: [1; 32],
                size: 1,
                mode: 0o644,
                encoding: Encoding::Raw,
            };
            let mut manifest = Manifest::default();
            let check = |record: &Manifest| {
                assert_eq!(invalid_destination(record, false).is_none(), ordinary);
                assert_eq!(invalid_destination(record, true).is_none(), managed);
            };
            manifest.outputs.push(output);
            check(&manifest);
            manifest.saved = std::mem::take(&mut manifest.outputs);
            check(&manifest);
            manifest.saved.clear();
            manifest.removed.push((root, path.into()));
            check(&manifest);
        }
    }

    /// A cache in the same Btrfs subvolume as what a test keeps beside it,
    /// for files that go from one to the other by a rename. One that a
    /// store makes itself has a tree of its own.
    fn cache_beside(dir: &tempfile::TempDir) -> PathBuf {
        let cache = dir.path().join("cache");
        fs::create_dir(&cache).unwrap();
        cache
    }

    #[test]
    fn the_restore_time_precedes_the_tick_even_at_a_second_boundary() {
        for (sec, nsec, expected) in [(4, 0, (3, 999_999_999)), (7, 1, (7, 0)), (8, 77, (8, 76))] {
            let earlier = preceding_nanosecond(libc::timespec {
                tv_sec: sec,
                tv_nsec: nsec,
            })
            .unwrap();
            assert_eq!((earlier.tv_sec, earlier.tv_nsec), expected);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sampling_btrfs_time_does_not_create_a_file_and_precedes_a_new_write() -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir()?;
        if filesystem(dir.path()).is_none_or(|s| s.f_type != libc::BTRFS_SUPER_MAGIC) {
            return Ok(());
        }
        let dest = dir.path().join("file");
        let mut file = File::create(&dest)?;
        let mut watch = inotify::Inotify::init()?;
        watch.watches().add(
            dir.path(),
            inotify::WatchMask::OPEN | inotify::WatchMask::CREATE,
        )?;
        for _ in 0..64 {
            let t = just_before_now(&dest).unwrap();
            file.write_all(b"x")?;
            let meta = file.metadata()?;
            assert!((t.tv_sec, t.tv_nsec) < (meta.mtime(), meta.mtime_nsec()));
        }
        let mut bytes = [0; 4096];
        assert!(matches!(
            watch.read_events(&mut bytes),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock
        ));
        Ok(())
    }

    #[test]
    fn a_new_kernel_does_not_make_every_filesystem_multigrain() {
        let dir = tempfile::tempdir().unwrap();
        let stamps = StampCache::open(dir.path()).unwrap();
        // This device was not identified as one with multigrain times.
        // Like a coarse mount, it can assign the same stamp to two writes.
        let stamp = Stamp {
            dev: 0,
            ino: 11,
            size: 2048,
            ctime: i64::MAX,
            ..Default::default()
        };
        stamps.put(&stamp, [1; 32]);
        assert_eq!(stamps.get(&stamp), None);
        let shared = SharedStamps::new();
        for digest in [[1; 32], [2; 32]] {
            let got = shared
                .get_or_hash(&stamp, || Ok((digest, Some((stamp, digest)), stamp.size)))
                .unwrap();
            assert_eq!(got.0, digest);
        }
        let old = Stamp { ctime: 1, ..stamp };
        stamps.put(&old, [3; 32]);
        assert_eq!(stamps.get(&old), Some([3; 32]));
    }

    #[test]
    fn a_second_write_in_one_tick_cannot_reuse_the_first_digest() {
        // Two equal-length writes yielding identical file metadata.
        // A future timestamp keeps the test independent of clock speed.
        COARSE_TEST.set(true);
        let dir = tempfile::tempdir().unwrap();
        let stamps = StampCache::open(dir.path()).unwrap();
        let shared = SharedStamps::new();
        for size in [1024, 1024 * 1024] {
            let stamp = Stamp {
                dev: 1,
                ino: size,
                size,
                ctime: i64::MAX,
                ..Default::default()
            };
            for digest in [[1; 32], [2; 32]] {
                let got = shared
                    .get_or_hash(&stamp, || Ok((digest, Some((stamp, digest)), size)))
                    .unwrap();
                assert_eq!(got.0, digest);
            }
            stamps.put(&stamp, [1; 32]);
            assert!(stamps.get(&stamp).is_none());
            // Tagged rlib entries also describe a physical file.
            let tagged = Stamp {
                dev: stamp.dev | RLIB_STAMP_BIT,
                ..stamp
            };
            stamps.put(&tagged, [1; 32]);
            assert!(stamps.get(&tagged).is_none());
            let old = Stamp { ctime: 1, ..stamp };
            shared.put(old, [3; 32]);
            stamps.put(&old, [3; 32]);
            assert_eq!(shared.get(&old), Some([3; 32]));
            assert_eq!(stamps.get(&old), Some([3; 32]));
        }
        // A digest key's time fields are arbitrary bits, not file times.
        let derived = crate::stamps::rlib_by_raw_key(&[127; 32]);
        stamps.put(&derived, [4; 32]);
        assert_eq!(stamps.get(&derived), Some([4; 32]));
        COARSE_TEST.set(false);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_unsettled_probe_has_its_own_bounded_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let out = target.join("debug/build/pkg/hash/out");
        fs::create_dir_all(&out).unwrap();
        let roots = Roots {
            work: None,
            target: Some(crate::roots::Root::at(target)),
        };
        let store = Store::at(tmp.path().join("cache")).unwrap();
        let probes = Predecessors::new(store.stamps());
        let object = out.join("flag_check");
        let bytes = b"first object";
        fs::write(&object, bytes).unwrap();
        // Keep the file unsettled however slowly the test runs.
        COARSE_TEST.set(true);
        fs::File::open(&object)
            .unwrap()
            .set_modified(SystemTime::now() + Duration::from_secs(3600))
            .unwrap();
        let meta = fs::metadata(&object).unwrap();
        let stamp = Stamp::of(&meta);
        let mode = crate::observe::file_mode(&meta);
        assert_eq!(probes.capture(&roots, &object, stamp), Err("open_or_stamp"));
        assert!(probes.output_metrics().is_none());

        let capture = |stamp, mode| probes.capture_probe(&roots, &object, stamp, mode);
        assert_eq!(capture(stamp, mode), Ok(*blake3::hash(bytes).as_bytes()));
        assert_eq!(store.stamps().get(&stamp), None);
        assert_eq!(capture(stamp, mode ^ 0o100), Err("open_or_stamp"));
        fs::hard_link(&object, out.join("alias")).unwrap();
        let linked = Stamp::of(&fs::metadata(&object).unwrap());
        assert_eq!(capture(linked, mode), Err("open_or_stamp"));
        assert_eq!(probes.outputs.usage(), (3, 3 * 4096, 0));
        probes
            .outputs
            .reserve(
                OutputSnapshots::MAX_BYTES - 3 * 4096,
                OutputScope::Other,
                false,
            )
            .unwrap();
        fs::remove_file(out.join("alias")).unwrap();
        assert_eq!(
            capture(Stamp::of(&fs::metadata(&object).unwrap()), mode),
            Err("budget")
        );
        let line = probes.output_metrics().unwrap();
        assert!(line.starts_with(&format!("generated output snapshots reads=1 declined=3 unsettled=4 verified_bytes={} elapsed_us=",bytes.len())), "{line}");
        COARSE_TEST.set(false);

        // Test the probe path itself with a readable stamp. A lookup would
        // return the sentinel, and a put would overwrite it.
        fs::write(&object, bytes).unwrap();
        crate::stamps::wait_for_stable_stamp(&object);
        let stable = Stamp::of(&fs::metadata(&object).unwrap());
        store.stamps().put(&stable, [7; 32]);
        let fresh = Predecessors::new(store.stamps());
        assert_eq!(
            fresh.capture_probe(&roots, &object, stable, mode),
            Ok(*blake3::hash(bytes).as_bytes())
        );
        assert_eq!(store.stamps().get(&stable), Some([7; 32]));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_output_reserve_protects_a_settled_tool_after_the_regular_budget_fills() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let object = target.join("debug/build/pkg/hash/out/object");
        fs::create_dir_all(object.parent().unwrap()).unwrap();
        let roots = Roots {
            work: None,
            target: Some(crate::roots::Root::at(target)),
        };
        let store = Store::at(tmp.path().join("cache")).unwrap();
        let script = Predecessors::new(store.stamps());
        let compiler = script.for_scope(OutputScope::Compiler);
        let tool = script.for_scope(OutputScope::Tool);
        let bytes = [7; 2192];
        fs::write(&object, bytes).unwrap();
        crate::stamps::wait_for_stable_stamp(&object);
        let meta = fs::metadata(&object).unwrap();
        let stamp = Stamp::of(&meta);

        // Reproduce the observed 469 small opens and 3,810 remaining bytes
        // under the present allowance. The earlier charges are synthetic.
        // Only the last object is read.
        let out = &script.outputs;
        for _ in 0..469 {
            out.reserve(0, OutputScope::Other, false).unwrap();
        }
        let full = OutputSnapshots::MAX_BYTES / (16 << 20) - 1;
        for _ in 0..full {
            out.reserve(16 << 20, OutputScope::Compiler, false).unwrap();
        }
        let last = (16 << 20) - 469 * 4096 - 3810;
        out.reserve(last, OutputScope::Tool, false).unwrap();
        let (attempts, used) = (469 + full + 1, OutputSnapshots::MAX_BYTES - 3810);
        assert_eq!(out.usage(), (attempts, used, 0));
        for worker in [&script, &compiler] {
            assert_eq!(worker.capture(&roots, &object, stamp), Err("budget"));
        }
        assert_eq!(
            tool.capture_probe(&roots, &object, stamp, crate::observe::file_mode(&meta)),
            Err("budget")
        );
        let large = Stamp {
            size: (2 << 20) + 1,
            ..stamp
        };
        assert_eq!(tool.capture(&roots, &object, large), Err("budget"));
        assert_eq!(out.usage(), (attempts, used, 0));
        let digest = Ok(*blake3::hash(&bytes).as_bytes());
        assert_eq!(tool.capture(&roots, &object, stamp), digest);
        assert_eq!(out.usage(), (attempts + 1, used, 4096));
        // A settled stamp hit still costs nothing, including in a different scope.
        assert_eq!(script.capture(&roots, &object, stamp), digest);
        assert_eq!(out.usage(), (attempts + 1, used, 4096));
        let metrics = script.output_metrics().unwrap();
        assert!(
            metrics.contains("reads=1 declined=4 unsettled=1 verified_bytes=2192 "),
            "{metrics}"
        );
        let compiler_bytes = full * (16 << 20);
        let expected = format!(
            "attempts={} charged_bytes={used} tool_bytes={} compiler_bytes={compiler_bytes} other_bytes={} large_bytes={} reserve_bytes=4096 reserve_limit_bytes=16777216 declined_bytes={}",
            attempts + 1,
            last + 4096,
            469 * 4096,
            compiler_bytes + last,
            3 * 4096 + large.size
        );
        assert!(metrics.ends_with(&expected), "{metrics}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_output_reserve_charges_whole_pages_and_never_splits_an_open() {
        let out = OutputSnapshots::new();
        let regular = |size| out.reserve(size, OutputScope::Other, false);
        let native = |size| out.reserve(size, OutputScope::Tool, false);
        let limit = OutputSnapshots::MAX_BYTES;
        regular(limit - 4096).unwrap();
        native(4097).unwrap();
        assert_eq!(out.usage(), (2, limit - 4096, 8192));
        regular(1).unwrap();
        for _ in 0..7 {
            native(2 << 20).unwrap();
        }
        native((2 << 20) - 3 * 4096).unwrap();
        assert_eq!(native(4097), Err("budget"));
        native(0).unwrap();
        assert_eq!(out.usage(), (12, limit, 16 << 20));
        assert_eq!(native(1), Err("budget"));
        assert_eq!(out.usage(), (12, limit, 16 << 20));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_output_reserve_shares_the_last_attempts_across_competing_clones() {
        use std::sync::atomic::Ordering::Relaxed;
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::at(tmp.path().join("cache")).unwrap();
        let probes = Predecessors::new(store.stamps());
        let each = OutputSnapshots::MAX_BYTES / OutputSnapshots::MAX_ATTEMPTS;
        let fill = |size| {
            probes
                .outputs
                .reserve(size, OutputScope::Compiler, false)
                .unwrap()
        };
        for _ in 0..OutputSnapshots::MAX_ATTEMPTS - 3 {
            fill(each);
        }
        fill(3 * each - 32768);
        // One open fits the regular pool. Just one more may use the reserve.
        // Both fail after reservation, so neither charge can be returned.
        let start = std::sync::Barrier::new(8);
        let opened = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..8 {
                let worker = probes.for_scope(OutputScope::Tool);
                let (start, opened) = (&start, &opened);
                s.spawn(move || {
                    let stamp = Stamp {
                        size: 32768,
                        ..Stamp::default()
                    };
                    start.wait();
                    let result = worker.snapshot_output(stamp, false, || {
                        opened.fetch_add(1, Relaxed);
                        None
                    });
                    assert!(matches!(
                        result,
                        Err("open_or_stamp" | "output_attempt_limit")
                    ));
                });
            }
        });
        assert_eq!(opened.into_inner(), 2);
        assert_eq!(
            probes.outputs.usage(),
            (
                OutputSnapshots::MAX_ATTEMPTS,
                OutputSnapshots::MAX_BYTES,
                32768
            )
        );
        let metrics = probes.output_metrics().unwrap();
        assert!(metrics.contains("reads=0 declined=8 "), "{metrics}");
        assert!(metrics.contains("tool_bytes=65536 "), "{metrics}");
        assert!(metrics.ends_with("declined_bytes=196608"), "{metrics}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn generated_output_attempts_are_bounded_across_simultaneous_scopes() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::at(tmp.path().join("cache")).unwrap();
        let probes = Predecessors::new(store.stamps());
        let opened = std::sync::atomic::AtomicUsize::new(0);
        let count = &opened;
        std::thread::scope(|scope| {
            for unsettled in [true, false, true, false] {
                let worker = probes.clone();
                scope.spawn(move || {
                    for _ in 0..2049 {
                        let result = worker.snapshot_output(Stamp::default(), unsettled, || {
                            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            None
                        });
                        assert!(matches!(
                            result,
                            Err("open_or_stamp" | "output_attempt_limit")
                        ));
                    }
                });
            }
        });
        assert_eq!(opened.into_inner(), 8192);
        assert_eq!(probes.outputs.usage(), (8192, 32 << 20, 0));
        assert_eq!(
            probes.snapshot_output(Stamp::default(), false, || panic!("over limit")),
            Err("output_attempt_limit")
        );
        let metrics = probes.output_metrics().unwrap();
        assert!(metrics.contains("reads=0 declined=8197 "), "{metrics}");
        assert!(
            metrics.contains("attempts=8192 charged_bytes=33554432"),
            "{metrics}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn script_probe_reads_are_bounded_per_build_and_stay_below_the_target() {
        use std::os::unix::fs::symlink;
        use std::sync::atomic::Ordering::Relaxed;
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let out = target.join("debug/build/pkg/hash/out");
        fs::create_dir_all(&out).unwrap();
        let roots = Roots {
            work: None,
            target: Some(crate::roots::Root::at(target.clone())),
        };
        let store = Store::at(tmp.path().join("cache")).unwrap();
        let probes = Predecessors::new(store.stamps());
        let worker = probes.clone();
        let small = out.join("empty");
        let stamp = Stamp::default();
        let big = Stamp {
            size: (16 << 20) + 1,
            ..stamp
        };
        assert_eq!(
            worker.capture(&roots, &small, big),
            Err("output_file_limit")
        );
        assert_eq!(
            worker.capture(&roots, &target.join("metadata"), stamp),
            Err("no_attempt")
        );
        assert_eq!(
            worker.capture(&roots, &tmp.path().join("elsewhere"), stamp),
            Err("no_attempt")
        );
        assert_eq!(probes.outputs.usage(), (0, 0, 0));

        let object = out.join("object.o");
        let bytes = vec![7; 2 << 20];
        fs::write(&object, &bytes).unwrap();
        crate::stamps::wait_for_stable_stamp(&object);
        let stable = Stamp::of(&fs::metadata(&object).unwrap());
        let digest = Ok(*blake3::hash(&bytes).as_bytes());
        assert_eq!(worker.capture(&roots, &object, stable), digest);
        assert_eq!(probes.outputs.usage(), (1, 2 << 20, 0));
        assert_eq!(probes.capture(&roots, &object, stable), digest);
        assert_eq!(probes.outputs.usage(), (1, 2 << 20, 0));
        assert_eq!(probes.updates.remaining.load(Relaxed), UpdateBudget::LIMIT);

        // Each failed open spends its share too. A stale or missing
        // file cannot let many scripts exceed the shared read budget.
        let full = OutputSnapshots::MAX_BYTES / (16 << 20) - 1;
        for _ in 0..full {
            worker
                .outputs
                .reserve(16 << 20, OutputScope::Other, false)
                .unwrap();
        }
        probes
            .outputs
            .reserve((14 << 20) - 4096, OutputScope::Other, false)
            .unwrap();
        assert_eq!(worker.capture(&roots, &small, stamp), Err("open_or_stamp"));
        let spent = (full + 3, OutputSnapshots::MAX_BYTES, 0);
        assert_eq!(probes.outputs.usage(), spent);
        assert_eq!(probes.capture(&roots, &small, stamp), Err("budget"));
        // Only a previous verified digest may bypass exhaustion.
        assert_eq!(worker.capture(&roots, &object, stable), digest);
        assert_eq!(probes.outputs.usage(), spent);
        assert_eq!(probes.cargo.load(Relaxed), Predecessors::REPLACED_BY_CARGO);
        let line = probes.output_metrics().unwrap();
        assert!(
            line.contains("reads=1 declined=2 unsettled=0 verified_bytes=2097152 "),
            "{line}"
        );

        let charged = format!("attempts={} charged_bytes={}", spent.0, spent.1);
        assert!(line.contains(&charged), "{line}");
        let external = tmp.path().join("external");
        fs::create_dir(&external).unwrap();
        fs::write(external.join("header"), b"elsewhere").unwrap();
        symlink(&external, out.join("linked-dir")).unwrap();
        symlink(external.join("header"), out.join("linked-file")).unwrap();
        let dir = crate::target_cleanup::Target::open(&target).unwrap();
        for p in ["linked-file", "linked-dir/header"] {
            assert!(dir.open_predecessor(&out.join(p)).is_err());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_scripts_cargo_may_replace_more_than_one_large_program() {
        use std::sync::atomic::Ordering::Relaxed;
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let deps = target.join("own/release/deps");
        fs::create_dir_all(&deps).unwrap();
        let roots = Roots {
            work: None,
            target: Some(crate::roots::Root::at(target.clone())),
        };
        let store = Store::at(tmp.path().join("cache")).unwrap();
        let probes = Predecessors::new(store.stamps());
        // Two programs of 96 MiB and one of 160 MiB, more together and the
        // last more alone than all a build could once have read. Files
        // with nothing in them cost the test no room.
        let mut left = Predecessors::REPLACED_BY_CARGO;
        for (name, size) in [
            ("one", 96usize << 20),
            ("two", 96 << 20),
            ("three", 160 << 20),
        ] {
            let program = deps.join(name);
            fs::File::create(&program)
                .unwrap()
                .set_len(size as u64)
                .unwrap();
            crate::stamps::wait_for_stable_stamp(&program);
            let stamp = Stamp::of(&fs::metadata(&program).unwrap());
            let digest = probes.capture_rewrite(&roots, &program, stamp).unwrap();
            left -= size;
            assert_eq!(probes.cargo.load(Relaxed), left, "{name}");
            // What is known of a file is not read again, nor counted.
            assert_eq!(probes.capture_rewrite(&roots, &program, stamp), Ok(digest));
            assert_eq!(probes.cargo.load(Relaxed), left, "{name}");
        }
        // The room there is has an end all the same.
        probes.cargo.store(4095, Relaxed);
        let small = deps.join("small");
        fs::write(&small, b"x").unwrap();
        crate::stamps::wait_for_stable_stamp(&small);
        let stamp = Stamp::of(&fs::metadata(&small).unwrap());
        assert_eq!(probes.capture_rewrite(&roots, &small, stamp), Err("budget"));
        // And nothing outside the target directory is read for it.
        let outside = tmp.path().join("outside");
        fs::write(&outside, b"x").unwrap();
        let stamp = Stamp::of(&fs::metadata(&outside).unwrap());
        assert_eq!(
            probes.capture_rewrite(&roots, &outside, stamp),
            Err("no_attempt")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn capture_rewrite_read_uses_metadata_reserve_when_cargo_budget_is_empty() {
        use std::sync::atomic::Ordering::Relaxed;
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let fp = target.join("own/release/fingerprint");
        fs::create_dir_all(&fp).unwrap();
        let roots = Roots {
            work: None,
            target: Some(crate::roots::Root::at(target.clone())),
        };
        let store = Store::at(tmp.path().join("cache")).unwrap();
        let probes = Predecessors::new(store.stamps());
        // Simulate 2 GiB of unread binary/archive removals exhausting the main
        // nested-Cargo budget.
        probes.cargo.store(0, Relaxed);
        let small = fp.join("lib-foo.json");
        fs::write(&small, b"{\"rustc\":1}").unwrap();
        crate::stamps::wait_for_stable_stamp(&small);
        let stamp = Stamp::of(&fs::metadata(&small).unwrap());
        assert_eq!(probes.capture_rewrite(&roots, &small, stamp), Err("budget"));
        let digest = probes.capture_rewrite_read(&roots, &small, stamp).unwrap();
        assert_eq!(digest, *blake3::hash(b"{\"rustc\":1}").as_bytes());
        assert_eq!(
            probes.cargo_reads.load(Relaxed),
            Predecessors::REPLACED_METADATA_BY_CARGO - 4096
        );
        // Files above the metadata size limit do not consume the metadata reserve.
        let large = fp.join("large.bin");
        fs::File::create(&large)
            .unwrap()
            .set_len(Predecessors::REPLACED_METADATA_FILE_LIMIT + 1)
            .unwrap();
        crate::stamps::wait_for_stable_stamp(&large);
        let large_stamp = Stamp::of(&fs::metadata(&large).unwrap());
        assert_eq!(
            probes.capture_rewrite_read(&roots, &large, large_stamp),
            Err("budget")
        );
        // Once the metadata reserve is also exhausted, capture_rewrite_read reports budget.
        probes.cargo_reads.store(4095, Relaxed);
        let small2 = fp.join("lib-bar.json");
        fs::write(&small2, b"{\"rustc\":2}").unwrap();
        crate::stamps::wait_for_stable_stamp(&small2);
        let stamp2 = Stamp::of(&fs::metadata(&small2).unwrap());
        assert_eq!(
            probes.capture_rewrite_read(&roots, &small2, stamp2),
            Err("budget")
        );
        let outside = tmp.path().join("outside");
        fs::write(&outside, b"x").unwrap();
        let outside_stamp = Stamp::of(&fs::metadata(&outside).unwrap());
        assert_eq!(
            probes.capture_rewrite_read(&roots, &outside, outside_stamp),
            Err("no_attempt")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn update_checks_share_one_limit_including_failed_comparisons() {
        use std::sync::atomic::Ordering::Relaxed;
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::at(tmp.path().join("store")).unwrap();
        let probes = Predecessors::new(store.stamps());
        let path = tmp.path().join("index");
        let data = vec![42; 8192];
        fs::write(&path, &data).unwrap();
        let stamp = Stamp::of(&fs::metadata(&path).unwrap());
        let digest = *blake3::hash(&data).as_bytes();
        let roots = Roots {
            work: None,
            target: None,
        };
        std::thread::sleep(std::time::Duration::from_millis(60));
        let worker = probes.clone();
        assert!(probes.updates.metrics().is_none());
        probes.updates.remaining.store(3 * 8192, Relaxed);
        assert_eq!(worker.capture_update(&roots, &path, stamp), Some(digest));
        assert_eq!(probes.updates.remaining.load(Relaxed), 2 * 8192);
        assert_eq!(
            worker
                .updates
                .verify(UpdateScope::Script, store.stamps(), &path, stamp, [0; 32]),
            Err("changed_bytes")
        );
        assert_eq!(
            probes
                .updates
                .verify(UpdateScope::Whole, store.stamps(), &path, stamp, digest),
            Ok(())
        );
        assert_eq!(worker.updates.remaining.load(Relaxed), 0);
        assert_eq!(
            worker
                .updates
                .verify(UpdateScope::Script, store.stamps(), &path, stamp, digest),
            Err("final_budget")
        );
        assert_eq!(probes.capture_update(&roots, &path, stamp), None);
        assert_eq!(
            worker.updates.overflow.load(Relaxed),
            UpdateBudget::OVERFLOW
        );
        assert!(
            probes
                .updates
                .metrics()
                .unwrap()
                .contains("declined_for_budget=2")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn whole_update_reserve_never_splits_a_read() {
        use std::sync::atomic::Ordering::Relaxed;
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::at(tmp.path().join("store")).unwrap();
        let budget = Predecessors::new(store.stamps()).updates;
        let index = Stamp {
            size: 19_105,
            ..Stamp::default()
        };
        let whole = Some(UpdateScope::Whole);
        // The last comparison needs 2,467 bytes more than the shared
        // remainder. Charge the entire read to the reserve.
        budget.remaining.store(16_638, Relaxed);
        assert_eq!(budget.claim(index, whole), Some(()));
        assert_eq!(
            budget.metrics().unwrap(),
            format!(
                "update checks reserved_bytes={} limit_bytes={} declined_for_budget=0 shared_initial=0 overflow_bytes=19105 overflow_limit_bytes={}",
                UpdateBudget::LIMIT - 16_638,
                UpdateBudget::LIMIT,
                UpdateBudget::OVERFLOW
            )
        );
        assert_eq!(budget.claim(index, None), None);
        assert_eq!(budget.claim(index, Some(UpdateScope::Script)), None);
        assert_eq!(budget.declined.load(Relaxed), 2);
        assert_eq!(
            budget.overflow.load(Relaxed),
            UpdateBudget::OVERFLOW - 19_105
        );
        // Enough combined space is insufficient. Neither pool loses
        // bytes and the failed comparison is counted just once.
        budget.overflow.store(2467, Relaxed);
        assert_eq!(budget.claim(index, whole), None);
        assert_eq!(budget.declined.load(Relaxed), 3);
        assert_eq!(budget.remaining.load(Relaxed), 16_638);
        assert_eq!(budget.overflow.load(Relaxed), 2467);
        // A prepaid page needs no further reservation at either scope.
        let page = Stamp {
            size: UpdateBudget::PREPAID,
            ..index
        };
        assert_eq!(budget.claim(page, None), Some(()));
        assert_eq!(budget.claim(page, Some(UpdateScope::Script)), Some(()));
        assert_eq!(budget.claim(page, whole), Some(()));
        assert_eq!(budget.remaining.load(Relaxed), 16_638 - 3 * 4096);
        assert_eq!(budget.overflow.load(Relaxed), 2467);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn whole_update_reserve_charges_failed_content_and_identity_checks() {
        use std::sync::atomic::Ordering::Relaxed;
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::at(tmp.path().join("store")).unwrap();
        let probes = Predecessors::new(store.stamps());
        let path = tmp.path().join("index");
        let other = tmp.path().join("other");
        fs::write(&path, [1; 8192]).unwrap();
        fs::write(&other, [1; 8192]).unwrap();
        let stamp = Stamp::of(&fs::metadata(&path).unwrap());
        probes.updates.remaining.store(0, Relaxed);
        let worker = probes.clone();
        let check = |byte| {
            worker.updates.verify(
                UpdateScope::Whole,
                store.stamps(),
                &path,
                stamp,
                *blake3::hash(&[byte; 8192]).as_bytes(),
            )
        };
        assert_eq!(check(0), Err("changed_bytes"));
        fs::rename(&other, &path).unwrap();
        assert_eq!(check(1), Err("open_or_stamp"));
        assert_eq!(
            probes.updates.overflow.load(Relaxed),
            UpdateBudget::OVERFLOW - 2 * 8192
        );
        assert_eq!(probes.updates.declined.load(Relaxed), 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn shared_update_snapshots_reopen_the_index_and_check_its_identity() {
        use std::os::unix::fs::symlink;
        use std::sync::atomic::Ordering::Relaxed;
        let temp = tempfile::tempdir().unwrap();
        let store = Store::at(temp.path().join("cache")).unwrap();
        let roots = Roots {
            work: None,
            target: None,
        };
        let index = temp.path().join("index");
        let other = temp.path().join("other");
        let alias = temp.path().join("alias");
        let data = vec![42; 8192];
        fs::write(&index, &data).unwrap();
        fs::write(&other, &data).unwrap();
        symlink(&index, &alias).unwrap();
        let stamp = Stamp::of(&fs::metadata(&index).unwrap());
        crate::stamps::wait_for_stable_stamp(&index);
        let probes = Predecessors::new(store.stamps());
        let worker = probes.clone();
        let digest = *blake3::hash(&data).as_bytes();
        probes
            .updates
            .remaining
            .store(8192 + 3 * 4096 + 8192, Relaxed);
        assert_eq!(probes.capture_update(&roots, &index, stamp), Some(digest));
        assert_eq!(worker.capture_update(&roots, &alias, stamp), None);
        assert_eq!(worker.capture_update(&roots, &other, stamp), None);
        assert_eq!(worker.capture_update(&roots, &index, stamp), Some(digest));
        assert!(
            probes
                .updates
                .metrics()
                .unwrap()
                .contains("shared_initial=1")
        );
        assert_eq!(worker.updates.remaining.load(Relaxed), 8192);
        assert_eq!(
            worker
                .updates
                .verify(UpdateScope::Script, store.stamps(), &index, stamp, digest),
            Ok(())
        );
        assert_eq!(worker.updates.remaining.load(Relaxed), 0);
        assert_eq!(worker.capture_update(&roots, &index, stamp), None);
        let fresh = Predecessors::new(store.stamps());
        assert_eq!(
            fresh
                .updates
                .verify(UpdateScope::Whole, store.stamps(), &alias, stamp, digest),
            Err("open_or_stamp")
        );
        fresh.updates.remaining.store(4096, Relaxed);
        assert_eq!(fresh.capture_update(&roots, &index, stamp), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn update_snapshots_reserve_all_reads_and_never_follow_links() {
        use std::os::unix::fs::symlink;
        use std::sync::atomic::Ordering::Relaxed;
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let roots = Roots {
            work: None,
            target: Some(crate::roots::Root::at(target.clone())),
        };
        let store = Store::at(tmp.path().join("store")).unwrap();
        let probes = Predecessors::new(store.stamps());
        let worker = probes.clone();
        let index = tmp.path().join("index");
        let stamp = Stamp::default();
        let big = Stamp {
            size: 128 * 1024 + 1,
            ..stamp
        };
        probes.updates.remaining.store(12288, Relaxed);
        assert_eq!(worker.capture_update(&roots, &index, big), None);
        assert_eq!(
            worker.capture_update(&roots, &target.join("previous"), stamp),
            None
        );
        assert_eq!(probes.updates.remaining.load(Relaxed), 12288);
        assert_eq!(worker.capture_update(&roots, &index, stamp), None);
        assert_eq!(probes.updates.remaining.load(Relaxed), 8192);
        let page = Stamp {
            size: 4096,
            ..stamp
        };
        assert_eq!(worker.capture_update(&roots, &index, page), None);
        assert_eq!(probes.updates.remaining.load(Relaxed), 8192);
        let half = Stamp {
            size: 2048,
            ..stamp
        };
        assert_eq!(worker.capture_update(&roots, &index, half), None);
        assert_eq!(probes.updates.remaining.load(Relaxed), 2048);
        assert_eq!(worker.capture_update(&roots, &index, stamp), None);
        assert_eq!(probes.updates.remaining.load(Relaxed), 2048);
        fs::create_dir(&target).unwrap();
        fs::write(target.join("previous"), b"first").unwrap();
        symlink(&target, &index).unwrap();
        assert!(open_for_snapshot(&index.join("previous")).is_none());
        let link = tmp.path().join("link");
        symlink(target.join("previous"), &link).unwrap();
        assert!(open_for_snapshot(&link).is_none());
    }

    #[test]
    fn object_names_keep_all_digest_bytes_and_the_literal_cache_root() {
        use std::os::unix::ffi::OsStrExt;
        let digest = std::array::from_fn(|i| (i * 17 + 3) as u8);
        let expected = "objects/03/1425364758697a8b9cadbecfe0f102132435465768798a9bacbdcedff00112";
        assert_eq!(
            blake3::Hash::from(digest).to_string(),
            expected[8..].replace('/', "")
        );
        for root in [b"".as_slice(), b"/", b"a b/", b"/cache/\xff.root", b"rel//"] {
            let dir = Path::new(std::ffi::OsStr::from_bytes(root));
            assert_eq!(
                object_path(dir, &digest, false).as_os_str(),
                dir.join(expected).as_os_str()
            );
            assert_eq!(
                object_path(dir, &digest, true).as_os_str(),
                dir.join(format!("{expected}.zst")).as_os_str()
            );
        }
    }

    #[test]
    fn concurrent_ranked_state_publishers_respect_the_recipe_limit() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let store = Store::at(cache.clone()).unwrap();
        let recipe = [13; 32];
        let writers = 8;
        let barrier = std::sync::Barrier::new(writers);
        std::thread::scope(|scope| {
            for n in 0..writers {
                let (cache, barrier) = (&cache, &barrier);
                let path = dir.path().join(format!("file-{n}"));
                scope.spawn(move || {
                    let mut store = Store::at(cache.clone()).unwrap();
                    fs::write(&path, vec![n as u8; 4096]).unwrap();
                    let file = store.stage(&path, &Roots::default()).unwrap();
                    let detail = crate::command::encode_detail(0, b"", b"");
                    let manifest = Manifest {
                        saved_at: n as u64 + 1,
                        saved: vec![crate::manifest::Output {
                            root: crate::roots::TARGET,
                            path: "inc/crate/s-test/dep-graph.bin".into(),
                            mode: 0o644,
                            encoding: Encoding::Raw,
                            size: file.size,
                            digest: file.digest,
                        }],
                        detail: *blake3::hash(&detail).as_bytes(),
                        ..Manifest::default()
                    };
                    barrier.wait();
                    assert!(
                        store
                            .commit(
                                crate::incremental::PRODUCER,
                                &recipe,
                                &manifest,
                                &detail,
                                0,
                                &mut [file]
                            )
                            .unwrap()
                            .is_some()
                    );
                });
            }
        });
        let candidates = store.candidates(&recipe).unwrap();
        assert_eq!(candidates.len(), crate::incremental::VARIANTS);
        for c in candidates {
            let m = Manifest::decode_verified(&store.record(&c).unwrap(), &recipe, &c.key).unwrap();
            assert!(store.has_object(&m.saved[0].digest));
        }
    }

    #[test]
    fn live_incremental_table_is_verified_after_cloning() {
        let dir = tempfile::tempdir_in(
            std::env::var_os("JATO_TEST_DIR")
                .map(PathBuf::from)
                .filter(|p| p.is_dir())
                .unwrap_or_else(std::env::temp_dir),
        )
        .unwrap();
        let source = dir.path().join("live.bin");
        let dest = dir.path().join("private.bin");
        let bytes = vec![42; 1 << 20];
        let output = crate::manifest::Output {
            root: crate::roots::TARGET,
            path: "query-cache.bin".into(),
            digest: *blake3::hash(&bytes).as_bytes(),
            size: bytes.len() as u64,
            mode: 0o644,
            encoding: Encoding::Raw,
        };
        fs::write(&source, vec![17; bytes.len()]).unwrap();
        assert!(!verified_table_clone(&source, &dest, &output));
        assert!(!dest.exists());
        if clones(dir.path()) {
            fs::write(&source, &bytes).unwrap();
            assert!(verified_table_clone(&source, &dest, &output));
            fs::write(&source, b"changed").unwrap();
            assert_eq!(fs::read(&dest).unwrap(), bytes);
        }
    }

    #[test]
    fn worker_stores_share_handles_without_copying_pending_updates() {
        let tmp = tempfile::tempdir().unwrap();
        let mut parent = Store::at(tmp.path().join("cache")).unwrap();
        let shared = Arc::new(SharedStamps::new());
        parent.set_shared_stamps(shared.clone());
        parent.force_packed = true;
        parent.clone = false;
        parent.verify = true;
        parent.env_limit = Some(123456);
        parent.env_memory = Some(4096);
        parent.used.push([1; 32]);
        parent.noted.push([2; 32]);
        parent.counts.insert("one".into(), 1);
        let mut worker = parent.for_worker();
        assert!(worker.used.is_empty() && worker.noted.is_empty() && worker.counts.is_empty());
        assert!(Arc::ptr_eq(&parent.objects, &worker.objects));
        assert!(Arc::ptr_eq(worker.shared_stamps().unwrap(), &shared));
        assert!(worker.verify && worker.force_packed && !worker.clone);
        assert_eq!(worker.env_limit, parent.env_limit);
        assert_eq!(worker.env_memory, parent.env_memory);
        worker.used.push([3; 32]);
        assert_eq!(parent.used, [[1; 32]]);
        parent.used.clear();
        parent.noted.clear();
        parent.counts.clear();
        worker.used.clear();
        drop(parent);
        worker.put_aux(index::AUX_KIND_MARK, b"worker-test", b"saved");
        assert_eq!(
            worker
                .get_aux(index::AUX_KIND_MARK, b"worker-test")
                .unwrap()
                .1,
            b"saved"
        );
    }

    #[test]
    fn metadata_backing_never_follows_redirected_directories_or_a_replaced_artifact() {
        use std::os::unix::fs::{MetadataExt, symlink};
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("target");
        let outside = tmp.path().join("personal");
        let profile = Path::new("debug");
        let rel = Path::new("debug/deps/libdep-abc.rmeta");
        let file = root.join(rel);
        let state = root.join("debug/incremental");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(&file, b"first").unwrap();
        let stamp = || Stamp::of(&fs::metadata(&file).unwrap());
        let old = stamp();
        fs::write(&file, b"second").unwrap();
        assert!(link_metadata(&root, profile, rel, old).is_err());
        symlink(&outside, &state).unwrap();
        assert!(link_metadata(&root, profile, rel, stamp()).is_err());
        fs::remove_file(&state).unwrap();
        fs::create_dir(&state).unwrap();
        symlink(&outside, state.join(META_ALIASES)).unwrap();
        let name = blake3::hash(rel.as_os_str().as_bytes()).to_hex();
        let other = outside.join(name.as_str());
        fs::write(&other, b"unrelated").unwrap();
        assert!(link_metadata(&root, profile, rel, stamp()).is_err());
        assert!(drop_metadata_link(&root, profile, rel).is_err());
        assert_eq!(fs::metadata(&file).unwrap().nlink(), 1);
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
        assert_eq!(fs::read(other).unwrap(), b"unrelated");
    }

    #[test]
    fn overlay_copies_check_small_lengths_and_publish_only_complete_files() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("input");
        let dest = dir.path().join("nested/output");
        let limit = 64 << 10;
        for n in [0, 1, limit - 1, limit, limit + 1] {
            let data: Vec<_> = (0..n).map(|x| (x % 251) as u8).collect();
            fs::write(&src, &data).unwrap();
            clone_or_copy_file(&src, &dest).unwrap();
            assert_eq!(fs::read(&dest).unwrap(), data);
            let input = || File::open(&src).unwrap();
            let private = stage_copy(&mut input(), &dest, Some(n as u64)).unwrap();
            assert_eq!(fs::read(private.path()).unwrap(), data);
            fs::write(&src, b"replacement").unwrap();
            assert_eq!(fs::read(&dest).unwrap(), data);
            assert_eq!(fs::read(private.path()).unwrap(), data);
            for wrong in [0, 10, 12, 65536] {
                assert!(stage_copy(&mut input(), &dest, Some(wrong)).is_err());
                assert_eq!(fs::read(&dest).unwrap(), data);
            }
        }
    }

    #[test]
    fn verified_metadata_checks_the_staged_bytes_even_with_a_matching_stamp() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::at(tmp.path().join("cache")).unwrap();
        store.verify = true;
        let src = tmp.path().join("from.rmeta");
        let dst = tmp.path().join("to.rmeta");
        let expected = *blake3::hash(b"valid").as_bytes();
        fs::write(&src, b"wrong").unwrap();
        fs::write(&dst, b"keep").unwrap();
        // Simulate damage invisible to stat on a non-checksumming volume.
        store
            .stamps()
            .put(&Stamp::of(&fs::metadata(&src).unwrap()), expected);
        assert!(
            store
                .verified_overlay_file(&src, 5, expected, None)
                .is_none()
        );
        assert!(
            store
                .restore_diag_metadata(&src, &dst, 5, expected)
                .is_none()
        );
        assert_eq!(fs::read(&dst).unwrap(), b"keep");
        fs::write(&src, b"valid").unwrap();
        assert!(
            store
                .restore_diag_metadata(&src, &dst, 5, expected)
                .is_some()
        );
        assert_eq!(fs::read(&dst).unwrap(), b"valid");
    }

    #[test]
    fn clone_probes_leave_preexisting_names_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let sentinel = dir
            .path()
            .join(format!("tmp-clone-{}-a", std::process::id()));
        fs::write(&sentinel, b"other probe").unwrap();
        let _ = clones(dir.path());
        assert_eq!(fs::read(sentinel).unwrap(), b"other probe");
    }

    #[test]
    fn renaming_a_populated_directory_keeps_file_stamps_intact() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("target.jato-test");
        let sub = staging.join("debug/deps");
        fs::create_dir_all(&sub).unwrap();
        let file_path = sub.join("libfoo.rlib");
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&file_path)
            .unwrap();
        f.write_all(b"hello world").unwrap();
        let times = [
            libc::timespec {
                tv_sec: 0,
                tv_nsec: libc::UTIME_OMIT,
            },
            libc::timespec {
                tv_sec: 1_700_000_000,
                tv_nsec: 123_456_789,
            },
        ];
        assert_eq!(unsafe { libc::futimens(f.as_raw_fd(), times.as_ptr()) }, 0);
        let before = Stamp::of(&f.metadata().unwrap());
        drop(f);

        let target = dir.path().join("target");
        fs::rename(&staging, &target).unwrap();
        let after = Stamp::of(&fs::metadata(target.join("debug/deps/libfoo.rlib")).unwrap());
        assert_eq!(before, after);
    }

    fn restore_damaged(encoding: Encoding, packed: bool, size: u64, data: &[u8]) -> (usize, u64) {
        let dir = tempfile::tempdir().unwrap();
        let source = object_path(dir.path(), &[7; 32], packed);
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        let objects = Directory::in_cache(dir.path(), "objects").unwrap();
        fs::write(&source, data).unwrap();
        let output = crate::manifest::Output {
            root: crate::roots::ABSOLUTE,
            path: dir.path().join("output"),
            digest: [7; 32],
            size,
            mode: 0o644,
            encoding,
        };
        let work = Work {
            at: 0,
            output: &output,
            dest: &output.path,
            direct: None,
            source,
            packed,
        };
        let how = How {
            rejected: Mutex::default(),
            objects: &objects,
            verify: true,
            clone: false,
            roots: &Roots::default(),
            time: None,
            umask: 0,
        };
        let mut scratch = RestoreScratch::new().unwrap();
        let (temp, _, verdict) = place(work, &how, &mut scratch);
        assert_eq!(verdict.unwrap(), Some(false));
        assert!(!output.path.exists());
        (
            scratch.in_buf.len(),
            temp.map_or(0, |file| file.metadata().unwrap().len()),
        )
    }

    #[test]
    fn materialized_objects_keep_mode_and_ignore_links_and_special_files() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let cache = cache_beside(&dir);
        let store = Store::at(cache.clone()).unwrap();
        let bytes = b"contents";
        let digest = *blake3::hash(bytes).as_bytes();
        let object = object_path(&cache, &digest, false);
        let shard = object.parent().unwrap();
        fs::create_dir_all(shard).unwrap();
        let out = dir.path().join("out");
        let put = |mode| {
            store
                .materialize_raw_object(&digest, bytes.len() as u64, mode, &out)
                .unwrap()
        };
        fs::write(&object, bytes).unwrap();
        assert!(put(0o600));
        assert!(put(0o700));
        assert_eq!(out.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        fs::remove_file(&out).unwrap();

        let archive = dir.path().join("archived");
        fs::rename(shard, &archive).unwrap();
        symlink(&archive, shard).unwrap();
        assert!(!put(0o700));
        fs::remove_file(shard).unwrap();
        fs::create_dir(shard).unwrap();
        let archived = archive.join(object.file_name().unwrap());
        let old = SystemTime::now() - Duration::from_secs(3600);
        File::open(&archived).unwrap().set_modified(old).unwrap();
        let mtime = archived.metadata().unwrap().modified().unwrap();
        symlink(&archived, &object).unwrap();
        touch_path_now(&object);
        assert_eq!(archived.metadata().unwrap().modified().unwrap(), mtime);
        assert!(!put(0o700));
        fs::remove_file(&object).unwrap();
        fs::create_dir(&object).unwrap();
        assert!(!put(0o700));
        assert!(!out.exists());
        assert_eq!(fs::read(archived).unwrap(), bytes);
    }

    #[test]
    fn damaged_objects_cannot_grow_the_restore_buffer_without_limit() {
        let data = vec![0; 8 << 20];
        let (marked, _) = restore_damaged(Encoding::Text, false, 17, &data);
        let (packed, _) = restore_damaged(Encoding::Raw, true, 64 << 10, &data);
        assert!(
            marked <= 18 && packed <= 2 << 20,
            "read {marked} and {packed}"
        );
    }

    #[test]
    fn damaged_objects_cannot_expand_beyond_the_expected_output() {
        let size = BULK_DECOMPRESS_LIMIT + 1;
        let data = vec![55; size as usize + (1 << 20)];
        let compressed = zstd::encode_all(&data[..], 1).unwrap();
        let (_, written) = restore_damaged(Encoding::Raw, true, size, &compressed);
        assert!(written <= size, "wrote {written} for {size}");
    }

    fn check_orphan_representation(packed: bool, before: bool, direct: bool) {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::at(dir.path().join("cache")).unwrap();
        store.clone = !packed;
        store.force_packed = packed;
        store.verify = false;
        let roots = Roots::default();
        let bytes = vec![0; 128 * 1024];
        let digest = *blake3::hash(&bytes).as_bytes();
        let source = dir.path().join("source");
        fs::write(&source, &bytes).unwrap();
        let orphan = object_path(&store.dir, &digest, if before { packed } else { !packed });
        let plant = || {
            let wrong = vec![1; bytes.len()];
            fs::create_dir_all(orphan.parent().unwrap()).unwrap();
            if orphan.extension().is_some_and(|ext| ext == "zst") {
                fs::write(&orphan, zstd::encode_all(&wrong[..], 1).unwrap()).unwrap();
            } else {
                fs::write(&orphan, wrong).unwrap();
            }
        };
        if before {
            plant();
        }
        let mut staged = [store
            .stage_many_inner(&[&source], &roots, None, false, !packed, false, false, 1)
            .pop()
            .unwrap()
            .unwrap()];
        assert_eq!(staged[0].digest, digest);
        assert_eq!(staged[0].packed, packed);
        let out = dir.path().join("out");
        let mut manifest = Manifest::default();
        manifest.outputs.push(crate::manifest::Output {
            root: crate::roots::ABSOLUTE,
            path: out.clone(),
            digest,
            size: staged[0].size,
            mode: staged[0].mode,
            encoding: Encoding::Raw,
        });
        let detail = crate::command::encode_detail(0, b"", b"");
        manifest.detail = *blake3::hash(&detail).as_bytes();
        let recipe = [9; 32];
        store
            .commit("compiler", &recipe, &manifest, &detail, 1, &mut staged)
            .unwrap()
            .unwrap();
        if !before {
            plant();
            store.clone = packed;
            store.force_packed = !packed;
        }
        if direct {
            assert!(
                store
                    .materialize_raw_object(&digest, bytes.len() as u64, 0o644, &out)
                    .unwrap()
            );
        } else {
            let candidate = store.candidates(&recipe).unwrap().pop().unwrap();
            let mut damaged = false;
            let restored = store
                .restore(
                    &candidate,
                    &mut manifest,
                    &roots,
                    Placing::default(),
                    &mut damaged,
                )
                .unwrap();
            assert!(!damaged && restored.is_some());
        }
        assert!(fs::read(&out).unwrap() == bytes);
        let state = dir.path().join("session");
        fs::create_dir(&state).unwrap();
        assert!(
            store
                .stage_saved(&manifest.outputs, &roots, &state, None)
                .is_some()
        );
        assert!(fs::read(state.join("out")).unwrap() == bytes);
    }

    #[test]
    fn orphan_representation_does_not_shadow_a_packed_diagnostic_input() {
        check_orphan_representation(true, false, true);
    }

    #[test]
    fn orphan_representation_does_not_shadow_a_packed_restore() {
        check_orphan_representation(true, false, false);
    }

    #[test]
    fn orphan_representation_does_not_shadow_a_raw_restore() {
        check_orphan_representation(false, false, false);
    }

    #[test]
    fn orphan_representation_cannot_be_published_as_raw() {
        check_orphan_representation(false, true, false);
    }

    #[test]
    fn orphan_representation_cannot_be_published_as_packed() {
        check_orphan_representation(true, true, false);
    }

    #[test]
    fn orphan_representation_is_verified_before_unindexed_diagnostic_use() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::at(dir.path().join("cache")).unwrap();
        store.verify = false;
        let digest = *blake3::hash(b"good").as_bytes();
        let path = object_path(&store.dir, &digest, false);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let out = dir.path().join("out");
        fs::write(&path, b"evil").unwrap();
        assert!(
            !store
                .materialize_raw_object(&digest, 4, 0o600, &out)
                .unwrap()
        );
        assert!(!out.exists());
        let packed = object_path(&store.dir, &digest, true);
        fs::write(&packed, zstd::encode_all(&b"good"[..], 1).unwrap()).unwrap();
        assert!(
            store
                .materialize_raw_object(&digest, 4, 0o600, &out)
                .unwrap()
        );
        assert_eq!(fs::read(&out).unwrap(), b"good");
        assert_eq!(fs::read(&path).unwrap(), b"evil");
        fs::remove_file(&out).unwrap();
        fs::remove_file(packed).unwrap();
        fs::write(path, b"good").unwrap();
        assert!(
            store
                .materialize_raw_object(&digest, 4, 0o600, &out)
                .unwrap()
        );
        assert_eq!(fs::read(out).unwrap(), b"good");
    }

    #[test]
    fn a_failed_diagnostic_rename_keeps_the_destination_and_no_staging_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::at(dir.path().join("cache"))?;
        let digest = *blake3::hash(b"good").as_bytes();
        let path = object_path(&store.dir, &digest, false);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, b"good")?;
        let parent = dir.path().join("output");
        let occupied = parent.join("keep");
        fs::create_dir_all(&occupied)?;
        assert!(
            store
                .materialize_raw_object(&digest, 4, 0o600, &occupied)
                .is_err()
        );
        assert!(occupied.is_dir());
        assert_eq!(fs::read_dir(parent)?.count(), 1);
        Ok(())
    }

    #[test]
    fn orphan_representation_is_not_uploaded_to_a_remote_cache() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::at(dir.path().join("cache")).unwrap();
        let remote = dir.path().join("remote");
        store.remote = Some(crate::remote::Remote::parse(remote.to_str().unwrap()).unwrap());
        let source = dir.path().join("src");
        let bytes = b"the published bytes";
        fs::write(&source, bytes).unwrap();
        let mut staged = [store.stage(&source, &Roots::default()).unwrap()];
        assert!(!staged[0].packed);
        let digest = staged[0].digest;
        let shadow = object_path(&store.dir, &digest, true);
        fs::create_dir_all(shadow.parent().unwrap()).unwrap();
        fs::write(
            &shadow,
            zstd::encode_all(&b"the abandoned bytes"[..], 1).unwrap(),
        )
        .unwrap();
        let detail = crate::command::encode_detail(0, b"", b"");
        let manifest = Manifest {
            outputs: vec![crate::manifest::Output {
                root: crate::roots::TARGET,
                path: "out".into(),
                digest,
                size: bytes.len() as u64,
                mode: 0o644,
                encoding: Encoding::Raw,
            }],
            detail: *blake3::hash(&detail).as_bytes(),
            ..Default::default()
        };
        store
            .commit("unit", &[42; 32], &manifest, &detail, 1, &mut staged)
            .unwrap()
            .unwrap();
        let hex = blake3::Hash::from(digest).to_hex();
        let sent = remote.join(format!("v1/objects/{}/{hex}.zst", &hex[..2]));
        assert_eq!(zstd::decode_all(File::open(sent).unwrap()).unwrap(), bytes);
    }

    #[test]
    fn a_rejected_object_cannot_remove_a_replacement_or_trust_a_wrong_size() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::at(cache_beside(&dir))?;
        let good = b"original";
        let digest = *blake3::hash(good).as_bytes();
        let path = object_path(&store.dir, &digest, false);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(&path, b"truncated or damaged")?;
        let mut wg = WriteGuard::begin(&store.env, &store.dir, "test")?;
        let size = good.len() as u64;
        index::NewObjects::default().insert(
            &mut wg.tx,
            &store.tables,
            &digest,
            size,
            size,
            false,
        )?;
        wg.commit_synced(&store.env, &store.stamps)?;
        let mut out = crate::manifest::Output {
            root: crate::roots::TARGET,
            path: "out".into(),
            digest,
            size,
            mode: 0o644,
            encoding: Encoding::Raw,
        };
        let roots = Roots::default();
        let how = How {
            objects: &store.objects,
            rejected: Mutex::default(),
            verify: true,
            clone: false,
            roots: &roots,
            time: None,
            umask: 0,
        };
        how.reject(&out, false, Stamp::of(&fs::metadata(&path)?));
        let replacement = dir.path().join("repaired");
        fs::write(&replacement, good)?;
        fs::rename(&replacement, &path)?;
        out.size += 1;
        how.reject(&out, false, Stamp::of(&fs::metadata(&path)?));
        how.discard_rejected(&store);
        assert_eq!(fs::read(&path)?, good);
        Ok(())
    }

    #[test]
    fn a_reader_of_a_replaced_result_cannot_retire_the_new_one() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cache = dir.path().join("cache");
        let mut store = Store::at(cache.clone())?;
        let roots = Roots::default();
        let recipe = [87; 32];
        let publish = |store: &mut Store, bytes: &[u8], message: &[u8]| -> Result<Digest> {
            let src = dir.path().join("source");
            fs::write(&src, bytes)?;
            let mut staged = [store.stage(&src, &roots)?];
            let detail = crate::command::encode_detail(0, message, b"");
            let manifest = Manifest {
                outputs: vec![crate::manifest::Output {
                    root: crate::roots::ABSOLUTE,
                    path: dir.path().join("dest"),
                    digest: staged[0].digest,
                    size: staged[0].size,
                    mode: staged[0].mode,
                    encoding: staged[0].encoding,
                }],
                detail: *blake3::hash(&detail).as_bytes(),
                ..Default::default()
            };
            Ok(store
                .commit("unit", &recipe, &manifest, &detail, 1, &mut staged)?
                .unwrap())
        };
        let key = publish(&mut store, b"first", b"a")?;
        let mut peer = Store::at(cache)?;
        // Stop after decoding, then let another publisher replace either
        // the linked file or just the captured output. Resume the restore.
        for (bytes, message) in [(b"after", b"a"), (b"after", b"b")] {
            let candidate = store.candidates(&recipe)?.remove(0);
            let mut old =
                Manifest::decode_verified(&store.record(&candidate).unwrap(), &recipe, &key)?;
            assert_eq!(publish(&mut peer, bytes, message)?, key);
            let mut damaged = false;
            assert!(
                store
                    .restore(
                        &candidate,
                        &mut old,
                        &roots,
                        Placing::default(),
                        &mut damaged
                    )?
                    .is_none()
            );
            if damaged {
                store.forget(candidate.rejected(Some(old.detail)));
            }
            let live = store
                .entry(&key)?
                .expect("a stale reader removed the replacement");
            let saved = Manifest::decode_verified(&store.record(&live).unwrap(), &recipe, &key)?;
            assert_eq!(saved.outputs[0].digest, *blake3::hash(bytes).as_bytes());
            assert_eq!(
                store.detail(&live).unwrap().0,
                crate::command::encode_detail(0, message, b"")
            );
        }
        assert_eq!(
            store
                .stats(false)?
                .counters
                .get("damaged")
                .copied()
                .unwrap_or(0),
            0
        );
        // Genuine damage to the generation we just read is still retired.
        let current = store.entry(&key)?.unwrap();
        let mut saved = Manifest::decode_verified(&store.record(&current).unwrap(), &recipe, &key)?;
        let digest = saved.outputs[0].digest;
        let row = store.object_row(&digest)?.unwrap();
        fs::remove_file(object_path(&store.dir, &digest, row.packed))?;
        let mut damaged = false;
        assert!(
            store
                .restore(
                    &current,
                    &mut saved,
                    &roots,
                    Placing::default(),
                    &mut damaged
                )?
                .is_none()
        );
        assert!(damaged);
        // A matching publication can refill a missing object under the
        // same key even if its captured diagnostics are unchanged.
        assert_eq!(publish(&mut peer, b"after", b"b")?, key);
        assert!(object_path(&store.dir, &digest, row.packed).is_file());
        store.forget(current.rejected(Some(saved.detail)));
        let repaired = store
            .entry(&key)?
            .expect("a stale reader removed an identical repair");
        assert_eq!(
            store
                .stats(false)?
                .counters
                .get("damaged")
                .copied()
                .unwrap_or(0),
            0
        );
        fs::remove_file(object_path(&store.dir, &digest, row.packed))?;
        let mut damaged = false;
        assert!(
            store
                .restore(
                    &repaired,
                    &mut saved,
                    &roots,
                    Placing::default(),
                    &mut damaged
                )?
                .is_none()
        );
        assert!(damaged);
        store.forget(repaired.rejected(Some(saved.detail)));
        assert!(store.entry(&key)?.is_none());
        assert_eq!(store.stats(false)?.counters.get("damaged"), Some(&1));
        Ok(())
    }

    #[test]
    fn republishing_a_variant_promotes_it_and_accounts_for_its_changed_detail() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::at(dir.path().join("cache"))?;
        let recipe = [44; 32];
        let publish = |store: &mut Store, input: u8, length: usize| -> Result<Digest> {
            let detail = crate::command::encode_detail(0, &vec![input; length], b"");
            let manifest = Manifest {
                env: vec![(b"MODE".to_vec(), Some(vec![input]))],
                detail: *blake3::hash(&detail).as_bytes(),
                ..Default::default()
            };
            let key = store
                .commit("unit", &recipe, &manifest, &detail, length as u64, &mut [])?
                .unwrap();
            let entries = store.candidates(&recipe)?;
            assert_eq!(entries[0].key, key);
            assert_eq!(store.detail(&entries[0]).unwrap(), (detail, length as u64));
            let ro = store.env.begin_ro()?;
            let mut charged = 0;
            for entry in entries {
                let saved = ro.get(store.tables.entry_manifest, &entry.key)?.unwrap();
                let detail = ro.get(store.tables.entry_detail, &entry.key)?.unwrap();
                charged += ENTRY_OVERHEAD + (saved.len() + detail.len()) as u64;
            }
            assert_eq!(
                index::get_counter_ro(&ro, &store.tables, b"bytes")?,
                charged as i64
            );
            Ok(key)
        };
        let first = publish(&mut store, b'a', 24)?;
        let second = publish(&mut store, b'b', 48)?;
        assert_ne!(first, second);
        // Both in-place changes and full replacements make this the newest variant.
        for size in [24, 1024, 64, 16384, 3] {
            assert_eq!(publish(&mut store, b'a', size)?, first);
        }
        assert_eq!(publish(&mut store, b'b', 81)?, second);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_published_replacement_finishes_its_unlinks_and_preserves_shared_objects() -> Result<()> {
        replace_twice(false)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_sweep_spares_files_adopted_after_a_publisher_handed_them_on() -> Result<()> {
        replace_twice(true)
    }

    #[cfg(target_os = "linux")]
    fn replace_twice(queued: bool) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::at(dir.path().join("cache"))?;
        let _worker = if queued {
            Some(crate::ofd_lock::IndexLock::try_worker(&store.dir)?.unwrap())
        } else {
            None
        };
        let sweep = || InlineSweep {
            start: 0,
            count: 256,
            grace: 0,
            legacy_pending: false,
        };
        let mut strays = Vec::new();
        let detail = crate::command::encode_detail(0, b"", b"");
        let recipe = [13; 32];
        let mut prior = Vec::new();
        let mut key = None;
        for generation in [1u8, 2, 1] {
            let mut record = Manifest {
                detail: *blake3::hash(&detail).as_bytes(),
                ..Default::default()
            };
            let mut staged = Vec::new();
            let mut paths = Vec::new();
            for i in 0..=8 {
                let name = format!("result-{i}");
                let src = dir.path().join(&name);
                fs::write(&src, [i, generation * i].repeat(4096))?;
                let file = store.stage(&src, &Roots::default())?;
                paths.push(object_path(&store.dir, &file.digest, file.packed));
                record.outputs.push(crate::manifest::Output {
                    root: crate::roots::TARGET,
                    path: name.into(),
                    digest: file.digest,
                    size: file.size,
                    mode: file.mode,
                    encoding: file.encoding,
                });
                staged.push(file);
            }
            let published = store
                .commit("unit", &recipe, &record, &detail, 1, &mut staged)?
                .unwrap();
            assert_eq!(*key.get_or_insert(published), published);
            assert!(paths.iter().all(|p| p.exists()));
            for (i, path) in std::mem::replace(&mut prior, paths).iter().enumerate() {
                assert_eq!(path.exists(), queued || i == 0);
            }
            if queued && generation == 2 {
                strays = sweep().candidates(&store)?;
                assert_eq!(strays.len(), 8);
            }
        }
        let counts = store.stats(false)?.counters;
        let direct = if queued { 0 } else { 16 };
        assert_eq!(counts["index_unlinks"], direct);
        assert_eq!(counts["index_deferred_unlinks"], direct);
        assert_eq!(counts.get("index_unlink_us").copied().unwrap_or(0), 0);
        if queued {
            assert_eq!(counts["index_room_queued"], 2);
            assert_eq!(counts["index_room_names"], 16);
            // An older Jato knows nothing about queued names. A sweep
            // that saw the first generation go must spare it now it is
            // back. The next pass finds the second generation instead.
            let writer = WriteGuard::begin(&store.env, &store.dir, "strays")?;
            for file in strays {
                file.remove_if_still_stray(&writer.tx, &store.tables, 0)?;
            }
            drop(writer);
            assert_eq!(sweep().candidates(&store)?.len(), 8);
            sweep().run(&store)?;
            assert!(sweep().candidates(&store)?.is_empty());
            assert!(prior.iter().all(|p| p.exists()));
        }
        let rows = store.stamps.churn();
        let old = &rows["unknown"];
        assert_eq!(old.superseded, 2);
        assert!(old.superseded_bytes > 2 * ENTRY_OVERHEAD);
        assert_eq!((old.retired, old.evicted), (0, 0));
        let charge = store.stats(false)?.stored_bytes;
        store.retire(&key.unwrap());
        let rows = store.stamps.churn();
        let last = &rows["unknown"];
        assert_eq!(last.superseded_bytes, old.superseded_bytes);
        assert_eq!((last.retired, last.evicted), (1, 0));
        assert_eq!(last.retired_bytes, charge);
        assert!(prior.iter().all(|p| !p.exists()));
        assert_eq!(
            store.stats(false)?.counters["index_deferred_unlinks"],
            direct
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn one_publication_can_hand_off_both_kinds_of_removal() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::at(dir.path().join("cache"))?;
        let detail = crate::command::encode_detail(0, b"", b"");
        let mut keys = Vec::new();
        let mut paths = Vec::new();
        for group in [1u8, 2] {
            let mut record = Manifest {
                detail: *blake3::hash(&detail).as_bytes(),
                ..Default::default()
            };
            let mut staged = Vec::new();
            for i in 0..5 {
                let name = format!("{group}-{i}");
                let src = dir.path().join(&name);
                fs::write(&src, [group, i].repeat(4096))?;
                let file = store.stage(&src, &Roots::default())?;
                paths.push(object_path(&store.dir, &file.digest, file.packed));
                record.outputs.push(crate::manifest::Output {
                    root: crate::roots::TARGET,
                    path: name.into(),
                    digest: file.digest,
                    size: file.size,
                    mode: file.mode,
                    encoding: file.encoding,
                });
                staged.push(file);
            }
            keys.push(
                store
                    .commit("unit", &[group; 32], &record, &detail, 1, &mut staged)?
                    .unwrap(),
            );
        }
        for abort in [true, false] {
            let mut wg = WriteGuard::begin(&store.env, &store.dir, "publish")?;
            let variants =
                index::Removals::retire(&mut wg.tx, &store.tables, &store.dir, &keys[0])?;
            let capacity =
                index::Removals::retire(&mut wg.tx, &store.tables, &store.dir, &keys[1])?;
            wg.record_removals(variants, capacity);
            if abort {
                drop(wg);
                assert!(paths.iter().all(|p| p.exists()));
            } else {
                wg.commit_synced(&store.env, store.stamps())?;
                assert!(paths.iter().all(|p| !p.exists()));
            }
        }
        let counts = store.stats(false)?.counters;
        assert_eq!(counts["index_unlinks"], 10);
        assert_eq!(counts["index_deferred_unlinks"], 10);
        Ok(())
    }

    #[test]
    fn the_same_conditions_can_publish_new_files_and_detail_atomically() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::at(dir.path().join("cache"))?;
        let roots = Roots::default();
        let recipe = [42; 32];
        let digest = |data: &[u8]| *blake3::hash(data).as_bytes();
        let common = b"shared by both generations";
        let before = b"old";
        let after = b"new";
        let publish =
            |store: &mut Store, recipe: Digest, data: &[u8], message: &[u8]| -> Result<Digest> {
                let mut outputs = Vec::new();
                let mut staged = Vec::new();
                for (path, bytes) in [
                    ("shared", common.as_slice()),
                    ("updated", data),
                    ("copy", data),
                ] {
                    let file = dir.path().join(path);
                    fs::write(&file, bytes)?;
                    staged.push(
                        store
                            .stage_many_inner(&[&file], &roots, None, false, true, false, false, 1)
                            .pop()
                            .unwrap()?,
                    );
                    outputs.push(crate::manifest::Output {
                        root: crate::roots::TARGET,
                        path: path.into(),
                        digest: digest(bytes),
                        size: bytes.len() as u64,
                        mode: 0o644,
                        encoding: Encoding::Raw,
                    });
                }
                let detail = crate::command::encode_detail(0, message, b"");
                let record = Manifest {
                    outputs,
                    detail: digest(&detail),
                    ..Default::default()
                };
                let key = store
                    .commit("unit", &recipe, &record, &detail, 1, &mut staged)?
                    .unwrap();
                let candidates = store.candidates(&recipe)?;
                assert_eq!(candidates.len(), 1);
                let raw = store.record(&candidates[0]).unwrap();
                let saved = Manifest::decode_verified(&raw, &recipe, &key)?;
                assert_eq!(saved.outputs, record.outputs);
                assert_eq!(store.detail(&candidates[0]).unwrap().0, detail);
                Ok(key)
            };
        let key = publish(&mut store, recipe, before, b"before")?;
        let old = digest(before);
        let old_path = object_path(&store.dir, &old, store.object_row(&old)?.unwrap().packed);
        assert_eq!(publish(&mut store, recipe, after, b"after")?, key);
        assert!(!old_path.exists());
        assert!(store.object_row(&old)?.is_none());
        // The next replacement needs no new object. The files can all
        // already be present under other keys.
        let other = publish(&mut store, [43; 32], before, b"other")?;
        assert_eq!(publish(&mut store, recipe, before, b"changed")?, key);
        assert_eq!(publish(&mut store, recipe, before, b"new detail")?, key);
        assert!(store.object_row(&digest(after))?.is_none());
        for bytes in [before.as_slice(), common] {
            assert_eq!(store.object_row(&digest(bytes))?.unwrap().refcount, 2);
        }
        store.retire(&key);
        assert_eq!(store.object_row(&old)?.unwrap().refcount, 1);
        store.retire(&other);
        let stats = store.stats(false)?;
        assert_eq!(
            (stats.entries, stats.objects, stats.stored_bytes),
            (0, 0, 0)
        );
        Ok(())
    }

    #[test]
    fn a_record_is_stored_beside_one_that_is_then_taken_away() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::at(dir.path().join("cache"))?;
        let source = dir.path().join("src");
        let bytes = vec![7; 2 * CLONE_FLOOR as usize];
        fs::write(&source, &bytes)?;
        let roots = Roots::default();
        let digest = *blake3::hash(&bytes).as_bytes();
        let detail = crate::command::encode_detail(0, b"said", b"");
        let place = b"JATO_WORK_AT".to_vec();
        let kept = Manifest {
            outputs: vec![crate::manifest::Output {
                root: crate::roots::TARGET,
                path: "out".into(),
                digest,
                size: bytes.len() as u64,
                mode: 0o644,
                encoding: Encoding::Raw,
            }],
            env: vec![(place.clone(), Some(b"/mnt/work#first".to_vec()))],
            detail: *blake3::hash(&detail).as_bytes(),
            ..Default::default()
        };
        let recipe = [31; 32];
        let mut staged = [store.stage(&source, &roots)?];
        let first = store
            .commit("unit", &recipe, &kept, &detail, 17, &mut staged)?
            .unwrap();
        // The same files under another condition: nothing is staged, and
        // what the command said and cost comes from the kept record.
        let mut record = kept.clone();
        record.env = vec![(place, Some(b"/mnt/work".to_vec()))];
        let beside = store
            .commit_beside("unit", &recipe, &first, &record)?
            .expect("stored beside");
        assert_ne!(beside, first);
        assert_eq!(store.object_row(&digest)?.unwrap().refcount, 2);
        let found = |store: &Store, key: &Digest| {
            store
                .candidates(&recipe)
                .unwrap()
                .into_iter()
                .find(|candidate| candidate.key == *key)
        };
        let candidate = found(&store, &beside).expect("the record beside");
        assert_eq!(store.detail(&candidate), Some((detail.clone(), 17)));
        // The kept one goes, and its object stays for the other.
        assert!(store.drop_record(&first));
        assert!(!store.drop_record(&first));
        assert!(found(&store, &first).is_none());
        assert!(found(&store, &beside).is_some());
        assert_eq!(store.object_row(&digest)?.unwrap().refcount, 1);
        // Beside a record that is gone, nothing is stored.
        let mut third = kept.clone();
        third.env = vec![(b"JATO_WORK_AT".to_vec(), Some(b"/elsewhere".to_vec()))];
        assert_eq!(store.commit_beside("unit", &recipe, &first, &third)?, None);
        Ok(())
    }

    #[test]
    fn publishing_another_command_replaces_a_truncated_shared_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::at(cache_beside(&dir))?;
        let source = dir.path().join("src");
        let bytes = vec![201; 2 * CLONE_FLOOR as usize];
        fs::write(&source, &bytes)?;
        let roots = Roots::default();
        let digest = *blake3::hash(&bytes).as_bytes();
        let detail = crate::command::encode_detail(0, b"", b"");
        let manifest = Manifest {
            outputs: vec![crate::manifest::Output {
                root: crate::roots::TARGET,
                path: "out".into(),
                digest,
                size: bytes.len() as u64,
                mode: 0o644,
                encoding: Encoding::Raw,
            }],
            detail: *blake3::hash(&detail).as_bytes(),
            ..Default::default()
        };
        for recipe in [24, 24, 25] {
            // No failed restore between publications. Test both a repeated
            // publication of the same entry and one for another command.
            // Staging already declined to use a file of the wrong length.
            let mut staged = [store
                .stage_many_inner(&[&source], &roots, None, false, true, false, false, 1)
                .pop()
                .unwrap()?];
            assert!(staged[0].has_temp());
            store
                .commit("unit", &[recipe; 32], &manifest, &detail, 1, &mut staged)?
                .unwrap();
            let row = store.object_row(&digest)?.unwrap();
            let path = object_path(&store.dir, &digest, row.packed);
            assert_eq!(fs::metadata(&path)?.len(), row.stored);
            if recipe == 24 {
                let truncated = dir.path().join("truncated");
                fs::write(&truncated, b"x")?;
                fs::rename(truncated, path)?;
            }
        }
        assert_eq!(store.object_row(&digest)?.unwrap().refcount, 2);
        let out = dir.path().join("out");
        assert!(store.materialize_raw_object(&digest, bytes.len() as u64, 0o644, &out)?);
        assert!(fs::read(out)? == bytes);
        Ok(())
    }

    #[test]
    fn a_remote_refill_keeps_both_references_and_charges_one_copy() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::at(dir.path().join("cache"))?;
        let remote = dir.path().join("remote");
        store.remote = Some(crate::remote::Remote::parse(remote.to_str().unwrap())?);
        let source = dir.path().join("src");
        let bytes = vec![201; 2 * CLONE_FLOOR as usize];
        fs::write(&source, &bytes)?;
        let roots = Roots::default();
        let mut staged = [store
            .stage_many_inner(&[&source], &roots, None, false, true, false, false, 1)
            .pop()
            .unwrap()?];
        assert!(!staged[0].packed);
        let digest = staged[0].digest;
        let detail = crate::command::encode_detail(0, b"", b"");
        let manifest = Manifest {
            outputs: vec![crate::manifest::Output {
                root: crate::roots::TARGET,
                path: "out".into(),
                digest,
                size: bytes.len() as u64,
                mode: 0o644,
                encoding: Encoding::Raw,
            }],
            detail: *blake3::hash(&detail).as_bytes(),
            ..Default::default()
        };
        let first = store
            .commit("unit", &[24; 32], &manifest, &detail, 1, &mut staged)?
            .unwrap();
        let recipe = [25; 32];
        let second = store
            .commit("unit", &recipe, &manifest, &detail, 1, &mut [])?
            .unwrap();
        let initial = store.stats(false)?;
        assert_eq!(initial.hot_bytes, bytes.len() as u64);
        store.retire(&second);
        fs::remove_file(object_path(&store.dir, &digest, false))?;

        // The other entry still owns the raw row. The fetch supplies a
        // compressed object and must not just discard it on seeing the row.
        store.clone = false;
        store.force_packed = true;
        let env = crate::manifest::Env::new();
        let mut here = crate::manifest::Here::new(&roots, &env, &[], None, false);
        assert!(store.pull_remote(&recipe, &mut here, &roots, false, "Rust compiler"));
        let row = store.object_row(&digest)?.unwrap();
        assert!(row.packed && row.refcount == 2);
        let repaired = store.stats(false)?;
        assert_eq!(repaired.hot_bytes, 0);
        assert_eq!(repaired.object_stored_bytes, row.stored);
        assert_eq!(
            repaired.stored_bytes - row.stored,
            initial.stored_bytes - initial.hot_bytes
        );

        store.retire(&first);
        assert_eq!(store.object_row(&digest)?.unwrap().refcount, 1);
        let out = dir.path().join("out");
        assert!(store.materialize_raw_object(&digest, bytes.len() as u64, 0o644, &out)?);
        assert!(fs::read(out)? == bytes);
        store.retire(&second);
        let empty = store.stats(false)?;
        assert_eq!(
            (
                empty.stored_bytes,
                empty.object_stored_bytes,
                empty.hot_bytes
            ),
            (0, 0, 0)
        );
        assert!(store.object_row(&digest)?.is_none());
        Ok(())
    }

    #[test]
    fn orphan_representation_sweep_rechecks_encoding_age_and_new_owners() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("cache")).unwrap();
        let digest = [10; 32];
        let raw = object_path(&store.dir, &digest, false);
        let packed = object_path(&store.dir, &digest, true);
        fs::create_dir_all(raw.parent().unwrap()).unwrap();
        let stale = |path: &Path| {
            File::create(path)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH)
                .unwrap()
        };
        stale(&raw);
        stale(&packed);
        let index = |packed| {
            let mut wg = WriteGuard::begin(&store.env, &store.dir, "test").unwrap();
            index::NewObjects::default()
                .insert(&mut wg.tx, &store.tables, &digest, 0, 0, packed)
                .unwrap();
            wg.commit_synced(&store.env, &store.stamps).unwrap();
        };
        index(true);
        let sweep = InlineSweep {
            start: 10,
            count: 1,
            grace: 60,
            legacy_pending: false,
        };
        let files = sweep.candidates(&store).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].file.file_name(), raw.file_name().unwrap());
        index(false);
        let wg = WriteGuard::begin(&store.env, &store.dir, "test").unwrap();
        files[0]
            .remove_if_still_stray(&wg.tx, &store.tables, 60)
            .unwrap();
        drop(wg);
        assert!(raw.exists());
        touch_path_now(&packed);
        assert!(sweep.candidates(&store).unwrap().is_empty());
        stale(&packed);
        sweep.run(&store).unwrap();
        assert!(raw.exists() && !packed.exists());

        stale(&packed);
        let twice = packed.with_extension("zst.zst");
        stale(&twice);
        let mut wg = WriteGuard::begin(&store.env, &store.dir, "test").unwrap();
        wg.tx
            .put(store.tables.objects, &digest, b"invalid")
            .unwrap();
        sweep_strays(&wg.tx, &store.tables, &store.dir).unwrap();
        assert!(raw.exists() && packed.exists() && !twice.exists());
        drop(wg);
        let wg = WriteGuard::begin(&store.env, &store.dir, "test").unwrap();
        sweep_strays(&wg.tx, &store.tables, &store.dir).unwrap();
        assert!(raw.exists() && !packed.exists());
    }

    #[test]
    fn a_packed_object_can_supply_both_literal_and_relocated_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::at(cache_beside(&dir)).unwrap();
        store.clone = false;
        store.force_packed = true;
        let roots = Roots {
            work: Some(crate::roots::Root::at("/work".into())),
            target: None,
        };
        let text = b"/work/generated/file\n".repeat(2048);
        let raw = roots.mark(&text).into_owned();
        let literal = dir.path().join("literal");
        let paths = dir.path().join("paths");
        fs::write(&literal, &raw).unwrap();
        fs::write(&paths, text).unwrap();
        let mut staged = store
            .stage_many_with(&[&literal, &paths], &roots, true)
            .into_iter()
            .collect::<Result<Vec<_>>>()
            .unwrap();
        assert_eq!(staged[0].encoding, Encoding::Raw);
        assert_eq!(staged[1].encoding, Encoding::Text);
        assert!(staged[0].packed);
        assert_eq!(staged[0].digest, staged[1].digest);
        let mut manifest = Manifest::default();
        for (name, file) in ["raw", "placed"].into_iter().zip(&staged) {
            manifest.outputs.push(crate::manifest::Output {
                root: crate::roots::ABSOLUTE,
                path: dir.path().join(name),
                digest: file.digest,
                size: file.size,
                mode: file.mode,
                encoding: file.encoding,
            });
        }
        let detail = crate::command::encode_detail(0, b"", b"");
        manifest.detail = *blake3::hash(&detail).as_bytes();
        let recipe = [8; 32];
        store
            .commit("compiler", &recipe, &manifest, &detail, 1, &mut staged)
            .unwrap()
            .unwrap();
        let candidate = store.candidates(&recipe).unwrap().pop().unwrap();
        let relocated = Roots {
            work: Some(crate::roots::Root::at("/different".into())),
            target: None,
        };
        let mut damaged = false;
        let restored = store
            .restore(
                &candidate,
                &mut manifest,
                &relocated,
                Placing::default(),
                &mut damaged,
            )
            .unwrap();
        assert!(!damaged && restored.is_some());
        assert!(fs::read(dir.path().join("raw")).unwrap() == raw);
        assert!(
            fs::read(dir.path().join("placed")).unwrap()
                == b"/different/generated/file\n".repeat(2048)
        );

        // A missing Cargo copy must match the current name in the
        // recorded rule. Check the object before trusting even a prefix.
        let literal = &manifest.outputs[0];
        let text = &manifest.outputs[1];
        let matches = |file: &crate::manifest::Output| {
            store
                .recorded_text_starts_with(file, &relocated, b"/different/generated/")
                .unwrap()
        };
        assert!(matches(text));
        assert!(!matches(literal));
        assert!(
            !store
                .recorded_text_starts_with(text, &relocated, b"/different/other/")
                .unwrap()
        );
        let mut wrong = text.clone();
        wrong.size += 1;
        assert!(!matches(&wrong));
        wrong.size = 256 * 1024 + 1;
        assert!(!matches(&wrong));
        let path = object_path(&store.dir, &text.digest, true);
        let mut altered = raw;
        *altered.last_mut().unwrap() = b'!';
        let bytes = zstd::bulk::compress(&altered, 1).unwrap();
        let other = dir.path().join("other");
        fs::write(&other, bytes).unwrap();
        fs::rename(other, path).unwrap();
        assert!(!matches(text));
    }

    #[test]
    fn bulk_decompress_handles_empty_and_small_packed_objects() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::at(dir.path().join("cache")).unwrap();
        store.clone = false;
        store.force_packed = true;
        let roots = Roots::default();
        let src_dir = dir.path().join("src");
        fs::create_dir_all(&src_dir).unwrap();
        let empty = src_dir.join("empty.bin");
        let small = src_dir.join("small.bin");
        fs::write(&empty, b"").unwrap();
        let payload: Vec<u8> = (0..64 * 1024).map(|i| (i % 251) as u8).collect();
        fs::write(&small, &payload).unwrap();
        let mut staged = vec![
            store.stage(&empty, &roots).unwrap(),
            store.stage(&small, &roots).unwrap(),
        ];
        let mut manifest = Manifest::default();
        let out_dir = dir.path().join("out");
        let outputs = [
            (out_dir.join("empty.bin"), &staged[0]),
            (out_dir.join("small.bin"), &staged[1]),
        ];
        for (p, s) in outputs {
            manifest.outputs.push(crate::manifest::Output {
                root: crate::roots::ABSOLUTE,
                path: p,
                digest: s.digest,
                size: s.size,
                mode: s.mode,
                encoding: s.encoding,
            });
        }
        let detail = crate::command::encode_detail(0, b"", b"");
        manifest.detail = *blake3::hash(&detail).as_bytes();
        let recipe = [7u8; 32];
        assert!(
            store
                .commit("compiler", &recipe, &manifest, &detail, 1, &mut staged)
                .unwrap()
                .is_some()
        );
        let cand = store.candidates(&recipe).unwrap().pop().unwrap();
        let mut damaged = false;
        let restored = store
            .restore(
                &cand,
                &mut manifest,
                &roots,
                Placing::default(),
                &mut damaged,
            )
            .unwrap();
        assert!(!damaged);
        assert!(restored.is_some());
        assert_eq!(fs::read(out_dir.join("empty.bin")).unwrap(), b"");
        assert_eq!(fs::read(out_dir.join("small.bin")).unwrap(), payload);
    }

    #[test]
    fn streaming_decompress_restores_large_packed_objects_and_detects_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::at(dir.path().join("cache")).unwrap();
        store.clone = false;
        store.force_packed = true;
        let roots = Roots::default();
        let src = dir.path().join("big.bin");
        // > BULK_DECOMPRESS_LIMIT (4 MiB) to exercise streaming raw::Decoder.
        let payload: Vec<u8> = (0..(5 * 1024 * 1024 + 123))
            .map(|i| ((i * 31 + (i >> 9)) % 251) as u8)
            .collect();
        fs::write(&src, &payload).unwrap();
        let mut staged = vec![store.stage(&src, &roots).unwrap()];
        let out_path = dir.path().join("out/big.bin");
        let mut manifest = Manifest::default();
        manifest.outputs.push(crate::manifest::Output {
            root: crate::roots::ABSOLUTE,
            path: out_path.clone(),
            digest: staged[0].digest,
            size: staged[0].size,
            mode: staged[0].mode,
            encoding: staged[0].encoding,
        });
        let detail = crate::command::encode_detail(0, b"", b"");
        manifest.detail = *blake3::hash(&detail).as_bytes();
        let recipe = [9u8; 32];
        assert!(
            store
                .commit("compiler", &recipe, &manifest, &detail, 1, &mut staged)
                .unwrap()
                .is_some()
        );
        let cand = store.candidates(&recipe).unwrap().pop().unwrap();
        let mut damaged = false;
        let restored = store
            .restore(
                &cand,
                &mut manifest,
                &roots,
                Placing::default(),
                &mut damaged,
            )
            .unwrap();
        assert!(!damaged);
        assert!(restored.is_some());
        assert_eq!(fs::read(&out_path).unwrap(), payload);

        // Truncate the stored packed object and confirm restore flags it damaged.
        let obj = object_path(&store.dir, &manifest.outputs[0].digest, true);
        let bytes = fs::read(&obj).unwrap();
        let mut perms = fs::metadata(&obj).unwrap().permissions();
        perms.set_mode(0o644);
        fs::set_permissions(&obj, perms).unwrap();
        fs::write(&obj, &bytes[..bytes.len() / 2]).unwrap();
        let mut damaged = false;
        let restored = store
            .restore(
                &cand,
                &mut manifest,
                &roots,
                Placing::default(),
                &mut damaged,
            )
            .unwrap();
        assert!(damaged);
        assert!(restored.is_none());
    }

    /// As compressible as a debug archive is, and no two pieces alike.
    fn archive_like(len: usize) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(len + 64);
        let mut i = 0u64;
        while bytes.len() < len {
            let word = i.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 40;
            bytes.extend_from_slice(format!("_ZN{word}4core3ops{i}E").as_bytes());
            i += 1;
        }
        bytes.truncate(len);
        bytes
    }

    thread_local! {
        /// Done once while the next file is put back, before it is closed.
        pub(super) static WHILE_WRITING: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::Cell::new(None) };
    }

    /// A process that starts while a program is put back has a copy of the
    /// descriptor it is written through until it runs its own program. The
    /// one put back can't be started before that.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_program_that_was_put_back_can_be_started_at_once() {
        use std::os::unix::process::CommandExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (src, out) = (dir.join("src"), dir.join("program"));
        fs::write(&src, "#!/bin/sh\nexit 7\n").unwrap();
        fs::set_permissions(&src, fs::Permissions::from_mode(0o755)).unwrap();
        let mut store = Store::at(dir.join("cache")).unwrap();
        let recipe = [7; 32];
        let mut manifest = commit_one(&mut store, &src, &out, recipe);
        let (wait, go) = io::pipe().unwrap();
        let started = Arc::new(std::sync::Barrier::new(2));
        let other = Arc::new(Mutex::new(None));
        let (begins, kept) = (Arc::clone(&started), Arc::clone(&other));
        let holds = wait.as_raw_fd();
        WHILE_WRITING.set(Some(Box::new(move || {
            let mut slow = std::process::Command::new("true");
            // This has the child wait before it runs its program, and no
            // longer than a minute if this process is gone by then.
            unsafe {
                slow.pre_exec(move || {
                    libc::alarm(60);
                    let mut byte = [0u8; 1];
                    match libc::read(holds, byte.as_mut_ptr().cast(), 1) {
                        1 => Ok(()),
                        _ => Err(io::Error::last_os_error()),
                    }
                });
            }
            let before = own_children();
            *kept.lock().unwrap() = Some(std::thread::spawn(move || slow.status().unwrap()));
            while own_children() == before {
                std::thread::sleep(Duration::from_millis(1));
            }
            begins.wait();
        })));
        let release = std::thread::spawn(move || {
            started.wait();
            std::thread::sleep(Duration::from_millis(300));
            (&go).write_all(b"x").unwrap();
        });
        assert_eq!(
            restore_one(&mut store, &mut manifest, recipe),
            (true, false)
        );
        let ended = std::process::Command::new(&out).status().unwrap();
        assert_eq!(ended.code(), Some(7));
        release.join().unwrap();
        let slow = other.lock().unwrap().take().unwrap();
        assert!(slow.join().unwrap().success());
        drop(wait);
    }

    /// How many processes this one has started that haven't been waited for.
    #[cfg(target_os = "linux")]
    fn own_children() -> usize {
        let tasks = fs::read_dir("/proc/self/task").unwrap();
        tasks
            .filter_map(|task| fs::read_to_string(task.ok()?.path().join("children")).ok())
            .map(|children| children.split_whitespace().count())
            .sum()
    }

    /// Commits one file and gives back what its record says.
    fn commit_one(store: &mut Store, src: &Path, out: &Path, recipe: Digest) -> Manifest {
        let mut staged = vec![store.stage(src, &Roots::default()).unwrap()];
        let mut manifest = Manifest::default();
        manifest.outputs.push(crate::manifest::Output {
            root: crate::roots::ABSOLUTE,
            path: out.to_owned(),
            digest: staged[0].digest,
            size: staged[0].size,
            mode: staged[0].mode,
            encoding: staged[0].encoding,
        });
        let detail = crate::command::encode_detail(0, b"", b"");
        manifest.detail = *blake3::hash(&detail).as_bytes();
        assert!(
            store
                .commit("compiler", &recipe, &manifest, &detail, 1, &mut staged)
                .unwrap()
                .is_some()
        );
        manifest
    }

    /// Puts a result back. Returns whether that worked and whether what
    /// the cache holds is damaged.
    fn restore_one(store: &mut Store, manifest: &mut Manifest, recipe: Digest) -> (bool, bool) {
        let cand = store.candidates(&recipe).unwrap().pop().unwrap();
        let mut damaged = false;
        let restored = store
            .restore(
                &cand,
                manifest,
                &Roots::default(),
                Placing::default(),
                &mut damaged,
            )
            .unwrap();
        (restored.is_some(), damaged)
    }

    #[test]
    fn large_outputs_that_shrink_are_packed_even_where_files_are_cloned() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let src = dir.join("output");
        let roots = Roots {
            work: Some(crate::roots::Root::at("/work".into())),
            target: None,
        };
        let store = Store::at(dir.join("cache")).unwrap();
        let mut scratch = StageScratch::new(&store).unwrap();
        assert!(scratch.pack_large);
        let floor = PACK_FLOOR as usize;
        let piece = scan::PIECE as usize;
        for size in [floor - 1, floor, piece, piece + 1, 3 * piece + 77] {
            let mut bytes = archive_like(size);
            // Where two pieces meet, if there are two.
            let at = if size > piece + 100 { piece - 2 } else { 1000 };
            bytes[at..at + 6].copy_from_slice(b"/work/");
            fs::write(&src, &bytes).unwrap();
            for (packs, hot) in [(true, false), (true, true), (false, false), (false, true)] {
                scratch.pack_large = packs;
                let (staged, learned) =
                    stage_file(true, hot, true, false, &src, &roots, &mut scratch).unwrap();
                assert_eq!(staged.digest, *blake3::hash(&bytes).as_bytes());
                assert_eq!(learned.unwrap().1, staged.digest);
                assert_eq!((staged.size, &staged.names[..]), (size as u64, &[true][..]));
                let stored = fs::read(staged.temp.as_ref().unwrap()).unwrap();
                assert_eq!(stored.len() as u64, staged.stored);
                if packs && size >= floor {
                    assert!(staged.packed && staged.stored < staged.size / 2);
                    let pieces = packed_pieces(&stored, staged.size).unwrap();
                    assert_eq!(pieces.len(), size.div_ceil(piece));
                }
                let raw = if staged.packed {
                    zstd::decode_all(&stored[..]).unwrap()
                } else {
                    stored
                };
                assert!(raw == bytes, "{size} packs={packs} hot={hot}");
            }
        }
        // What doesn't shrink is cloned, where files can be.
        scratch.pack_large = true;
        let mut x = 1u64;
        let noise: Vec<u8> = (0..floor + 5)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect();
        fs::write(&src, &noise).unwrap();
        assert!(!worth_packing(
            &File::open(&src).unwrap(),
            noise.len() as u64
        ));
        let (staged, _) = stage_file(true, true, true, false, &src, &roots, &mut scratch).unwrap();
        assert!(!staged.packed);
        assert!(fs::read(staged.temp.as_ref().unwrap()).unwrap() == noise);
    }

    #[test]
    fn an_output_is_unpacked_whether_it_was_packed_in_pieces_or_as_one_stream() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::at(dir.path().join("cache")).unwrap();
        store.force_packed = true;
        let src = dir.path().join("big.rlib");
        let out = dir.path().join("out/big.rlib");
        let piece = scan::PIECE as usize;
        for (n, size) in [
            // Packed in pieces, unpacked as one stream.
            PARALLEL_UNPACK as usize - 1,
            // Unpacked in pieces, the last one full or not.
            PARALLEL_UNPACK as usize,
            4 * piece + 99,
        ]
        .into_iter()
        .enumerate()
        {
            let bytes = archive_like(size);
            fs::write(&src, &bytes).unwrap();
            let recipe = [n as u8 + 1; 32];
            let mut manifest = commit_one(&mut store, &src, &out, recipe);
            let object = object_path(&store.dir, &manifest.outputs[0].digest, true);
            fs::set_permissions(&object, fs::Permissions::from_mode(0o644)).unwrap();
            let pieces = fs::read(&object).unwrap();
            assert_eq!(
                packed_pieces(&pieces, size as u64).unwrap().len(),
                size.div_ceil(piece)
            );
            // As an earlier Jato packed it.
            let stream = zstd::encode_all(&bytes[..], 1).unwrap();
            assert!(packed_pieces(&stream, size as u64).is_none());
            for packed in [&pieces, &stream] {
                fs::write(&object, packed).unwrap();
                assert_eq!(
                    restore_one(&mut store, &mut manifest, recipe),
                    (true, false)
                );
                assert!(fs::read(&out).unwrap() == bytes);
                fs::remove_file(&out).unwrap();
            }
            // A piece too few or too many, half a piece, another piece in
            // the place of one, and a byte that is another.
            let ends = packed_pieces(&pieces, size as u64).unwrap();
            let mut swapped = pieces[ends[1].clone()].to_vec();
            swapped.extend_from_slice(&pieces[ends[0].clone()]);
            swapped.extend_from_slice(&pieces[ends[1].end..]);
            let mut other = pieces.clone();
            let middle = (ends[1].start + ends[1].end) / 2;
            other[middle] ^= 0x55;
            let mut more = pieces.clone();
            more.extend_from_slice(&pieces[ends[0].clone()]);
            for damaged in [
                &pieces[..ends[2].end],
                &pieces[..middle],
                &swapped[..],
                &other[..],
                &more[..],
                &pieces[..0],
            ] {
                fs::write(&object, damaged).unwrap();
                assert_eq!(
                    restore_one(&mut store, &mut manifest, recipe),
                    (false, true),
                    "{size} {}",
                    damaged.len()
                );
                assert!(!out.exists());
            }
        }
    }

    #[test]
    fn a_target_created_during_staging_must_be_checked_before_publishing_files() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::at(dir.path().join("cache")).unwrap();
        let target = dir.path().join("target");
        let work = dir.path().join("work");
        fs::create_dir_all(&work).unwrap();
        let roots = Roots {
            work: crate::roots::Root::new(&work),
            target: crate::roots::Root::new(&target),
        };
        let mut manifest = Manifest::default();
        manifest.outputs.push(crate::manifest::Output {
            root: crate::roots::TARGET,
            path: PathBuf::from("debug/generated/result"),
            digest: [0; 32],
            size: 1,
            mode: 0o644,
            encoding: Encoding::Raw,
        });
        manifest
            .removed
            .push((crate::roots::TARGET, PathBuf::from("obsolete")));
        let profiles = crate::target_lock::Profiles::manifest(&manifest);
        let mut valid = || {
            store
                .lock_new_target(&manifest, &roots, &profiles, None)
                .unwrap()
                .is_some()
        };
        fs::write(work.join("result"), b"original").unwrap();
        symlink(&work, &target).unwrap();
        assert!(!valid());
        fs::remove_file(&target).unwrap();
        let parent = target.join("debug/generated");
        fs::create_dir_all(parent.parent().unwrap()).unwrap();
        symlink(&work, &parent).unwrap();
        assert!(!valid());
        fs::remove_file(&parent).unwrap();
        fs::create_dir(&parent).unwrap();
        symlink(work.join("result"), parent.join("result")).unwrap();
        assert!(!valid());
        fs::remove_file(parent.join("result")).unwrap();
        fs::write(target.join("obsolete"), b"new").unwrap();
        assert!(!valid());
        fs::remove_file(target.join("obsolete")).unwrap();
        assert!(valid());
        assert_eq!(fs::read(work.join("result")).unwrap(), b"original");
    }

    #[test]
    fn only_slow_publication_reports_unlinks() {
        let mut restored = Restored::in_place(
            crate::target_lock::CargoLocks::default(),
            Vec::new(),
            0,
            Duration::from_secs(3),
            (0, Duration::ZERO),
        );
        restored.took[2] = Duration::from_millis(499);
        assert!(!restored.phases(12).contains("unlink"));
        restored.took[2] = Duration::from_millis(500);
        let line = restored.phases(12);
        assert!(
            line.ends_with(" unlink_files=0 unlink_bytes=0 unlink_ms=0 max_unlink_ms=0"),
            "{line}"
        );
    }

    #[test]
    fn restore_deduplicates_identical_large_target_outputs_with_hardlinks() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::at(dir.path().join("cache")).unwrap();
        store.clone = false;
        store.force_packed = true;
        let target = dir.path().join("target");
        let work = dir.path().join("work");
        fs::create_dir_all(&work).unwrap();
        let roots = Roots {
            work: crate::roots::Root::new(&work),
            target: crate::roots::Root::new(&target),
        };
        let src = dir.path().join("app.bin");
        // >= 64 KiB raw binary so tree-mode restore deduplicates it with a hardlink.
        let payload: Vec<u8> = (0..(1024 * 1024 + 7))
            .map(|i| ((i * 17 + (i >> 7)) % 251) as u8)
            .collect();
        fs::write(&src, &payload).unwrap();
        fs::set_permissions(&src, fs::Permissions::from_mode(0o755)).unwrap();
        let mut staged = vec![store.stage(&src, &roots).unwrap()];
        let mut manifest = Manifest::default();
        for rel in ["debug/deps/app-1234", "debug/app"] {
            manifest.outputs.push(crate::manifest::Output {
                root: crate::roots::TARGET,
                path: PathBuf::from(rel),
                digest: staged[0].digest,
                size: staged[0].size,
                mode: 0o755,
                encoding: Encoding::Raw,
            });
        }
        let detail = crate::command::encode_detail(0, b"", b"");
        manifest.detail = *blake3::hash(&detail).as_bytes();
        let recipe = [11u8; 32];
        assert!(
            store
                .commit("compiler", &recipe, &manifest, &detail, 1, &mut staged)
                .unwrap()
                .is_some()
        );
        let cand = store.candidates(&recipe).unwrap().pop().unwrap();
        let time = Some(libc::timespec {
            tv_sec: 1_700_000_000,
            tv_nsec: 0,
        });
        // 1. Fresh missing target (`staging_target` atomic rename path).
        let mut damaged = false;
        let restored = store
            .restore(
                &cand,
                &mut manifest,
                &roots,
                Placing {
                    build_tail: None,
                    tree: true,
                    leave: None,
                    time,
                },
                &mut damaged,
            )
            .unwrap()
            .unwrap();
        assert!(!damaged);
        assert_eq!(restored.files, 2);
        let a = target.join("debug/deps/app-1234");
        let b = target.join("debug/app");
        assert_eq!(fs::read(&a).unwrap(), payload);
        assert_eq!(fs::read(&b).unwrap(), payload);
        let ma = fs::metadata(&a).unwrap();
        let mb = fs::metadata(&b).unwrap();
        assert_eq!((ma.dev(), ma.ino()), (mb.dev(), mb.ino()));
        assert_eq!(ma.nlink(), 2);
        assert_eq!(ma.permissions().mode() & 0o777, 0o755);

        drop(restored);
        // 2. Subsequent `fresh` check sees 0 files to restore.
        let mut damaged = false;
        let fresh = store
            .restore(
                &cand,
                &mut manifest,
                &roots,
                Placing {
                    build_tail: None,
                    tree: true,
                    leave: None,
                    time,
                },
                &mut damaged,
            )
            .unwrap()
            .unwrap();
        assert!(!damaged);
        assert_eq!(fresh.files, 0);
        drop(fresh);

        // Other PID namespaces can have the same PID. Names beside the
        // destinations can also belong to the project itself.
        let siblings = [&a, &b].map(|path| {
            let mut name = path.as_os_str().to_owned();
            name.push(format!(".jato-{}", std::process::id()));
            let sibling = PathBuf::from(name);
            fs::write(&sibling, b"unrelated").unwrap();
            sibling
        });
        // 3. Overwriting both files in an existing target (`undo` path).
        fs::write(&a, vec![0u8; payload.len()]).unwrap();
        fs::write(&b, vec![1u8; payload.len()]).unwrap();
        #[cfg(target_os = "linux")]
        let mut watch = {
            use inotify::{Inotify, WatchMask};
            let watch = Inotify::init().unwrap();
            for path in [&a, &b] {
                watch
                    .watches()
                    .add(
                        path.parent().unwrap(),
                        WatchMask::DELETE | WatchMask::MOVED_TO,
                    )
                    .unwrap();
            }
            watch
        };
        let mut damaged = false;
        let undone = store
            .restore(
                &cand,
                &mut manifest,
                &roots,
                Placing {
                    build_tail: None,
                    tree: true,
                    leave: None,
                    time,
                },
                &mut damaged,
            )
            .unwrap()
            .unwrap();
        assert!(!damaged);
        assert_eq!(undone.files, 2);
        for sibling in siblings {
            assert_eq!(fs::read(sibling).unwrap(), b"unrelated");
        }
        assert_eq!(fs::read(&a).unwrap(), payload);
        assert_eq!(fs::read(&b).unwrap(), payload);
        let ma2 = fs::metadata(&a).unwrap();
        let mb2 = fs::metadata(&b).unwrap();
        assert_eq!((ma2.dev(), ma2.ino()), (mb2.dev(), mb2.ino()));
        assert_eq!(ma2.nlink(), 2);
        #[cfg(target_os = "linux")]
        {
            let mut buf = [0; 4096];
            let events: Vec<_> = watch
                .read_events(&mut buf)
                .unwrap()
                .filter(|e| e.name == a.file_name() || e.name == b.file_name())
                .map(|e| e.mask)
                .collect();
            assert_eq!(events, [inotify::EventMask::MOVED_TO; 2]);
        }
    }

    #[test]
    fn remove_entry_cleans_builds_and_failed_commit_leaves_no_orphan_objects() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let mut store = Store::at(cache.clone()).unwrap();
        store.clone = false;
        store.force_packed = true;
        let roots = Roots::default();
        let src = dir.path().join("a.bin");
        fs::write(&src, b"hello object").unwrap();
        let mut staged = vec![store.stage(&src, &roots).unwrap()];
        let digest = staged[0].digest;
        let detail = crate::command::encode_detail(0, b"", b"");
        let mut manifest = Manifest::default();
        manifest.outputs.push(crate::manifest::Output {
            root: crate::roots::ABSOLUTE,
            path: dir.path().join("out/a.bin"),
            digest,
            size: staged[0].size,
            mode: staged[0].mode,
            encoding: staged[0].encoding,
        });
        manifest.detail = *blake3::hash(&detail).as_bytes();
        let recipe = [3u8; 32];
        let env_tag = [4u8; 32];
        let stamps = store.stamps.clone();
        let writes = || {
            stamps
                .read_counters()
                .into_iter()
                .find_map(|(name, count)| (name == "index_writes").then_some(count))
                .unwrap_or(0)
        };
        let publish = |store: &mut Store,
                       staged: &mut [Staged],
                       env_tag,
                       bits: &[u8],
                       only_there: Option<&str>,
                       exec: Option<&[u8]>| {
            let CommitOutcome::Stored(key) = store
                .commit_with_missing(
                    "whole build",
                    &recipe,
                    &manifest,
                    &detail,
                    10,
                    staged,
                    RecordIndex::Build {
                        env_tag,
                        kind: 1,
                        selected: Some(&TestSelection::Bits(bits.to_vec())),
                        exec,
                        only_there,
                    },
                )
                .unwrap()
            else {
                panic!("expected a published build")
            };
            let (_, payload) = store.get_aux(index::AUX_KIND_TEST_MARKERS, &key).unwrap();
            let (stored, stamp) = payload.split_at(bits.len());
            assert_eq!(stored, bits);
            assert_eq!(stamp, blake3::keyed_hash(&key, bits).as_bytes());
            key
        };
        store.note_unrecorded("overlap");
        assert_eq!(store.stats(false).unwrap().unrecorded.unwrap().1, "overlap");
        let key = publish(
            &mut store,
            &mut staged,
            [5u8; 32],
            &[1],
            Some("prior target"),
            Some(b"launch"),
        );
        let launch_key = crate::direct_exec::exec_key(&key);
        assert_eq!(
            store.get_check_plan(&launch_key),
            Some(crate::direct_exec::seal(&key, &manifest, b"launch"))
        );
        let stats = store.stats(false).unwrap();
        assert!(stats.unrecorded.is_none());
        assert_eq!(stats.only_there.unwrap().1, "prior target");
        assert_eq!(store.whole_builds(&[5u8; 32], &[9u8; 32]).unwrap().len(), 1);
        // Repeat publication takes the existing-key path. The initial
        // publication may also have completed legacy file cleanup.
        let before = writes();
        store.remember_reason_with_note(
            &recipe,
            "not stored: input changed",
            Some("input changed"),
        );
        assert_eq!(writes() - before, 1);
        assert_eq!(
            store.last_reason(&recipe).unwrap().1,
            "not stored: input changed"
        );
        let stats = store.stats(false).unwrap();
        assert_eq!(stats.unrecorded.unwrap().1, "input changed");
        assert_eq!(stats.only_there.unwrap().1, "prior target");

        store.put_aux(index::AUX_KIND_TEST_FILES, &key, b"earlier selection");
        let before = writes();
        assert_eq!(publish(&mut store, &mut [], env_tag, &[0], None, None), key);
        assert!(store.get_aux(index::AUX_KIND_TEST_FILES, &key).is_none());
        assert!(store.get_check_plan(&launch_key).is_none());
        assert_eq!(
            writes() - before,
            1,
            "build, seed and notes must commit together"
        );
        let stats = store.stats(false).unwrap();
        assert!(stats.unrecorded.is_none() && stats.only_there.is_none());
        assert!(
            store
                .whole_builds(&[5u8; 32], &[9u8; 32])
                .unwrap()
                .is_empty()
        );
        assert_eq!(store.whole_builds(&env_tag, &[9u8; 32]).unwrap().len(), 1);

        assert_eq!(
            publish(&mut store, &mut [], env_tag, &[0], None, Some(b"fresh")),
            key
        );
        let fresh = crate::direct_exec::seal(&key, &manifest, b"fresh");
        // Neither a failed capacity trim nor a failed variant replacement
        // may unlink the files of a record that survives the abort.
        let object = object_path(&cache, &digest, staged[0].packed);
        let bytes = fs::read(&object).unwrap();
        for capacity in [true, false] {
            let mut wg = WriteGuard::begin(&store.env, &cache, "test-abort").unwrap();
            if capacity {
                let evicted =
                    index::evict_entries(&mut wg.tx, &store.tables, &cache, 0, 0, now(), false)
                        .unwrap();
                assert_eq!(evicted.entries, 1);
                wg.record_removals(Default::default(), evicted);
            } else {
                let trimmed = index::PendingLinks::default()
                    .trim_recipe_variants(&mut wg.tx, &store.tables, &cache, &recipe, 0, None)
                    .unwrap();
                assert_eq!(trimmed.entries, 1);
                wg.record_removals(trimmed, Default::default());
            }
            assert!(!wg.tx.exists(store.tables.entries, &key).unwrap());
            drop(wg);
            assert!(store.entry_still_present(&key));
            assert_eq!(store.get_check_plan(&launch_key).as_ref(), Some(&fresh));
            assert_eq!(fs::read(&object).unwrap(), bytes);
        }

        // Retiring the entry must also remove its `builds` row and object.
        store.retire(&key);
        assert!(store.get_check_plan(&launch_key).is_none());
        assert_eq!(store.whole_builds(&env_tag, &[9u8; 32]).unwrap().len(), 0);
        assert!(!store.has_object(&digest));
        assert!(!object.exists());

        // A failed commit referencing a missing second object must roll back
        // and clean up the first staged object file it moved into `objects/`.
        let src2 = dir.path().join("b.bin");
        fs::write(&src2, b"second staged object").unwrap();
        let mut staged2 = vec![store.stage(&src2, &roots).unwrap()];
        let digest2 = staged2[0].digest;
        let packed2 = staged2[0].packed;
        let mut bad_manifest = Manifest::default();
        bad_manifest.outputs.push(crate::manifest::Output {
            root: crate::roots::ABSOLUTE,
            path: dir.path().join("out/b.bin"),
            digest: digest2,
            size: staged2[0].size,
            mode: staged2[0].mode,
            encoding: staged2[0].encoding,
        });
        // Missing object digest not in `objects` or `staged2`.
        bad_manifest.outputs.push(crate::manifest::Output {
            root: crate::roots::ABSOLUTE,
            path: dir.path().join("out/missing.bin"),
            digest: [0xee; 32],
            size: 10,
            mode: 0o644,
            encoding: Encoding::Raw,
        });
        bad_manifest.detail = *blake3::hash(&detail).as_bytes();
        let err = store.commit(
            "compiler",
            &[5u8; 32],
            &bad_manifest,
            &detail,
            1,
            &mut staged2,
        );
        assert!(err.is_err());
        assert!(
            !object_path(&cache, &digest2, packed2).exists(),
            "failed commit must not leave moved object file orphaned"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn command_index_keeps_only_the_environment_between_stores() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("cache");
        let path = dir.join("index-v3.mdbx");
        let mut index = CommandIndex::default();
        let store = Store::at(dir.clone()).unwrap();
        index.retain(&store);
        drop(store);
        assert!(Env::open_idle(&path).is_err());
        let peer = Store::at(dir.clone()).unwrap();
        let writer = WriteGuard::try_begin(&peer.env, &dir, "test")
            .unwrap()
            .unwrap();
        writer.commit_synced(&peer.env, &peer.stamps).unwrap();
        drop(peer);
        index.release();
        drop(Env::open_idle(&path).unwrap());
    }

    #[test]
    fn headroom_uses_one_snapshot_or_skips_it_when_disabled() {
        const GIB: u64 = 1 << 30;
        assert_eq!(headroom_deficit(Some(0), || panic!("disabled")), 0);
        assert_eq!(headroom_deficit(None, || None), 0);
        assert_eq!(headroom_deficit(None, || Some((39 * GIB, 0))), 0);
        assert_eq!(headroom_deficit(None, || Some((40 * GIB, GIB))), GIB);
        assert_eq!(
            headroom_deficit(None, || Some((200 * GIB, 8 * GIB))),
            2 * GIB
        );
        assert_eq!(
            headroom_deficit(None, || Some((2000 * GIB, 40 * GIB))),
            10 * GIB
        );
        assert_eq!(headroom_deficit(Some(1024), || Some((4096, 256))), 768);
        assert_eq!(headroom_deficit(Some(1024), || Some((4096, 2048))), 0);
    }

    #[test]
    fn version_probe_declines_a_writer_that_arrives_during_rustc() {
        use crate::ofd_lock::OfdLock;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("cache");
        let mut store = Store::at(dir.clone()).unwrap();
        store.standalone_version_probe();
        assert!(!store.skip_probe_recording());

        let recipe = [9; 32];
        let detail = crate::command::encode_detail(0, b"rustc", b"");
        let manifest = Manifest {
            detail: *blake3::hash(&detail).as_bytes(),
            ..Manifest::default()
        };
        let gate = OfdLock::lock(&dir, "index-writer", 0).unwrap();
        // Release even if a regression makes publish or reason block.
        let (done, wait) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let result = wait.recv_timeout(Duration::from_secs(60));
            drop(gate);
            result
        });
        let publish =
            |store: &mut Store| store.commit("rustc", &recipe, &manifest, &detail, 10, &mut []);
        let failure = publish(&mut store).unwrap_err();
        store.remember_reason(&recipe, "busy");
        done.send(()).unwrap();
        holder.join().unwrap().unwrap();
        assert!(failure.to_string().contains("index writer busy"));
        assert!(store.last_reason(&recipe).is_none());
        assert!(store.candidates(&recipe).unwrap().is_empty());
        assert!(publish(&mut store).unwrap().is_some());
    }

    #[test]
    fn delayed_sweep_preserves_updated_created_and_deleted_target_rows() {
        let root = tempfile::tempdir().unwrap();
        let mut store = Store::at(root.path().join("cache")).unwrap();
        let paths = ["changed", "added", "deleted", "unchanged"].map(|name| {
            let p = root.path().join(name);
            fs::create_dir_all(&p).unwrap();
            p.canonicalize().unwrap()
        });
        for i in [0, 2, 3] {
            store.record_target_incremental(&paths[i], 3, 3072);
        }
        let batch = paths
            .each_ref()
            .map(|p| store.measure_swept_target(p, 1, 1024).unwrap());
        // Builds start after the walk releases its locks but before the
        // writer is available. Only the last target still has its old row.
        store.record_target_incremental(&paths[0], 4, 4096);
        store.record_target_incremental(&paths[1], 5, 5120);
        store.record_target_incremental(&paths[2], 0, 0);
        store.record_swept_targets(&batch);
        let ro = store.env.begin_ro().unwrap();
        for (i, n) in [4, 5, 0, 1].into_iter().enumerate() {
            let rows = store.target_records(&ro, Some(&paths[i])).unwrap();
            if n == 0 {
                assert!(rows.is_empty());
            } else {
                assert_eq!((rows[0].dirs, rows[0].bytes), (n, n * 1024));
            }
            assert_eq!(
                index::until_target_sweep(&ro, &store.tables, &paths[i], Duration::from_secs(3600))
                    .is_zero(),
                i != 3
            );
        }
    }

    #[test]
    fn required_bookkeeping_and_sweep_usage_take_one_writer() {
        let root = tempfile::tempdir().unwrap();
        let mut store = Store::at(root.path().join("cache")).unwrap();
        let target = root.path().join("target");
        fs::create_dir_all(&target).unwrap();
        let before = store.data_version();
        store.note_now(&[13; 32]);
        store.count("test_unmapped", 3);
        assert!(!store.settle_build(Some(TargetUsage::new(&target, 12, 4096))));
        assert_eq!(store.data_version(), before + 1);
        assert_eq!(store.pending_updates(), 0);
        assert!(store.seconds_since_note(&[13; 32]).is_some());
        assert!(!store.target_sweep_due(&target, Duration::from_secs(300)));
        let ro = store.env.begin_ro().unwrap();
        let rows = store.target_records(&ro, None).unwrap();
        assert_eq!((rows[0].dirs, rows[0].bytes), (12, 4096));
    }

    #[test]
    fn whole_hit_can_skip_busy_usage_and_retries_after_contention() {
        use crate::ofd_lock::OfdLock;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("cache");
        let mut store = Store::at(dir.clone()).unwrap();
        let target = root.path().join("target");
        let interval = Duration::from_secs(300);
        fs::create_dir(&target).unwrap();
        let usage = TargetUsage::new(&target, 12, 4096);
        let gate = OfdLock::lock(&dir, "index-writer", 0).unwrap();
        assert!(!store.settle_build(None));
        store.touch(&[7; 32]);
        assert!(store.settle_build(None));
        store.touch(&[8; 32]);
        store.count("build_hit", 1);
        assert!(store.settle_build(Some(usage)));
        assert_eq!(store.pending_updates(), 0);
        assert!(store.target_sweep_due(&target, interval));
        let pending = || TargetUsage::pending(&target, store.stamps(), interval);
        assert_eq!(pending(), Some(usage));
        assert!(TargetUsage::pending(&target, store.stamps(), Duration::ZERO).is_none());
        let mut old = usage;
        old.at -= 300;
        old.defer(store.stamps());
        assert!(pending().is_none());
        old.at += 7200;
        old.defer(store.stamps());
        assert!(pending().is_none());
        usage.defer(store.stamps());
        fs::rename(&target, root.path().join("old-target")).unwrap();
        fs::create_dir(&target).unwrap();
        assert!(pending().is_none());
        drop(gate);
        let before = store.data_version();
        store.touch(&[8; 32]);
        assert!(!store.settle_build(Some(usage)));
        assert_eq!(store.data_version(), before + 1);
        assert!(!store.target_sweep_due(&target, interval));
        assert!(
            store
                .stamps
                .read_counters()
                .iter()
                .any(|(k, v)| *k == "build_hit" && *v == 1)
        );

        store.note_now(&[9; 32]);
        store.count("test_unmapped", 3);
        assert!(!store.settle_build(None));
        assert_eq!(store.pending_updates(), 0);
        assert!(store.seconds_since_note(&[9; 32]).is_some());
        let ro = store.env.begin_ro().unwrap();
        assert_eq!(
            index::get_counter_ro(&ro, &store.tables, b"test_unmapped").unwrap(),
            3
        );
    }

    #[test]
    fn shared_counters_keep_old_counts_without_new_transactions() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("cache");
        let mut store = Store::at(dir.clone()).unwrap();
        let names = [
            "left_to_cargo_disabled",
            "dt_fb_other",
            "diag_slow_goal",
            "scratch_swept_entries",
            "scratch_swept_bytes",
        ];
        // Older versions stored the same counter in the index.
        for name in names {
            store.counts.insert(name.into(), 5);
        }
        store.flush();
        let before = store.data_version();
        for name in names {
            store.count(name, 2);
        }
        store.flush();
        assert_eq!(store.data_version(), before);
        drop(store);
        let stats = Store::at(dir).unwrap().stats(false).unwrap();
        for name in names {
            assert_eq!(stats.counters[name], 7, "{name}");
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn publishing_uses_the_time_after_writer_admission() {
        use inotify::{Inotify, WatchMask};
        use std::time::Instant;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("cache");
        let mut store = Store::at(dir.clone()).unwrap();
        let detail = crate::command::encode_detail(0, b"", b"");
        let manifest = Manifest {
            detail: *blake3::hash(&detail).as_bytes(),
            ..Manifest::default()
        };
        let gate = crate::ofd_lock::OfdLock::lock(&dir, "index-writer", 0).unwrap();
        let mut watch = Inotify::init().unwrap();
        watch
            .watches()
            .add(dir.join("locks/index-writer.lock"), WatchMask::OPEN)
            .unwrap();
        let holder = std::thread::spawn(move || {
            // Wait for publication to request this private writer. The only
            // time comparison is the ordering of admission and the LRU row.
            let start = Instant::now();
            let mut buf = [0; 1024];
            loop {
                match watch.read_events(&mut buf) {
                    Ok(_) => break,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) => panic!("{e}"),
                }
                assert!(start.elapsed() < Duration::from_secs(30));
                std::thread::sleep(Duration::from_millis(1));
            }
            let released = now();
            drop(gate);
            released
        });
        let key = store
            .commit("rustc", &[1; 32], &manifest, &detail, 1, &mut [])
            .unwrap()
            .unwrap();
        let released = holder.join().unwrap();
        let entry = store.entry(&key).unwrap().unwrap();
        assert!(entry.used >= released, "{} < {released}", entry.used);
    }

    #[test]
    fn recipe_misses_require_a_recent_eviction_of_the_same_command() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = Store::at(root.path().join("cache"))?;
        let mut writer = WriteGuard::begin(&store.env, &store.dir, "test")?;
        let t = now();
        for (recipe, at) in [(1, t), (2, t - 3_600_000_001), (3, i64::MAX)] {
            index::put_reason(
                &mut writer.tx,
                &store.tables,
                &[recipe; 32],
                at,
                index::CAPACITY_REASON,
            )?;
        }
        index::put_reason(
            &mut writer.tx,
            &store.tables,
            &[4; 32],
            t,
            "script writes elsewhere",
        )?;
        writer.commit_synced(&store.env, &store.stamps)?;
        let version = store.data_version();
        let mut collision = [1; 32];
        collision[31] = 0;
        assert!(store.miss_reason(&collision, "Rust compiler").is_none());
        for id in [2, 3, 4] {
            assert!(store.miss_reason(&[id; 32], "Rust compiler").is_some());
        }
        assert!(store.last_reason(&[1; 32]).is_some());
        assert_eq!(
            store.miss_reason(&[1; 32], "build script").as_deref(),
            Some(index::CAPACITY_REASON)
        );
        let churn = store.stamps.churn();
        assert_eq!(churn["Rust compiler"].recipe_misses_1h, 0);
        assert_eq!(churn["build script"].recipe_misses_1h, 1);
        assert_eq!(churn["build script"].reasked_1h, 0);
        assert_eq!(store.data_version(), version);
        Ok(())
    }

    #[test]
    fn workers_share_a_reason_commit_and_leave_newer_explanations_alone() -> Result<()> {
        let root = tempfile::tempdir()?;
        let reader = Store::at(root.path().join("cache"))?;
        let mut pool = [reader.for_worker(), reader.for_worker()];
        let original = reader.data_version();
        for index in 0..30u8 {
            pool[usize::from(index % 2)]
                .remember_unit_reason(&[index; 32], &format!("tool {index}"));
        }
        assert_eq!(reader.data_version(), original);
        // A test hint shares a bucket with a pending compiler reason.
        let mut later = [7; 32];
        later[31] = 77;
        reader.remember_reason(&later, "test backoff");
        reader.remember_reason_with_note(&[8; 32], "newer whole build", Some("superseded"));
        let before = reader.data_version();
        let stats = Store::flush_pool(&mut pool);
        assert_eq!((stats.pending, stats.batches, stats.failed), (2, 1, 0));
        assert_eq!(reader.data_version(), before + 1);
        assert_eq!(reader.last_reason(&later).unwrap().1, "test backoff");
        assert!(reader.last_reason(&[7; 32]).is_none());
        assert_eq!(reader.last_reason(&[8; 32]).unwrap().1, "newer whole build");
        assert_eq!(reader.stats(false)?.unrecorded.unwrap().1, "superseded");
        for i in [0, 1, 28, 29] {
            assert_eq!(reader.last_reason(&[i; 32]).unwrap().1, format!("tool {i}"));
        }
        assert_eq!(Store::flush_pool(&mut pool).batches, 0);
        Ok(())
    }

    #[test]
    fn worker_hints_are_bounded_and_never_retry_a_busy_writer() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path().join("cache");
        let reader = Store::at(dir.clone())?;
        let mut worker = reader.for_worker();
        let before = reader.data_version();
        for _ in 0..MAX_UNIT_REASONS {
            worker.remember_unit_reason(&[0; 32], "recorded");
        }
        assert_eq!(reader.data_version(), before + 1);
        assert_eq!(reader.last_reason(&[0; 32]).unwrap().1, "recorded");
        assert_eq!(worker.unit_reason_count(), 0);

        let gate = crate::ofd_lock::OfdLock::lock(&dir, "index-writer", 0)?;
        let (done, waiting) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let result = waiting.recv_timeout(Duration::from_secs(10));
            drop(gate);
            result
        });
        for _ in 0..=MAX_UNIT_REASONS {
            worker.remember_unit_reason(&[1; 32], "writer busy");
        }
        let tail = worker.unit_reason_count();
        worker.flush();
        let after = worker.unit_reason_count();
        let _ = done.send(());
        holder.join().unwrap()?;
        assert_eq!((tail, after), (1, 0));
        drop(worker);
        assert!(reader.last_reason(&[1; 32]).is_none());
        assert!(
            reader
                .stamps
                .read_counters()
                .contains(&("index_reason_busy", MAX_UNIT_REASONS as u64 + 1))
        );
        Ok(())
    }

    #[test]
    fn cache_explanations_do_not_join_a_busy_writer_queue() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("cache");
        let store = Store::at(dir.clone()).unwrap();
        let recipe = [9; 32];
        let gate = crate::ofd_lock::OfdLock::lock(&dir, "index-writer", 0).unwrap();
        let (done, waiting) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            // A blocking implementation still gets to release the writer.
            let finished = waiting.recv_timeout(Duration::from_secs(10));
            drop(gate);
            finished
        });
        let before = store.data_version();
        store.remember_reason_with_note(&recipe, "not stored: changed", Some("changed"));
        store.remember_reason(&recipe, "busy");
        store.note_unrecorded("overlap");
        let _ = done.send(());
        holder
            .join()
            .unwrap()
            .expect("waited to record an explanation");
        assert_eq!(before, store.data_version());
        assert!(store.last_reason(&recipe).is_none());
        assert!(store.stats(false).unwrap().unrecorded.is_none());
        assert!(
            store
                .stamps
                .read_counters()
                .contains(&("index_reason_busy", 3))
        );

        // The next explanation is still stored atomically and there is
        // no deferred operation to overwrite a more recent result.
        store.remember_reason_with_note(&recipe, "not stored: retry", Some("retry"));
        assert_eq!(store.last_reason(&recipe).unwrap().1, "not stored: retry");
        assert_eq!(store.stats(false).unwrap().unrecorded.unwrap().1, "retry");
    }

    #[test]
    fn compiler_mark_does_not_queue_behind_a_busy_writer() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("cache");
        let store = Store::at(dir.clone()).unwrap();
        let gate = crate::ofd_lock::OfdLock::lock(&dir, "index-writer", 0).unwrap();
        let (done, wait) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            // Allow a blocking implementation to fail without hanging the suite.
            let _ = wait.recv_timeout(Duration::from_secs(10));
            drop(gate);
        });
        let before = store.data_version();
        store.put_aux(index::AUX_KIND_MARK, b"options", b"first");
        let _ = done.send(());
        holder.join().unwrap();
        assert_eq!(store.data_version(), before);
        assert!(store.get_aux(index::AUX_KIND_MARK, b"options").is_none());
        store.put_aux(index::AUX_KIND_MARK, b"options", b"next");
        assert!(
            store
                .stamps
                .read_counters()
                .contains(&("compiler_mark_busy", 1))
        );
        assert_eq!(
            store.get_aux(index::AUX_KIND_MARK, b"options").unwrap().1,
            b"next"
        );
    }

    #[test]
    fn compiler_recency_skips_a_busy_writer_even_on_drop() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("cache");
        let open = || Store::at(dir.clone()).unwrap();
        let mut pool = [open(), open()];
        let mut standalone = open();
        let detail = crate::command::encode_detail(0, b"", b"");
        let manifest = Manifest {
            detail: *blake3::hash(&detail).as_bytes(),
            ..Manifest::default()
        };
        let key = standalone
            .commit("rustc", &[5; 32], &manifest, &detail, 1, &mut [])
            .unwrap()
            .unwrap();
        let gate = crate::ofd_lock::OfdLock::lock(&dir, "index-writer", 0).unwrap();
        // Release even on a regression that blocks while flushing or closing.
        let (done, wait) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let result = wait.recv_timeout(Duration::from_secs(60));
            drop(gate);
            result
        });
        let before = pool[0].data_version();
        pool[0].touch(&key);
        pool[1].touch(&[2; 32]);
        let stats = Store::flush_pool(&mut pool);
        standalone.touch(&key);
        drop(standalone);
        done.send(()).unwrap();
        holder.join().unwrap().unwrap();
        assert_eq!(
            (stats.pending, stats.batches, stats.failed, stats.skipped),
            (2, 1, 0, 1)
        );
        assert!(pool.iter().all(|s| s.pending_updates() == 0));
        assert_eq!(pool[0].data_version(), before);
        // An available writer still records recency. A mixed batch must
        // commit its run marker as well as the other store's touches.
        pool[0].touch(&key);
        assert_eq!(Store::flush_pool(&mut pool).skipped, 0);
        pool[0].touch(&[2; 32]);
        pool[1].note_now(&[4; 32]);
        assert_eq!(Store::flush_pool(&mut pool).skipped, 0);
        assert_eq!(pool[0].data_version(), before + 2);
        assert!(pool[0].seconds_since_note(&[4; 32]).is_some());
    }

    #[test]
    fn compiler_stores_share_a_bounded_flush_only_with_the_same_index() {
        let root = tempfile::tempdir().unwrap();
        let open = || Store::at(root.path().join("cache")).unwrap();
        let reader = open();
        let other = Store::at(root.path().join("other")).unwrap();
        let mut pool = [open(), open(), open(), other];
        let before = reader.data_version();
        pool[0].count("test_counter", 2);
        pool[0].note_now(&[1; 32]);
        // The idle store between two pending stores needs no transaction.
        pool[2].count("test_counter", 3);
        pool[2].note_now(&[2; 32]);
        pool[3].count("test_counter", 7);
        pool[3].note_now(&[3; 32]);
        let stats = Store::flush_pool(&mut pool);
        assert_eq!((stats.pending, stats.batches, stats.failed), (3, 2, 0));
        assert_eq!(reader.data_version(), before + 1);
        let count = |s: &Store| {
            index::get_counter_ro(&s.env.begin_ro().unwrap(), &s.tables, b"test_counter").unwrap()
        };
        assert_eq!(count(&reader), 5);
        assert_eq!(count(&pool[3]), 7);
        assert!(reader.seconds_since_note(&[1; 32]).is_some());
        assert!(reader.seconds_since_note(&[2; 32]).is_some());
        assert!(reader.seconds_since_note(&[3; 32]).is_none());
        assert!(pool[3].seconds_since_note(&[3; 32]).is_some());
        assert_eq!(Store::flush_pool(&mut pool).batches, 0);

        // An oversized store occupies a transaction by itself.
        pool[0].used.resize(1025, [0; 32]);
        pool[1].count("test_counter", 8);
        pool[2].count("test_counter", 9);
        let stats = Store::flush_pool(&mut pool);
        assert_eq!((stats.pending, stats.batches, stats.failed), (3, 2, 0));
        drop(pool);
        assert_eq!(count(&reader), 22);
    }

    #[test]
    fn failed_compiler_flush_rolls_back_and_preserves_each_stores_retry() {
        let root = tempfile::tempdir().unwrap();
        let open = || Store::at(root.path().join("cache")).unwrap();
        let reader = open();
        let mut pool = [open(), open()];
        pool[0].note_now(&[1; 32]);
        pool[1].note_now(&[2; 32]);
        // Reject the final write after both notes have been staged.
        pool[1].count(&"x".repeat(65536), 1);
        let stats = Store::flush_pool(&mut pool);
        assert_eq!((stats.pending, stats.batches, stats.failed), (2, 1, 1));
        for id in [1, 2] {
            assert!(reader.seconds_since_note(&[id; 32]).is_none());
        }
        pool[1].counts.clear();
        drop(pool);
        for id in [1, 2] {
            assert!(reader.seconds_since_note(&[id; 32]).is_some());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parallel_test_workers_keep_recency_bounded_and_flush_run_markers() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::at(root.path().join("cache")).unwrap();
        let mut workers = [store.for_worker(), store.for_worker()];
        for worker in &mut workers {
            worker.used = vec![[1; 32]; 63];
            worker.flush_test_updates_if_needed();
            assert_eq!(worker.pending_updates(), 63);
        }
        let stats = Store::flush_pool(&mut workers);
        assert_eq!(stats.batches, 1);
        assert_eq!(stats.failed, 0);
        assert_eq!(store.stamps.index_writers()["hit_usage"].writes, 1);
        workers[0].used = vec![[1; 32]; 64];
        workers[0].flush_test_updates_if_needed();
        assert_eq!(workers[0].pending_updates(), 0);
        workers[1].noted.push([2; 32]);
        workers[1].flush_test_updates_if_needed();
        assert_eq!(workers[1].pending_updates(), 0);
        assert_eq!(store.stamps.index_writers()["bookkeeping"].writes, 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn plan_batches_respect_cache_identity_and_limits() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::at(root.path().join("cache")).unwrap();
        let peer = Store::at(store.dir.clone()).unwrap();
        let other = Store::at(root.path().join("other")).unwrap();
        let plans = [
            PlanWrite {
                keys: vec![vec![0; 8], vec![1; 8]],
                deletes: vec![vec![2; 8]],
                encoded: vec![7; 1024],
            },
            PlanWrite::default(),
        ];
        let bytes = PlanWrite::size(&plans);
        assert_eq!(bytes, 2072);
        assert!(plans[0].fits_after(&plans[..1]));
        let oversized = PlanWrite {
            keys: vec![vec![1]],
            encoded: vec![0; PlanBatch::MAX_BYTES],
            ..PlanWrite::default()
        };
        assert!(oversized.fits_after(&[]));
        assert!(!oversized.fits_after(&plans[..1]));
        assert!(!plans[0].fits_after(&[oversized]));
        let mut batch = PlanBatch {
            env: store.env.clone(),
            bytes: PlanBatch::MAX_BYTES - bytes,
            joined: Vec::new(),
        };
        assert!(batch.accepts(&peer.env, bytes));
        assert!(!batch.accepts(&other.env, bytes));
        assert!(!batch.accepts(&peer.env, bytes + 1));
        let plans = Arc::new(PlanRefresh::Unit(plans));
        for _ in 0..PlanBatch::MAX_JOINED {
            batch.joined.push(JointWrite::Refresh(
                plans.clone(),
                std::sync::mpsc::channel().0,
            ));
        }
        assert!(!batch.accepts(&peer.env, bytes));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn just_one_restored_plan_batch_can_publish_after_the_reply() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::at(root.path().join("cache")).unwrap();
        let hits = HitPlans::default();
        let plans = |key, value| {
            [
                PlanWrite {
                    keys: vec![vec![key]],
                    encoded: vec![value; PlanBatch::MAX_BYTES - 1],
                    ..Default::default()
                },
                PlanWrite::default(),
            ]
        };
        // Each batch fills on bytes with a single unit. Two successive
        // units replace the same key. A third is ready to drain them
        // as soon as the second compiler has received its answer.
        hits.add(&store, plans(1, 1));
        let writer = PlanBatch {
            env: store.env.clone(),
            bytes: 0,
            joined: Vec::new(),
        };
        let gate = crate::ofd_lock::OfdLock::lock(&store.dir, "index-writer", 1).unwrap();
        let (answer, receiver) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                hits.on_hit(&store, plans(1, 2), || {
                    answer.send(()).unwrap();
                    Err::<(), _>("disconnected")
                })
            });
            let early = receiver.recv_timeout(Duration::from_secs(30));
            // An unrelated writer must keep going without taking the
            // second batch. Release our gate even if the reply is late.
            let queue_free = hits.pending.try_lock().is_ok();
            let reserved = hits.publishing.try_lock().is_err();
            let skipped = hits.take_for(&writer).is_none();
            let empty = store.get_check_plan(&[1]).is_none();
            scope.spawn(|| {
                hits.on_hit(&store, plans(3, 3), || {
                    // The writer is free now. The update commits before
                    // the compiler gets its answer.
                    assert_eq!(store.get_check_plan(&[1]).unwrap()[0], 2);
                    assert!(store.get_check_plan(&[3]).is_none());
                });
            });
            drop(gate);
            assert_eq!(first.join().unwrap(), Err("disconnected"));
            assert!(early.is_ok() && queue_free && reserved && skipped && empty);
        });
        assert_eq!(store.get_check_plan(&[1]).unwrap()[0], 2);
        assert!(store.get_check_plan(&[3]).is_none());
        // The same nonblocking rule applies when only the queue is busy.
        let queue = hits.pending.lock().unwrap();
        assert!(hits.take_for(&writer).is_none());
        drop(queue);
        hits.flush(&store);
        assert_eq!(store.get_check_plan(&[3]).unwrap()[0], 3);
        assert_eq!(store.stamps.index_writers()["check_plans"].writes, 3);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn restored_plans_drain_at_the_count_and_byte_limits_and_at_exit() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::at(root.path().join("cache")).unwrap();
        let peer = Store::at(store.dir.clone()).unwrap();
        let other = Store::at(root.path().join("other")).unwrap();
        let writes = || store.stamps.index_writers()["check_plans"].writes;
        let hits = HitPlans::default();
        let plans = |id: u8, size: usize| {
            [
                PlanWrite {
                    keys: vec![vec![id]],
                    encoded: vec![id; size],
                    ..Default::default()
                },
                PlanWrite::default(),
            ]
        };
        hits.add(&store, Default::default());
        hits.flush(&store);
        for id in 0..16 {
            hits.add(&store, plans(id, 1));
        }
        assert_eq!(writes(), 0);
        hits.add(&other, plans(90, 1));
        hits.flush(&other);
        assert_eq!(other.get_check_plan(&[90]), Some(vec![90]));
        assert_eq!(writes(), 0);
        hits.add(&peer, plans(16, 1));
        assert_eq!(writes(), 1);
        assert!(store.get_check_plan(&[16]).is_none());
        for id in 0..16 {
            assert_eq!(store.get_check_plan(&[id]), Some(vec![id]));
        }
        hits.add(&store, plans(17, PlanBatch::MAX_BYTES - 1));
        assert_eq!(writes(), 2);
        assert_eq!(store.get_check_plan(&[16]), Some(vec![16]));
        // An oversized replacement drains earlier writes first.
        hits.add(&store, plans(17, PlanBatch::MAX_BYTES));
        assert_eq!(writes(), 4);
        assert_eq!(
            store.get_check_plan(&[17]).unwrap().len(),
            PlanBatch::MAX_BYTES
        );
        hits.flush(&peer);
        hits.flush(&store);
        assert_eq!(
            store.get_check_plan(&[17]).unwrap().len(),
            PlanBatch::MAX_BYTES
        );
        assert_eq!(writes(), 4);
        assert!(store.get_check_plan(&[90]).is_none());
        assert!(other.get_check_plan(&[16]).is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn restored_plan_retry_keeps_both_families_of_each_unit_atomic() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::at(root.path().join("cache")).unwrap();
        let hits = HitPlans::default();
        for id in 0..3 {
            hits.add(
                &store,
                [
                    PlanWrite {
                        keys: vec![vec![id]],
                        encoded: vec![id],
                        ..Default::default()
                    },
                    PlanWrite {
                        keys: vec![vec![id; if id == 1 { 65536 } else { 2 }]],
                        encoded: vec![id, id],
                        ..Default::default()
                    },
                ],
            );
        }
        hits.flush(&store);
        for id in [0, 2] {
            assert_eq!(store.get_check_plan(&[id]), Some(vec![id]));
            assert_eq!(store.get_check_plan(&[id, id]), Some(vec![id, id]));
        }
        assert!(store.get_check_plan(&[1]).is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unrelated_plan_variants_stay_in_the_index_until_a_trim_is_due() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::at(root.path().join("cache")).unwrap();
        store.put_check_plans(&[(b"va", b"a"), (b"vb", b"b"), (b"xa", b"x")]);
        let read = |key: &[u8], cap| store.plan_variants_for_write(b"v", key, cap);
        assert!(read(b"vc", 3).is_empty());
        assert_eq!(read(b"vb", 2), [(b"vb".to_vec(), b"b".to_vec())]);
        assert_eq!(read(b"vc", 2), store.list_check_plan_entries(b"v"));
        assert_eq!(read(b"vb", 1).len(), 2);
        assert_eq!(store.list_check_plans(b"v"), [b"a".to_vec(), b"b".to_vec()]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn fresh_plan_retry_preserves_independent_updates_and_atomic_keys() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::at(root.path().join("cache")).unwrap();
        let mut updates: Vec<_> = (0..3u8)
            .map(|id| PlanWrite {
                keys: vec![vec![id], vec![id; if id == 1 { 65536 } else { 2 }]],
                encoded: vec![id],
                ..Default::default()
            })
            .collect();
        store.flush_fresh_plans(&mut updates);
        assert!(updates.is_empty());
        for id in [0, 2] {
            assert_eq!(store.get_check_plan(&[id]), Some(vec![id]));
            assert_eq!(store.get_check_plan(&[id; 2]), Some(vec![id]));
        }
        assert!(store.get_check_plan(&[1]).is_none());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_waiting_compiler_can_read_the_published_recipe_before_sync_and_retirement() -> Result<()> {
        use crate::ofd_lock::OfdLock;
        let dir = tempfile::tempdir()?;
        let cache = dir.path().join("index");
        let mut store = Store::at(cache.clone())?;
        let detail = crate::command::encode_detail(0, b"version", b"");
        let entry = Manifest {
            detail: *blake3::hash(&detail).as_bytes(),
            ..Manifest::default()
        };
        let recipe = [7; 32];
        let key = entry.encode_with_key(&recipe)?.0;
        // Exercise both insertion and a refresh of the same result.
        for _ in 0..2 {
            let mut queue = Some(OfdLock::lock(&cache, "recipes", 17)?);
            assert!(OfdLock::try_lock(&cache, "recipes", 17)?.is_none());
            let reader = Store::at(cache.clone())?;
            index::BEFORE_SYNC.set(Some(Box::new(move || {
                let _turn = OfdLock::try_lock(&reader.dir, "recipes", 17)
                    .unwrap()
                    .expect("compiler still queued behind cleanup");
                let found = reader.candidates(&recipe).unwrap();
                assert_eq!(found.len(), 1);
                assert_eq!(found[0].key, key);
            })));
            let outcome = store.commit_queued(
                "compiler probe",
                &recipe,
                &entry,
                &detail,
                3,
                &mut [],
                RecordIndex::Plans(&[]),
                &mut queue,
            )?;
            assert!(matches!(outcome, CommitOutcome::Stored(k) if k == key));
            assert!(queue.is_none());
            assert!(index::BEFORE_SYNC.take().is_none());
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_publisher_still_at_work_after_cargo_and_its_sweep_defer_sync() -> Result<()> {
        use crate::stamps::SYNC_TIME;

        let tmp = tempfile::tempdir()?;
        let mut store = Store::at(tmp.path().join("cache"))?;
        let shared = Arc::new(SharedStamps {
            sync_worker: Some(index::SyncWorker::default()),
            ..SharedStamps::new()
        });
        store.set_shared_stamps(shared.clone());
        store.stamps.sync_at(true, || Duration::ZERO, |_| true);
        SYNC_TIME.set(Some(Duration::from_secs(1)));
        // Cargo exits during the first publication. The second recorder
        // has yet to start, with a preparatory flush already due.
        let exiting = shared.clone();
        index::BEFORE_SYNC.set(Some(Box::new(move || {
            SYNC_TIME.set(Some(Duration::from_secs(6)));
            exiting.cargo_exited();
        })));
        let detail = crate::command::encode_detail(0, b"output", b"");
        let entry = Manifest {
            detail: *blake3::hash(&detail).as_bytes(),
            ..Manifest::default()
        };
        for recipe in [[1; 32], [2; 32]] {
            store.for_worker().commit_queued(
                "worker",
                &recipe,
                &entry,
                &detail,
                3,
                &mut [],
                RecordIndex::Plans(&[]),
                &mut None,
            )?;
            assert_eq!(store.candidates(&recipe)?.len(), 1);
        }
        shared.join_sync();
        assert!(index::BEFORE_SYNC.take().is_none());
        let counts = store.stamps.read_counters();
        assert!(
            !counts
                .iter()
                .any(|(k, _)| *k == "index_elapsed_syncs" || *k == "index_flushes"),
            "{counts:?}"
        );
        let next = index::SyncWorker::default();
        let writer = WriteGuard::begin(&store.env, &store.dir, "publish")?;
        writer.finish_unit(&store.env, &store.stamps, false, Some(&next), || {})?;
        next.close();
        SYNC_TIME.set(None);
        assert!(
            store
                .stamps
                .read_counters()
                .contains(&("index_worker_syncs", 1))
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn scripts_and_saved_state_can_leave_periodic_sync_to_the_supervisor() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut store = Store::at(tmp.path().join("cache"))?;
        let shared = Arc::new(SharedStamps {
            sync_worker: Some(index::SyncWorker::default()),
            ..SharedStamps::new()
        });
        store.set_shared_stamps(shared.clone());
        let detail = crate::command::encode_detail(0, b"output", b"");
        let out = [1; 32];
        let stdout = [2; 32];
        for state in [false, true] {
            let entry = Manifest {
                detail: *blake3::hash(&detail).as_bytes(),
                saved_at: if state { 42 } else { 0 },
                ..Manifest::default()
            };
            let recipe = [u8::from(state); 32];
            let key = entry.encode_with_key(&recipe)?.0;
            let secondary = if state {
                RecordIndex::State {
                    origin: Some(tmp.path()),
                    replace: &[],
                }
            } else {
                RecordIndex::Script {
                    out,
                    stdout,
                    program: [5; 32],
                }
            };
            let mut writer = store.for_worker();
            // Do not move the next deadline while a sync is in progress.
            let guard = WriteGuard::begin(&store.env, &store.dir, "seed")?;
            writer.stamps.sync_at(true, || Duration::ZERO, |_| true);
            drop(guard);
            let result = writer.commit_queued(
                "worker",
                &recipe,
                &entry,
                &detail,
                3,
                &mut [],
                secondary,
                &mut None,
            )?;
            assert!(matches!(result, CommitOutcome::Stored(k) if k == key));
            assert_eq!(store.candidates(&recipe)?[0].key, key);
            let ro = store.env.begin_ro()?;
            let (kind, binding) = if state {
                (index::AUX_KIND_STATE_ORIGIN, key)
            } else {
                (index::AUX_KIND_SCRIPT_INPUTS, out)
            };
            assert!(index::aux_get(&ro, &store.tables, kind, &binding).is_some());
        }
        shared.join_sync();
        let counters = store.stamps.read_counters();
        assert!(counters.contains(&("index_worker_syncs", 2)));
        assert!(counters.contains(&("index_elapsed_syncs", 2)));
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn waiting_publishers_share_the_commit_and_keep_each_private_file_on_abort() {
        use crate::ofd_lock::OfdLock;
        #[derive(PartialEq, Debug)]
        enum Case {
            Normal,
            Abort,
            Replace,
            Pending,
            HardLimit,
            ChangedBudget,
            OneDifferentLimit,
            PendingStateLink,
            AtStateLimit,
            AboveStateLimit,
            Independent,
            AbortReplacements,
        }
        use Case::*;
        for (count, case) in [
            (6usize, Normal),
            (6, Abort),
            (18, Normal),
            (6, Replace),
            (6, Pending),
            (6, HardLimit),
            (6, ChangedBudget),
            (6, OneDifferentLimit),
            (6, PendingStateLink),
            (6, AtStateLimit),
            (6, AboveStateLimit),
            (6, Independent),
            (6, AbortReplacements),
        ] {
            let retire = case == Replace;
            let independent = matches!(case, Independent | AbortReplacements);
            let fail = matches!(case, Abort | AbortReplacements);
            // One file is already staged for every worker.
            let extra_files = match case {
                AtStateLimit => 255,
                AboveStateLimit => 256,
                _ if count == 18 || fail || independent => 48,
                _ => 0,
            };
            let split = matches!(case, HardLimit | ChangedBudget);
            let root = tempfile::tempdir().unwrap();
            let cache = root.path().join("index");
            let mut store = Store::at(cache.clone()).unwrap();
            let shared = Arc::new(SharedStamps::new());
            store.set_shared_stamps(shared.clone());
            let mut before = 0;
            if matches!(case, Pending | HardLimit) {
                // Exercise both a pending trim below the hard ceiling and
                // a first new entry that immediately crosses the ceiling.
                let n = 2049u64;
                let cost = ENTRY_OVERHEAD + 8;
                let limit = if case == Pending {
                    (n - 1) * cost
                } else {
                    n * cost + 1
                };
                store.set_budget(Some(limit)).unwrap();
                let mut seed = WriteGuard::begin(&store.env, &cache, "seed").unwrap();
                for k in 0..n {
                    let key = *blake3::hash(&k.to_le_bytes()).as_bytes();
                    index::insert_entry(
                        &mut seed.tx,
                        &store.tables,
                        &key,
                        &key,
                        k as i64,
                        1,
                        &[],
                        &k.to_le_bytes(),
                    )
                    .unwrap();
                }
                index::add_counter(&mut seed.tx, &store.tables, b"bytes", (n * cost) as i64)
                    .unwrap();
                let batch = evict_with_headroom(
                    &mut seed,
                    &store.tables,
                    &cache,
                    limit,
                    limit - limit / 10,
                    false,
                    now(),
                )
                .unwrap();
                assert_eq!(batch.pending, case == Pending);
                before = batch.entries;
                assert_eq!(before > 0, case == Pending);
                seed.record_removals(Default::default(), batch);
                seed.commit_synced(&store.env, &store.stamps).unwrap();
            }
            let detail = crate::command::encode_detail(0, b"", b"");
            let prepare = |store: &mut Store, id: usize| {
                let path = root.path().join(format!("file-{id}"));
                // Two recipes refer to one object. A failed sibling must
                // leave the correct number of references after retry.
                fs::write(&path, [if id == 3 { 0 } else { id as u8 }; 1024]).unwrap();
                let file = store.stage(&path, &Roots::default()).unwrap();
                let mut record = Manifest::default();
                record.outputs.push(crate::manifest::Output {
                    root: crate::roots::ABSOLUTE,
                    path,
                    digest: file.digest,
                    size: file.size,
                    mode: file.mode,
                    encoding: file.encoding,
                });
                record.detail = *blake3::hash(&detail).as_bytes();
                (record, vec![file])
            };
            let mut old_objects = Vec::new();
            if independent {
                for i in 0..count {
                    let (old, mut files) = prepare(&mut store, i + 40);
                    old_objects.push(object_path(&cache, &files[0].digest, files[0].packed));
                    assert!(
                        store
                            .commit(
                                "Rust compiler",
                                &[i as u8; 32],
                                &old,
                                &detail,
                                10,
                                &mut files
                            )
                            .unwrap()
                            .is_some()
                    );
                }
            }
            if retire {
                // Replacing this result in the first publication schedules
                // the object needed by worker 2 for deletion on commit.
                let (old, mut files) = prepare(&mut store, 2);
                assert!(
                    store
                        .commit("Rust compiler", &[0; 32], &old, &detail, 10, &mut files)
                        .unwrap()
                        .is_some()
                );
            }
            let mut wanted = Vec::new();
            std::thread::scope(|scope| {
                let gate = crate::ofd_lock::OfdLock::lock(&cache, "index-writer", 0).unwrap();
                // Hold the leader after the transaction commits. A joined
                // worker must already be able to read the published row
                // before the leader starts the periodic sync or cleanup.
                let (read, ready) = std::sync::mpsc::channel();
                let mut wait = (case == Normal && count == 6).then_some(ready);
                for id in 0..count {
                    let mut worker = store.for_worker();
                    if case == ChangedBudget || (case == OneDifferentLimit && id == 1) {
                        worker.env_limit = Some(4 * 1024 * 1024 + id as u64);
                    }
                    let (mut record, mut staged) = prepare(&mut worker, id);
                    // A state renewal can join the same commit. Some callers
                    // remember where to find a clone. The others replace
                    // previous variants of just their own recipe.
                    let state = id == 5;
                    let origin = root.path().join("incremental");
                    let mut earlier = Vec::new();
                    if state {
                        record.saved_at = 42;
                        record.saved = std::mem::take(&mut record.outputs);
                        // A saved session with more than 32 files can
                        // share a writer, including on abort and retry.
                        for j in 0..extra_files {
                            let path = root.path().join(format!("module-{j}.o"));
                            fs::write(&path, format!("module {j}")).unwrap();
                            let file = worker.stage(&path, &Roots::default()).unwrap();
                            record.saved.push(crate::manifest::Output {
                                root: crate::roots::ABSOLUTE,
                                path,
                                digest: file.digest,
                                size: file.size,
                                mode: file.mode,
                                encoding: file.encoding,
                            });
                            staged.push(file);
                        }
                        if independent {
                            earlier = worker.candidates(&[id as u8; 32]).unwrap();
                            assert_eq!(earlier.len(), 1);
                        }
                    }
                    let detail = &detail;
                    let file = &staged[0];
                    let pending_link = state && case == PendingStateLink;
                    if pending_link {
                        // Another process linked the object before our
                        // writer arrived, but has not committed its row.
                        let other = worker
                            .stage(&root.path().join("file-5"), &Roots::default())
                            .unwrap();
                        assert_eq!(other.digest, file.digest);
                        PreparedObject::link(&worker.objects, &cache, &other).unwrap();
                    }
                    let invalid = fail && id == 4;
                    let recipe = [id as u8; 32];
                    let key = record.encode_with_key(&recipe).unwrap().0;
                    wanted.push((recipe, key, file.digest, file.packed, invalid));
                    let before_sync = wait.take();
                    let read = read.clone();
                    let job = scope.spawn(move || {
                        let mut queue =
                            Some(OfdLock::lock(&worker.dir, "recipes", id as i64).unwrap());
                        if let Some(ready) = before_sync {
                            let dir = worker.dir.clone();
                            index::BEFORE_SYNC.set(Some(Box::new(move || {
                                assert!(
                                    OfdLock::try_lock(&dir, "recipes", id as i64)
                                        .unwrap()
                                        .is_some()
                                );
                                ready
                                    .recv_timeout(Duration::from_secs(10))
                                    .expect("joined publication still waiting for sync");
                            })));
                        }
                        let plans = [PlanWrite {
                            keys: vec![
                                vec![id as u8],
                                vec![id as u8; if invalid { 65536 } else { 2 }],
                            ],
                            encoded: vec![id as u8; 27],
                            ..Default::default()
                        }];
                        let secondary = if state {
                            RecordIndex::State {
                                replace: &earlier,
                                origin: (!independent).then_some(origin.as_path()),
                            }
                        } else if id == 1 {
                            RecordIndex::Script {
                                out: recipe,
                                stdout: [35; 32],
                                program: [45; 32],
                            }
                        } else {
                            RecordIndex::Plans(&plans)
                        };
                        let mut result = worker.commit_queued(
                            if state {
                                "saved state"
                            } else {
                                "Rust compiler"
                            },
                            &recipe,
                            &record,
                            detail,
                            20,
                            &mut staged,
                            secondary,
                            &mut queue,
                        );
                        if retire && id == 2 && matches!(result, Ok(CommitOutcome::Missing(_))) {
                            assert!(queue.is_some());
                            staged[0] = worker
                                .stage(&record.outputs[0].path, &Roots::default())
                                .unwrap();
                            result = worker.commit_queued(
                                "Rust compiler",
                                &recipe,
                                &record,
                                detail,
                                20,
                                &mut staged,
                                secondary,
                                &mut queue,
                            );
                        }
                        assert_eq!(queue.is_some(), invalid);
                        if invalid {
                            assert!(result.is_err());
                        } else {
                            assert!(matches!(result.unwrap(), CommitOutcome::Stored(k) if k==key));
                            assert!(worker.entry_still_present(&key));
                            if id != 0 {
                                let _ = read.send(());
                            }
                        }
                    });
                    if pending_link || (state && case == AboveStateLimit) {
                        // A missing link or a session above the file
                        // limit makes this worker publish separately.
                        assert_eq!(id + 1, count);
                        continue;
                    }
                    let started = std::time::Instant::now();
                    while shared
                        .waiting_units
                        .lock()
                        .unwrap()
                        .iter()
                        .flatten()
                        .map(|b| b.joined.len() + 1)
                        .sum::<usize>()
                        != id + 1
                    {
                        assert!(
                            !job.is_finished() && started.elapsed() < Duration::from_secs(20),
                            "could not queue worker {id}"
                        );
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
                drop(gate);
            });
            let writers = store.stamps.index_writers();
            // A different limit or a claim for an object that this
            // transaction retires should split off only that worker.
            let isolated = retire || case == OneDifferentLimit;
            let expected = if fail {
                count - 1
            } else if isolated || matches!(case, PendingStateLink | AboveStateLimit) {
                2
            } else if split {
                count
            } else {
                count.div_ceil(16)
            };
            assert_eq!(
                writers["publish"].writes,
                (expected + old_objects.len() + usize::from(retire)) as u64,
                "{case:?}"
            );
            for (id, path) in old_objects.iter().enumerate() {
                assert_eq!(path.exists(), fail && id == 4, "{case:?} old object {id}");
            }
            let counters: BTreeMap<_, _> = store.stamps.read_counters().into_iter().collect();
            let joined = if fail { 0 } else { count - expected };
            let retries = if fail {
                count
            } else if isolated {
                1
            } else if split {
                count - 1
            } else {
                0
            };
            assert_eq!(
                counters.get("index_publish_joined").copied().unwrap_or(0),
                joined as u64
            );
            assert_eq!(
                counters.get("index_publish_retry").copied().unwrap_or(0),
                retries as u64
            );
            let report = crate::report(&store.stats(false).unwrap());
            assert!(report.contains(&format!("Grouped    {joined} publications joined another writer's commit, {retries} retried separately")), "{report}");
            let ro = store.env.begin_ro().unwrap();
            if case == Pending {
                let retired = index::get_counter_ro(&ro, &store.tables, b"evicted").unwrap();
                assert_eq!(retired as u64, before * 2);
            }
            if matches!(case, Pending | HardLimit) {
                let bytes = index::get_counter_ro(&ro, &store.tables, b"bytes").unwrap();
                assert!(bytes as u64 <= store.budget().unwrap());
            }
            for (i, (recipe, key, digest, packed, invalid)) in wanted.into_iter().enumerate() {
                // An aborted replacement keeps the old result with
                // this key, while the attempted new object is absent.
                assert_eq!(store.entry_still_present(&key), !invalid || independent);
                assert_eq!(object_path(&cache, &digest, packed).is_file(), !invalid);
                let row = ro
                    .get(store.tables.objects, &digest)
                    .unwrap()
                    .and_then(index::ObjectRow::decode);
                assert_eq!(
                    row.map(|r| r.refcount),
                    (!invalid).then_some(if i == 0 || i == 3 { 2 } else { 1 })
                );
                if i == 5 {
                    for j in 0..extra_files {
                        let digest = blake3::hash(format!("module {j}").as_bytes());
                        let row = ro
                            .get(store.tables.objects, digest.as_bytes())
                            .unwrap()
                            .and_then(index::ObjectRow::decode);
                        assert_eq!(row.map(|r| r.refcount), Some(1));
                    }
                    let origin = store.get_aux(index::AUX_KIND_STATE_ORIGIN, &key);
                    if independent {
                        assert!(origin.is_none());
                        assert_eq!(store.candidates(&recipe).unwrap().len(), 1);
                    } else {
                        assert_eq!(
                            origin.unwrap().1,
                            root.path().join("incremental").as_os_str().as_bytes()
                        );
                    }
                } else if i == 1 {
                    let (_, value) = store
                        .get_aux(index::AUX_KIND_SCRIPT_INPUTS, &recipe)
                        .unwrap();
                    assert_eq!(
                        value,
                        crate::scripts_cache::plan_input_value(&[35; 32], &recipe, &key, &[45; 32])
                    );
                } else {
                    assert_eq!(
                        store.get_check_plan(&[i as u8]),
                        (!invalid).then(|| vec![i as u8; 27])
                    );
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn publications_take_the_hit_plans_that_fit_in_order_and_retry_on_abort() {
        for (count, bytes, invalid, different, joined) in [
            (1, 8, false, false, 1),
            (15, 8, false, false, 15),
            (16, 8, false, false, 15),
            (2, PlanBatch::MAX_BYTES / 2 - 1, false, false, 1),
            (1, PlanBatch::MAX_BYTES - 1, false, false, 0),
            (2, 8, false, true, 0),
            (3, 8, true, false, 3),
            (16, 8, true, false, 15),
        ] {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().join("cache");
            let shared = Arc::new(SharedStamps::new());
            let mut store = Store::at(dir.clone()).unwrap();
            store.set_shared_stamps(shared.clone());
            let reader = Store::at(if different {
                root.path().join("other")
            } else {
                dir
            })
            .unwrap();
            for id in 0..count {
                let mut plans = [
                    PlanWrite {
                        keys: vec![vec![id]],
                        encoded: vec![id; bytes],
                        ..Default::default()
                    },
                    PlanWrite::default(),
                ];
                if invalid && id == 1 {
                    plans[1].keys.push(vec![id; 65536]);
                }
                shared.hit_plans.add(&reader, plans);
            }
            let record = Manifest {
                detail: *blake3::hash(b"unit").as_bytes(),
                ..Default::default()
            };
            let key = store
                .commit("Rust compiler", &[55; 32], &record, b"unit", 10, &mut [])
                .unwrap()
                .unwrap();
            assert!(store.entry(&key).unwrap().is_some());
            for id in 0..count {
                assert_eq!(
                    store.get_check_plan(&[id]).is_some(),
                    id < joined && !(invalid && id == 1)
                );
            }
            let left = count - joined;
            assert_eq!(
                shared
                    .hit_plans
                    .pending
                    .lock()
                    .unwrap()
                    .as_ref()
                    .map(|q| (q.joined.len(), q.bytes)),
                (left > 0).then_some((usize::from(left), usize::from(left) * (1 + bytes)))
            );
            shared.hit_plans.flush(&reader);
            for id in 0..count {
                let plan = reader.get_check_plan(&[id]);
                assert_eq!(plan, (!(invalid && id == 1)).then(|| vec![id; bytes]));
                if different {
                    assert!(store.get_check_plan(&[id]).is_none());
                }
            }
            let stats = reader.stamps.index_writers();
            assert_eq!(
                stats["check_plans"].writes,
                u64::from(left > 0) + if invalid { u64::from(joined - 1) } else { 0 }
            );
            let counters: BTreeMap<_, _> = store.stamps.read_counters().into_iter().collect();
            assert_eq!(
                counters
                    .get(if invalid {
                        "index_plan_retry"
                    } else {
                        "index_plan_joined"
                    })
                    .copied()
                    .unwrap_or(0),
                u64::from(joined)
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_short_plan_batch_cannot_skip_a_replacement_or_its_delete() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::at(root.path().join("cache")).unwrap();
        let hits = HitPlans::default();
        let write = |key: u8, val: u8| PlanWrite {
            keys: vec![vec![key]],
            encoded: vec![val],
            ..Default::default()
        };
        hits.add(&store, [write(0, 1), write(1, 1)]);
        hits.add(&store, [write(0, 2), write(1, 2)]);
        hits.add(
            &store,
            [
                PlanWrite {
                    deletes: vec![vec![1]],
                    ..Default::default()
                },
                write(2, 3),
            ],
        );
        let mut writer = PlanBatch {
            env: store.env.clone(),
            bytes: PlanBatch::MAX_BYTES - 7,
            joined: Vec::new(),
        };
        // Three bytes would fit the last unit. It must stay behind
        // the four-byte unit that replaces both of the first two keys.
        let (batch, order) = hits.take_for(&writer).unwrap();
        assert_eq!((batch.bytes, batch.joined.len()), (4, 1));
        writer.bytes = 0;
        assert!(hits.take_for(&writer).is_none());
        HitPlans::publish(&store, batch, None, false);
        assert_eq!(store.get_check_plan(&[1]), Some(vec![1]));
        drop(order);
        let (batch, _order) = hits.take_for(&writer).unwrap();
        assert_eq!((batch.bytes, batch.joined.len()), (7, 2));
        HitPlans::publish(&store, batch, None, false);
        assert_eq!(store.get_check_plan(&[0]), Some(vec![2]));
        assert!(store.get_check_plan(&[1]).is_none());
        assert_eq!(store.get_check_plan(&[2]), Some(vec![3]));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_refresh_accepts_one_publication_only_from_its_own_index() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::at(root.path().join("cache")).unwrap();
        let peer = Store::at(store.dir.clone()).unwrap();
        let other = Store::at(root.path().join("other")).unwrap();
        let shared = SharedStamps::new();
        let mut leader =
            PlanBatch::enroll(&shared.waiting_plans, &store.env, 32, || unreachable!()).unwrap();
        let separate = |env: &Env| {
            assert!(
                shared
                    .enroll_publication(env, 1, || unreachable!())
                    .is_some()
            );
        };
        separate(&other.env);
        assert!(
            shared
                .enroll_publication(&peer.env, 1, || JointWrite::Publish {
                    limit: 1024,
                    apply: Box::new(|_, _, _| unreachable!()),
                    reply: std::sync::mpsc::channel().0,
                })
                .is_none()
        );
        separate(&peer.env);
        let batch = leader.take().unwrap();
        assert_eq!((batch.joined.len(), batch.bytes), (1, 33));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn concurrent_plan_refreshes_commit_together_and_retry_individually() {
        use crate::ofd_lock::OfdLock;
        // Hold the writer while peers arrive. Exercise both caps, including
        // requests that arrive after the first batch has filled.
        for (count, bytes, fail, mixed, publisher, commits) in [
            (4, 5, false, false, None, 1),
            (4, 5, true, false, None, 3),
            (36, 5, false, false, None, 3),
            (6, 400 * 1024, false, false, None, 3),
            (8, 5, false, true, None, 1),
            (8, 5, true, true, None, 7),
            (8, 5, false, true, Some(0), 1),
            (8, 5, true, true, Some(0), 7),
            // A script invalidation queues first. The failing update
            // arrives after the publisher and rolls back its files too.
            (8, 5, false, true, Some(1), 1),
            (8, 5, true, true, Some(1), 7),
            (8, 5, true, true, Some(2), 7),
            // A plan, a publication, then another plan in one transaction.
            (3, 5, false, false, Some(1), 1),
            (17, 5, false, false, Some(16), 2),
            (2, PlanBatch::MAX_BYTES - 8, false, false, Some(1), 2),
        ] {
            let check_order = !mixed && publisher == Some(1) && commits == 1;
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().join("cache");
            let store = Store::at(dir.clone()).unwrap();
            let shared = Arc::new(SharedStamps::new());
            let peers: Vec<_> = (0..count)
                .map(|_| {
                    let mut peer = Store::open_at(dir.clone()).unwrap();
                    peer.set_shared_stamps(shared.clone());
                    peer
                })
                .collect();
            let writes = || {
                store
                    .stamps
                    .read_counters()
                    .into_iter()
                    .find_map(|(name, count)| (name == "index_writes").then_some(count))
                    .unwrap_or(0)
            };
            // The first new entry can complete the legacy format sweep.
            // Make this a current-format cache so its one-time cleanup
            // transaction stays out of the publication and plan counts.
            if publisher.is_some() {
                let mut tx = store.env.begin_rw().unwrap();
                index::set_u64_setting(&mut tx, &store.tables, b"legacy_cleaned", 3).unwrap();
                tx.commit().unwrap();
            }
            let initial = writes();
            std::thread::scope(|scope| {
                let gate = OfdLock::lock(&dir, "index-writer", 0).unwrap();
                // Stop the first writer just after commit. Joined plan
                // readers must be able to finish before periodic sync.
                let (read, ready) = std::sync::mpsc::channel();
                let mut wait = (mixed && !fail).then_some(ready);
                for (id, peer) in peers.into_iter().enumerate() {
                    let before_sync = wait.take();
                    let path = root.path().join("result");
                    let read = read.clone();
                    let worker = scope.spawn(move || {
                        if let Some(ready) = before_sync {
                            index::BEFORE_SYNC.set(Some(Box::new(move || {
                                for _ in 1..count {
                                    ready
                                        .recv_timeout(Duration::from_secs(10))
                                        .expect("joined plan reader still waiting for sync");
                                }
                            })));
                        }
                        let invalid = fail && id == 2;
                        if publisher == Some(id) {
                            let mut peer = peer;
                            fs::write(&path, b"published bytes").unwrap();
                            let file = peer.stage(&path, &Roots::default()).unwrap();
                            let object = object_path(&peer.dir, &file.digest, file.packed);
                            let record = Manifest {
                                detail: *blake3::hash(b"unit").as_bytes(),
                                outputs: vec![crate::manifest::Output {
                                    root: crate::roots::ABSOLUTE,
                                    path,
                                    digest: file.digest,
                                    size: file.size,
                                    mode: file.mode,
                                    encoding: file.encoding,
                                }],
                                ..Default::default()
                            };
                            let recipe = [55; 32];
                            // Overwrite the preceding plan. The following
                            // refresh must in turn overwrite our second key.
                            let plans = [PlanWrite {
                                keys: vec![vec![0], vec![2; if invalid { 65536 } else { 1 }]],
                                encoded: b"published".to_vec(),
                                ..Default::default()
                            }];
                            let secondary = if check_order || invalid {
                                &plans[..]
                            } else {
                                &[]
                            };
                            let published = peer.commit_with_missing(
                                "Rust compiler",
                                &recipe,
                                &record,
                                b"unit",
                                10,
                                &mut [file],
                                RecordIndex::Plans(secondary),
                            );
                            if invalid {
                                assert!(published.is_err());
                                assert!(peer.candidates(&recipe).unwrap().is_empty());
                                assert!(peer.get_check_plan(&[0]).is_none());
                                assert!(!object.exists());
                                return;
                            }
                            let CommitOutcome::Stored(key) = published.unwrap() else {
                                panic!("publication failed");
                            };
                            assert!(peer.entry(&key).unwrap().is_some());
                            assert!(object.is_file());
                            if mixed && id != 0 && !fail {
                                read.send(()).unwrap();
                            }
                            return;
                        }
                        if mixed && (id % 2 == 1 || id == 0) {
                            let out = [id as u8; 32];
                            let value = (id % 4 == 1).then_some([id as u8; 128]);
                            peer.refresh_script_inputs(out, value);
                            let (_, actual) =
                                peer.get_aux(index::AUX_KIND_SCRIPT_INPUTS, &out).unwrap();
                            assert_eq!(actual, value.map(|v| v.to_vec()).unwrap_or_default());
                            if id != 0 && !fail {
                                read.send(()).unwrap();
                            }
                            return;
                        }
                        let key = vec![id as u8];
                        let check = PlanWrite {
                            keys: vec![key.clone()],
                            encoded: vec![id as u8; bytes],
                            ..Default::default()
                        };
                        let build = PlanWrite {
                            // MDBX rejects oversized keys. The earlier check
                            // in this same request must roll back too.
                            keys: vec![vec![id as u8; if invalid { 65536 } else { 2 }]],
                            encoded: b"build".to_vec(),
                            ..Default::default()
                        };
                        peer.refresh_unit_plans([check, build]);
                        let expected = if check_order && id == 0 {
                            Some(b"published".to_vec())
                        } else {
                            (!invalid).then(|| vec![id as u8; bytes])
                        };
                        assert_eq!(peer.get_check_plan(&key), expected);
                        assert_eq!(
                            peer.get_check_plan(&[id as u8; 2]),
                            (!invalid).then(|| b"build".to_vec())
                        );
                        if mixed && !fail {
                            read.send(()).unwrap();
                        }
                    });
                    let start = std::time::Instant::now();
                    let queued = || {
                        let plans = shared
                            .waiting_plans
                            .lock()
                            .unwrap()
                            .iter()
                            .flatten()
                            .map(|batch| 1 + batch.joined.len())
                            .sum::<usize>();
                        plans
                            + shared
                                .waiting_units
                                .lock()
                                .unwrap()
                                .iter()
                                .flatten()
                                .map(|batch| 1 + batch.joined.len())
                                .sum::<usize>()
                    };
                    while queued() != id + 1 {
                        assert!(
                            start.elapsed() < Duration::from_secs(20),
                            "worker {id} did not join"
                        );
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    assert!(!worker.is_finished());
                }
                assert_eq!(writes(), initial);
                drop(gate);
            });
            assert!(shared.waiting_plans.lock().unwrap().is_empty());
            assert!(shared.waiting_units.lock().unwrap().is_empty());
            if fail && publisher == Some(0) {
                // The valid plan requests can join one another on retry.
                assert!((2..=commits).contains(&(writes() - initial)));
            } else {
                assert_eq!(writes() - initial, commits);
            }
            if publisher == Some(0) {
                let counters: BTreeMap<_, _> = store.stamps.read_counters().into_iter().collect();
                let name = if fail {
                    "index_plan_retry"
                } else {
                    "index_plan_joined"
                };
                assert_eq!(counters.get(name).copied(), Some((count - 1) as u64));
            } else if publisher.is_some() {
                let counters: BTreeMap<_, _> = store.stamps.read_counters().into_iter().collect();
                let name = if fail {
                    "index_publish_retry"
                } else {
                    "index_publish_joined"
                };
                assert_eq!(
                    counters.get(name).copied().unwrap_or(0),
                    u64::from(fail || commits == 1)
                );
                assert_eq!(
                    store.stamps.index_writers()["publish"].writes,
                    u64::from(!(fail && publisher == Some(2)))
                );
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn both_plan_families_commit_once_and_empty_updates_skip_the_writer() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::at(root.path().join("cache")).unwrap();
        let stamps = store.stamps.clone();
        let writes = || {
            stamps
                .read_counters()
                .into_iter()
                .find_map(|(name, count)| (name == "index_writes").then_some(count))
                .unwrap_or(0)
        };
        store.put_check_plans(&[(b"old-check", b"a"), (b"old-build", b"b")]);
        let initial = writes();
        let check = PlanWrite {
            keys: vec![
                b"workspace-check".to_vec(),
                b"repo-check".to_vec(),
                b"by-rmeta".to_vec(),
            ],
            encoded: b"check".to_vec(),
            deletes: vec![b"old-check".to_vec()],
        };
        let build = PlanWrite {
            keys: vec![b"workspace-build".to_vec(), b"repo-build".to_vec()],
            encoded: b"build".to_vec(),
            deletes: vec![b"old-build".to_vec()],
        };
        store.put_unit_plans(&[check, build]);
        assert_eq!(writes(), initial + 1);
        for key in ["workspace-check", "repo-check", "by-rmeta"] {
            assert_eq!(store.get_check_plan(key.as_bytes()).unwrap(), b"check");
        }
        for key in ["workspace-build", "repo-build"] {
            assert_eq!(store.get_check_plan(key.as_bytes()).unwrap(), b"build");
        }
        assert!(store.get_check_plan(b"old-check").is_none());
        assert!(store.get_check_plan(b"old-build").is_none());
        store.put_unit_plans(&[PlanWrite::default(), PlanWrite::default()]);
        assert_eq!(writes(), initial + 1);
    }

    #[test]
    fn cache_maintenance_does_not_prune_a_linked_test_tree() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let mut store = Store::at(cache.clone()).unwrap();
        let outside = dir.path().join("elsewhere");
        fs::create_dir_all(outside.join("shared")).unwrap();
        let data = outside.join("shared/existing");
        fs::write(&data, b"keep").unwrap();
        let folder = cache.join("direct-test");
        std::os::unix::fs::symlink(&outside, &folder).unwrap();
        store.prune(Some(0)).unwrap();
        assert_eq!(fs::read(&data).unwrap(), b"keep");
        fs::remove_file(&folder).unwrap();
        fs::create_dir_all(folder.join("shared")).unwrap();
        fs::write(folder.join("shared/old"), b"remove").unwrap();
        store.prune(Some(0)).unwrap();
        assert!(!folder.join("shared").exists());
    }

    #[test]
    fn cache_maintenance_does_not_prune_linked_analyzer_logs() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let outside = dir.path().join("elsewhere");
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(&outside).unwrap();
        for i in 0..14 {
            let file = File::create(outside.join(format!("backend-{i}.log"))).unwrap();
            file.set_modified(SystemTime::UNIX_EPOCH).unwrap();
        }
        let logs = cache.join("rust-analyzer");
        std::os::unix::fs::symlink(&outside, &logs).unwrap();
        let sweep = || crate::sweep::sweep_ra_logs_at(&cache, SystemTime::now());
        assert_eq!(sweep(), 0);
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 14);
        fs::remove_file(&logs).unwrap();
        fs::rename(&outside, &logs).unwrap();
        assert_eq!(sweep(), 2);
    }

    #[test]
    fn publication_does_not_follow_a_replaced_shard() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::at(dir.path().join("cache")).unwrap();
        let source = dir.path().join("file");
        fs::write(&source, b"complete").unwrap();
        let roots = Roots::default();
        let file = store.stage(&source, &roots).unwrap();
        let object = object_path(&store.dir, &file.digest, file.packed);
        let shard = object.parent().unwrap();
        let outside = dir.path().join("other");
        fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, shard).unwrap();
        let victim = outside.join(object.file_name().unwrap());
        assert!(PreparedObject::link(&store.objects, &store.dir, &file).is_err());
        assert!(!victim.exists());
        fs::write(&victim, b"original").unwrap();
        let detail = crate::command::encode_detail(0, b"", b"");
        let manifest = Manifest {
            outputs: vec![crate::manifest::Output {
                root: crate::roots::ABSOLUTE,
                path: source.clone(),
                digest: file.digest,
                size: file.size,
                mode: file.mode,
                encoding: file.encoding,
            }],
            detail: *blake3::hash(&detail).as_bytes(),
            ..Manifest::default()
        };
        let recipe = [19; 32];
        let result = store.commit("compiler", &recipe, &manifest, &detail, 1, &mut [file]);
        assert_eq!(fs::read(&victim).unwrap(), b"original");
        assert!(result.is_err() || result.unwrap().is_none());
        assert!(store.candidates(&recipe).unwrap().is_empty());
        fs::remove_file(shard).unwrap();
        let file = store.stage(&source, &roots).unwrap();
        assert!(
            store
                .commit("compiler", &recipe, &manifest, &detail, 1, &mut [file])
                .unwrap()
                .is_some()
        );
        assert_eq!(fs::read(object).unwrap(), b"complete");
    }

    #[test]
    fn publication_does_not_refresh_objects_through_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::at(dir.path().join("cache")).unwrap();
        let source = dir.path().join("unit");
        for size in [9, 512 * 1024] {
            let bytes = vec![5; size];
            fs::write(&source, &bytes).unwrap();
            let digest = *blake3::hash(&bytes).as_bytes();
            let object = object_path(&store.dir, &digest, false);
            let outside = dir.path().join(format!("other-{size}"));
            fs::create_dir(&outside).unwrap();
            let shard = object.parent().unwrap();
            std::os::unix::fs::symlink(&outside, shard).unwrap();
            let victim = outside.join(object.file_name().unwrap());
            fs::write(&victim, bytes).unwrap();
            File::open(&victim)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH)
                .unwrap();
            let staged = store.stage(&source, &Roots::default()).unwrap();
            assert_eq!(staged.digest, digest);
            assert_eq!(
                fs::metadata(victim).unwrap().modified().unwrap(),
                SystemTime::UNIX_EPOCH
            );
            assert!(staged.has_temp());
            fs::remove_file(shard).unwrap();
        }
    }

    #[test]
    fn publication_rollback_preserves_a_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(cache_beside(&dir)).unwrap();
        let object = object_path(&store.dir, &[6; 32], false);
        fs::create_dir_all(object.parent().unwrap()).unwrap();
        let mut guard = CommitGuard::new(&store.objects);
        let source = dir.path().join("mine");
        fs::write(&source, b"mine").unwrap();
        guard.install(&source, object.clone()).unwrap();
        fs::rename(&object, &source).unwrap();
        fs::write(&object, b"replacement").unwrap();
        drop(guard);
        assert_eq!(fs::read(object).unwrap(), b"replacement");
    }

    #[test]
    fn publication_discards_temps_in_the_original_bucket() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::at(cache_beside(&dir)).unwrap();
        let source = dir.path().join("unit");
        fs::write(&source, b"complete").unwrap();
        let staged = store.stage(&source, &Roots::default()).unwrap();
        let path = staged.temp.as_ref().unwrap();
        let original = fs::canonicalize(path.parent().unwrap()).unwrap();
        let name = path.file_name().unwrap().to_owned();
        let moved = dir.path().join("moved");
        fs::rename(&original, &moved).unwrap();
        let outside = dir.path().join("outside");
        fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, &original).unwrap();
        let victim = outside.join(&name);
        fs::write(&victim, b"keep").unwrap();
        drop(staged);
        assert_eq!(fs::read(victim).unwrap(), b"keep");
        assert!(!moved.join(name).exists());
    }

    #[test]
    fn prepared_links_survive_racing_adoption_and_check_inode_before_rollback() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::at(dir.path().join("cache")).unwrap();
        let source = dir.path().join("file");
        fs::write(&source, b"complete").unwrap();
        let roots = Roots::default();
        let staged = store.stage(&source, &roots).unwrap();
        let path = object_path(&store.dir, &staged.digest, staged.packed);
        // A busy writer need not delay placement. The path is usable only
        // after a writer has installed the corresponding index row.
        let mut wg = WriteGuard::begin(&store.env, &store.dir, "test").unwrap();
        let prepared = PreparedObject::link(&store.objects, &store.dir, &staged).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"complete");
        assert!(!wg.tx.exists(store.tables.objects, &staged.digest).unwrap());
        assert!(PreparedObject::link(&store.objects, &store.dir, &staged).is_err());
        index::NewObjects::default()
            .insert(
                &mut wg.tx,
                &store.tables,
                &staged.digest,
                staged.size,
                staged.stored,
                staged.packed,
            )
            .unwrap();
        wg.commit_synced(&store.env, &store.stamps).unwrap();

        let wg = WriteGuard::begin(&store.env, &store.dir, "test").unwrap();
        let mut guard = CommitGuard::new(&store.objects);
        assert!(!prepared.claim(&wg.tx, &store.tables, &mut guard).unwrap());
        drop(guard);
        drop(wg);
        drop(staged);
        assert_eq!(fs::read(path).unwrap(), b"complete");

        fs::write(&source, b"another").unwrap();
        let staged = store.stage(&source, &roots).unwrap();
        let prepared = PreparedObject::link(&store.objects, &store.dir, &staged).unwrap();
        let path = prepared.path.clone();
        let wg = WriteGuard::begin(&store.env, &store.dir, "test").unwrap();
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"replacement").unwrap();
        let mut guard = CommitGuard::new(&store.objects);
        assert!(!prepared.claim(&wg.tx, &store.tables, &mut guard).unwrap());
        drop(guard);
        assert_eq!(fs::read(&path).unwrap(), b"replacement");
        assert_eq!(fs::read(staged.temp.as_ref().unwrap()).unwrap(), b"another");
    }

    #[test]
    fn sweep_claims_are_shared_and_recheck_publications_and_touches() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("cache")).unwrap();
        let mut wg = WriteGuard::begin(&store.env, &store.dir, "test").unwrap();
        let sweep = InlineSweep::reserve_at(&mut wg.tx, &store.tables, false, 600, 10).unwrap();
        assert_eq!((sweep.start, sweep.count), (0, 1));
        wg.commit_synced(&store.env, &store.stamps).unwrap();
        let other = Store::at(store.dir.clone()).unwrap();
        let mut wg = WriteGuard::begin(&other.env, &other.dir, "test").unwrap();
        assert!(InlineSweep::reserve_at(&mut wg.tx, &other.tables, false, 600, 10).is_none());
        let next = InlineSweep::reserve_at(&mut wg.tx, &other.tables, true, 600, 11).unwrap();
        assert_eq!((next.start, next.count), (1, 4));
        let forced = InlineSweep::reserve_at(&mut wg.tx, &other.tables, false, 0, 11).unwrap();
        assert_eq!(forced.start, 5);
        drop(wg);

        let mut digests = [[0; 32]; 3];
        let shard = store.dir.join("objects/00");
        fs::create_dir_all(&shard).unwrap();
        let old = SystemTime::now() - Duration::from_secs(3600);
        for (i, digest) in digests.iter_mut().enumerate() {
            digest[1] = i as u8;
            let path = object_path(&store.dir, digest, i == 0);
            File::create(path).unwrap().set_modified(old).unwrap();
        }
        let candidates = sweep.candidates(&store).unwrap();
        assert_eq!(candidates.len(), 3);
        let mut wg = WriteGuard::begin(&other.env, &other.dir, "test").unwrap();
        index::NewObjects::default()
            .insert(&mut wg.tx, &other.tables, &digests[0], 0, 0, true)
            .unwrap();
        touch_path_now(&object_path(&store.dir, &digests[1], false));
        wg.commit_synced(&other.env, &other.stamps).unwrap();
        let wg = WriteGuard::begin(&store.env, &store.dir, "test").unwrap();
        for file in candidates {
            file.remove_if_still_stray(&wg.tx, &store.tables, sweep.grace)
                .unwrap();
        }
        assert!(object_path(&store.dir, &digests[0], true).exists());
        assert!(object_path(&store.dir, &digests[1], false).exists());
        assert!(!object_path(&store.dir, &digests[2], false).exists());
        for n in 0..80 {
            File::create(shard.join(format!("orphan-{n}")))
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
        // Even when a writer is busy, discovery succeeds and cleanup defers.
        assert_eq!(sweep.candidates(&store).unwrap().len(), 64);
        sweep.run(&store).unwrap();
        assert_eq!(fs::read_dir(shard).unwrap().count(), 82);
        wg.commit_synced(&store.env, &store.stamps).unwrap();
    }

    #[test]
    fn rotating_and_full_sweeps_stay_in_the_opened_cache_shards() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let root = dir.path().join("configured-link");
        fs::create_dir(&cache).unwrap();
        symlink(&cache, &root).unwrap();
        let store = Store::at(root.clone()).unwrap();
        let sweep = InlineSweep {
            start: 0,
            count: 1,
            grace: 0,
            legacy_pending: false,
        };
        let shard = cache.join("objects/00");
        let external = dir.path().join("external");
        fs::create_dir(&external).unwrap();
        fs::create_dir(&shard).unwrap();
        fs::write(shard.join("stray"), b"old").unwrap();
        fs::write(external.join("stray"), b"keep").unwrap();
        let found = sweep.candidates(&store).unwrap();
        assert_eq!(found.len(), 1);

        // Change the path between the read snapshot and the writer.
        fs::rename(&shard, cache.join("objects/retired")).unwrap();
        symlink(&external, &shard).unwrap();
        let wg = WriteGuard::begin(&store.env, &root, "test").unwrap();
        found[0]
            .remove_if_still_stray(&wg.tx, &store.tables, 0)
            .unwrap();
        assert_eq!(fs::read(external.join("stray")).unwrap(), b"keep");
        assert!(sweep.candidates(&store).unwrap().is_empty());
        let old = SystemTime::now() - Duration::from_secs(86_400);
        let other = external.join("old");
        File::create(&other).unwrap().set_modified(old).unwrap();
        sweep_strays(&wg.tx, &store.tables, &root).unwrap();
        assert!(other.exists());
        drop(wg);
        fs::remove_file(&shard).unwrap();
        fs::create_dir(&shard).unwrap();
        fs::write(shard.join("new-stray"), b"remove").unwrap();
        sweep.run(&store).unwrap();
        assert!(!shard.join("new-stray").exists());
    }

    #[test]
    fn maintenance_skips_linked_object_and_lock_directories() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let external = dir.path().join("external");
        fs::create_dir(&cache).unwrap();
        fs::create_dir_all(external.join("stage-00")).unwrap();
        let old = SystemTime::now() - Duration::from_secs(86_400);
        for name in ["tmp-old", "stage-00/tmp-unit-old", "mark-old"] {
            File::create(external.join(name))
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
        symlink(&external, cache.join("objects")).unwrap();
        symlink(&external, cache.join("locks")).unwrap();
        sweep_temp_objects(&cache, Some(0));
        sweep_staging_shard(&cache, 0);
        sweep_legacy_locks(&cache, Some(0), None);
        for name in ["tmp-old", "stage-00/tmp-unit-old", "mark-old"] {
            assert!(external.join(name).exists(), "{name}");
        }
    }

    #[test]
    fn private_staging_rotates_with_the_object_sweep() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::at(dir.path().join("cache")).unwrap();
        let input = dir.path().join("unit");
        fs::write(&input, b"output").unwrap();
        let live = store.stage(&input, &Roots::default()).unwrap();
        let path = live.temp.as_ref().unwrap();
        let bucket = fs::canonicalize(path.parent().unwrap()).unwrap();
        let name = bucket.file_name().unwrap().to_str().unwrap();
        let shard = u8::from_str_radix(name.strip_prefix("stage-").unwrap(), 16).unwrap();
        assert_eq!(bucket, staging_shard(&store.dir, shard));
        let stale = bucket.join("tmp-unit-abandoned");
        let unrelated = bucket.join("unrelated");
        for file in [&stale, &unrelated] {
            File::create(file)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH)
                .unwrap();
        }
        let sweep = InlineSweep {
            start: u32::from(shard),
            count: 1,
            grace: 0,
            legacy_pending: false,
        };
        sweep.run(&store).unwrap();
        assert!(!stale.exists());
        assert!(unrelated.exists());
        assert_eq!(fs::read(path).unwrap(), b"output");
        let path = bucket.join(path.file_name().unwrap());
        drop(live);
        assert!(!path.exists());
    }

    #[test]
    fn zero_grace_does_not_unlink_live_staging_files() {
        let dir = tempfile::tempdir().unwrap();
        let objects = dir.path().join("objects");
        fs::create_dir(&objects).unwrap();
        for prefix in ["tmp", "tmp-clone", "remote"] {
            let path = objects.join(format!("{prefix}-{}-1", std::process::id()));
            fs::write(&path, b"publishing").unwrap();
            sweep_temp_objects(dir.path(), Some(0));
            assert_eq!(fs::read(&path).unwrap(), b"publishing");
        }
    }

    #[test]
    fn inline_commit_sweeps_strays_and_legacy_v2_files_without_manual_gc() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let mut store = Store::at(cache.clone()).unwrap();
        store.clone = false;
        store.force_packed = true;
        let old_time = SystemTime::now() - Duration::from_secs(3 * 86_400);
        let set_old = |p: &Path| {
            let d = old_time.duration_since(UNIX_EPOCH).unwrap();
            let ts = libc::timespec {
                tv_sec: d.as_secs() as _,
                tv_nsec: 0,
            };
            let times = [ts, ts];
            let cp = std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
            assert_eq!(
                unsafe { libc::utimensat(libc::AT_FDCWD, cp.as_ptr(), times.as_ptr(), 0) },
                0
            );
        };

        // Plant strays: dead-PID tmp object, orphan shard 00 object, stale legacy
        // 40-hex lock, stale probe dir, and legacy SQLite v2 files.
        let stray_tmp = cache.join("objects/tmp-999999-0");
        fs::write(&stray_tmp, b"leaked staging").unwrap();
        set_old(&stray_tmp);

        let shard = cache.join("objects/00");
        fs::create_dir_all(&shard).unwrap();
        let orphan_obj = shard.join("a".repeat(62));
        fs::write(&orphan_obj, b"orphan").unwrap();
        set_old(&orphan_obj);

        let stale_lock = cache.join("locks").join("a".repeat(40));
        fs::write(&stale_lock, b"").unwrap();
        set_old(&stale_lock);

        let stale_probe = cache.join("locks/probe-999999-0");
        fs::create_dir_all(&stale_probe).unwrap();
        set_old(&stale_probe);

        let legacy_v2 = cache.join("index-v2.sqlite3");
        fs::write(&legacy_v2, b"legacy sqlite").unwrap();
        set_old(&legacy_v2);

        let legacy_store = cache.join("store");
        fs::create_dir_all(legacy_store.join("packs")).unwrap();
        let legacy_root = legacy_store.join("ROOT");
        fs::write(&legacy_root, b"JATOROOT 1\ngeneration 1\n").unwrap();
        fs::write(legacy_store.join("packs/dead.jpk"), b"legacy pack bytes").unwrap();
        set_old(&legacy_root);
        set_old(&legacy_store);

        // One ordinary commit triggers inline shard-00 + temp + legacy cleanup
        // with zero manual `jato gc` call.
        let roots = Roots::default();
        let src = dir.path().join("clean.bin");
        fs::write(&src, b"fresh object").unwrap();
        let mut staged = vec![store.stage(&src, &roots).unwrap()];
        let detail = crate::command::encode_detail(0, b"", b"");
        let mut manifest = Manifest::default();
        manifest.outputs.push(crate::manifest::Output {
            root: crate::roots::ABSOLUTE,
            path: dir.path().join("out/clean.bin"),
            digest: staged[0].digest,
            size: staged[0].size,
            mode: staged[0].mode,
            encoding: staged[0].encoding,
        });
        manifest.detail = *blake3::hash(&detail).as_bytes();
        let committed = store
            .commit("compiler", &[7u8; 32], &manifest, &detail, 5, &mut staged)
            .unwrap();
        assert!(committed.is_some());

        assert!(!stray_tmp.exists(), "dead-PID tmp object swept inline");
        assert!(!orphan_obj.exists(), "orphan shard 00 swept inline");
        assert!(!stale_lock.exists(), "legacy 40-hex lock swept inline");
        assert!(!stale_probe.exists(), "dead probe dir swept inline");
        assert!(!legacy_v2.exists(), "legacy v2 sqlite swept inline");
        assert!(
            !legacy_store.exists(),
            "legacy JATOROOT pack store swept inline"
        );

        // An unrelated `store/` directory without the `JATOROOT ` marker must never be deleted.
        let foreign_store = cache.join("store");
        fs::create_dir_all(&foreign_store).unwrap();
        fs::write(foreign_store.join("ROOT"), b"NOT_JATO\n").unwrap();
        let (freed, _) = remove_earlier_formats_checked(&cache, Some(0));
        assert_eq!(freed, 0);
        assert!(
            foreign_store.exists(),
            "foreign store dir without JATOROOT header must survive"
        );

        // Active OFD lock pool files (`*.lock`) must survive untouched.
        assert!(cache.join("locks/index-writer.lock").exists());
    }

    #[test]
    fn steady_sync_recycles_mdbx_pages_across_rapid_commits_without_gc() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let roots = Roots::default();
        let src = dir.path().join("item.bin");
        fs::write(&src, b"steady sync payload").unwrap();
        let recipe = [0x42u8; 32];

        // Perform 400 rapid commits across fresh `Store::open_at` handles
        // (simulating short-lived `rustc` wrapper processes). Each commit
        // replaces/trims variants beyond `VARIANTS = 24`, generating retired
        // pages that `commit_synced` must recycle automatically without `gc`.
        for i in 0u64..400 {
            let mut store = Store::open_at(cache.clone()).unwrap();
            store.clone = false;
            store.force_packed = true;
            let mut staged = vec![store.stage(&src, &roots).unwrap()];
            let mut manifest = Manifest::default();
            manifest.outputs.push(crate::manifest::Output {
                root: crate::roots::ABSOLUTE,
                path: dir.path().join(format!("out/item-{i}.bin")),
                digest: staged[0].digest,
                size: staged[0].size,
                mode: staged[0].mode,
                encoding: staged[0].encoding,
            });
            let detail = crate::command::encode_detail(0, format!("run-{i}").as_bytes(), b"");
            manifest.detail = *blake3::hash(&detail).as_bytes();
            assert!(
                store
                    .commit("compiler", &recipe, &manifest, &detail, 1, &mut staged)
                    .unwrap()
                    .is_some()
            );
        }

        let db_bytes = fs::metadata(cache.join("index-v3.mdbx")).unwrap().len();
        assert!(
            db_bytes < 8 * 1024 * 1024,
            "index-v3.mdbx should recycle retired pages across commits without gc (size={db_bytes})"
        );

        // Verify a cache hit + lock-free counter updates advance zero libmdbx
        // write transactions (100% read-only against index-v3.mdbx).
        let mut store = Store::open_at(cache.clone()).unwrap();
        let tx_before = store.data_version();
        store.count("hit", 1);
        store.count("saved_ms", 250);
        store.count("restored_bytes", 4096);
        store.flush();
        let tx_after = store.data_version();
        assert_eq!(
            tx_before, tx_after,
            "lock-free hit counters must not open a libmdbx write transaction"
        );
        let stats = store.stats(false).unwrap();
        assert_eq!(stats.counters.get("hit").copied(), Some(1));
        assert_eq!(stats.counters.get("saved_ms").copied(), Some(250));
        assert_eq!(stats.counters.get("restored_bytes").copied(), Some(4096));
    }

    #[test]
    fn touch_path_now_refreshes_readonly_object_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("readonly-obj");
        fs::write(&file, b"cached bytes").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();

        let old = SystemTime::now() - Duration::from_secs(3600);
        let d = old.duration_since(UNIX_EPOCH).unwrap();
        let ts = libc::timespec {
            tv_sec: d.as_secs() as _,
            tv_nsec: 0,
        };
        let cp = std::ffi::CString::new(file.as_os_str().as_bytes()).unwrap();
        assert_eq!(
            unsafe { libc::utimensat(libc::AT_FDCWD, cp.as_ptr(), [ts, ts].as_ptr(), 0) },
            0
        );
        let before = fs::metadata(&file).unwrap().modified().unwrap();
        touch_path_now(&file);
        let after = fs::metadata(&file).unwrap().modified().unwrap();
        assert!(
            after > before,
            "touch_path_now must advance mtime even on 0444 objects"
        );
    }

    #[test]
    fn in_place_workers_hash_a_cold_large_inode_once_and_check_every_link() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::at(dir.path().join("cache")).unwrap();
        let target = dir.path().join("target");
        fs::create_dir(&target).unwrap();
        let roots = Roots {
            work: None,
            target: crate::roots::Root::new(&target),
        };
        let bytes = vec![17u8; 1 << 20];
        let source = target.join("exe");
        fs::write(&source, &bytes).unwrap();
        let stamp = fs::metadata(&source).unwrap();
        let mut outputs = Vec::new();
        let digest = *blake3::hash(&bytes).as_bytes();
        for n in 0..128 {
            let path = PathBuf::from(format!("bin{n}"));
            fs::hard_link(&source, target.join(&path)).unwrap();
            outputs.push(crate::manifest::Output {
                root: crate::roots::TARGET,
                path,
                digest,
                size: stamp.len(),
                mode: stamp.permissions().mode(),
                encoding: crate::manifest::Encoding::Raw,
            });
        }
        crate::stamps::wait_for_stable_stamp(&source);
        let mut leave = [false; 128];
        assert_eq!(
            store.holds_all_parallel(&outputs, &leave, &roots),
            (None, stamp.len())
        );
        outputs[127].digest[0] ^= 1;
        assert_eq!(
            store.holds_all_parallel(&outputs, &leave, &roots).0,
            Some(super::OutputMismatch {
                index: Some(127),
                change: "contents"
            })
        );
        leave[127] = true;
        assert!(
            store
                .holds_all_parallel(&outputs, &leave, &roots)
                .0
                .is_none()
        );
        outputs[1].mode ^= 0o100;
        assert_eq!(
            store.holds_all_parallel(&outputs, &leave, &roots).0,
            Some(super::OutputMismatch {
                index: Some(1),
                change: "permissions"
            })
        );
        outputs[1].mode ^= 0o100;
        fs::remove_file(target.join(&outputs[100].path)).unwrap();
        assert_eq!(
            store.holds_all_parallel(&outputs, &leave, &roots).0,
            Some(super::OutputMismatch {
                index: Some(100),
                change: "missing"
            })
        );
    }

    #[test]
    fn raw_and_placed_digests_stay_distinct_through_staging_and_restore() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::at(dir.path().join("cache")).unwrap();
        let shared = Arc::new(SharedStamps::new());
        store.set_shared_stamps(shared.clone());
        let work = dir.path().join("work");
        let target = dir.path().join("target");
        fs::create_dir(&work).unwrap();
        fs::create_dir(&target).unwrap();
        let roots = Roots {
            work: crate::roots::Root::new(&work),
            target: crate::roots::Root::new(&target),
        };
        let other = Roots {
            work: None,
            target: crate::roots::Root::new(&target),
        };
        let path = target.join("generated");
        let text = format!("{}/probe", work.display());
        fs::write(&path, &text).unwrap();
        let stamp = Stamp::of(&fs::metadata(&path).unwrap());
        let raw = *blake3::hash(text.as_bytes()).as_bytes();
        let marked = roots.mark(text.as_bytes());
        let placed = blake3::derive_key("jato placed text v1", &marked);
        assert_ne!(raw, placed);
        let staged = store.stage(&path, &roots).unwrap();
        assert_eq!(staged.digest, *blake3::hash(&marked).as_bytes());
        assert_eq!(store.digest_known(&path, stamp).unwrap(), raw);
        assert_eq!(store.digest_placed(&path, stamp, &roots).unwrap(), placed);
        for (in_target, build, want) in [
            (true, &other, raw),
            (false, &roots, raw),
            (true, &roots, placed),
        ] {
            let (got, _, _) = digest_for_check(
                &path,
                stamp,
                in_target,
                build,
                store.stamps(),
                Some(&shared),
            )
            .unwrap();
            assert_eq!(got, want);
        }

        // A restore to a new inode expands the marks. Start with no
        // process-local hints, then verify the raw and marked views.
        let dest = target.join("restored");
        fs::copy(&path, &dest).unwrap();
        let restored = Stamp::of(&fs::metadata(&dest).unwrap());
        let output = crate::manifest::Output {
            root: crate::roots::TARGET,
            path: "restored".into(),
            digest: staged.digest,
            size: staged.size,
            mode: staged.mode,
            encoding: staged.encoding,
        };
        store.remember_output(restored, &output);
        let (got, _, _) =
            digest_for_check(&dest, restored, false, &roots, store.stamps(), None).unwrap();
        assert_eq!(got, raw);
        assert_eq!(
            store.digest_placed(&dest, restored, &roots).unwrap(),
            placed
        );
        assert_eq!(store.digest_placed(&dest, restored, &other).unwrap(), raw);
        assert!(store.holds(&output, &dest, &roots));
        fs::write(&dest, &marked).unwrap();
        assert!(!store.holds(&output, &dest, &roots));
        assert!(
            store
                .holds_all_parallel(&[output], &[false], &roots)
                .0
                .is_some()
        );
    }

    fn linked_file_with_restored_mtime(dir: &Path) -> (PathBuf, File, Stamp, Digest) {
        let path = dir.join("product.o");
        fs::write(&path, b"old").unwrap();
        let file = File::open(&path).unwrap();
        let meta = file.metadata().unwrap();
        let before = Stamp::of(&meta);
        // Make sure the change of ctime is visible on coarse filesystems.
        std::thread::sleep(Duration::from_millis(60));
        let alias = dir.join("new-name.o");
        fs::hard_link(&path, &alias).unwrap();
        fs::write(&alias, b"new").unwrap();
        file.set_modified(meta.modified().unwrap()).unwrap();
        let after = Stamp::of(&file.metadata().unwrap());
        assert!(before.same_contents(&after));
        assert_ne!(before, after);
        (path, file, before, *blake3::hash(b"old").as_bytes())
    }

    #[test]
    fn hardlink_adoption_rejects_a_rewrite_with_restored_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let (path, file, before, old) = linked_file_with_restored_mtime(dir.path());
        let after = Stamp::of(&file.metadata().unwrap());
        let mut store = Store::at(dir.path().join("cache")).unwrap();
        let original = dir.path().join("unchanged");
        fs::write(&original, b"old").unwrap();
        let staged = store.stage(&original, &Roots::default()).unwrap();
        let detail = crate::command::encode_detail(0, &[], &[]);
        let record = Manifest {
            saved: vec![crate::manifest::Output {
                root: crate::roots::TARGET,
                path: "product.o".into(),
                digest: staged.digest,
                size: staged.size,
                mode: staged.mode,
                encoding: staged.encoding,
            }],
            detail: *blake3::hash(&detail).as_bytes(),
            ..Default::default()
        };
        store.remember(before, old);
        assert_eq!(store.indexed_stamps([&before].into_iter()), [None]);
        store
            .commit("state", &[9; 32], &record, &detail, 0, &mut [staged])
            .unwrap()
            .unwrap();
        for shared in [false, true] {
            if shared {
                store.set_shared_stamps(Arc::new(SharedStamps::new()));
                store.remember(before, old);
            }
            let mut stamps = [before; 258];
            stamps[256] = after;
            let digests = store.indexed_stamps(stamps.iter());
            assert_eq!(digests[255..], [Some(old), None, Some(old)]);
        }
        assert_eq!(
            store.digest_known(&path, after).unwrap(),
            *blake3::hash(b"new").as_bytes()
        );
    }

    #[test]
    fn hardlink_during_staging_must_preserve_the_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let (path, mut file, before, old) = linked_file_with_restored_mtime(dir.path());
        let mut buf = Vec::new();
        assert!(verify_unchanged(&mut file, &path, before, &old, &mut buf).is_err());
        let before = Stamp::of(&file.metadata().unwrap());
        fs::hard_link(&path, dir.path().join("uplift")).unwrap();
        let new = *blake3::hash(b"new").as_bytes();
        assert_eq!(
            verify_unchanged(&mut file, &path, before, &new, &mut buf).unwrap(),
            Stamp::of(&file.metadata().unwrap())
        );
    }

    #[test]
    fn verified_marked_outputs_are_reused_only_with_the_same_stamp_roots_and_encoding() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let roots = Roots {
            work: crate::roots::Root::new(dir.path()),
            target: None,
        };
        let mut store = Store::at(dir.path().join("cache")).unwrap();
        let text = format!("{}/test", dir.path().display());
        fs::write(&path, &text).unwrap();
        let staged = store.stage(&path, &roots).unwrap();
        let mut out = crate::manifest::Output {
            root: crate::roots::WORK,
            path: "file".into(),
            digest: staged.digest,
            size: staged.size,
            mode: staged.mode,
            encoding: staged.encoding,
        };
        assert_eq!(out.encoding, Encoding::Text);
        crate::stamps::wait_for_stable_stamp(&path);
        let before = Stamp::of(&fs::metadata(&path).unwrap());
        let check = |out: &crate::manifest::Output, roots: &Roots, stamps: &StampCache| {
            let (result, bytes) = holds_readonly(out, &path, None, roots, stamps, None);
            (result.is_ok(), bytes)
        };
        assert_eq!(check(&out, &roots, store.stamps()), (true, before.size));
        assert!(store.holds(&out, &path, &roots));
        assert_eq!(check(&out, &roots, store.stamps()), (true, 0));
        assert!(!store.holds(&out, &path, &Roots::default()));
        out.encoding = Encoding::CargoDep;
        assert!(!check(&out, &roots, store.stamps()).0);
        out.encoding = Encoding::Text;
        out.digest[0] ^= 1;
        assert!(!store.holds(&out, &path, &roots));
        out.digest[0] ^= 1;
        let edited = text.replace("/test", "/edit");
        fs::write(&path, &edited).unwrap();
        crate::stamps::wait_for_stable_stamp(&path);
        let compare = |output: &crate::manifest::Output| {
            holds_readonly(output, &path, None, &roots, store.stamps(), None)
        };
        assert_eq!(compare(&out), (Err("marked_contents"), edited.len() as u64));
        assert_eq!(compare(&out), (Err("marked_contents"), 0));
        let mut next = out.clone();
        next.digest = *blake3::hash(&roots.mark(edited.as_bytes())).as_bytes();
        assert_eq!(compare(&next), (Ok(()), 0));
        next.encoding = Encoding::CargoDep;
        assert_eq!(compare(&next).0, Err("marked_format"));
        assert!(!store.holds(&out, &path, &roots));
        assert!(!check(&out, &roots, store.stamps()).0);
    }

    #[test]
    fn cargo_dep_placement_is_specific_to_the_name_of_a_hardlink() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::at(dir.path().join("cache")).unwrap();
        let roots = Roots {
            work: crate::roots::Root::new(dir.path()),
            target: None,
        };
        let name = dir.path().join("source");
        let data = name.as_os_str().as_bytes();
        let mut dep = b"\x01\0\0\0\0".to_vec();
        dep.extend_from_slice(&(data.len() as u32).to_le_bytes());
        dep.extend_from_slice(data);
        dep.extend_from_slice(&0u32.to_le_bytes());
        let plain = dir.path().join("ordinary");
        let fingerprint = dir.path().join("dep-lib");
        fs::write(&plain, &dep).unwrap();
        fs::hard_link(&plain, &fingerprint).unwrap();
        let stamp = Stamp::of(&fs::metadata(&plain).unwrap());
        let raw = *blake3::hash(&dep).as_bytes();
        let marked = crate::roots::mark_cargo_dep(&dep, &roots).unwrap();
        let placed = blake3::derive_key("jato placed Cargo dep v1", &marked);
        assert_ne!(placed, raw);
        assert_eq!(store.digest_placed(&plain, stamp, &roots).unwrap(), raw);
        let (got, _, _) =
            digest_for_check(&fingerprint, stamp, true, &roots, store.stamps(), None).unwrap();
        assert_eq!(got, placed);
        assert_eq!(store.digest_placed(&plain, stamp, &roots).unwrap(), raw);
        assert_eq!(store.digest_known(&fingerprint, stamp).unwrap(), raw);
        // An apparent fingerprint with a literal mark is binary data.
        let mut invalid = dep[..5].to_vec();
        let mut value = data.to_vec();
        value.extend_from_slice(b"/\0jato:work\0");
        invalid.extend_from_slice(&(value.len() as u32).to_le_bytes());
        invalid.extend_from_slice(&value);
        invalid.extend_from_slice(&0u32.to_le_bytes());
        assert!(crate::roots::mark_cargo_dep(&invalid, &roots).is_none());
    }

    #[test]
    fn rlib_by_raw_key_reuses_rlib_digest_across_restored_files() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let mut store = Store::at(cache).unwrap();
        let target = dir.path().join("target");
        let work = dir.path().join("work");
        fs::create_dir_all(target.join("debug/deps")).unwrap();
        fs::create_dir_all(&work).unwrap();
        let roots = Roots {
            work: crate::roots::Root::new(&work),
            target: crate::roots::Root::new(&target),
        };

        // Construct a minimal valid Unix ar archive that `scan::digest_rlib`
        // recognizes as an `.rlib` (with `lib.rmeta`).
        let mut ar = b"!<arch>\n".to_vec();
        let member = b"fake-rmeta-payload";
        let header = format!(
            "{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
            "lib.rmeta",
            0,
            0,
            0,
            100644,
            member.len()
        );
        assert_eq!(header.len(), 60);
        ar.extend_from_slice(header.as_bytes());
        ar.extend_from_slice(member);
        if member.len() % 2 == 1 {
            ar.push(b'\n');
        }
        let rlib1 = target.join("debug/deps/libdemo-1111.rlib");
        let rlib2 = target.join("debug/deps/libdemo-2222.rlib");
        fs::write(&rlib1, &ar).unwrap();
        fs::write(&rlib2, &ar).unwrap();

        let raw_digest = *blake3::hash(&ar).as_bytes();
        let s1 = Stamp::of(&fs::metadata(&rlib1).unwrap());
        let s2 = Stamp::of(&fs::metadata(&rlib2).unwrap());
        crate::stamps::wait_for_stable_stamp(&rlib1);
        crate::stamps::wait_for_stable_stamp(&rlib2);
        // Pretend both files were staged/restored with their raw digest known.
        store.remember(s1, raw_digest);
        store.remember(s2, raw_digest);

        // First lookup hashes `rlib1` and populates `rlib_by_raw_key`.
        let d1 = store.digest_placed(&rlib1, s1, &roots).unwrap();
        // Second lookup on a different inode (`rlib2`) with the same raw digest
        // hits `rlib_by_raw_key` with 0 hashed bytes.
        let (d2, _, hashed) =
            digest_for_check(&rlib2, s2, true, &roots, store.stamps(), None).unwrap();
        assert_eq!(d1, d2);
        assert_eq!(
            hashed, 0,
            "second worktree rlib must hit rlib_by_raw_key with 0 disk I/O"
        );
    }

    #[test]
    fn large_entries_group_object_keys_without_changing_the_manifest() {
        let mut record = Manifest::default();
        for i in (0..1536_u32).rev() {
            let mut digest = [0; 32];
            digest[..4].copy_from_slice(&i.to_be_bytes());
            let file = crate::manifest::Output {
                root: crate::roots::TARGET,
                path: i.to_string().into(),
                digest,
                size: 12,
                mode: 0o644,
                encoding: crate::manifest::Encoding::Raw,
            };
            if i % 2 == 0 {
                record.outputs.push(file.clone());
            }
            if i % 3 == 0 || i % 2 != 0 {
                record.saved.push(file);
            }
        }
        let (seen, list) = entry_outputs(&record, "saved state");
        let (keys, tag) = list.as_chunks::<32>();
        assert_eq!(tag, [crate::stamps::producer_code("saved state")]);
        assert_eq!(keys.len(), 1536);
        assert_eq!(seen.len(), keys.len());
        assert!(keys.windows(2).all(|w| w[0] < w[1]));
        assert!(keys.iter().all(|key| seen.contains(key)));
        assert_eq!(record.outputs[0].path, Path::new("1534"));
        assert_eq!(record.saved[0].path, Path::new("1535"));
    }

    #[test]
    fn many_state_links_roll_back_and_retry_before_private_names_go() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::at(dir.path().join("cache")).unwrap();
        let files: Vec<_> = (0..81)
            .map(|n| {
                let path = dir.path().join(format!("{n}.o"));
                // Two private names for the first digest.
                fs::write(&path, [n % 80; 256]).unwrap();
                path
            })
            .collect();
        let paths: Vec<_> = files.iter().map(PathBuf::as_path).collect();
        let mut staged: Vec<_> = store
            .restage_many(&paths, &Roots::default())
            .into_iter()
            .map(Result::unwrap)
            .collect();
        let names: Vec<_> = staged
            .iter()
            .map(|file| {
                let temp = file.temp.clone().unwrap();
                let path = object_path(&store.dir, &file.digest, file.packed);
                let bytes = fs::read(&temp).unwrap();
                (temp, path, bytes)
            })
            .collect();
        let detail = crate::command::encode_detail(0, &[], &[]);
        let record = Manifest {
            saved_at: 1,
            saved: staged
                .iter()
                .zip(files)
                .map(|(file, path)| crate::manifest::Output {
                    root: crate::roots::ABSOLUTE,
                    path,
                    digest: file.digest,
                    size: file.size,
                    mode: file.mode,
                    encoding: file.encoding,
                })
                .collect(),
            detail: *blake3::hash(&detail).as_bytes(),
            ..Default::default()
        };
        let mut publish = |batch: &mut [Staged]| {
            store
                .commit_with_missing(
                    "saved state",
                    &[7; 32],
                    &record,
                    &detail,
                    0,
                    batch,
                    RecordIndex::State {
                        replace: &[],
                        origin: None,
                    },
                )
                .unwrap()
        };
        // A dependency evicted before publication leaves no new object
        // names. Every temporary copy remains available for a retry.
        let missing = staged[79].digest;
        assert!(matches!(publish(&mut staged[..79]), CommitOutcome::Missing(d) if d == [missing]));
        for (temp, path, _) in &names {
            assert!(temp.is_file());
            assert!(!path.exists());
        }
        assert!(matches!(publish(&mut staged), CommitOutcome::Stored(_)));
        assert_eq!(Staged::discard_temps(&mut staged), names.len());
        assert_eq!(Staged::discard_temps(&mut staged), 0);
        assert!(staged.iter().all(|file| !file.has_temp()));
        for (temp, path, bytes) in names {
            assert!(!temp.exists());
            assert_eq!(fs::read(path).unwrap(), bytes);
        }
    }

    #[test]
    fn renewing_state_reclaims_old_bytes_before_capacity_eviction() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::at(dir.path().join("cache")).unwrap();
        store.env_limit = Some(32 * 1024);
        let src = dir.path().join("work");
        let detail = crate::command::encode_detail(0, &[42; 12 * 1024], &[]);
        // The unrelated entry is oldest. Two lots of state and this entry
        // exceed the budget, but replacing the old lot fits comfortably.
        let unrelated = Manifest {
            detail: *blake3::hash(&detail).as_bytes(),
            ..Manifest::default()
        };
        let keep = store
            .commit("compiler", &[4; 32], &unrelated, &detail, 1, &mut [])
            .unwrap()
            .unwrap();
        let recipe = [5; 32];
        let mut previous = None;
        // The fourth session keeps exactly the third one's bytes.
        for version in 1u8..=4 {
            fs::write(&src, [version.min(3); 42]).unwrap();
            let file = store.stage(&src, &Roots::default()).unwrap();
            let path = object_path(&store.dir, &file.digest, file.packed);
            let manifest = Manifest {
                saved_at: u64::from(version),
                saved: vec![crate::manifest::Output {
                    root: crate::roots::ABSOLUTE,
                    path: src.clone(),
                    digest: file.digest,
                    size: file.size,
                    mode: file.mode,
                    encoding: file.encoding,
                }],
                detail: unrelated.detail,
                ..Manifest::default()
            };
            let mut earlier = store.candidates(&recipe).unwrap();
            // A malformed candidate list must never retire a different recipe.
            earlier.extend(store.candidates(&[4; 32]).unwrap());
            let secondary = RecordIndex::State {
                replace: &earlier,
                origin: None,
            };
            let CommitOutcome::Stored(key) = store
                .commit_with_missing(
                    "saved state",
                    &recipe,
                    &manifest,
                    &detail,
                    0,
                    &mut [file],
                    secondary,
                )
                .unwrap()
            else {
                panic!("saved state must fit")
            };
            assert!(store.entry_still_present(&keep));
            assert!(store.entry_still_present(&key));
            assert!(path.exists());
            if let Some((old, old_path)) = previous.replace((key, path)) {
                assert!(!store.entry_still_present(&old));
                assert_eq!(old_path.exists(), version == 4);
            }
        }
        assert_eq!(store.stats(false).unwrap().counters["index_transferred"], 1);
        let (key, path) = previous.unwrap();
        store.retire(&key);
        assert!(!path.exists());
        assert!(store.entry_still_present(&keep));
    }

    #[test]
    fn small_capacity_trims_keep_the_regular_sync_schedule() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::at(dir.path().join("cache")).unwrap();
        store.env_limit = Some(32 * 1024);
        let detail = crate::command::encode_detail(0, &[42; 4096], &[]);
        let manifest = Manifest {
            detail: *blake3::hash(&detail).as_bytes(),
            ..Manifest::default()
        };
        let mut keys = Vec::new();
        for n in 0..24 {
            let recipe = [n; 32];
            let key = store
                .commit("compiler", &recipe, &manifest, &detail, 1, &mut [])
                .unwrap()
                .unwrap();
            keys.push(key);
        }
        assert!(store.entry(&keys[0]).unwrap().is_none());
        assert!(store.entry(keys.last().unwrap()).unwrap().is_some());
        let forced = || {
            store
                .stamps
                .read_counters()
                .into_iter()
                .find_map(|(name, count)| (name == "index_forced_syncs").then_some(count))
                .unwrap_or(0)
        };
        assert_eq!(forced(), 0, "small trims should not each force a sync");
    }

    #[test]
    fn capacity_trimming_shares_the_cushion_across_publishers() {
        capacity_trimming_shares_the_cushion(false);
    }

    /// Scored records come a few to a sample. A publication takes as many
    /// samples as its share of the cushion needs.
    #[test]
    fn scored_capacity_trimming_shares_the_cushion_across_publishers() {
        capacity_trimming_shares_the_cushion(true);
    }

    fn capacity_trimming_shares_the_cushion(scored: bool) {
        crate::retain::OFF.with(|off| off.set(!scored));
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("cache");
        let store = Store::at(cache.clone()).unwrap();
        let tables = &store.tables;
        const N: u64 = 2049;
        const COST: u64 = ENTRY_OVERHEAD + 8;
        let key = |n: u64| *blake3::hash(&n.to_le_bytes()).as_bytes();
        let mut seed = WriteGuard::begin(&store.env, &cache, "test").unwrap();
        for n in 0..N {
            let digest = key(n);
            // Only the two entries on the cutoff need actual object files.
            // Give every other entry the same cost in inline detail bytes.
            let tx = &mut seed.tx;
            if !matches!(n, 205 | 206) {
                index::insert_entry(
                    tx,
                    tables,
                    &digest,
                    &digest,
                    n as i64,
                    1,
                    &[],
                    &n.to_le_bytes(),
                )
                .unwrap();
                continue;
            }
            let path = object_path(&cache, &digest, false);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, n.to_le_bytes()).unwrap();
            let id =
                index::insert_entry(tx, tables, &digest, &digest, n as i64, 1, &[], &[]).unwrap();
            let mut objects = index::NewObjects::default();
            objects.insert(tx, tables, &digest, 8, 8, false).unwrap();
            let links = objects
                .link_entry_outputs(tx, tables, id, &digest)
                .unwrap()
                .unwrap();
            assert_eq!(links.stored, 8);
            let empty = links
                .trim_recipe_variants(tx, tables, &cache, &digest, 1, None)
                .unwrap();
            assert_eq!(empty.entries, 0);
        }
        index::add_counter(&mut seed.tx, tables, b"bytes", (N * COST) as i64).unwrap();
        seed.commit_and_sync_now(&store.env, &store.stamps).unwrap();

        let trim = |limit: u64| {
            let peer = Store::at(cache.clone()).unwrap();
            let mut wg = WriteGuard::begin(&peer.env, &cache, "test-trim").unwrap();
            let n = evict_with_headroom(
                &mut wg,
                tables,
                &cache,
                limit,
                limit - limit / 10,
                true,
                now(),
            )
            .unwrap();
            assert_eq!(
                n.pending,
                index::usage_rw(&wg.tx, tables).unwrap() > limit - limit / 10 && n.entries != 0
            );
            let result = (n.entries, n.force_sync);
            wg.record_removals(Default::default(), n);
            assert!(index::usage_rw(&wg.tx, tables).unwrap() <= limit);
            wg.commit_synced(&peer.env, &peer.stamps).unwrap();
            result
        };
        let limit = 2048 * COST;
        assert_eq!(trim(limit), (64, false));
        assert_eq!(trim(limit), (64, false));
        assert_eq!(trim(limit), (64, false));
        assert_eq!(trim(limit), (14, true));
        assert_eq!(trim(limit), (0, false));
        // The window takes the oldest. Among records worth the same, a
        // sample takes the oldest it happened on.
        assert!(scored || !object_path(&cache, &key(205), false).exists());
        assert!(scored || object_path(&cache, &key(206), false).exists());
        // The hard ceiling is met, but the trim to 90% is still pending.
        assert_eq!(trim(1600 * COST), (243, false));
        assert_eq!(
            trim(limit),
            (0, false),
            "a larger budget must cancel the old trim"
        );
    }

    #[test]
    fn build_location_stamps_are_optional_and_separate_from_archive_stamps() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::at(tmp.path().join("cache")).unwrap();
        let here = Roots {
            work: crate::roots::Root::new(Path::new("/here")),
            target: crate::roots::Root::new(Path::new("/here/target")),
        };
        let mut record = Manifest::default();
        let key = [42; 32];
        let archive = crate::stamps::rlib_by_raw_key(&key);
        store.stamps.put(&archive, [1; 32]);
        assert!(!store.built_elsewhere(&key, &here));
        assert_eq!(store.pin_matches(&key, &here), None);
        record.pins.push((crate::roots::WORK, "/there".into()));
        store.remember_build_location(&key, &record);
        assert!(!store.built_elsewhere(&key, &here));

        record.own.push(0);
        store.remember_build_location(&key, &record);
        assert_eq!(store.pin_matches(&key, &here), Some(false));
        let there = Roots {
            work: crate::roots::Root::new(Path::new("/there")),
            target: None,
        };
        assert_eq!(store.pin_matches(&key, &there), Some(true));
        assert!(store.built_elsewhere(&key, &here));
        assert!(!store.built_elsewhere(&key, &Roots::default()));
        assert!(!store.built_elsewhere(&[41; 32], &here));
        assert_eq!(store.stamps.get(&archive), Some([1; 32]));

        let local = [43; 32];
        record.pins[0] = (crate::roots::TARGET, "/here/target".into());
        store.remember_build_location(&local, &record);
        assert!(!store.built_elsewhere(&local, &here));
        // Even a stale hint that appears to match cannot establish a hit.
        record.pins[0] = (crate::roots::TARGET, "/there/target".into());
        assert!(record.placed(&here).is_err());
    }

    #[test]
    fn checkout_specific_builds_share_the_cost_of_existing_objects() {
        let limit = 8 << 30;
        let linked = 1 << 30;
        let charged = 5 << 20;
        let mut record = Manifest::default();
        record
            .pins
            .push((crate::roots::WORK, PathBuf::from("/work")));
        // A compiler result keeps its normal limit.
        assert_eq!(variants_for_record(&record, linked, charged, limit, 1.0), 2);
        record.inputs.push(crate::manifest::Input {
            root: crate::roots::WORK,
            path: PathBuf::from("missing"),
            link: None,
            state: crate::manifest::State::Absent,
        });
        record.own.push(0);
        assert_eq!(variants_for_record(&record, linked, linked, limit, 1.0), 2);
        assert_eq!(
            variants_for_record(&record, linked, 20 << 20, limit, 1.0),
            4
        );
        assert_eq!(
            variants_for_record(&record, linked, charged, limit, 1.0),
            16
        );
        assert_eq!(
            variants_for_record(&record, linked, 8 << 20, limit, 1.0),
            10
        );
        assert_eq!(
            variants_for_record(&record, charged, charged, limit, 1.0),
            24
        );
        record.pins.clear();
        assert_eq!(variants_for_record(&record, linked, charged, limit, 1.0), 2);
    }

    #[test]
    fn churn_keeps_legacy_entries_and_aborted_evictions_separate() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::at(dir.path().join("cache"))?;
        let mut seed = WriteGuard::begin(&store.env, &store.dir, "seed")?;
        let tx = &mut seed.tx;
        let tables = &store.tables;
        let digest = [7; 32];
        for (i, producer) in [None, Some("saved state"), Some("test run")]
            .into_iter()
            .enumerate()
        {
            let key = [i as u8; 32];
            let id = index::insert_entry(tx, tables, &key, &key, i as i64, 1, &[], &[])?;
            let mut new = index::NewObjects::default();
            if i == 0 {
                new.insert(tx, tables, &digest, 8, 8, false)?;
            }
            let mut encoded = digest.to_vec();
            if let Some(kind) = producer {
                encoded.push(crate::stamps::producer_code(kind));
            }
            let links = new.link_entry_outputs(tx, tables, id, &encoded)?.unwrap();
            assert_eq!(links.stored, 8);
            let trimmed = links.trim_recipe_variants(tx, tables, &store.dir, &key, 1, None)?;
            assert_eq!(trimmed.entries, 0);
        }
        index::add_counter(tx, tables, b"bytes", (3 * ENTRY_OVERHEAD + 8) as i64)?;
        seed.commit_synced(&store.env, &store.stamps)?;
        let evict = || -> Result<_> {
            let mut wg = WriteGuard::begin(&store.env, &store.dir, "test")?;
            let trim = index::evict_entries(&mut wg.tx, tables, &store.dir, 0, 0, 10, false)?;
            wg.record_removals(Default::default(), trim);
            Ok(wg)
        };
        drop(evict()?);
        // Rollback of a grouped replacement must not report retirements.
        let replace = || -> Result<_> {
            let mut wg = WriteGuard::begin(&store.env, &store.dir, "publish")?;
            for i in 0..3 {
                let old = index::Removals::retire(&mut wg.tx, tables, &store.dir, &[i; 32])?;
                assert_eq!(old.entries, 1);
                wg.record_removals(old, Default::default());
            }
            Ok(wg)
        };
        drop(replace()?);
        assert!(
            store
                .stamps
                .churn()
                .values()
                .all(|c| c.evicted == 0 && c.superseded == 0 && c.retired == 0)
        );
        evict()?.commit_synced(&store.env, &store.stamps)?;
        let kinds = store.stamps.churn();
        for (name, charged) in [
            ("unknown", ENTRY_OVERHEAD),
            ("saved state", ENTRY_OVERHEAD),
            ("test run", ENTRY_OVERHEAD + 8),
        ] {
            assert_eq!(kinds[name].evicted, 1);
            assert_eq!(kinds[name].evicted_bytes, charged);
            assert_eq!(kinds[name].superseded_bytes, 0);
            assert_eq!(kinds[name].retired_bytes, 0);
        }
        Ok(())
    }

    #[test]
    fn cost_density_eviction_variants_and_concurrent_eviction_not_damaged() {
        // Small cache (10 GiB): preserves the conservative per-size floors.
        let small_cache = 10u64 << 30;
        assert_eq!(variants_for_bytes(1 << 20, small_cache), 24);
        assert_eq!(variants_for_bytes(32 << 20, small_cache), 12);
        assert_eq!(variants_for_bytes(128 << 20, small_cache), 6);
        assert_eq!(variants_for_bytes(512 << 20, small_cache), 3);
        assert_eq!(variants_for_bytes(1 << 30, small_cache), 2);
        // Large shared build-server cache (768 GiB, ~7.68 GiB per-recipe budget):
        // keeps up to 24 variants of ~250 MiB crates and scales heavier crates cleanly.
        let large_cache = 768u64 << 30;
        assert_eq!(variants_for_bytes(250 << 20, large_cache), 24);
        assert_eq!(variants_for_bytes(550 << 20, large_cache), 14);
        assert_eq!(variants_for_bytes(1 << 30, large_cache), 7);
        assert_eq!(variants_for_bytes(2 << 30, large_cache), 3);

        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::at(dir.path().join("cache")).unwrap();
        let target = dir.path().join("target");
        let work = dir.path().join("work");
        fs::create_dir_all(&target).unwrap();
        fs::create_dir_all(&work).unwrap();
        let roots = Roots {
            work: crate::roots::Root::new(&work),
            target: crate::roots::Root::new(&target),
        };

        // Create one compact expensive entry (1 MiB, 8000 ms => 8000 ms/MiB)
        // and one large cheap entry (4 MiB, 1000 ms => 250 ms/MiB) using
        // incompressible BLAKE3 XOF bytes so both CoW and zstd-packed stores
        // charge the full ~1 MiB and ~4 MiB footprints.
        let small_path = target.join("small.rmeta");
        let big_path = target.join("big.bin");
        let mut small_data = vec![0u8; 1 << 20];
        blake3::Hasher::new()
            .update(b"jato-small-incompressible")
            .finalize_xof()
            .fill(&mut small_data);
        let mut big_data = vec![0u8; 4 << 20];
        blake3::Hasher::new()
            .update(b"jato-big-incompressible")
            .finalize_xof()
            .fill(&mut big_data);
        fs::write(&small_path, &small_data).unwrap();
        fs::write(&big_path, &big_data).unwrap();

        let mut small_staged = vec![store.stage(&small_path, &roots).unwrap()];
        let mut big_staged = vec![store.stage(&big_path, &roots).unwrap()];

        let small_recipe = *blake3::hash(b"small-recipe").as_bytes();
        let big_recipe = *blake3::hash(b"big-recipe").as_bytes();

        let make_manifest = |name: &str, st: &Staged| Manifest {
            outputs: vec![crate::manifest::Output {
                root: crate::roots::TARGET,
                path: PathBuf::from(name),
                digest: st.digest,
                size: st.size,
                mode: st.mode,
                encoding: Encoding::Raw,
            }],
            ..Default::default()
        };

        let small_manifest = make_manifest("small.rmeta", &small_staged[0]);
        let big_manifest = make_manifest("big.bin", &big_staged[0]);

        let small_key = store
            .commit(
                "Rust compiler",
                &small_recipe,
                &small_manifest,
                b"ok",
                8000,
                &mut small_staged,
            )
            .unwrap()
            .unwrap();
        let big_key = store
            .commit(
                "native tool",
                &big_recipe,
                &big_manifest,
                b"ok",
                1000,
                &mut big_staged,
            )
            .unwrap()
            .unwrap();

        // Age both entries past the 60 s fresh cutoff so cost-density decides.
        let old_ts = now() - 600_000_000;
        {
            let mut wg = WriteGuard::begin(&store.env, &store.dir, "test").unwrap();
            index::touch_entry(&mut wg.tx, &store.tables, &small_key, old_ts).unwrap();
            index::touch_entry(&mut wg.tx, &store.tables, &big_key, old_ts + 1).unwrap();
            let evicted = index::evict_entries(
                &mut wg.tx,
                &store.tables,
                &store.dir,
                2 << 20,
                2 << 20,
                now(),
                false,
            )
            .unwrap();
            assert!(evicted.entries >= 1);
            wg.record_removals(Default::default(), evicted);
            wg.commit_and_sync_now(&store.env, &store.stamps).unwrap();
        }
        assert!(
            store.entry_still_present(&small_key),
            "compact high-density entry must survive eviction ahead of large low-density blob"
        );
        assert!(
            !store.entry_still_present(&big_key),
            "large low-density blob must be evicted first"
        );

        // Restoring an entry that was concurrently evicted must NOT set `damaged`.
        let ghost = Candidate {
            key: big_key,
            used: old_ts,
            id: 0,
        };
        let mut ghost_manifest = Manifest {
            outputs: vec![crate::manifest::Output {
                root: crate::roots::TARGET,
                path: PathBuf::from("big.bin"),
                digest: *blake3::hash(&big_data).as_bytes(),
                size: big_data.len() as u64,
                mode: 0o644,
                encoding: Encoding::Raw,
            }],
            ..Default::default()
        };
        let mut damaged = false;
        let res = store
            .restore(
                &ghost,
                &mut ghost_manifest,
                &roots,
                Placing {
                    build_tail: None,
                    tree: false,
                    leave: None,
                    time: None,
                },
                &mut damaged,
            )
            .unwrap();
        assert!(res.is_none());
        assert!(
            !damaged,
            "concurrently evicted entry must not be counted as damaged"
        );

        // Recomputing the exact capacity-evicted unit entry within 1h increments
        // `evicted_reasked_1h` once (and consumes the tombstone so a second commit
        // without another eviction does not double-count).
        let mut big_staged2 = vec![store.stage(&big_path, &roots).unwrap()];
        let big_manifest2 = make_manifest("big.bin", &big_staged2[0]);
        store
            .commit(
                "native tool",
                &big_recipe,
                &big_manifest2,
                b"ok",
                1000,
                &mut big_staged2,
            )
            .unwrap()
            .unwrap();
        let stats1 = store.stats(false).unwrap();
        let tools = &stats1.churn["native tool"];
        assert_eq!(
            (tools.evicted, tools.published, tools.reasked_1h),
            (1, 2, 1)
        );
        assert_eq!(tools.evicted_bytes, stats1.counters["evicted_bytes"]);
        assert_eq!(stats1.churn["Rust compiler"].evicted, 0);
        assert_eq!(stats1.churn["Rust compiler"].published, 1);
        assert_eq!(stats1.counters.get("evicted_reasked_1h").copied(), Some(1));
        assert_eq!(
            stats1.counters.get("build_evicted_reasked_1h").copied(),
            Some(0)
        );

        // Re-committing without a fresh eviction must not double-count.
        let mut big_staged3 = vec![store.stage(&big_path, &roots).unwrap()];
        store
            .commit(
                "native tool",
                &big_recipe,
                &big_manifest2,
                b"ok",
                1000,
                &mut big_staged3,
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            store
                .stats(false)
                .unwrap()
                .counters
                .get("evicted_reasked_1h")
                .copied(),
            Some(1)
        );

        assert_eq!(
            store.stats(false).unwrap().churn["native tool"].published,
            2
        );

        // Capacity-evicting a whole-build manifest and re-committing within 1h
        // increments `build_evicted_reasked_1h`; an eviction older than 1h does not.
        let build_recipe = *blake3::hash(b"build-reask-recipe").as_bytes();
        let mut b_staged = vec![store.stage(&small_path, &roots).unwrap()];
        let mut build_manifest = make_manifest("small.rmeta", &b_staged[0]);
        build_manifest.own.push(0);
        let build_key = store
            .commit(
                "whole build",
                &build_recipe,
                &build_manifest,
                b"ok",
                2000,
                &mut b_staged,
            )
            .unwrap()
            .unwrap();
        // Evict `build_key` via real capacity pruning, then re-commit within 1h.
        store.prune(Some(0)).unwrap();
        let mut b_staged2 = vec![store.stage(&small_path, &roots).unwrap()];
        store
            .commit(
                "whole build",
                &build_recipe,
                &build_manifest,
                b"ok",
                2000,
                &mut b_staged2,
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            store
                .stats(false)
                .unwrap()
                .counters
                .get("build_evicted_reasked_1h")
                .copied(),
            Some(1)
        );
        // Stale eviction (> 1h ago) must not increment.
        store.prune(Some(0)).unwrap();
        {
            let mut wg = WriteGuard::begin(&store.env, &store.dir, "test").unwrap();
            index::put_evicted_key(&mut wg.tx, &store.tables, &build_key, now() - 4_000_000_000)
                .unwrap();
            wg.commit_and_sync_now(&store.env, &store.stamps).unwrap();
        }
        let mut b_staged3 = vec![store.stage(&small_path, &roots).unwrap()];
        store
            .commit(
                "whole build",
                &build_recipe,
                &build_manifest,
                b"ok",
                2000,
                &mut b_staged3,
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            store
                .stats(false)
                .unwrap()
                .counters
                .get("build_evicted_reasked_1h")
                .copied(),
            Some(1)
        );

        let stats = store.stats(false).unwrap();
        let builds = &stats.churn["whole build"];
        assert_eq!(
            (builds.evicted, builds.published, builds.reasked_1h),
            (2, 3, 1)
        );
        assert_eq!(
            stats.churn.values().map(|k| k.evicted).sum::<u64>(),
            stats.counters["evicted"]
        );
        assert_eq!(
            stats.churn.values().map(|k| k.evicted_bytes).sum::<u64>(),
            stats.counters["evicted_bytes"]
        );

        // Tiny tool object (20 KiB, 100 ms => ~5,120 ms/MiB) and a whole-build
        // manifest referencing a large shared blob must BOTH survive capacity
        // eviction ahead of a 4 MiB low-density one-off blob.
        let tiny_path = target.join("tiny.o");
        let mut tiny_data = vec![0u8; 20 << 10];
        blake3::Hasher::new()
            .update(b"jato-tiny-tool-obj")
            .finalize_xof()
            .fill(&mut tiny_data);
        fs::write(&tiny_path, &tiny_data).unwrap();
        let mut tiny_staged = vec![store.stage(&tiny_path, &roots).unwrap()];
        let tiny_manifest = make_manifest("tiny.o", &tiny_staged[0]);
        let tiny_recipe = *blake3::hash(b"tiny-tool-recipe").as_bytes();
        let tiny_key = store
            .commit(
                "cc",
                &tiny_recipe,
                &tiny_manifest,
                b"ok",
                100,
                &mut tiny_staged,
            )
            .unwrap()
            .unwrap();

        let shared_blob_path = target.join("shared.rlib");
        let mut shared_data = vec![0u8; 2 << 20];
        blake3::Hasher::new()
            .update(b"jato-shared-rlib-blob")
            .finalize_xof()
            .fill(&mut shared_data);
        fs::write(&shared_blob_path, &shared_data).unwrap();
        let mut shared_staged = vec![store.stage(&shared_blob_path, &roots).unwrap()];
        let mut wb_manifest = make_manifest("shared.rlib", &shared_staged[0]);
        wb_manifest.own.push(0);
        let wb_recipe = *blake3::hash(b"wb-protect-recipe").as_bytes();
        let wb_key = store
            .commit(
                "cargo",
                &wb_recipe,
                &wb_manifest,
                b"ok",
                500,
                &mut shared_staged,
            )
            .unwrap()
            .unwrap();

        let mut big_staged_again = vec![store.stage(&big_path, &roots).unwrap()];
        let big_key_again = store
            .commit(
                "rustc",
                &big_recipe,
                &big_manifest,
                b"ok",
                1000,
                &mut big_staged_again,
            )
            .unwrap()
            .unwrap();

        let old2 = now() - 1_800_000_000;
        {
            let mut wg = WriteGuard::begin(&store.env, &store.dir, "test").unwrap();
            index::touch_entry(&mut wg.tx, &store.tables, &tiny_key, old2).unwrap();
            index::touch_entry(&mut wg.tx, &store.tables, &wb_key, old2 + 1).unwrap();
            index::touch_entry(&mut wg.tx, &store.tables, &big_key_again, old2 + 2).unwrap();
            let ev = index::evict_entries(
                &mut wg.tx,
                &store.tables,
                &store.dir,
                4 << 20,
                4 << 20,
                now(),
                false,
            )
            .unwrap();
            assert!(ev.entries >= 1);
            wg.record_removals(Default::default(), ev);
            wg.commit_and_sync_now(&store.env, &store.stamps).unwrap();
        }
        assert!(
            store.entry_still_present(&tiny_key),
            "tiny 20 KiB C tool object must survive ahead of 4 MiB one-off blob"
        );
        assert!(
            store.entry_still_present(&wb_key),
            "whole-build manifest must survive ahead of 4 MiB one-off blob"
        );
        assert!(
            !store.entry_still_present(&big_key_again),
            "4 MiB one-off blob must be evicted first"
        );
    }

    /// A library's result, the recorded build that holds the library and
    /// a program of its own, and a result nobody else holds.
    #[test]
    fn a_result_outlives_the_recorded_build_that_holds_its_files() {
        if !crate::retain::enabled() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::at(dir.path().join("cache")).unwrap();
        let target = dir.path().join("target");
        let work = dir.path().join("work");
        fs::create_dir_all(&target).unwrap();
        fs::create_dir_all(&work).unwrap();
        let roots = Roots {
            work: crate::roots::Root::new(&work),
            target: crate::roots::Root::new(&target),
        };
        let file = |name: &str, len: usize| {
            let mut data = vec![0u8; len];
            blake3::Hasher::new()
                .update(name.as_bytes())
                .finalize_xof()
                .fill(&mut data);
            fs::write(target.join(name), &data).unwrap();
            target.join(name)
        };
        let output = |name: &str, st: &Staged| crate::manifest::Output {
            root: crate::roots::TARGET,
            path: PathBuf::from(name),
            digest: st.digest,
            size: st.size,
            mode: st.mode,
            encoding: Encoding::Raw,
        };
        let recipe = |name: &str| *blake3::hash(name.as_bytes()).as_bytes();
        const MIB: usize = 1 << 20;

        let library = file("liblib.rlib", 2 * MIB);
        let mut staged = vec![store.stage(&library, &roots).unwrap()];
        let library_manifest = Manifest {
            outputs: vec![output("liblib.rlib", &staged[0])],
            ..Default::default()
        };
        let library_key = store
            .commit(
                "Rust compiler",
                &recipe("library"),
                &library_manifest,
                b"ok",
                2000,
                &mut staged,
            )
            .unwrap()
            .unwrap();

        let program = file("program", 3 * MIB);
        let mut staged = vec![
            store.stage(&library, &roots).unwrap(),
            store.stage(&program, &roots).unwrap(),
        ];
        let mut build_manifest = Manifest {
            outputs: vec![
                output("liblib.rlib", &staged[0]),
                output("program", &staged[1]),
            ],
            ..Default::default()
        };
        build_manifest.own.push(0);
        let build_key = store
            .commit(
                "whole build",
                &recipe("build"),
                &build_manifest,
                b"ok",
                2000,
                &mut staged,
            )
            .unwrap()
            .unwrap();

        let other = file("libother.rlib", 2 * MIB);
        let mut staged = vec![store.stage(&other, &roots).unwrap()];
        let other_manifest = Manifest {
            outputs: vec![output("libother.rlib", &staged[0])],
            ..Default::default()
        };
        let other_key = store
            .commit(
                "Rust compiler",
                &recipe("other"),
                &other_manifest,
                b"ok",
                2000,
                &mut staged,
            )
            .unwrap()
            .unwrap();

        // Seven megabytes, all idle for half an hour, and room for six.
        let trim = |store: &Store, limit: u64| {
            let mut wg = WriteGuard::begin(&store.env, &store.dir, "test").unwrap();
            let evicted = index::evict_entries(
                &mut wg.tx,
                &store.tables,
                &store.dir,
                limit,
                limit,
                now(),
                false,
            )
            .unwrap();
            let entries = evicted.entries;
            wg.record_removals(Default::default(), evicted);
            wg.commit_and_sync_now(&store.env, &store.stamps).unwrap();
            entries
        };
        let old = now() - 1_800_000_000;
        {
            let mut wg = WriteGuard::begin(&store.env, &store.dir, "test").unwrap();
            index::touch_entry(&mut wg.tx, &store.tables, &library_key, old).unwrap();
            index::touch_entry(&mut wg.tx, &store.tables, &build_key, old + 2).unwrap();
            index::touch_entry(&mut wg.tx, &store.tables, &other_key, old + 1).unwrap();
            wg.commit_and_sync_now(&store.env, &store.stamps).unwrap();
        }
        // The library's result is the oldest and would give back nothing:
        // the build holds its file. The build is the youngest and answers
        // for the library and its own program, more than either result.
        assert_eq!(trim(&store, 6 << 20), 1);
        assert!(!store.entry_still_present(&build_key));
        assert!(store.entry_still_present(&library_key));
        assert!(store.entry_still_present(&other_key));

        // Now each result holds its own two megabytes at the same cost.
        // The one that was used again is kept.
        {
            let mut wg = WriteGuard::begin(&store.env, &store.dir, "test").unwrap();
            crate::retain::used(&mut wg.tx, &store.tables, &library_key, old + 3).unwrap();
            wg.commit_and_sync_now(&store.env, &store.stamps).unwrap();
        }
        assert_eq!(trim(&store, 3 << 20), 1);
        assert!(store.entry_still_present(&library_key));
        assert!(!store.entry_still_present(&other_key));
        let summary = store.retention().unwrap();
        assert_eq!((summary.ghosts, summary.regrets), (2, 0));

        // Made again from the same inputs, the one given up was a mistake,
        // and one that produced the same bytes.
        let mut staged = vec![store.stage(&other, &roots).unwrap()];
        let again = store
            .commit(
                "Rust compiler",
                &recipe("other"),
                &other_manifest,
                b"ok",
                2500,
                &mut staged,
            )
            .unwrap()
            .unwrap();
        assert_eq!(again, other_key);
        let summary = store.retention().unwrap();
        assert_eq!(
            (
                summary.ghosts,
                summary.regrets,
                summary.regrets_exact,
                summary.regret_ms
            ),
            (1, 1, 1, 2500)
        );
        let mistaken = &summary.regretted[0];
        assert_eq!(
            (mistaken.name.as_str(), mistaken.kind),
            ("libother.rlib", "Rust compiler")
        );
        assert_eq!(store.next_victims(false).unwrap().len(), 1);
    }

    /// A command line keeps so many results. The one that goes for the
    /// newest is remembered like one that goes for room, and whoever
    /// makes it again is told that the cache had it.
    #[test]
    fn a_result_that_went_for_newer_ones_and_is_made_again_says_so() -> Result<()> {
        if !crate::retain::enabled() {
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let mut store = Store::at(dir.path().join("cache"))?;
        let recipe = [45; 32];
        let publish = |store: &mut Store, input: u8| -> Result<Digest> {
            let detail = crate::command::encode_detail(0, &[input; 8], b"");
            let manifest = Manifest {
                env: vec![(b"MODE".to_vec(), Some(vec![input]))],
                detail: *blake3::hash(&detail).as_bytes(),
                ..Default::default()
            };
            Ok(store
                .commit("Rust compiler", &recipe, &manifest, &detail, 700, &mut [])?
                .unwrap())
        };
        let first = publish(&mut store, 0)?;
        assert_eq!(store.take_given_up(), None);
        for input in 1..=VARIANTS as u8 {
            publish(&mut store, input)?;
            assert_eq!(store.take_given_up(), None);
        }
        assert!(!store.entry_still_present(&first));
        assert_eq!(store.candidates(&recipe)?.len(), VARIANTS);
        let summary = store.retention()?;
        assert_eq!(
            (summary.ghosts, summary.regrets, summary.regrets_newer),
            (1, 0, 0)
        );

        // The same inputs again: the same key, and a result the cache held.
        assert_eq!(publish(&mut store, 0)?, first);
        let given_up = store.take_given_up().expect("the cache had held it");
        assert!(given_up.newer && given_up.exact, "{given_up:?}");
        let says = given_up.says();
        assert!(
            says.contains("gave it up for a newer result of the same command line")
                && says.contains("with the same bytes"),
            "{says}"
        );
        assert_eq!(store.take_given_up(), None);
        let summary = store.retention()?;
        assert_eq!(
            (
                summary.regrets,
                summary.regrets_newer,
                summary.regret_newer_ms
            ),
            (1, 1, 700)
        );
        // It took the place of the next oldest, which is remembered now.
        assert_eq!(summary.ghosts, 1);
        let learned = &summary.regretted[0];
        assert!(
            learned.evicted > 1.9 && learned.regrets > 0.9,
            "{learned:?}"
        );
        Ok(())
    }

    #[test]
    fn staging_scans_a_whole_directory_name_across_read_boundaries() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::create_dir(dir.join("objects")).unwrap();
        let src = dir.join("output");
        let roots = Roots {
            work: Some(crate::roots::Root::at("/work".into())),
            target: None,
        };
        let store = Store::at(dir.to_owned()).unwrap();
        let mut scratch = StageScratch::new(&store).unwrap();
        // The short path and the precheck must agree with streaming.
        for size in [16, 32 * 1024, 2 * 1024 * 1024] {
            let mut bytes = vec![0; size];
            bytes.extend_from_slice(b"/workcalled");
            fs::write(&src, &bytes).unwrap();
            let (staged, _) =
                stage_file(false, false, false, false, &src, &roots, &mut scratch).unwrap();
            assert_eq!(staged.names, [true], "size={size}");
            assert_eq!(staged.digest, *blake3::hash(&bytes).as_bytes());
        }
        fs::write(&src, b"/work-old/file").unwrap();
        let (sibling, _) =
            stage_file(false, false, true, false, &src, &roots, &mut scratch).unwrap();
        assert_eq!(sibling.names, [false]);
        assert_eq!(sibling.digest, *blake3::hash(b"/work-old/file").as_bytes());
        for suffix in ["-old", "/src", "called", ""] {
            let mut bytes = vec![0; 5 * 256 * 1024 - 5];
            bytes.extend_from_slice(b"/work");
            bytes.extend_from_slice(suffix.as_bytes());
            fs::write(&src, &bytes).unwrap();
            for hot in [false, true] {
                let (staged, _) =
                    stage_file(false, hot, true, false, &src, &roots, &mut scratch).unwrap();
                assert_eq!(staged.names, [true], "hot={hot}, suffix={suffix:?}");
                assert_eq!(staged.digest, *blake3::hash(&bytes).as_bytes());
                let stored = fs::read(staged.temp.as_ref().unwrap()).unwrap();
                let raw = if hot {
                    stored
                } else {
                    zstd::decode_all(&stored[..]).unwrap()
                };
                assert_eq!(raw.len(), bytes.len());
                assert!(raw == bytes);
            }
        }
    }

    #[test]
    fn staging_new_buffered_binaries_keeps_the_inspected_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let src = dir.join("unit.rmeta");
        let roots = Roots {
            work: Some(crate::roots::Root::at("/work".into())),
            target: None,
        };
        let store = Store::at(dir.join("cache")).unwrap();
        let mut scratch = StageScratch::new(&store).unwrap();
        for size in [16 << 10, 256 << 10, (256 << 10) + 1] {
            let mut bytes = vec![0; size];
            bytes[size - 5..].copy_from_slice(b"/work");
            fs::write(&src, &bytes).unwrap();
            let digest = *blake3::hash(&bytes).as_bytes();
            for (hot, fresh) in [(false, true), (true, true), (false, false)] {
                let (staged, learned) =
                    stage_file(true, hot, fresh, false, &src, &roots, &mut scratch).unwrap();
                assert_eq!(staged.digest, digest);
                assert_eq!(learned.unwrap().1, digest);
                assert_eq!(staged.names, [true]);
                let stored = fs::read(staged.temp.as_ref().unwrap()).unwrap();
                assert_eq!(stored.len() as u64, staged.stored);
                if fresh && size <= 256 << 10 {
                    assert_eq!(staged.packed, !hot);
                }
                let raw = if staged.packed {
                    zstd::decode_all(&stored[..]).unwrap()
                } else {
                    stored
                };
                assert!(raw == bytes);
            }
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn staging_cached_build_outputs_creates_no_temporaries() {
        use inotify::{Inotify, WatchMask};
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::create_dir(dir.join("objects")).unwrap();
        let src = dir.join("output");
        let roots = Roots {
            work: Some(crate::roots::Root::at("/work".into())),
            target: None,
        };
        let store = Store::at(dir.to_owned()).unwrap();
        let mut scratch = StageScratch::new(&store).unwrap();
        let mut watch = Inotify::init().unwrap();
        watch
            .watches()
            .add(
                scratch.staging_dir().unwrap(),
                WatchMask::CREATE | WatchMask::DELETE,
            )
            .unwrap();
        let mut buffer = [0; 4096];
        let mut events = || match watch.read_events(&mut buffer) {
            Ok(events) => events.count(),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => 0,
            Err(e) => panic!("{e}"),
        };
        for size in [64 * 1024, 2 * 1024 * 1024] {
            let mut bytes = vec![0; size];
            bytes[..9].copy_from_slice(b"/work/lib");
            fs::write(&src, &bytes).unwrap();
            let digest = *blake3::hash(&bytes).as_bytes();
            for packed in [true, false] {
                let path = object_path(dir, &digest, packed);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                let data = if packed {
                    zstd::encode_all(&bytes[..], 1).unwrap()
                } else {
                    bytes.clone()
                };
                fs::write(&path, &data).unwrap();
                let mut wg = WriteGuard::begin(&store.env, dir, "test").unwrap();
                index::NewObjects::default()
                    .insert(
                        &mut wg.tx,
                        &store.tables,
                        &digest,
                        bytes.len() as u64,
                        data.len() as u64,
                        packed,
                    )
                    .unwrap();
                wg.commit_synced(&store.env, &store.stamps).unwrap();
                for (clone, hot) in [(false, false), (false, true), (true, false)] {
                    for one_pass in [false, true] {
                        if one_pass && size as u64 > TEXT_LIMIT {
                            continue;
                        }
                        let _ = events();
                        let (staged, _) =
                            stage_file(clone, hot, one_pass, false, &src, &roots, &mut scratch)
                                .unwrap();
                        assert_eq!(
                            events(),
                            0,
                            "size={size} packed={packed} clone={clone} hot={hot}"
                        );
                        assert!(!staged.has_temp());
                        assert_eq!(staged.digest, digest);
                        assert_eq!(staged.names, [true]);
                        assert_eq!(staged.stored, data.len() as u64);
                        assert_eq!(staged.packed, packed);
                    }
                }
                let (retry, _) =
                    stage_file(false, false, true, true, &src, &roots, &mut scratch).unwrap();
                assert!(retry.has_temp());
                fs::remove_file(path).unwrap();
            }
        }
    }

    #[test]
    fn publication_charges_only_referenced_objects_and_retirement_reverses_the_charge() {
        let root = tempfile::tempdir().unwrap();
        let mut store = Store::at(root.path().join("cache")).unwrap();
        let src = root.path().join("output");
        let mut staged = Vec::new();
        store.clone = false;
        store.force_packed = false;
        store.env_memory = Some(1 << 20);
        for byte in 0..4 {
            fs::write(&src, [byte; 32 * 1024]).unwrap();
            if byte % 2 == 0 {
                staged.push(
                    store
                        .stage_many_packed(&[&src], &Roots::default(), 1)
                        .pop()
                        .unwrap()
                        .unwrap(),
                );
            } else {
                staged.push(store.stage(&src, &Roots::default()).unwrap());
            }
        }
        assert!(staged[0].packed && !staged[1].packed);
        let detail = crate::command::encode_detail(0, b"", b"");
        let file = |i: usize, name: &str| crate::manifest::Output {
            root: crate::roots::TARGET,
            path: name.into(),
            digest: staged[i].digest,
            size: staged[i].size,
            mode: staged[i].mode,
            encoding: staged[i].encoding,
        };
        let mut manifest = Manifest {
            outputs: vec![file(0, "a"), file(1, "b")],
            saved: vec![file(0, "copy"), file(2, "c")],
            detail: *blake3::hash(&detail).as_bytes(),
            ..Default::default()
        };
        let counts = |store: &Store| {
            let ro = store.env.begin_ro().unwrap();
            [
                "_stored_bytes",
                "_logical_bytes",
                "_raw_bytes",
                "_object_count",
                "_entry_count",
            ]
            .map(|name| index::get_counter_ro(&ro, &store.tables, name.as_bytes()).unwrap() as u64)
        };
        let totals = |files: &[Staged], entries| {
            [
                files.iter().map(|s| s.stored).sum(),
                files.iter().map(|s| s.size).sum(),
                files.iter().filter(|s| !s.packed).map(|s| s.stored).sum(),
                files.len() as u64,
                entries,
            ]
        };
        // A leftover staging file must never become a charged object with
        // no references, even if it could fit within the budget.
        let k1 = store
            .commit("compiler", &[1; 32], &manifest, &detail, 1, &mut staged)
            .unwrap()
            .unwrap();
        assert_eq!(counts(&store), totals(&staged[..3], 1));
        assert!(!store.has_object(&staged[3].digest));
        assert!(!object_path(&store.dir, &staged[3].digest, staged[3].packed).exists());
        manifest.saved.clear();
        let k2 = store
            .commit("compiler", &[2; 32], &manifest, &detail, 1, &mut [])
            .unwrap()
            .unwrap();
        assert_eq!(counts(&store), totals(&staged[..3], 2));
        store.retire(&k1);
        assert_eq!(counts(&store), totals(&staged[..2], 1));
        store.retire(&k2);
        assert_eq!(counts(&store), [0; 5]);
        assert_eq!(store.stats(false).unwrap().stored_bytes, 0);
    }

    #[test]
    fn admission_counts_each_new_object_once_even_across_batches() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::at(dir.path().join("cache")).unwrap();
        store.set_budget(Some(32 * 1024)).unwrap();
        let roots = Roots::default();
        let src = dir.path().join("output");
        fs::write(&src, [42; 10 * 1024]).unwrap();
        let mut copies = vec![
            store.stage(&src, &roots).unwrap(),
            store.stage(&src, &roots).unwrap(),
        ];
        let mut second = vec![store.stage(&src, &roots).unwrap()];
        let detail = crate::command::encode_detail(0, b"", b"");
        let mut manifest = Manifest {
            detail: *blake3::hash(&detail).as_bytes(),
            ..Default::default()
        };
        let output = |name: &str, file: &Staged| crate::manifest::Output {
            root: crate::roots::TARGET,
            path: name.into(),
            digest: file.digest,
            size: file.size,
            mode: file.mode,
            encoding: file.encoding,
        };
        manifest.outputs.push(output("a", &copies[0]));
        manifest.outputs.push(output("b", &copies[1]));
        assert!(
            store
                .commit("compiler", &[1; 32], &manifest, &detail, 1, &mut copies)
                .unwrap()
                .is_some()
        );

        // A concurrent build staged its own copy before the first commit.
        fs::write(&src, [43; 10 * 1024]).unwrap();
        second.push(store.stage(&src, &roots).unwrap());
        manifest.outputs[1] = output("b", &second[1]);
        assert!(
            store
                .commit("compiler", &[2; 32], &manifest, &detail, 1, &mut second)
                .unwrap()
                .is_some()
        );

        // Two genuinely new objects still exceed the half-cache limit.
        let mut distinct = Vec::new();
        for byte in [44, 45] {
            fs::write(&src, [byte; 10 * 1024]).unwrap();
            distinct.push(store.stage(&src, &roots).unwrap());
        }
        manifest.outputs = vec![output("a", &distinct[0]), output("b", &distinct[1])];
        assert!(
            store
                .commit("compiler", &[3; 32], &manifest, &detail, 1, &mut distinct)
                .unwrap()
                .is_none()
        );
        assert!(store.candidates(&[3; 32]).unwrap().is_empty());
    }

    #[test]
    fn inspected_output_reads_stop_at_the_first_extra_byte() {
        let file = Path::new("output");
        let mut source = &b"abcdefgh"[..];
        assert!(read_for_inspection(&mut source, 3, file).is_err());
        assert_eq!(source, b"efgh");
        assert!(read_for_inspection(source, 5, file).is_err());
        assert_eq!(read_for_inspection(source, 4, file).unwrap(), b"efgh");
    }

    #[test]
    fn buffered_unit_outputs_share_one_copy_and_preserve_binary_paths() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::at(dir.path().join("cache")).unwrap();
        let roots = Roots {
            work: Some(crate::roots::Root::at("/work".into())),
            target: None,
        };
        let mut bytes = vec![0; TEXT_LIMIT as usize];
        bytes[512 * 1024 - 3..512 * 1024 + 8].copy_from_slice(b"/workcalled");
        let digest = *blake3::hash(&bytes).as_bytes();
        let paths: Vec<_> = (0..8)
            .map(|i| {
                let path = dir.path().join(format!("lib{i}.rmeta"));
                fs::write(&path, &bytes).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o600 | (i & 1))).unwrap();
                path
            })
            .collect();
        let files: Vec<_> = paths.iter().map(|p| p.as_path()).collect();
        for (clone, hot) in [(false, false), (false, true), (true, false)] {
            let outputs = store
                .stage_many_inner(&files, &roots, None, clone, hot, true, false, 4)
                .into_iter()
                .collect::<Result<Vec<_>>>()
                .unwrap();
            for (i, output) in outputs.iter().enumerate() {
                assert_eq!(output.digest, digest);
                assert_eq!(output.size, TEXT_LIMIT);
                assert_eq!(output.mode, 0o600 | (i as u32 & 1));
                assert_eq!(output.names, [true]);
            }
            assert_eq!(outputs.iter().filter(|s| s.has_temp()).count(), 1);
            let output = outputs.iter().find(|s| s.has_temp()).unwrap();
            let stored = fs::read(output.temp.as_ref().unwrap()).unwrap();
            assert_eq!(output.stored, stored.len() as u64);
            let raw = if output.packed {
                zstd::decode_all(&stored[..]).unwrap()
            } else {
                stored
            };
            assert!(raw == bytes);
            let retry = store.restage_many(&files[..2], &roots);
            assert!(retry.iter().all(|s| s.as_ref().unwrap().has_temp()));
        }
    }

    #[test]
    fn parallel_staging_writes_one_copy_but_keeps_each_files_mode() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::at(dir.path().join("cache")).unwrap();
        let paths: Vec<_> = (0..64)
            .map(|i| {
                let path = dir.path().join(i.to_string());
                fs::write(&path, [42; 4096]).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o600 | (i & 1))).unwrap();
                path
            })
            .collect();
        let files: Vec<_> = paths.iter().map(|p| p.as_path()).collect();
        for one_pass in [true, false] {
            let outputs = store
                .stage_many_with(&files, &Roots::default(), one_pass)
                .into_iter()
                .collect::<Result<Vec<_>>>()
                .unwrap();
            assert_eq!(outputs.iter().filter(|s| s.has_temp()).count(), 1);
            for (i, s) in outputs.iter().enumerate() {
                assert_eq!(s.digest, *blake3::hash(&[42; 4096]).as_bytes());
                assert_eq!(s.mode, 0o600 | (i as u32 & 1));
            }
        }
        let retry = store.restage_many(&files[..2], &Roots::default());
        assert!(retry.iter().all(|s| s.as_ref().unwrap().has_temp()));

        let bytes = vec![0; TEXT_LIMIT as usize + 1];
        for file in &files[..8] {
            fs::write(file, &bytes).unwrap();
        }
        for packed in [false, true] {
            store.clone = !packed;
            store.force_packed = packed;
            let large = store
                .stage_many_with(&files[..8], &Roots::default(), false)
                .into_iter()
                .collect::<Result<Vec<_>>>()
                .unwrap();
            let expected = *blake3::hash(&bytes).as_bytes();
            assert!(large.iter().all(|s| s.digest == expected));
            assert_eq!(large.iter().filter(|s| s.has_temp()).count(), 1);
        }
    }

    #[test]
    fn commit_with_missing_reports_evicted_objects_and_recovers_after_restage() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        let work = tmp.path().join("work");
        let target = work.join("target");
        fs::create_dir_all(&target).unwrap();
        let roots = Roots {
            work: Some(crate::roots::Root::at(work)),
            target: Some(crate::roots::Root::at(target.clone())),
        };
        let out_file = target.join("out.bin");
        let payload = vec![0x5au8; 128 << 10];
        fs::write(&out_file, &payload).unwrap();

        let mut store = Store::open_at(cache).unwrap();
        let mut staged1 = vec![store.stage(&out_file, &roots).unwrap()];
        let digest = staged1[0].digest;
        let detail = b"detail".to_vec();
        let manifest = Manifest {
            outputs: vec![crate::manifest::Output {
                root: crate::roots::TARGET,
                path: PathBuf::from("out.bin"),
                digest,
                size: payload.len() as u64,
                mode: 0o644,
                encoding: staged1[0].encoding,
            }],
            detail: *blake3::hash(&detail).as_bytes(),
            ..Default::default()
        };
        let k1 = store
            .commit("unit", &[1u8; 32], &manifest, &detail, 10, &mut staged1)
            .unwrap()
            .unwrap();
        let mut reused = [store
            .stage_many_with(&[&out_file], &roots, false)
            .pop()
            .unwrap()
            .unwrap()];
        assert!(!reused[0].has_temp());
        // Retire entry 1 so `digest` is evicted from `objects` (simulating a
        // concurrent capacity eviction while a whole build is finishing).
        store.retire(&k1);
        assert!(!store.has_object(&digest));

        // A same-size unindexed replacement does not rescue a staged
        // reference. The normal restage path must obtain the bytes again.
        let path = object_path(&store.dir, &digest, reused[0].packed);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, vec![17; reused[0].stored as usize]).unwrap();
        assert!(matches!(
            store.commit_with_missing("whole build", &[2;32], &manifest, &detail, 20,
                &mut reused, RecordIndex::Plans(&[])).unwrap(),
            CommitOutcome::Missing(ref missing) if missing == &[digest]
        ));
        // Commit referencing `digest` with empty `staged` reports `Missing` cleanly.
        let mut staged2: Vec<Staged> = Vec::new();
        let plans = [PlanWrite {
            keys: vec![b"test-plan".to_vec()],
            encoded: b"verified".to_vec(),
            deletes: Vec::new(),
        }];
        match store
            .commit_with_missing(
                "whole build",
                &[2u8; 32],
                &manifest,
                &detail,
                20,
                &mut staged2,
                RecordIndex::Plans(&plans),
            )
            .unwrap()
        {
            CommitOutcome::Missing(missing) => assert_eq!(missing, vec![digest]),
            other => panic!("expected Missing, got {:?}", std::mem::discriminant(&other)),
        }

        assert!(store.get_check_plan(b"test-plan").is_none());
        // Re-stage from disk unconditionally and retry commit -> succeeds!
        let restaged = store.restage_many(&[out_file.as_path()], &roots);
        assert_eq!(restaged.len(), 1);
        let st = restaged.into_iter().next().unwrap().unwrap();
        assert_eq!(st.digest, digest);
        assert!(st.has_temp());
        staged2.push(st);
        match store
            .commit_with_missing(
                "whole build",
                &[2u8; 32],
                &manifest,
                &detail,
                20,
                &mut staged2,
                RecordIndex::Plans(&plans),
            )
            .unwrap()
        {
            CommitOutcome::Stored(_) => {}
            other => panic!(
                "expected Stored after restage, got {:?}",
                std::mem::discriminant(&other)
            ),
        }
        assert_eq!(store.get_check_plan(b"test-plan").unwrap(), b"verified");
        assert!(store.has_object(&digest));
    }

    #[test]
    fn the_name_of_the_cache_goes_nowhere_up() {
        let tmp = tempfile::tempdir().unwrap();
        let tmp = tmp.path().canonicalize().unwrap();
        fs::create_dir_all(tmp.join("a/b/c")).unwrap();
        std::os::unix::fs::symlink("a/b/c", tmp.join("link")).unwrap();
        std::os::unix::fs::symlink("a", tmp.join("short")).unwrap();
        for (said, meant) in [
            ("a/cache", "a/cache"),
            ("a/../cache", "cache"),
            ("a/b/../../cache", "cache"),
            ("a/./b/../cache", "a/cache"),
            // Not there yet: made on the way, and left out all the same.
            ("new/../cache", "cache"),
            // Up from where a link leads. A link that is gone through and
            // not left again keeps its name.
            ("link/../cache", "a/b/cache"),
            ("link/../../cache", "a/cache"),
            ("short/b/../cache", "short/cache"),
            ("link/cache", "link/cache"),
        ] {
            assert_eq!(without_going_up(&tmp.join(said)), tmp.join(meant), "{said}");
        }
        assert_eq!(without_going_up(Path::new("/../../x")), Path::new("/x"));
    }

    #[test]
    fn an_index_that_is_put_aside_says_why_beside_it() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("cache");
        {
            let store = Store::open_at(dir.clone()).unwrap();
            store.put_aux(crate::index::AUX_KIND_PROBE, b"before", b"yes");
        }
        set_aside(&dir, &anyhow::anyhow!("a page of it was not there"));
        let names: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(!names.iter().any(|n| n == "index-v3.mdbx"), "{names:?}");
        let why = names.iter().find(|n| n.ends_with(".why")).unwrap();
        assert!(names.contains(&why.trim_end_matches(".why").to_owned()));
        let said = fs::read_to_string(dir.join(why)).unwrap();
        assert!(
            said.contains("a page of it was not there") && said.contains(env!("CARGO_PKG_VERSION")),
            "{said}"
        );
        // Nothing to put aside, nothing said.
        set_aside(&dir, &anyhow::anyhow!("again"));
        assert_eq!(
            fs::read_dir(&dir)
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_name().to_string_lossy().ends_with(".why"))
                .count(),
            1
        );
        let store = Store::open_at(dir).unwrap();
        assert!(
            store
                .get_aux(crate::index::AUX_KIND_PROBE, b"before")
                .is_none()
        );
    }

    /// The last process that has an index open leaves its lock file in
    /// place where commits are not steady yet, and the next one alone
    /// takes it up. Two that arrive while it closes both find the file
    /// taken and go on beside each other. An earlier Jato left that file
    /// without its mutexes, and every transaction of the two was refused
    /// until both had gone: the index was taken for damaged, put aside,
    /// and every record of the cache was lost with it. Neither may find
    /// the index unusable, after a close of this Jato or of an earlier
    /// one, and none may be put aside for what is wrong with a handle.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_index_opened_by_two_processes_as_its_last_user_closes_is_kept() {
        use std::io::Write;
        use std::os::fd::AsRawFd;
        use std::process::{Command, Stdio};

        const CHILD: &str = "JATO_TEST_OPENS_AS_ANOTHER_CLOSES";
        const KIND: u8 = crate::index::AUX_KIND_PROBE;
        const NAME: &str =
            "cas::tests::an_index_opened_by_two_processes_as_its_last_user_closes_is_kept";
        if let Some(spec) = std::env::var_os(CHILD) {
            let spec = spec.into_string().unwrap();
            let mut parts = spec.split('\n');
            let dir = PathBuf::from(parts.next().unwrap());
            let key = parts.next().unwrap();
            let said = |what: &dyn std::fmt::Display| -> ! {
                let _ = writeln!(std::io::stderr(), "child {key}: {what:#}");
                std::process::exit(3);
            };
            if key.starts_with("first") {
                // The one that has the index first and closes it last.
                crate::mdbx::close_as_an_earlier_jato(key == "first-earlier");
                let store = Store::open_at(dir).unwrap_or_else(|e| said(&e));
                store.put_aux(KIND, b"first", b"yes");
                return;
            }
            let store = Store::open_at(dir.clone()).unwrap_or_else(|e| said(&e));
            if store.get_aux(KIND, b"first").is_none() {
                said(&"what the first process stored is not there");
            }
            store.put_aux(KIND, key.as_bytes(), b"yes");
            if store.get_aux(KIND, key.as_bytes()).is_none() {
                said(&"what this process stored is not there");
            }
            let again = crate::mdbx::opened_again();
            if again > 0 {
                let _ = fs::write(dir.join(format!("again-{key}")), again.to_string());
            }
            return;
        }
        let child = |dir: &Path, key: &str| {
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME])
                .env(CHILD, format!("{}\n{key}", dir.display()))
                .stdout(Stdio::null())
                .spawn()
                .unwrap()
        };
        let hold = |file: &File, kind: libc::c_short| {
            let mut lock: libc::flock = unsafe { std::mem::zeroed() };
            lock.l_type = kind;
            lock.l_whence = libc::SEEK_SET as libc::c_short;
            lock.l_start = 0;
            lock.l_len = 1;
            let done = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_OFD_SETLK, &lock) };
            assert_eq!(done, 0, "{}", io::Error::last_os_error());
        };
        let rounds: usize = std::env::var("JATO_TEST_OPEN_ROUNDS")
            .ok()
            .and_then(|n| n.parse().ok())
            .unwrap_or(12);
        let mut came_back = 0;
        // What an earlier Jato left has to be met at all. On a busy machine
        // the processes let in together can still come one after the other,
        // so there are more rounds until some have met.
        let met = |round: usize, came_back: usize| rounds < 12 || came_back > 0 || round >= 72;
        for round in 0.. {
            if round >= rounds && met(round, came_back) {
                break;
            }
            let earlier = round % 2 == 1 || round >= rounds;
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("cache");
            let first = if earlier { "first-earlier" } else { "first" };
            assert!(
                child(&dir, first).wait().unwrap().success(),
                "round {round}"
            );
            // Stand where a process that is closing the index stands: it
            // holds the first byte of the lock file for itself.
            let lck = OpenOptions::new()
                .read(true)
                .write(true)
                .open(dir.join("index-v3.mdbx-lck"))
                .unwrap();
            let inode = {
                use std::os::unix::fs::MetadataExt;
                lck.metadata().unwrap().ino()
            };
            hold(&lck, libc::F_WRLCK as libc::c_short);
            let keys: Vec<String> = (0..2 + round % 3).map(|i| format!("child-{i}")).collect();
            let children: Vec<_> = keys.iter().map(|key| child(&dir, key)).collect();
            // All of them wait for that byte before it is let go.
            let waiting = || {
                fs::read_to_string("/proc/locks").map_or(0, |locks| {
                    locks
                        .lines()
                        .filter(|l| l.contains("->") && l.contains(&format!(":{inode} ")))
                        .count()
                })
            };
            let started = std::time::Instant::now();
            while waiting() < children.len() && started.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(Duration::from_millis(2));
            }
            hold(&lck, libc::F_UNLCK as libc::c_short);
            drop(lck);
            for mut child in children {
                let status = child.wait().unwrap();
                assert!(status.success(), "round {round}: {status:?}");
            }
            let names: Vec<String> = fs::read_dir(&dir)
                .unwrap()
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            let aside: Vec<_> = names.iter().filter(|n| n.starts_with("damaged-")).collect();
            assert!(aside.is_empty(), "round {round}: put aside: {aside:?}");
            let again = names.iter().filter(|n| n.starts_with("again-")).count();
            assert!(
                earlier || again == 0,
                "round {round}: {again} opened the index again after a close of this Jato"
            );
            let again_total: u64 = names
                .iter()
                .filter(|n| n.starts_with("again-"))
                .map(|n| {
                    fs::read_to_string(dir.join(n))
                        .unwrap()
                        .trim()
                        .parse::<u64>()
                        .unwrap()
                })
                .sum();
            came_back += again;
            let store = Store::open_at(dir.clone()).unwrap();
            let stats = store.stats(false).unwrap();
            let stats_reopened = stats
                .counters
                .get("index_opened_again")
                .copied()
                .unwrap_or(0);
            assert_eq!(
                stats_reopened, again_total,
                "round {round}: stats index_opened_again must match child reopen count"
            );
            assert!(
                earlier || stats_reopened == 0,
                "round {round}: unexpected index_opened_again={stats_reopened} after a close of this Jato"
            );
            for key in std::iter::once("first").chain(keys.iter().map(String::as_str)) {
                assert!(
                    store.get_aux(KIND, key.as_bytes()).is_some(),
                    "round {round}: {key} is gone"
                );
            }
        }
        eprintln!("opened again after an earlier Jato's close: {came_back}");
        assert!(rounds < 12 || came_back > 0);
    }

    #[test]
    fn trim_target_bounds_large_cache_sawtooth_while_preserving_small_cache_cushion() {
        const MIB: u64 = 1 << 20;
        const GIB: u64 = 1 << 30;
        // Small caches (<= 10 GiB) keep the 10% cushion.
        assert_eq!(trim_target(10 * MIB), 9 * MIB);
        assert_eq!(trim_target(GIB), GIB - GIB / 10);
        assert_eq!(trim_target(10 * GIB), 9 * GIB);
        // Mid-sized caches keep at least 1 GiB until 2% exceeds 1 GiB (50 GiB).
        assert_eq!(trim_target(20 * GIB), 19 * GIB);
        assert_eq!(trim_target(50 * GIB), 49 * GIB);
        assert_eq!(trim_target(100 * GIB), 98 * GIB);
        // Large caches trim 2% capped at 8 GiB instead of 10%.
        assert_eq!(trim_target(400 * GIB), 392 * GIB);
        assert_eq!(trim_target(450 * GIB), 442 * GIB);
        assert_eq!(trim_target(650 * GIB), 642 * GIB);
        assert_eq!(trim_target(1024 * GIB), 1016 * GIB);
        assert_eq!(trim_target(0), 0);
    }

    #[test]
    fn large_budget_trim_stops_at_bounded_target_instead_of_dropping_a_tenth() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let store = Store::at(cache.clone()).unwrap();
        let tables = &store.tables;
        const OBJ_BYTES: u64 = 1 << 30;
        const COST: u64 = ENTRY_OVERHEAD + OBJ_BYTES;
        let limit: u64 = 100 * COST; // ~100 GiB -> trim_target ~98 GiB (not ~90 GiB)
        let target = trim_target(limit);
        assert!(
            target > limit - limit / 10,
            "large limit must trim less than a tenth: target={target}, limit={limit}"
        );
        let base_time = 10_000_000i64;
        {
            let mut wg = WriteGuard::begin(&store.env, &cache, "seed-large-trim").unwrap();
            for i in 0u64..101 {
                let digest = *blake3::hash(&i.to_le_bytes()).as_bytes();
                let id = index::insert_entry(
                    &mut wg.tx,
                    tables,
                    &digest,
                    &digest,
                    base_time + i as i64 * 1000,
                    100,
                    &[],
                    &[],
                )
                .unwrap();
                let mut objects = index::NewObjects::default();
                objects
                    .insert(&mut wg.tx, tables, &digest, OBJ_BYTES, OBJ_BYTES, false)
                    .unwrap();
                let links = objects
                    .link_entry_outputs(&mut wg.tx, tables, id, &digest)
                    .unwrap()
                    .unwrap();
                assert_eq!(links.stored, OBJ_BYTES);
            }
            index::add_counter(&mut wg.tx, tables, b"bytes", (101 * COST) as i64).unwrap();
            wg.commit_and_sync_now(&store.env, &store.stamps).unwrap();
        }
        {
            let mut wg = WriteGuard::begin(&store.env, &cache, "run-large-trim").unwrap();
            let batch = evict_with_headroom(
                &mut wg,
                tables,
                &cache,
                limit,
                target,
                false,
                base_time + 1_000_000_000,
            )
            .unwrap();
            let after = index::usage_rw(&wg.tx, tables).unwrap();
            assert_eq!(
                batch.entries, 3,
                "expected 101 GiB -> 98 GiB (3 entries, not 11)"
            );
            assert!(after <= target && after > limit - limit / 10);
            assert!(!batch.pending);
            wg.record_removals(Default::default(), batch);
            wg.commit_and_sync_now(&store.env, &store.stamps).unwrap();
        }
    }

    #[test]
    fn adaptive_variant_cap_stops_ring_thrashing_and_matches_lookup_cap() -> Result<()> {
        // Scaled size/budget math on 450 GiB shared cache and 2 GiB small cache.
        let shared = 450u64 << 30;
        assert_eq!(variants_for_bytes_scaled(40 << 10, shared, 1.0), 24);
        assert_eq!(variants_for_bytes_scaled(40 << 10, shared, 4.0), 96);
        assert_eq!(variants_for_bytes_scaled(40 << 10, shared, 0.5), 12);
        assert_eq!(variants_for_bytes_scaled(446 << 20, shared, 1.0), 10);
        assert_eq!(variants_for_bytes_scaled(446 << 20, shared, 4.0), 41);
        assert_eq!(variants_for_bytes_scaled(1148 << 20, shared, 1.0), 4);
        assert_eq!(variants_for_bytes_scaled(1148 << 20, shared, 4.0), 16);
        assert_eq!(variants_for_bytes_scaled(200 << 20, shared, 1.0), 23);
        assert_eq!(variants_for_bytes_scaled(200 << 20, shared, 0.5), 11);
        assert_eq!(variants_for_bytes_scaled(1 << 30, shared, 0.5), 2);
        // Small cache (2 GiB): a 20 MiB crate must not grow past VARIANTS when
        // 4% of the cache (80 MiB) cannot hold > 24 copies.
        let tiny = 2u64 << 30;
        assert_eq!(variants_for_bytes_scaled(20 << 20, tiny, 4.0), 24);

        if !crate::retain::enabled() {
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let mut store = Store::at(dir.path().join("cache"))?;
        let recipe = [77; 32];
        let publish = |store: &mut Store, input: u8| -> Result<Digest> {
            let detail = crate::command::encode_detail(0, &[input; 8], b"");
            let manifest = Manifest {
                env: vec![(b"BRANCH".to_vec(), Some(vec![input]))],
                detail: *blake3::hash(&detail).as_bytes(),
                ..Default::default()
            };
            Ok(store
                .commit("Rust compiler", &recipe, &manifest, &detail, 1200, &mut [])?
                .unwrap())
        };
        // 30 distinct worktree states push past VARIANTS (24), evicting 0..6.
        let mut keys = Vec::new();
        for input in 0..30u8 {
            keys.push(publish(&mut store, input)?);
        }
        assert_eq!(store.candidates(&recipe)?.len(), VARIANTS);
        assert!(!store.entry_still_present(&keys[0]));
        assert!(!store.entry_still_present(&keys[1]));

        // First regret (0) keeps baseline cap (24). Second regret (1) expands
        // the recipe's cap and lookup limit so the remaining 4 evicted states
        // are retained without further ring thrashing.
        assert_eq!(publish(&mut store, 0)?, keys[0]);
        assert_eq!(store.candidates(&recipe)?.len(), VARIANTS);
        assert_eq!(publish(&mut store, 1)?, keys[1]);
        for input in 2..8u8 {
            publish(&mut store, input)?;
        }
        let cands = store.candidates(&recipe)?;
        assert!(
            cands.len() >= 30 && cands.len() <= MAX_VARIANTS,
            "expected expanded lookup candidates >= 30, got {}",
            cands.len()
        );
        for key in &keys {
            assert!(
                store.entry_still_present(key),
                "all 30 ring variants should now stay cached"
            );
        }
        // An empty lookup after capacity eviction reports a recipe ghost.
        let ghost_recipe = [78; 32];
        let detail = crate::command::encode_detail(0, b"ok", b"");
        let manifest = Manifest {
            detail: *blake3::hash(&detail).as_bytes(),
            ..Default::default()
        };
        let evicted_key = store
            .commit(
                "Rust compiler",
                &ghost_recipe,
                &manifest,
                &detail,
                500,
                &mut [],
            )?
            .unwrap();
        assert_eq!(store.recipe_ghost(&ghost_recipe), None);
        {
            let mut wg = WriteGuard::begin(&store.env, &store.dir, "evict-for-ghost")?;
            let evicted = index::evict_entries(
                &mut wg.tx,
                &store.tables,
                &store.dir,
                0,
                0,
                now() + 120_000_000,
                false,
            )?;
            assert!(evicted.entries >= 1);
            wg.record_removals(Default::default(), evicted);
            wg.commit_and_sync_now(&store.env, &store.stamps)?;
        }
        assert!(!store.entry_still_present(&evicted_key));
        let ghost = store
            .recipe_ghost(&ghost_recipe)
            .expect("empty lookup should see recipe ghost after eviction");
        assert!(!ghost.newer);
        assert!(
            ghost.says().contains("given up for room"),
            "{}",
            ghost.says()
        );
        Ok(())
    }

    #[test]
    fn damaged_indexes_are_reported_in_stats_and_removed_after_max_age() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cache = dir.path().join("cache");
        let mut store = Store::at(cache.clone())?;
        let stats0 = store.stats(false)?;
        assert_eq!(stats0.damaged_indexes, 0);
        assert_eq!(stats0.damaged_index_bytes, 0);

        let d1 = cache.join("damaged-1000");
        let d1_lck = cache.join("damaged-1000-lck");
        let d1_why = cache.join("damaged-1000.why");
        let d2 = cache.join("damaged-2000");
        let d2_why = cache.join("damaged-2000.why");
        fs::write(&d1, vec![1u8; 4096])?;
        fs::write(&d1_lck, vec![2u8; 512])?;
        fs::write(&d1_why, b"corrupted\n")?;
        fs::write(&d2, vec![3u8; 2048])?;
        fs::write(&d2_why, b"corrupted again\n")?;

        let group1_bytes = 4096 + 512 + b"corrupted\n".len() as u64;
        let group2_bytes = 2048 + b"corrupted again\n".len() as u64;
        let stats1 = store.stats(false)?;
        assert_eq!(stats1.damaged_indexes, 2);
        assert_eq!(stats1.damaged_index_bytes, group1_bytes + group2_bytes);

        let old = SystemTime::now() - Duration::from_secs(DAMAGED_MAX_AGE_SECS + 60);
        let backdate = |p: &Path| -> Result<()> {
            OpenOptions::new().write(true).open(p)?.set_modified(old)?;
            Ok(())
        };

        // Backdating only the main file while its .why sibling is fresh must
        // keep the whole group (rename preserves an old index mtime).
        backdate(&d1)?;
        assert_eq!(
            remove_damaged_indexes(&cache, Some(DAMAGED_MAX_AGE_SECS)),
            0
        );
        assert!(d1.exists() && d1_lck.exists() && d1_why.exists());

        // Once every sibling of group 1 is older than the max age, an inline
        // sweep removes group 1 while leaving fresh group 2 intact.
        backdate(&d1_lck)?;
        backdate(&d1_why)?;
        let sweep = InlineSweep {
            start: 0,
            count: 1,
            grace: 0,
            legacy_pending: false,
        };
        sweep.run(&store)?;
        assert!(!d1.exists() && !d1_lck.exists() && !d1_why.exists());
        assert!(d2.exists() && d2_why.exists());
        let stats2 = store.stats(false)?;
        assert_eq!(stats2.damaged_indexes, 1);
        assert_eq!(stats2.damaged_index_bytes, group2_bytes);

        // `prune(Some(0))` clears remaining damaged indexes immediately.
        let report = store.prune(Some(0))?;
        assert_eq!(report.damaged_bytes, group2_bytes);
        assert!(!d2.exists() && !d2_why.exists());
        let stats3 = store.stats(false)?;
        assert_eq!(stats3.damaged_indexes, 0);
        assert_eq!(stats3.damaged_index_bytes, 0);
        Ok(())
    }

    #[test]
    fn first_look_records_are_not_pushed_to_remote_but_promoted_records_are() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::at(dir.path().join("cache"))?;
        let remote = dir.path().join("remote");
        store.remote = Some(crate::remote::Remote::parse(remote.to_str().unwrap())?);

        let source = dir.path().join("src");
        let bytes = vec![19u8; 2 * CLONE_FLOOR as usize];
        fs::write(&source, &bytes)?;
        let roots = Roots::default();
        let digest = *blake3::hash(&bytes).as_bytes();
        let detail = crate::command::encode_detail(0, b"ok", b"");
        let place = crate::manifest::WORK_AT.to_vec();
        let first_manifest = Manifest {
            outputs: vec![crate::manifest::Output {
                root: crate::roots::TARGET,
                path: "out".into(),
                digest,
                size: bytes.len() as u64,
                mode: 0o644,
                encoding: Encoding::Raw,
            }],
            env: vec![(place.clone(), Some(b"/mnt/work#first".to_vec()))],
            detail: *blake3::hash(&detail).as_bytes(),
            ..Default::default()
        };
        assert!(first_manifest.is_first_look());
        let recipe = [89; 32];
        let mut staged = [store.stage(&source, &roots)?];
        let first_key = store
            .commit("unit", &recipe, &first_manifest, &detail, 11, &mut staged)?
            .unwrap();
        store.flush();
        assert_eq!(
            store
                .stats(false)?
                .counters
                .get("remote_push")
                .copied()
                .unwrap_or(0),
            0,
            "#first records must not be pushed to a remote cache"
        );
        assert!(
            !remote.exists() || fs::read_dir(&remote)?.next().is_none(),
            "remote cache directory must remain empty after committing #first"
        );

        // Promoting the kept record to portable WORK_AT (without #first) does push.
        let mut promoted = first_manifest.clone();
        promoted.env = vec![(place, Some(b"/mnt/work".to_vec()))];
        assert!(!promoted.is_first_look());
        let promoted_key = store
            .commit_beside("unit", &recipe, &first_key, &promoted)?
            .expect("promoted record stored beside");
        store.flush();
        assert_eq!(
            store
                .stats(false)?
                .counters
                .get("remote_push")
                .copied()
                .unwrap_or(0),
            1,
            "promoted portable record must be pushed to the remote cache"
        );
        let remote_reader = crate::remote::Remote::parse(remote.to_str().unwrap())?;
        let remote_candidates = remote_reader.recipe_keys(&recipe)?;
        assert!(
            remote_candidates.contains(&promoted_key) && !remote_candidates.contains(&first_key),
            "remote must hold only promoted key, got {remote_candidates:?}"
        );
        Ok(())
    }

    #[test]
    fn declined_missing_prechecks_and_cleans_prepared_links_outside_writer_lock() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cache = dir.path().join("cache");
        let mut store = Store::at(cache.clone())?;
        let roots = Roots::default();
        let detail = crate::command::encode_detail(0, b"ok", b"");

        // 1. Read-only pre-check returns CommitOutcome::Missing without waiting
        // on index-writer.lock or linking any prepared object files.
        let borrowed_path = dir.path().join("borrowed");
        fs::write(&borrowed_path, b"borrowed-object-bytes")?;
        let borrowed_digest = *blake3::hash(b"borrowed-object-bytes").as_bytes();
        let mut staged = Vec::new();
        let mut outputs = Vec::new();
        for i in 0..40_u32 {
            let path = dir.path().join(format!("priv-{i}"));
            fs::write(&path, format!("private-payload-{i:04}"))?;
            let file = store.stage(&path, &roots)?;
            assert!(file.has_temp());
            outputs.push(crate::manifest::Output {
                root: crate::roots::ABSOLUTE,
                path,
                digest: file.digest,
                size: file.size,
                mode: file.mode,
                encoding: file.encoding,
            });
            staged.push(file);
        }
        outputs.push(crate::manifest::Output {
            root: crate::roots::ABSOLUTE,
            path: borrowed_path.clone(),
            digest: borrowed_digest,
            size: b"borrowed-object-bytes".len() as u64,
            mode: 0o644,
            encoding: Encoding::Raw,
        });
        let manifest = Manifest {
            outputs: outputs.clone(),
            detail: *blake3::hash(&detail).as_bytes(),
            ..Default::default()
        };
        let recipe = [91; 32];
        let obj_paths: Vec<PathBuf> = staged
            .iter()
            .map(|s| object_path(&store.dir, &s.digest, s.packed))
            .collect();

        // Hold index-writer.lock while calling commit_with_missing. A writer
        // acquisition here would deadlock; the RO pre-check must return at once.
        let gate = crate::ofd_lock::OfdLock::lock(&cache, "index-writer", 0)?;
        let precheck = store.commit_with_missing(
            "whole build",
            &recipe,
            &manifest,
            &detail,
            10,
            &mut staged,
            RecordIndex::Plans(&[]),
        )?;
        drop(gate);
        assert!(
            matches!(precheck, CommitOutcome::Missing(ref m) if m == &[borrowed_digest]),
            "RO pre-check must report the missing borrowed digest immediately"
        );
        for (file, obj) in staged.iter().zip(&obj_paths) {
            assert!(file.has_temp(), "private temp must survive RO Missing");
            assert!(
                !obj.exists(),
                "RO Missing must not create prepared link {}",
                obj.display()
            );
        }

        // 2. Racing eviction after RO pre-check (while waiting on the writer):
        // commit the borrowed object first so the publisher passes RO pre-check,
        // parallel-links all 40 prepared files, and queues on index-writer.lock.
        let mut borrowed_staged = [store.stage(&borrowed_path, &roots)?];
        let borrowed_manifest = Manifest {
            outputs: vec![outputs.last().unwrap().clone()],
            detail: *blake3::hash(&detail).as_bytes(),
            ..Default::default()
        };
        let borrowed_key = store
            .commit(
                "Rust compiler",
                &[92; 32],
                &borrowed_manifest,
                &detail,
                5,
                &mut borrowed_staged,
            )?
            .expect("borrowed entry stored");
        assert!(store.has_object(&borrowed_digest));

        // Hold the writer transaction while a worker passes RO pre-check and
        // creates all 40 prepared hard links, then retire the borrowed object
        // inside that writer transaction before releasing the lock.
        let mut wg = WriteGuard::begin(&store.env, &store.dir, "test-race")?;
        let worker_cache = cache.clone();
        let worker_manifest = manifest.clone();
        let worker_detail = detail.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let mut worker_staged = staged;
        let handle = std::thread::spawn(move || {
            let mut worker = Store::at(worker_cache).unwrap();
            let outcome = worker
                .commit_with_missing(
                    "whole build",
                    &recipe,
                    &worker_manifest,
                    &worker_detail,
                    10,
                    &mut worker_staged,
                    RecordIndex::Plans(&[]),
                )
                .unwrap();
            let _ = done_tx.send((outcome, worker_staged));
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !obj_paths.iter().all(|p| p.exists()) {
            assert!(
                std::time::Instant::now() < deadline,
                "worker did not link prepared objects before waiting on writer"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        // Replace one prepared path with a distinct inode to prove
        // PreparedCleanup never removes a concurrent publisher's file.
        let replaced_path = obj_paths[0].clone();
        fs::remove_file(&replaced_path)?;
        fs::write(&replaced_path, b"concurrent-replacement")?;
        // Retire the borrowed entry and its object row before releasing wg.
        let removed =
            index::Removals::retire(&mut wg.tx, &store.tables, &store.dir, &borrowed_key)?;
        assert!(removed.entries > 0);
        wg.record_removals(removed, Default::default());
        wg.commit_synced(&store.env, &store.stamps)?;

        let (raced, mut worker_staged) = done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("worker did not finish after writer release");
        handle.join().unwrap();
        assert!(
            matches!(raced, CommitOutcome::Missing(ref m) if m == &[borrowed_digest]),
            "racing eviction must return Missing without claiming or stalling writer"
        );
        assert_eq!(
            fs::read(&replaced_path)?,
            b"concurrent-replacement",
            "PreparedCleanup must preserve a concurrent replacement inode"
        );
        for obj in &obj_paths[1..] {
            assert!(
                !obj.exists(),
                "PreparedCleanup must remove unclaimed link {}",
                obj.display()
            );
        }
        for file in &worker_staged {
            assert!(file.has_temp(), "private temps must remain for retry");
        }
        // Clean up the synthetic replacement, restage the borrowed file, and
        // confirm the retry commits cleanly.
        fs::remove_file(&replaced_path)?;
        let restaged = store
            .restage_many(&[borrowed_path.as_path()], &roots)
            .pop()
            .unwrap()?;
        worker_staged.push(restaged);
        let stored = store.commit_with_missing(
            "whole build",
            &recipe,
            &manifest,
            &detail,
            10,
            &mut worker_staged,
            RecordIndex::Plans(&[]),
        )?;
        assert!(
            matches!(stored, CommitOutcome::Stored(_)),
            "retry after restaging must store cleanly"
        );
        Ok(())
    }

    #[test]
    fn declined_too_large_cleans_prepared_links_outside_writer_lock() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cache = dir.path().join("cache");
        let mut store = Store::at(cache.clone())?;
        let roots = Roots::default();
        let detail = crate::command::encode_detail(0, b"ok", b"");

        // Commit a 12 KiB object first so the RO pre-check sees it already in
        // `tables.objects` and estimates new bytes below half the 20 KiB budget.
        let shared_path = dir.path().join("shared");
        fs::write(&shared_path, vec![0x5a; 12 * 1024])?;
        let mut shared_staged = [store.stage(&shared_path, &roots)?];
        let shared_manifest = Manifest {
            outputs: vec![crate::manifest::Output {
                root: crate::roots::ABSOLUTE,
                path: shared_path.clone(),
                digest: shared_staged[0].digest,
                size: shared_staged[0].size,
                mode: shared_staged[0].mode,
                encoding: shared_staged[0].encoding,
            }],
            detail: *blake3::hash(&detail).as_bytes(),
            ..Default::default()
        };
        let shared_key = store
            .commit(
                "Rust compiler",
                &[93; 32],
                &shared_manifest,
                &detail,
                5,
                &mut shared_staged,
            )?
            .expect("shared stored");

        // Prepare a second entry carrying a private copy of `shared` plus a
        // fresh 2 KiB private object. With `shared` present, new bytes = 2 KiB
        // (<= 10 KiB half-budget). Once `shared` is evicted while waiting on
        // the writer, new bytes = 14 KiB (> 10 KiB) -> TooLarge inside writer!
        let fresh_path = dir.path().join("fresh");
        fs::write(&fresh_path, vec![0x3c; 2 * 1024])?;
        let shared_copy = store
            .restage_many(&[shared_path.as_path()], &roots)
            .pop()
            .unwrap()?;
        let fresh_copy = store
            .restage_many(&[fresh_path.as_path()], &roots)
            .pop()
            .unwrap()?;
        let fresh_obj = object_path(&store.dir, &fresh_copy.digest, fresh_copy.packed);
        let manifest = Manifest {
            outputs: vec![
                crate::manifest::Output {
                    root: crate::roots::ABSOLUTE,
                    path: shared_path,
                    digest: shared_copy.digest,
                    size: shared_copy.size,
                    mode: shared_copy.mode,
                    encoding: shared_copy.encoding,
                },
                crate::manifest::Output {
                    root: crate::roots::ABSOLUTE,
                    path: fresh_path,
                    digest: fresh_copy.digest,
                    size: fresh_copy.size,
                    mode: fresh_copy.mode,
                    encoding: fresh_copy.encoding,
                },
            ],
            detail: *blake3::hash(&detail).as_bytes(),
            ..Default::default()
        };

        let mut wg = WriteGuard::begin(&store.env, &store.dir, "test-toolarge")?;
        let worker_cache = cache.clone();
        let worker_manifest = manifest.clone();
        let worker_detail = detail.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let mut worker = Store::at(worker_cache).unwrap();
            worker.env_limit = Some(20 * 1024);
            let mut batch = vec![shared_copy, fresh_copy];
            let outcome = worker
                .commit_with_missing(
                    "whole build",
                    &[94; 32],
                    &worker_manifest,
                    &worker_detail,
                    10,
                    &mut batch,
                    RecordIndex::Plans(&[]),
                )
                .unwrap();
            let _ = done_tx.send((outcome, batch));
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !fresh_obj.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "worker did not link fresh object before waiting on writer"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let removed = index::Removals::retire(&mut wg.tx, &store.tables, &store.dir, &shared_key)?;
        assert!(removed.entries > 0);
        wg.record_removals(removed, Default::default());
        wg.commit_synced(&store.env, &store.stamps)?;

        let (outcome, batch) = done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("worker did not finish TooLarge decline");
        handle.join().unwrap();
        assert!(
            matches!(outcome, CommitOutcome::TooLarge),
            "evicted shared object must trigger TooLarge inside writer"
        );
        assert!(
            !fresh_obj.exists(),
            "TooLarge rollback must remove prepared link outside writer lock"
        );
        assert!(batch.iter().all(Staged::has_temp));
        Ok(())
    }

    #[test]
    fn group_rollback_unlinks_claimed_objects_before_waking_followers() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cache = dir.path().join("cache");
        let mut store = Store::at(cache.clone())?;
        let roots = Roots::default();

        // 1. A follower in `group()` that claims a prepared link into `guard`
        // and then fails must never be woken before `guard` unlinks that link
        // under the writer lock.
        let file_path = dir.path().join("follower.d");
        fs::write(&file_path, b"follower-dep-info-bytes")?;
        let staged = store.stage(&file_path, &roots)?;
        let prepared = PreparedObject::link(&store.objects, &cache, &staged)?;
        let obj_path = prepared.path.clone();
        assert!(obj_path.exists());

        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        let (checked_tx, checked_rx) = std::sync::mpsc::channel();
        let watcher_path = obj_path.clone();
        let watcher_cache = cache.clone();
        let watcher = std::thread::spawn(move || {
            assert!(
                reply_rx.recv().is_err(),
                "rolled-back group must drop follower sender without replying"
            );
            // At the exact instant the follower wakes, the rollback unlink and
            // writer lock release must both already have finished.
            assert!(
                !watcher_path.exists(),
                "claimed prepared link must be unlinked before waking follower"
            );
            assert!(
                crate::ofd_lock::OfdLock::try_lock(&watcher_cache, "index-writer", 0)
                    .unwrap()
                    .is_some(),
                "index writer lock must be released before waking follower"
            );
            let _ = checked_tx.send(());
        });

        let wg = WriteGuard::begin(&store.env, &store.dir, "publish")?;
        let mut queue = None;
        let err = store.group(
            wg,
            None,
            vec![JointWrite::Publish {
                limit: store.budget()?,
                apply: Box::new(move |store, wg, guard| {
                    assert!(prepared.claim(&wg.tx, &store.tables, guard)?);
                    anyhow::bail!("simulated follower failure after claiming link")
                }),
                reply: reply_tx,
            }],
            &[],
            &mut queue,
        );
        assert!(err.is_err());
        checked_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("follower wakeup check did not complete");
        watcher.join().unwrap();

        // 2. Two concurrent `Plans` units sharing an identical output (such as
        // two binary crates' 0-byte `.rmeta` files) must leave every committed
        // object intact on disk even if a colliding pre-link triggers `group()`
        // rollback and retry.
        let detail = crate::command::encode_detail(0, b"ok", b"");
        let empty = dir.path().join("empty.rmeta");
        fs::write(&empty, b"")?;
        let app_d = dir.path().join("app.d");
        fs::write(&app_d, b"app-dep-info")?;
        let tool_d = dir.path().join("tool.d");
        fs::write(&tool_d, b"tool-dep-info")?;

        let shared = Arc::new(SharedStamps::new());
        let mut s_tool = Store::at(cache.clone())?;
        s_tool.shared = Some(Arc::clone(&shared));
        let mut s_app = Store::at(cache.clone())?;
        s_app.shared = Some(Arc::clone(&shared));

        let mut tool_staged = vec![
            s_tool.stage(&tool_d, &roots)?,
            s_tool.stage(&empty, &roots)?,
        ];
        let mut app_staged = vec![s_app.stage(&app_d, &roots)?, s_app.stage(&empty, &roots)?];
        let make_manifest = |paths: &[&Path], staged: &[Staged]| Manifest {
            outputs: paths
                .iter()
                .zip(staged)
                .map(|(p, s)| crate::manifest::Output {
                    root: crate::roots::ABSOLUTE,
                    path: p.to_path_buf(),
                    digest: s.digest,
                    size: s.size,
                    mode: s.mode,
                    encoding: s.encoding,
                })
                .collect(),
            detail: *blake3::hash(&detail).as_bytes(),
            ..Default::default()
        };
        let tool_manifest = make_manifest(&[&tool_d, &empty], &tool_staged);
        let app_manifest = make_manifest(&[&app_d, &empty], &app_staged);
        let app_d_obj = object_path(&cache, &app_staged[0].digest, app_staged[0].packed);
        let tool_d_obj = object_path(&cache, &tool_staged[0].digest, tool_staged[0].packed);
        let empty_obj = object_path(&cache, &app_staged[1].digest, app_staged[1].packed);

        let gate = crate::ofd_lock::OfdLock::lock(&cache, "index-writer", 0)?;
        let d_tool = detail.clone();
        let d_app = detail.clone();
        let h_tool = std::thread::spawn(move || {
            s_tool.commit_with_missing(
                "Rust compiler",
                &[101; 32],
                &tool_manifest,
                &d_tool,
                10,
                &mut tool_staged,
                RecordIndex::Plans(&[]),
            )
        });
        let h_app = std::thread::spawn(move || {
            s_app.commit_with_missing(
                "Rust compiler",
                &[102; 32],
                &app_manifest,
                &d_app,
                10,
                &mut app_staged,
                RecordIndex::Plans(&[]),
            )
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !(app_d_obj.exists() && tool_d_obj.exists() && empty_obj.exists()) {
            assert!(
                std::time::Instant::now() < deadline,
                "concurrent units did not prepare object links"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        drop(gate);
        assert!(matches!(h_tool.join().unwrap()?, CommitOutcome::Stored(_)));
        assert!(matches!(h_app.join().unwrap()?, CommitOutcome::Stored(_)));
        assert!(app_d_obj.exists(), "app.d object must stay on disk");
        assert!(tool_d_obj.exists(), "tool.d object must stay on disk");
        assert!(empty_obj.exists(), "shared empty object must stay on disk");
        Ok(())
    }

    #[test]
    fn prepared_cleanup_preserves_refill_of_indexed_object() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cache = dir.path().join("cache");
        let mut store = Store::at(cache.clone())?;
        let roots = Roots::default();
        let detail = crate::command::encode_detail(0, b"ok", b"");

        // Commit a live object `refill` and a borrowed object `borrowed`.
        let refill_path = dir.path().join("refill");
        fs::write(&refill_path, b"live-indexed-refill-bytes")?;
        let mut refill_init = [store.stage(&refill_path, &roots)?];
        let refill_obj = object_path(&cache, &refill_init[0].digest, refill_init[0].packed);
        let refill_manifest = Manifest {
            outputs: vec![crate::manifest::Output {
                root: crate::roots::ABSOLUTE,
                path: refill_path.clone(),
                digest: refill_init[0].digest,
                size: refill_init[0].size,
                mode: refill_init[0].mode,
                encoding: refill_init[0].encoding,
            }],
            detail: *blake3::hash(&detail).as_bytes(),
            ..Default::default()
        };
        store
            .commit(
                "Rust compiler",
                &[103; 32],
                &refill_manifest,
                &detail,
                5,
                &mut refill_init,
            )?
            .expect("refill stored");

        let borrowed_path = dir.path().join("borrowed");
        fs::write(&borrowed_path, b"borrowed-bytes-to-evict")?;
        let mut borrowed_init = [store.stage(&borrowed_path, &roots)?];
        let borrowed_digest = borrowed_init[0].digest;
        let borrowed_manifest = Manifest {
            outputs: vec![crate::manifest::Output {
                root: crate::roots::ABSOLUTE,
                path: borrowed_path.clone(),
                digest: borrowed_init[0].digest,
                size: borrowed_init[0].size,
                mode: borrowed_init[0].mode,
                encoding: borrowed_init[0].encoding,
            }],
            detail: *blake3::hash(&detail).as_bytes(),
            ..Default::default()
        };
        let borrowed_key = store
            .commit(
                "Rust compiler",
                &[104; 32],
                &borrowed_manifest,
                &detail,
                5,
                &mut borrowed_init,
            )?
            .expect("borrowed stored");

        // Simulate `discard_rejected` vacating `refill_obj` while keeping its
        // live row in `tables.objects`.
        fs::remove_file(&refill_obj)?;
        assert!(!refill_obj.exists());

        // Stage a fresh entry carrying a private copy of `refill`, an unindexed
        // `fresh` object, and the borrowed object (no private copy).
        let fresh_path = dir.path().join("fresh");
        fs::write(&fresh_path, b"unindexed-fresh-bytes")?;
        let refill_copy = store
            .restage_many(&[refill_path.as_path()], &roots)
            .pop()
            .unwrap()?;
        let fresh_copy = store
            .restage_many(&[fresh_path.as_path()], &roots)
            .pop()
            .unwrap()?;
        let fresh_obj = object_path(&cache, &fresh_copy.digest, fresh_copy.packed);
        let manifest = Manifest {
            outputs: vec![
                crate::manifest::Output {
                    root: crate::roots::ABSOLUTE,
                    path: refill_path,
                    digest: refill_copy.digest,
                    size: refill_copy.size,
                    mode: refill_copy.mode,
                    encoding: refill_copy.encoding,
                },
                crate::manifest::Output {
                    root: crate::roots::ABSOLUTE,
                    path: fresh_path,
                    digest: fresh_copy.digest,
                    size: fresh_copy.size,
                    mode: fresh_copy.mode,
                    encoding: fresh_copy.encoding,
                },
                crate::manifest::Output {
                    root: crate::roots::ABSOLUTE,
                    path: borrowed_path,
                    digest: borrowed_digest,
                    size: b"borrowed-bytes-to-evict".len() as u64,
                    mode: 0o644,
                    encoding: Encoding::Raw,
                },
            ],
            detail: *blake3::hash(&detail).as_bytes(),
            ..Default::default()
        };

        // Hold the writer while the worker passes RO pre-check and creates
        // prepared links for both `refill` (filling the vacant indexed slot)
        // and `fresh` (unindexed), then retire `borrowed` so the worker
        // declines inside the writer and runs `PreparedCleanup` outside it.
        let mut wg = WriteGuard::begin(&store.env, &store.dir, "test-refill")?;
        let worker_cache = cache.clone();
        let worker_manifest = manifest.clone();
        let worker_detail = detail.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let mut worker = Store::at(worker_cache).unwrap();
            let mut batch = vec![refill_copy, fresh_copy];
            let outcome = worker
                .commit_with_missing(
                    "whole build",
                    &[105; 32],
                    &worker_manifest,
                    &worker_detail,
                    10,
                    &mut batch,
                    RecordIndex::Plans(&[]),
                )
                .unwrap();
            let _ = done_tx.send(outcome);
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !(refill_obj.exists() && fresh_obj.exists()) {
            assert!(
                std::time::Instant::now() < deadline,
                "worker did not link refill and fresh objects"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let removed =
            index::Removals::retire(&mut wg.tx, &store.tables, &store.dir, &borrowed_key)?;
        assert!(removed.entries > 0);
        wg.record_removals(removed, Default::default());
        wg.commit_synced(&store.env, &store.stamps)?;

        let outcome = done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("worker did not finish decline");
        handle.join().unwrap();
        assert!(matches!(outcome, CommitOutcome::Missing(ref m) if m == &[borrowed_digest]));
        assert!(
            refill_obj.exists(),
            "PreparedCleanup must preserve a link that refilled an indexed object"
        );
        assert!(
            !fresh_obj.exists(),
            "PreparedCleanup must still unlink unindexed prepared links"
        );
        Ok(())
    }
}
