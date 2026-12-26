//! Fixed-size, lock-free memory-mapped 8-way set-associative file digest cache
//! (`stamps-v3.cache`).
//!
//! Replaces SQLite's unbounded `stamps` table completely:
//! - Fixed disk/RAM ceiling (default 128 MiB = 1,048,576 × 128-byte slots,
//!   allocated lazily via sparse 4 KiB pages on Linux so small test caches use
//!   only a few hundred KiB on disk).
//! - Zero GC, zero WAL, zero writer locks, zero fsyncs: writing into a full
//!   8-way bucket evicts the least-recently-seen slot inline.
//! - Shared across all concurrent Jato processes in a single Linux page-cache
//!   mapping with lock-free atomic seqlock reads. An interrupted write costs
//!   one way in that bucket. A full bucket can always miss safely.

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
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAGIC: u64 = u64::from_le_bytes(*b"JATOSTP3");
const HEADER_BYTES: usize = 4096;
const WAYS: usize = 8;
const SLOT_BYTES: usize = 128;
const MIN_STAMPS_MB: usize = 1;
const MAX_STAMPS_MB: usize = 2048;

/// Virtual device tag for caching `raw_file_digest -> session_independent_rlib_digest`
/// inside the same lock-free `StampCache` (bits 32..63 are unused by kernel `dev_t`;
/// strictly disjoint from `cas::RLIB_STAMP_BIT = 1 << 62`).
const RLIB_RAW_MAP_DEV: u64 = 1u64 << 61;
/// A whole-build key maps to a checkout or target location hint.
const BUILD_LOCATION_DEV: u64 = 1u64 << 60;
/// A deferred automatic sweep measurement. Never used to validate files.
const SWEEP_DEV: u64 = 1u64 << 59;
/// A digest with the paths of a particular build replaced by marks.
const PLACED_DEV: u64 = 1u64 << 58;
/// Verified stored object digest of a live path-bearing output.
const MARKED_OUTPUT_DEV: u64 = 1u64 << 57;
/// A whole build and a workspace path map to the file digest in the record.
/// Bit 56 is reserved for settled file stamps on coarse clocks.
const BUILD_INPUT_DEV: u64 = 1u64 << 55;
/// Per-recipe counter for 1-in-8 probe saves of compiler state whose saved
/// state has never been given. Never used to validate files.
const STATE_PROBE_DEV: u64 = 1u64 << 54;
/// The names in a directory, by the directory's own stamp.
const LISTING_DEV: u64 = 1u64 << 53;
/// When a target directory was last looked through for files nothing names.
const LEFTOVERS_DEV: u64 = 1u64 << 52;
/// Whether a file of these contents holds the name of Cargo's marker for a
/// primary package, by the digest of the contents.
const MARKER_DEV: u64 = 1u64 << 51;

// Keep the static slots, runtime lookup and display names in one list.
// Writers already know their slots and need no name lookup after commit.
macro_rules! counters {
    ($($key:ident),+ $(,)?) => {
        #[allow(non_camel_case_types)]
        #[repr(usize)]
        pub(crate) enum Counter { $($key),+ }

        pub const COUNTER_NAMES: &[&str] = &[$(stringify!($key)),+];

        #[inline]
        pub fn counter_slot(name: &str) -> Option<usize> {
            match name {
                $(stringify!($key) => Some(Counter::$key as usize),)+
                _ => MORE_COUNTERS
                    .iter()
                    .position(|more| *more == name)
                    .map(|at| MAX_COUNTERS + at),
            }
        }
    };
}

// APPEND ONLY. Slot numbers are persisted across upgrades in the
// lock-free header of stamps-v3.cache.
counters! {
    hit,
    miss,
    uncacheable,
    saved_ms,
    stored,
    continued,
    queued,
    queued_ms,
    build_hit,
    build_miss,
    build_stored,
    build_left_to_cargo,
    build_near,
    build_seeded,
    build_continued,
    build_doubted,
    build_replanned,
    build_uncacheable,
    ra_seeded,
    tool_hit,
    tool_miss,
    tool_stored,
    tool_uncacheable,
    script_hit,
    script_miss,
    script_stored,
    script_uncacheable,
    test_hit,
    test_miss,
    test_stored,
    test_uncacheable,
    test_build_rechecked,
    test_event_limit,
    test_failed,
    test_forced,
    test_incomplete,
    test_input,
    test_network,
    test_output_limit,
    test_process_table,
    test_side_effect,
    test_socket,
    test_storage,
    test_survivor,
    test_unobserved,
    remote_hit,
    remote_push,
    incremental_swept_dirs,
    incremental_swept_bytes,
    noted,
    reported,
    hashed_bytes,
    restored_bytes,
    pinned,
    coalesced,
    damaged,
    state_saved,
    state_given,
    query_hit,
    query_miss,
    query_stored,
    query_uncacheable,
    unobserved,
    diag_direct,
    diag_cargo,
    direct_exec,
    diag_fb_no_plan,
    diag_fb_missing_pkg,
    diag_fb_unmapped,
    diag_fb_test_harness,
    diag_fb_upstream_plan,
    diag_fb_proc_macro,
    diag_fb_guard,
    diag_fb_missing_cas,
    diag_fb_rustc_extern,
    diag_fb_rustc_failed,
    diag_fb_uncovered,
    diag_fb_forced,
    diag_rmeta_hit,
    diag_inc_seeded,
    coalesce_waits,
    coalesce_wait_ms,
    diag_fb_rustc_inc,
    diag_verdict_hit,
    load_throttled,
    load_throttled_ms,
    direct_test_direct,
    direct_test_clean,
    direct_test_unit_hit,
    direct_test_cargo,
    evicted_reasked_1h,
    build_evicted_reasked_1h,
    unverified_ws_dep_fallback,
    state_variant_saved,
    state_older_given,
    state_clone_bytes,
    state_warm_given,
    direct_test_pipelined,
    index_writes,
    index_wait_us,
    index_held_us,
    index_commit_us,
    index_sync_us,
    index_long_waits,
    index_long_holds,
    index_publish_us,
    index_syncs,
    index_forced_syncs,
    index_sync_failures,
    left_to_cargo_edit_window,
    left_to_cargo_busy,
    left_to_cargo_no_prior,
    left_to_cargo_diverged,
    left_to_cargo_non_compiler,
    left_to_cargo_evicted,
    left_to_cargo_pinned,
    left_to_cargo_locked,
    left_to_cargo_disabled,
    left_to_cargo_other,
    left_to_cargo_unreadable,
    left_to_cargo_no_parts,
    diag_slow_goal,
    scratch_swept_entries,
    scratch_swept_bytes,
    dt_fb_no_binding,
    dt_fb_no_plan,
    dt_fb_upstream_plan,
    dt_fb_guard,
    dt_fb_build_script,
    dt_fb_proc_macro,
    dt_fb_missing_cas,
    dt_fb_rustc_extern,
    dt_fb_rustc_inc,
    dt_fb_rustc_failed,
    dt_fb_other,
    compiler_mark_busy,
    index_begin_us,
    index_claim_us,
    index_check_us,
    index_insert_us,
    index_link_us,
    index_storage_us,
    index_trim_us,
    index_unlinks,
    index_unlink_us,
    index_close_us,
    index_transferred,
    state_renewal_deferred,
    index_reason_busy,
    index_reason_batched,
    tool_declined_incomplete,
    tool_declined_probe,
    tool_declined_read,
    tool_declined_update,
    tool_declined_removed,
    tool_declined_name,
    tool_declined_other,
    index_publish_joined,
    index_publish_retry,
    index_evict_rows,
    index_evict_extra_rows,
    index_evict_extended,
    index_evict_extra_entries,
    index_deferred_unlinks,
    index_deferred_unlink_us,
    diag_fb_targets,
    diag_fb_build_script,
    diag_fb_plan_graph,
    diag_fb_other,
    metadata_link_checks,
    metadata_link_wait_us,
    metadata_link_rechecks,
    metadata_link_hits,
    diag_fb_selection,
    diag_upstream_direct_artifact,
    diag_upstream_transitive_artifact,
    diag_upstream_unverified_artifact,
    diag_upstream_external_path,
    diag_upstream_missing_live_artifact,
    diag_upstream_conflicting_digests,
    diag_upstream_compiler_read,
    index_evict_resumed,
    index_plan_joined,
    index_plan_retry,
    index_elapsed_syncs,
    index_commit_syncs,
    index_sync_retries,
    index_evict_deferred,
    index_retire_slot_waits,
    index_retire_slot_wait_us,
    index_worker_syncs,
    index_flushes,
    hidden_again,
}

/// The table above is full: the counts of misses follow it. These are kept
/// where the last writer classes would have been, and their slots go on
/// from `MAX_COUNTERS`. APPEND ONLY as well.
const MORE_COUNTERS: &[&str] = &[
    "build_kept_here",
    "kept_record_used",
    "state_from_checkout",
    "state_held_elsewhere",
    "attic_hit",
    "attic_ms",
    "attic_saved_ms",
    "attic_stored",
    "attic_stored_bytes",
    "attic_removed",
    "debug_leftovers",
    "debug_leftovers_bytes",
    "programs_packed",
    "programs_packed_bytes",
    "primary_unnamed",
    "index_room_unlinks",
    "index_room_unlink_us",
];
const MORE_SLOTS: usize = 24;
const _: () = assert!(MORE_COUNTERS.len() <= MORE_SLOTS);

/// The names of all counters that have a slot.
pub fn counter_names() -> impl Iterator<Item = &'static str> {
    COUNTER_NAMES.iter().chain(MORE_COUNTERS).copied()
}

// All v3 stores reserve and initially zero the full header page.
// Extending the trailing array keeps every old offset and the first
// digest bucket at byte 4096.
const MAX_COUNTERS: usize = 256;
/// Count one primary cause per Cargo pass, with the same labels as
/// upstream_reason in a single diagnostic. Never key a counter by a path.
pub(crate) const UPSTREAM_COUNTERS: &[(&str, &str)] = &[
    ("direct_artifact", "diag_upstream_direct_artifact"),
    ("transitive_artifact", "diag_upstream_transitive_artifact"),
    ("unverified_artifact", "diag_upstream_unverified_artifact"),
    ("external_path", "diag_upstream_external_path"),
    (
        "missing_live_artifact",
        "diag_upstream_missing_live_artifact",
    ),
    ("conflicting_digests", "diag_upstream_conflicting_digests"),
    ("compiler_read", "diag_upstream_compiler_read"),
];

// One detail per counted DirectTest guard or upstream failure. The slot
// numbers are shared by all Jato versions using this v3 stamp file.
macro_rules! test_fallbacks {
    ($($parent:literal, $prefix:literal => { $($name:ident = $slot:literal: $label:literal),+ $(,)? })+) => {
        #[derive(Clone, Copy)]
        #[repr(usize)]
        pub(crate) enum TestFallback {
            $($($name = $slot,)+)+
        }

        impl TestFallback {
            pub const ALL: &[Self] = &[$($(Self::$name,)+)+];

            /// Existing counter, detail counter and path-free display label.
            pub const fn names(self) -> (&'static str, &'static str, &'static str) {
                match self {
                    $($(Self::$name => ($parent, concat!($prefix, $label), $label),)+)+
                }
            }
        }
    };
}

test_fallbacks! {
    "dt_fb_upstream_plan", "dt_upstream_" => {
        BinaryBinding = 0: "binary_binding",
        DirectExtern = 1: "direct_extern",
        TransitiveDep = 2: "transitive_dep",
        UnverifiedMaterialization = 3: "unverified_materialization",
        ConflictingDigests = 4: "conflicting_digests",
        LiveShadow = 5: "live_shadow",
        CompilerRead = 6: "compiler_read",
    }
    "dt_fb_guard", "dt_guard_" => {
        Binding = 7: "binding",
        TargetInventory = 8: "target_inventory",
        Discovery = 9: "discovery",
        Closure = 10: "closure",
        DepManifest = 11: "dep_manifest",
        LegacyScript = 12: "legacy_script",
    }
}

// Producer codes are persisted in the index. Append only. Each group
// grows down from the end of the reserved stamp counters so pre-existing
// names, offsets and the first stamp bucket stay put.
const PRODUCERS: &[&str] = &[
    "unknown",
    "Rust compiler",
    "Rust test harness",
    "compiler probe",
    "native tool",
    "build script",
    "test run",
    "whole build",
    "saved state",
    crate::incremental::PRODUCER,
    "remote fetch",
];
const PER_KIND: usize = 4;
// Keep all 13 sets of original churn counters at their existing
// offsets. Count empty lookups separately in the preceding zeroed slots.
const MISSES_END: usize = MAX_COUNTERS - PER_KIND * 13;
const _: () = assert!(COUNTER_NAMES.len() + PRODUCERS.len() <= MISSES_END);

fn recipe_miss_slot(code: usize) -> usize {
    MISSES_END - 1 - code
}

fn churn_start(code: usize) -> usize {
    MAX_COUNTERS - (code + 1) * PER_KIND
}

/// The position among the producers that a stored code stands for.
pub(crate) fn producer_index(code: u8) -> usize {
    if (code as usize) < PRODUCERS.len() {
        code as usize
    } else {
        0
    }
}

pub(crate) fn producer_names() -> &'static [&'static str] {
    PRODUCERS
}

pub(crate) fn producer_code(producer: &str) -> u8 {
    PRODUCERS
        .iter()
        .position(|&kind| kind == producer)
        .unwrap_or(0) as u8
}

#[derive(Default, Debug)]
pub(crate) struct RemovalTotals([(u64, u64); PRODUCERS.len()]);

impl RemovalTotals {
    pub fn record(&mut self, tag: &[u8], bytes: u64) {
        let code = match tag {
            [code] if (*code as usize) < PRODUCERS.len() => *code as usize,
            _ => 0,
        };
        self.0[code].0 += 1;
        self.0[code].1 += bytes;
    }

    pub fn merge(&mut self, earlier: &Self) {
        for (total, prior) in self.0.iter_mut().zip(&earlier.0) {
            total.0 += prior.0;
            total.1 += prior.1;
        }
    }

    pub fn publish(&self, stamps: &StampCache, reason: RemovalReason) {
        let header = stamps.header();
        for (code, &(entries, bytes)) in self.0.iter().enumerate() {
            if entries == 0 {
                continue;
            }
            let group = &header.removals[code];
            let (count, charge) = match reason {
                RemovalReason::Capacity => {
                    let start = churn_start(code);
                    (&header.counters[start + 2], &header.counters[start + 3])
                }
                RemovalReason::Superseded => (&group.superseded, &group.superseded_bytes),
                RemovalReason::Retired => (&group.retired, &group.retired_bytes),
            };
            count.fetch_add(entries, Ordering::Relaxed);
            charge.fetch_add(bytes, Ordering::Relaxed);
        }
    }
}

pub(crate) enum RemovalReason {
    Capacity,
    Superseded,
    Retired,
}

#[repr(C)]
struct RemovalCounters {
    superseded: AtomicU64,
    superseded_bytes: AtomicU64,
    retired: AtomicU64,
    retired_bytes: AtomicU64,
}

#[derive(serde::Serialize)]
pub(crate) struct Churn {
    pub published: u64,
    pub reasked_1h: u64,
    pub recipe_misses_1h: u64,
    pub evicted: u64,
    pub evicted_bytes: u64,
    pub superseded: u64,
    pub superseded_bytes: u64,
    pub retired: u64,
    pub retired_bytes: u64,
}

#[cfg(test)]
thread_local! {
    pub(crate) static COARSE_TEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(crate) static SYNC_TIME: std::cell::Cell<Option<Duration>> = const { std::cell::Cell::new(None) };
}

// Linux 6.13 introduced multigrain timestamps. Only filesystems
// opting in supply them. The devices of the cache, the workspace and
// the target directory are looked up once, so the fast path needs
// neither a path search nor a system call per input. Every Btrfs
// subvolume is a device of its own. Other devices follow the
// coarse-clock rule. A process that sees more of them than fit, a
// server for many worktrees, forgets the first.
static MULTIGRAIN_DEVICES: [AtomicU64; 32] = [const { AtomicU64::new(0) }; 32];
static FORGET_NEXT: AtomicU64 = AtomicU64::new(0);

fn supports_multigrain() -> bool {
    static FINE: OnceLock<bool> = OnceLock::new();
    *FINE.get_or_init(|| {
        let mut uts: libc::utsname = unsafe { std::mem::zeroed() };
        if !cfg!(target_os = "linux") || unsafe { libc::uname(&raw mut uts) } != 0 {
            return false;
        }
        let release = unsafe { std::ffi::CStr::from_ptr(uts.release.as_ptr()) }.to_string_lossy();
        let mut parts = release
            .split(['.', '-'])
            .map(|p| p.parse::<u32>().unwrap_or(0));
        (parts.next().unwrap_or(0), parts.next().unwrap_or(0)) >= (6, 13)
    })
}

fn note_clock(file: &fs::File, dev: u64) {
    note_device(dev, |stat| unsafe { libc::fstatfs(file.as_raw_fd(), stat) });
}

/// As [`note_clock`], for a directory whose files are about to be looked
/// at. It is not opened: an observer above would take that for a reading.
pub(crate) fn note_clock_at(dir: &Path) {
    use std::os::unix::ffi::OsStrExt;
    if !supports_multigrain() {
        return;
    }
    if let Ok(meta) = fs::metadata(dir)
        && let Ok(name) = std::ffi::CString::new(dir.as_os_str().as_bytes())
    {
        note_device(meta.dev(), |stat| unsafe {
            libc::statfs(name.as_ptr(), stat)
        });
    }
}

fn note_device(dev: u64, look: impl FnOnce(*mut libc::statfs) -> libc::c_int) {
    if !supports_multigrain() || dev == 0 || known_multigrain(dev) {
        return;
    }
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    if look(&raw mut stat) != 0
        || !matches!(stat.f_type, libc::BTRFS_SUPER_MAGIC | libc::XFS_SUPER_MAGIC)
    {
        return;
    }
    for known in &MULTIGRAIN_DEVICES {
        match known.compare_exchange(0, dev, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return,
            Err(there) if there == dev => return,
            Err(_) => (),
        }
    }
    let at = FORGET_NEXT.fetch_add(1, Ordering::Relaxed) as usize % MULTIGRAIN_DEVICES.len();
    MULTIGRAIN_DEVICES[at].store(dev, Ordering::Relaxed);
}

#[inline]
fn known_multigrain(dev: u64) -> bool {
    MULTIGRAIN_DEVICES
        .iter()
        .map(|known| known.load(Ordering::Relaxed))
        .take_while(|known| *known != 0)
        .any(|known| known == dev)
}

#[inline]
fn multigrain(dev: u64) -> bool {
    #[cfg(test)]
    if COARSE_TEST.get() {
        return false;
    }
    known_multigrain(dev & !(crate::cas::RLIB_STAMP_BIT | LISTING_DEV))
}

#[inline]
fn shared_key(mut stamp: Stamp) -> Option<Stamp> {
    // Derived keys use the timestamps for digest bytes. An rlib
    // stamp, even when tagged, still describes a physical file.
    if matches!(
        stamp.dev,
        RLIB_RAW_MAP_DEV
            | BUILD_LOCATION_DEV
            | BUILD_INPUT_DEV
            | STATE_PROBE_DEV
            | SWEEP_DEV
            | LEFTOVERS_DEV
            | MARKER_DEV
            | PLACED_DEV
            | MARKED_OUTPUT_DEV
    ) || multigrain(stamp.dev)
    {
        return Some(stamp);
    }
    if !old_enough(stamp) {
        return None;
    }
    // An earlier process might have cached a digest from the first
    // write in this tick, before a second write got the same stamp.
    // Waiting to read it does not make that digest trustworthy. Use
    // a separate tag even after the stamp has aged. Leave the bucket
    // alone so these versions compete for the same eight slots.
    const SETTLED: u64 = 1 << 56;
    stamp.dev |= SETTLED;
    Some(stamp)
}

/// A fresh file on a coarse clock can change again with the same
/// stamp. This applies to shared memory and to a single Cargo invocation.
#[inline]
pub(crate) fn stamp_at_rest(stamp: Stamp) -> bool {
    multigrain(stamp.dev) || old_enough(stamp)
}

#[inline]
fn old_enough(stamp: Stamp) -> bool {
    old_enough_at(stamp, SystemTime::now())
}

#[cfg(target_os = "linux")]
pub(crate) fn stamp_at_rest_by(stamp: Stamp, start: SystemTime) -> bool {
    multigrain(stamp.dev) || old_enough_at(stamp, start)
}

#[inline]
fn old_enough_at(stamp: Stamp, at: SystemTime) -> bool {
    let now = at.duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    now as i128 - stamp.mtime.max(stamp.ctime) as i128 >= 50_000_000
}

/// Tests of an already cached digest need a file that can be cached.
/// On a coarse clock this is after the last write or hard link, before
/// the first attempt to remember the digest.
#[cfg(test)]
pub(crate) fn wait_for_stable_stamp(path: &std::path::Path) {
    let stamp = Stamp::of(&fs::metadata(path).unwrap());
    if !stamp_at_rest(stamp) {
        std::thread::sleep(std::time::Duration::from_millis(60));
        assert!(
            stamp_at_rest(stamp),
            "fixture still has a fresh stamp: {path:?}"
        );
    }
}

/// Construct a collision-free virtual `Stamp` key from a 256-bit raw object
/// digest for caching `raw_digest -> session-independent rlib_digest`.
#[inline]
pub fn rlib_by_raw_key(raw: &Digest) -> Stamp {
    digest_stamp(RLIB_RAW_MAP_DEV, raw)
}

/// The entries of a directory as they were when it had this stamp. The
/// times stay in it: a directory that changed a moment ago is no more
/// remembered than such a file.
pub fn listing_key(directory: Stamp) -> Stamp {
    Stamp {
        dev: directory.dev | LISTING_DEV,
        ..directory
    }
}

/// The same bytes can be generated text for one build and literal
/// input for another. Mirror the ordered substitutions in Roots::mark.
/// Only a dep-* name permits rewriting a binary Cargo fingerprint.
pub fn placed_key(raw: &Digest, roots: &crate::roots::Roots, cargo_dep: bool) -> Stamp {
    let mut h = blake3::Hasher::new();
    h.update(raw);
    h.update(&[u8::from(cargo_dep)]);
    digest_stamp(PLACED_DEV, &with_roots(h, roots))
}

/// A marked output must still have the exact physical stamp that was
/// verified, interpreted with the same encoding and path spellings.
pub fn marked_output_key(
    stamp: Stamp,
    roots: &crate::roots::Roots,
    encoding: crate::manifest::Encoding,
) -> Option<Stamp> {
    // Once hashed with the roots this becomes a derived key, with
    // no file times left to check. Settle and tag the file first.
    Some(marked_key(shared_key(stamp)?, roots, encoding))
}

fn marked_key(
    stamp: Stamp,
    roots: &crate::roots::Roots,
    encoding: crate::manifest::Encoding,
) -> Stamp {
    let mut h = blake3::Hasher::new();
    h.update(&stamp.dev.to_le_bytes());
    h.update(&stamp.ino.to_le_bytes());
    h.update(&stamp.size.to_le_bytes());
    h.update(&stamp.mtime.to_le_bytes());
    h.update(&stamp.ctime.to_le_bytes());
    h.update(&[encoding as u8]);
    digest_stamp(MARKED_OUTPUT_DEV, &with_roots(h, roots))
}

fn with_roots(mut h: blake3::Hasher, roots: &crate::roots::Roots) -> Digest {
    for (id, spelling) in roots.spellings() {
        h.update(&[id]);
        h.update(&(spelling.len() as u64).to_le_bytes());
        h.update(spelling);
    }
    *h.finalize().as_bytes()
}

pub fn build_input_key(key: &Digest, path: &Digest) -> Stamp {
    let mut hash = blake3::Hasher::new();
    hash.update(key);
    hash.update(path);
    digest_stamp(BUILD_INPUT_DEV, hash.finalize().as_bytes())
}

pub fn build_location_key(key: &Digest) -> Stamp {
    digest_stamp(BUILD_LOCATION_DEV, key)
}

pub fn state_probe_key(recipe: &Digest) -> Stamp {
    digest_stamp(STATE_PROBE_DEV, recipe)
}

pub fn sweep_key(target: &std::path::Path) -> Option<Stamp> {
    target_key(SWEEP_DEV, "jato pending target usage v1", target)
}

pub fn leftovers_key(target: &std::path::Path) -> Option<Stamp> {
    target_key(LEFTOVERS_DEV, "jato debug leftovers v1", target)
}

pub fn packed_key(target: &std::path::Path) -> Option<Stamp> {
    target_key(LEFTOVERS_DEV, "jato packed programs v1", target)
}

/// A program as it was when it was to be compressed.
pub fn tried_key(meta: &std::fs::Metadata) -> Stamp {
    use std::os::unix::fs::MetadataExt;
    let mut hash = blake3::Hasher::new_derive_key("jato packed program v1");
    for number in [meta.dev(), meta.ino(), meta.len()] {
        hash.update(&number.to_le_bytes());
    }
    for number in [meta.ctime(), meta.ctime_nsec()] {
        hash.update(&number.to_le_bytes());
    }
    digest_stamp(LEFTOVERS_DEV, hash.finalize().as_bytes())
}

fn target_key(dev: u64, context: &str, target: &std::path::Path) -> Option<Stamp> {
    use std::os::unix::fs::MetadataExt;
    let meta = target.symlink_metadata().ok()?;
    if !meta.is_dir() {
        return None;
    }
    let mut hash = blake3::Hasher::new_derive_key(context);
    hash.update(&meta.dev().to_le_bytes());
    hash.update(&meta.ino().to_le_bytes());
    hash.update(target.as_os_str().as_encoded_bytes());
    Some(digest_stamp(dev, hash.finalize().as_bytes()))
}

/// Where `marker` keeps what it found in a file of these contents. Another
/// name for the key where it looks for something else.
pub(crate) fn marker_key(contents: &Digest) -> Stamp {
    let mut hash = blake3::Hasher::new_derive_key("jato primary marker by name v1");
    hash.update(contents);
    digest_stamp(MARKER_DEV, hash.finalize().as_bytes())
}

fn digest_stamp(dev: u64, raw: &Digest) -> Stamp {
    Stamp {
        dev,
        ino: u64::from_le_bytes(raw[0..8].try_into().unwrap()),
        size: u64::from_le_bytes(raw[8..16].try_into().unwrap()),
        mtime: i64::from_le_bytes(raw[16..24].try_into().unwrap()),
        ctime: i64::from_le_bytes(raw[24..32].try_into().unwrap()),
    }
}

/// Cache-line-aligned 128-byte atomic slot. Every payload field is accessed
/// atomically (`Ordering::Relaxed`) bracketed by the seqlock `seq` (`Acquire` /
/// `Release`) so concurrent cross-thread and cross-process reads/writes are
/// completely data-race-free.
#[repr(C, align(128))]
struct Slot {
    /// Even = consistent readable snapshot; odd = write in progress.
    seq: AtomicU64,
    /// Unix seconds in the upper half, as in older v3 slots.
    written: AtomicU64,
    dev: AtomicU64,
    ino: AtomicU64,
    size: AtomicU64,
    mtime: AtomicI64,
    ctime: AtomicI64,
    digest: [AtomicU64; 4],
    /// Says that the fields belong together, where `seq` has `CHECKED`.
    check: AtomicU64,
    _pad: [u64; 4],
}

/// Set in the sequence of a slot that has a check word, which an earlier
/// Jato neither writes nor looks at. A slot takes two cache lines. Where the
/// machine goes down while the page is written out, one can reach the disk
/// without the other, and the sequence is in only one of them. A filesystem
/// that writes in place does nothing about that.
const CHECKED: u64 = 1 << 63;

#[inline]
fn slot_check(stamp: &Stamp, digest: &[u64; 4]) -> u64 {
    let fields = [
        stamp.dev,
        stamp.ino,
        stamp.size,
        stamp.mtime as u64,
        stamp.ctime as u64,
    ];
    let mut z = 0x9e37_79b9_7f4a_7c15_u64;
    for word in fields.iter().chain(digest) {
        z = (z ^ word).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z ^= z >> 29;
    }
    z
}

const _: () = assert!(std::mem::size_of::<Slot>() == SLOT_BYTES);

// One cache line per writer class after the previous counters. Class
// numbers persist across upgrades. No paths, arguments or other input
// values go in this table.
const WRITERS: &[&str] = &[
    "other",
    "publish",
    "check_plans",
    "script_inputs",
    "script_invalidate",
    "compiler_probe",
    "compiler_mark",
    "aux",
    "reason",
    "hit_usage",
    "bookkeeping",
    "target_usage",
    "prune",
    "strays",
    "remote_publish",
    "repair",
    "retire",
    "room",
];

#[derive(Default, serde::Serialize)]
pub(crate) struct WriterStats {
    pub writes: u64,
    pub contended: u64,
    pub wait_us: u64,
    pub held_us: u64,
    pub commit_us: u64,
    pub syncs: u64,
    pub sync_us: u64,
    pub unlink_us: u64,
}

#[repr(C, align(64))]
struct WriterCounters {
    writes: AtomicU64,
    contended: AtomicU64,
    wait_us: AtomicU64,
    held_us: AtomicU64,
    commit_us: AtomicU64,
    syncs: AtomicU64,
    sync_us: AtomicU64,
    unlink_us: AtomicU64,
}

// Keep the first 17 groups in place. The last unused writer reservations
// in the zeroed v3 page now hold more counters and the DirectTest ones.
const WRITER_SLOTS: usize = 19;
const TEST_FALLBACK_SLOTS: usize = 16;
const _: () = assert!(WRITERS.len() <= WRITER_SLOTS);
const _: () = assert!(TestFallback::ALL.len() <= TEST_FALLBACK_SLOTS);

#[repr(C)]
struct Header {
    magic: AtomicU64,
    num_buckets: AtomicU64,
    /// Cross-process unix timestamp of the last `libmdbx` steady sync.
    last_sync_secs: AtomicU64,
    /// Cross-process write transaction count since the last `libmdbx` steady sync.
    txns_since_sync: AtomicU64,
    /// Lock-free monotonic telemetry counters shared across all processes.
    counters: [AtomicU64; MAX_COUNTERS],
    writers: [WriterCounters; WRITER_SLOTS],
    more: [AtomicU64; MORE_SLOTS],
    test_fallbacks: [AtomicU64; TEST_FALLBACK_SLOTS],
    removals: [RemovalCounters; 13],
    /// Keep the seconds field for older writers. Only trust the precise
    /// completion time when both fields describe the same second.
    last_sync_ns: AtomicU64,
    /// When a writer that held nothing last began to write the index's
    /// pages out ahead of a steady sync, and when it was done. Zero in a
    /// cache no such writer has used; older writers leave both alone.
    flush_started_ns: AtomicU64,
    flush_done_ns: AtomicU64,
}

const _: () = assert!(std::mem::offset_of!(Header, counters) == 32);
const _: () = assert!(std::mem::offset_of!(Header, writers) == 2112);
const _: () = assert!(std::mem::size_of::<WriterCounters>() == 64);
const _: () = assert!(std::mem::offset_of!(Header, more) == 3328);
const _: () = assert!(std::mem::offset_of!(Header, test_fallbacks) == 3520);
const _: () = assert!(std::mem::offset_of!(Header, removals) == 3648);
const _: () = assert!(std::mem::size_of::<RemovalCounters>() == 32);
const _: () = assert!(PRODUCERS.len() <= 13);
const _: () = assert!(std::mem::offset_of!(Header, last_sync_ns) == 4064);
const _: () = assert!(std::mem::offset_of!(Header, flush_started_ns) == 4072);
const _: () = assert!(std::mem::offset_of!(Header, flush_done_ns) == 4080);
const _: () = assert!(std::mem::size_of::<Header>() == HEADER_BYTES);

/// How long the index goes without a steady sync while it is written to,
/// and after how many commits it gets one regardless.
const SYNC_EVERY: Duration = Duration::from_secs(5);
const SYNC_COMMITS: u64 = 128;
/// Upper bound on unsynced commits for post-Cargo and whole-build writes
/// that defer non-forced steady syncs to a later overlapped commit.
const DEFER_SYNC_CEILING: u64 = SYNC_COMMITS * 4;
const DEFER_SYNC_FOR: Duration = Duration::from_secs(60);
/// How long before a sync is due a writer writes the pages out first,
/// holding nothing, and how many commits before.
const FLUSH_LEAD: Duration = Duration::from_secs(1);
const FLUSH_COMMITS: u64 = 16;
/// How long a sync that is due waits for such a flush, and how long it
/// takes before another writer starts one.
const FLUSH_PATIENCE: Duration = Duration::from_secs(2);

fn nanos(time: Duration) -> u64 {
    u64::try_from(time.as_nanos()).unwrap_or(u64::MAX)
}

fn unix_time() -> Duration {
    #[cfg(test)]
    if let Some(now) = SYNC_TIME.get() {
        return now;
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

impl Header {
    fn sync_completed(&self, now: Duration) {
        self.last_sync_ns.store(
            u64::try_from(now.as_nanos()).unwrap_or_default(),
            Ordering::Relaxed,
        );
        self.last_sync_secs.store(now.as_secs(), Ordering::Relaxed);
    }

    /// Whether a writer is writing the index's pages out right now. A
    /// time that is ahead of the clock says nothing: nobody waits for it.
    fn flush_running(&self, now: Duration) -> bool {
        let started = self.flush_started_ns.load(Ordering::Relaxed);
        started > self.flush_done_ns.load(Ordering::Relaxed)
            && nanos(now)
                .checked_sub(started)
                .is_some_and(|d| d < nanos(FLUSH_PATIENCE))
    }

    fn last_sync(&self) -> Duration {
        let seconds = self.last_sync_secs.load(Ordering::Relaxed);
        let precise = Duration::from_nanos(self.last_sync_ns.load(Ordering::Relaxed));
        if seconds == precise.as_secs() {
            precise
        } else {
            Duration::from_secs(seconds)
        }
    }
}

type CacheRegKey = (crate::own_tree::DirectoryId, String);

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

/// Default sparse stamp cache size in MiB, scaled cleanly to host RAM:
/// 128 MiB (~1M slots) up to 64 GiB RAM, 256 MiB (~2M slots) at 128 GiB,
/// 512 MiB (~4.2M slots) on 256+ GiB servers. Only touched 4 KiB pages consume
/// physical disk/RAM.
fn default_stamps_mb() -> usize {
    let pages = unsafe { libc::sysconf(libc::_SC_PHYS_PAGES) };
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if pages <= 0 || page_size <= 0 {
        return 128;
    }
    let ram_mib = (pages as u128 * page_size as u128) >> 20;
    let target = (ram_mib / 512).clamp(128, 1024) as usize;
    // Floor to power of 2 (128, 256, 512 or 1024).
    1usize << (usize::BITS - 1 - target.leading_zeros())
}

fn configured_buckets() -> usize {
    let mb = env::var("JATO_STAMPS_MB")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or_else(default_stamps_mb)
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
    // A legacy writer could take another writer’s slot and leave an
    // inconsistent digest. Leave both earlier digest buckets (offsets
    // zero and one) behind. Keep the non-file sweep hints and counters.
    let offset = if dev == SWEEP_DEV { 0 } else { 2 };
    ((z as usize) ^ offset) & mask
}

#[inline]
fn now_secs_u32() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1, |d| d.as_secs().min(u64::from(u32::MAX)) as u32)
        .max(1)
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
    /// Open or create `<dir>/stamps-v3.cache`, reusing the mapping process-wide.
    pub fn open(dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let dmeta = fs::metadata(dir).with_context(|| format!("stat {}", dir.display()))?;
        let name = "stamps-v3.cache".to_owned();
        let reg_key = (crate::own_tree::directory_id(&dmeta), name.clone());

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

        let metadata = file.metadata()?;
        note_clock(&file, metadata.dev());
        let existing_len = metadata.len() as usize;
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
            // Every process writes to pages all over this file. Copied on
            // write, each page written out is a new extent.
            crate::own_tree::write_in_place(&file);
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
            hdr.sync_completed(unix_time());
            hdr.txns_since_sync.store(0, Ordering::Relaxed);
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

    #[cfg(test)]
    pub(crate) fn same_file(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    #[inline]
    fn bucket(&self, dev: u64, ino: u64) -> &[Slot; WAYS] {
        let idx = bucket_index(dev, ino, self.inner.num_buckets - 1);
        let byte_off = HEADER_BYTES + idx * WAYS * SLOT_BYTES;
        unsafe { &*(self.inner.ptr.add(byte_off).cast::<[Slot; WAYS]>()) }
    }

    /// Increment and return the 1-based attempt count for saving compiler
    /// state under a never-given recipe. Lock-free and persisted across
    /// processes in the shared stamp file; an evicted slot simply starts over
    /// at 1.
    pub fn next_state_probe(&self, recipe: &Digest) -> u64 {
        let key = state_probe_key(recipe);
        let prev = self
            .get(&key)
            .map_or(0, |raw| u64::from_le_bytes(raw[..8].try_into().unwrap()));
        let next = prev.wrapping_add(1).max(1);
        let mut val = [0u8; 32];
        val[..8].copy_from_slice(&next.to_le_bytes());
        self.put(&key, val);
        next
    }

    /// Look up the exact `Stamp` without blocking or taking any lock.
    #[inline]
    pub fn get(&self, stamp: &Stamp) -> Option<Digest> {
        let key = shared_key(*stamp)?;
        let bucket = self.bucket(stamp.dev, stamp.ino);
        for slot in bucket {
            if let Some((found, digest)) = read_slot(slot)
                && found == key
            {
                return Some(digest);
            }
        }
        None
    }

    /// Insert or update `(stamp, digest)` in its 8-way bucket, evicting the
    /// least-recently-seen way inline if the bucket is full. Never blocks.
    pub fn put(&self, stamp: &Stamp, digest: Digest) {
        let Some(key) = shared_key(*stamp) else {
            return;
        };
        let bucket = self.bucket(stamp.dev, stamp.ino);
        let stamp = key;
        let now_sec = now_secs_u32();
        let words = digest_to_words(&digest);
        let mut chosen = None;
        let mut oldest = u32::MAX;
        for slot in bucket {
            let seq = slot.seq.load(Ordering::Acquire);
            // An odd sequence belongs to a writer. It may be paused
            // before publishing even its first field, or may live in
            // another PID namespace. Never try to steal its slot.
            if seq & 1 != 0 {
                continue;
            }
            if seq != 0
                && slot.dev.load(Ordering::Relaxed) == stamp.dev
                && slot.ino.load(Ordering::Relaxed) == stamp.ino
            {
                chosen = Some((slot, seq));
                break;
            }
            if oldest != 0 {
                let written = if seq == 0 {
                    0
                } else {
                    (slot.written.load(Ordering::Relaxed) >> 32) as u32
                };
                if chosen.is_none() || written < oldest {
                    oldest = written;
                    chosen = Some((slot, seq));
                }
            }
        }
        let Some((slot, seq)) = chosen else {
            return;
        };
        if slot
            .seq
            .compare_exchange(
                seq,
                seq.wrapping_add(1),
                Ordering::Acquire,
                Ordering::Relaxed,
            )
            .is_err()
        {
            return;
        }
        // Pair with the acquire fence in read_slot. A reader observing
        // any of the new payload must also see the change to seq.
        fence(Ordering::Release);
        // Older v3 writers interpret the low word as a PID. Use 1,
        // which stays live in each namespace, for their benefit.
        slot.written
            .store((u64::from(now_sec) << 32) | 1, Ordering::Relaxed);
        slot.dev.store(stamp.dev, Ordering::Relaxed);
        slot.ino.store(stamp.ino, Ordering::Relaxed);
        slot.size.store(stamp.size, Ordering::Relaxed);
        slot.mtime.store(stamp.mtime, Ordering::Relaxed);
        slot.ctime.store(stamp.ctime, Ordering::Relaxed);
        for (dst, &w) in slot.digest.iter().zip(&words) {
            dst.store(w, Ordering::Relaxed);
        }
        slot.check
            .store(slot_check(&stamp, &words), Ordering::Relaxed);
        slot.seq
            .store(seq.wrapping_add(2) | CHECKED, Ordering::Release);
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

    #[inline]
    fn header(&self) -> &Header {
        unsafe { &*(self.inner.ptr.cast::<Header>()) }
    }

    /// Increment a lock-free monotonic counter in the shared mmap header.
    #[inline]
    pub fn add_counter(&self, slot: usize, delta: u64) {
        let hdr = self.header();
        if delta > 0
            && let Some(counter) = hdr.counters.iter().chain(&hdr.more).nth(slot)
        {
            counter.fetch_add(delta, Ordering::Relaxed);
        }
    }

    pub fn note_recipe_miss(&self, producer: &str) {
        self.add_counter(recipe_miss_slot(producer_code(producer) as usize), 1);
    }

    pub fn note_publication(&self, producer: &str, reasked: bool) {
        let start = churn_start(producer_code(producer) as usize);
        self.add_counter(start, 1);
        self.add_counter(start + 1, u64::from(reasked));
    }

    pub fn churn(&self) -> std::collections::BTreeMap<&'static str, Churn> {
        let counters = &self.header().counters;
        PRODUCERS
            .iter()
            .enumerate()
            .map(|(code, &name)| {
                let start = churn_start(code);
                let read = |offset: usize| counters[start + offset].load(Ordering::Relaxed);
                let group = &self.header().removals[code];
                (
                    name,
                    Churn {
                        published: read(0),
                        reasked_1h: read(1),
                        recipe_misses_1h: counters[recipe_miss_slot(code)].load(Ordering::Relaxed),
                        evicted: read(2),
                        evicted_bytes: read(3),
                        superseded: group.superseded.load(Ordering::Relaxed),
                        superseded_bytes: group.superseded_bytes.load(Ordering::Relaxed),
                        retired: group.retired.load(Ordering::Relaxed),
                        retired_bytes: group.retired_bytes.load(Ordering::Relaxed),
                    },
                )
            })
            .collect()
    }

    pub(crate) fn note_writer(&self, operation: &str, sample: WriterStats) {
        let idx = WRITERS
            .iter()
            .position(|name| *name == operation)
            .unwrap_or(0);
        let group = &self.header().writers[idx];
        let add = |counter: &AtomicU64, value| {
            if value != 0 {
                counter.fetch_add(value, Ordering::Relaxed);
            }
        };
        add(&group.writes, sample.writes);
        add(&group.contended, sample.contended);
        add(&group.wait_us, sample.wait_us);
        add(&group.held_us, sample.held_us);
        add(&group.commit_us, sample.commit_us);
        add(&group.syncs, sample.syncs);
        add(&group.sync_us, sample.sync_us);
        add(&group.unlink_us, sample.unlink_us);
    }

    pub fn index_writers(&self) -> std::collections::BTreeMap<&'static str, WriterStats> {
        WRITERS
            .iter()
            .copied()
            .zip(&self.header().writers)
            .map(|(name, group)| {
                let read = |field: &AtomicU64| field.load(Ordering::Relaxed);
                (
                    name,
                    WriterStats {
                        writes: read(&group.writes),
                        contended: read(&group.contended),
                        wait_us: read(&group.wait_us),
                        held_us: read(&group.held_us),
                        commit_us: read(&group.commit_us),
                        syncs: read(&group.syncs),
                        sync_us: read(&group.sync_us),
                        unlink_us: read(&group.unlink_us),
                    },
                )
            })
            .collect()
    }

    pub(crate) fn note_test_fallback(&self, reason: TestFallback) {
        self.header().test_fallbacks[reason as usize].fetch_add(1, Ordering::Relaxed);
    }

    /// Read the lock-free counters from the shared mmap header.
    pub fn read_counters(&self) -> Vec<(&'static str, u64)> {
        let hdr = self.header();
        let mut out = Vec::new();
        let more = MORE_COUNTERS.iter().zip(&hdr.more);
        for (&name, counter) in COUNTER_NAMES.iter().zip(&hdr.counters).chain(more) {
            let v = counter.load(Ordering::Relaxed);
            if v > 0 {
                out.push((name, v));
            }
        }
        for &reason in TestFallback::ALL {
            let (_, key, _) = reason.names();
            out.push((
                key,
                hdr.test_fallbacks[reason as usize].load(Ordering::Relaxed),
            ));
        }
        out
    }

    /// Called with index-writer.lock held across the commit and sync. No
    /// other publisher can increment the shared counter during this call.
    /// Measure the interval from completion so a slow sync cannot leave
    /// another one immediately due for the first writer in the queue.
    pub fn sync_due(&self, force: bool) -> Option<&'static str> {
        self.sync_due_at(force, unix_time)
    }

    /// Whole-build and post-Cargo commits are already visible to every
    /// reader in the OS page cache once `tx.commit()` returns. Defer
    /// non-forced steady syncs so a finished command does not wait behind
    /// `fdatasync`, while keeping a bounded commit ceiling so retired pages
    /// are still recycled even across long runs of build-only commits.
    pub fn sync_due_deferred(&self, force: bool) -> Option<&'static str> {
        self.sync_due_deferred_at(force, unix_time)
    }

    fn sync_due_deferred_at(
        &self,
        force: bool,
        clock: impl Fn() -> Duration,
    ) -> Option<&'static str> {
        self.sync_due_for(force, true, clock())
    }

    fn sync_due_at(&self, force: bool, clock: impl Fn() -> Duration) -> Option<&'static str> {
        self.sync_due_for(force, false, clock())
    }

    fn sync_due_for(&self, force: bool, defer: bool, now: Duration) -> Option<&'static str> {
        let hdr = self.header();
        let previous = hdr.txns_since_sync.load(Ordering::Relaxed);
        let age = now.checked_sub(hdr.last_sync());
        let (limit, interval) = if defer {
            (DEFER_SYNC_CEILING, DEFER_SYNC_FOR)
        } else {
            (SYNC_COMMITS, SYNC_EVERY)
        };
        let reason = if force {
            "forced"
        } else if previous >= limit {
            "retry"
        } else if previous == limit - 1 {
            "commits"
        } else if age.is_none_or(|d| d >= interval) {
            "elapsed"
        } else {
            hdr.txns_since_sync.store(previous + 1, Ordering::Relaxed);
            return None;
        };
        // A flush can spare the next writer most of the work. Keep counting
        // every commit while it runs. Neither deadline may slip for it.
        if !force
            && previous < DEFER_SYNC_CEILING - 1
            && age.is_some_and(|d| d < DEFER_SYNC_FOR)
            && hdr.flush_running(now)
        {
            hdr.txns_since_sync.store(previous + 1, Ordering::Relaxed);
            return None;
        }
        // If the process dies or the sync fails, even a writer after Cargo
        // must retry. Only successful completion clears this count.
        hdr.txns_since_sync
            .store(DEFER_SYNC_CEILING, Ordering::Relaxed);
        Some(reason)
    }

    /// Whether the caller, who holds neither the writer nor a
    /// transaction, is the one to write the index's pages out now: a
    /// steady sync is due soon and nobody began to within the last while.
    /// The caller says when it is done.
    pub fn claim_flush(&self) -> bool {
        self.claim_flush_at(unix_time())
    }

    fn claim_flush_at(&self, now: Duration) -> bool {
        let hdr = self.header();
        let soon = hdr.txns_since_sync.load(Ordering::Relaxed) + FLUSH_COMMITS >= SYNC_COMMITS
            || now
                .checked_sub(hdr.last_sync())
                .is_none_or(|d| d + FLUSH_LEAD >= SYNC_EVERY);
        if !soon {
            return false;
        }
        let started = hdr.flush_started_ns.load(Ordering::Relaxed);
        let recent = nanos(now)
            .checked_sub(started)
            .is_some_and(|d| d < nanos(FLUSH_PATIENCE));
        !recent
            && hdr
                .flush_started_ns
                .compare_exchange(
                    started,
                    nanos(now).max(1),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                )
                .is_ok()
    }

    pub fn flush_done(&self) {
        self.flush_done_at(unix_time());
    }

    fn flush_done_at(&self, now: Duration) {
        let hdr = self.header();
        // Never earlier than the start it answers, on a clock set back.
        let started = hdr.flush_started_ns.load(Ordering::Relaxed);
        hdr.flush_done_ns
            .store(nanos(now).max(started), Ordering::Relaxed);
    }

    pub fn sync_completed(&self) {
        self.sync_completed_at(unix_time());
    }

    fn sync_completed_at(&self, now: Duration) {
        let hdr = self.header();
        hdr.sync_completed(now);
        hdr.txns_since_sync.store(0, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn sync_at(
        &self,
        force: bool,
        clock: impl Fn() -> Duration,
        sync: impl FnOnce(&'static str) -> bool,
    ) {
        if let Some(reason) = self.sync_due_at(force, &clock)
            && sync(reason)
        {
            self.sync_completed_at(clock());
        }
    }

    pub fn disk_bytes(&self, dir: &Path) -> u64 {
        fs::metadata(dir.join("stamps-v3.cache")).map_or(0, |m| m.blocks().saturating_mul(512))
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
        let check = slot.check.load(Ordering::Relaxed);
        fence(Ordering::Acquire);
        let s2 = slot.seq.load(Ordering::Relaxed);
        if s1 == s2 {
            let stamp = Stamp {
                dev,
                ino,
                size,
                mtime,
                ctime,
            };
            if s1 & CHECKED != 0 && check != slot_check(&stamp, &w) {
                return None;
            }
            return Some((stamp, words_to_digest(w)));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slot_that_reached_the_disk_by_halves_is_not_believed() {
        let dir = tempfile::tempdir().unwrap();
        let cache = StampCache::open(dir.path()).unwrap();
        let stamp = Stamp {
            dev: 9,
            ino: 70,
            size: 5,
            mtime: 1_700_000_000_000_000_000,
            ctime: 1_700_000_000_000_000_001,
        };
        let edited = Stamp {
            size: 6,
            mtime: stamp.mtime + 77,
            ctime: stamp.ctime + 77,
            ..stamp
        };
        let slot = || {
            let found = cache.bucket(stamp.dev, stamp.ino).iter().find(|slot| {
                slot.seq.load(Ordering::Relaxed) != 0
                    && slot.ino.load(Ordering::Relaxed) == stamp.ino
            });
            found.unwrap()
        };
        let line = |at: usize| {
            let start = std::ptr::from_ref(slot()).cast::<u8>();
            unsafe { start.add(at * 64).cast::<[u8; 64]>() }
        };
        let read = |at: usize| unsafe { line(at).read_volatile() };
        let write = |at: usize, bytes: [u8; 64]| unsafe {
            line(at).cast_mut().write_volatile(bytes);
        };
        cache.put(&stamp, [1; 32]);
        assert_eq!(cache.get(&stamp), Some([1; 32]));
        let before = [read(0), read(1)];
        cache.put(&edited, [2; 32]);
        let after = [read(0), read(1)];
        assert_eq!(cache.get(&edited), Some([2; 32]));

        // Either half can be the one that was written.
        write(1, before[1]);
        assert_eq!(cache.get(&edited), None);
        assert_eq!(cache.get(&stamp), None);
        write(0, before[0]);
        assert_eq!(cache.get(&stamp), Some([1; 32]));
        write(1, after[1]);
        assert_eq!(cache.get(&stamp), None);
        assert_eq!(cache.get(&edited), None);
        // The next one to look at the file writes the slot again.
        cache.put(&edited, [2; 32]);
        assert_eq!(cache.get(&edited), Some([2; 32]));

        // An earlier Jato writes no check, and what it wrote is taken as
        // it always was. Over a slot that has one it leaves the old one.
        let seq = slot().seq.load(Ordering::Relaxed);
        slot().check.store(0, Ordering::Relaxed);
        assert_eq!(cache.get(&edited), None);
        slot().seq.store(seq & !CHECKED, Ordering::Relaxed);
        assert_eq!(cache.get(&edited), Some([2; 32]));
    }

    #[test]
    fn a_new_stamp_cache_is_written_in_place_on_btrfs() {
        let dir = tempfile::tempdir().unwrap();
        let cache = StampCache::open(dir.path()).unwrap();
        let file = fs::File::open(dir.path().join("stamps-v3.cache")).unwrap();
        assert_eq!(
            crate::own_tree::is_written_in_place(&file),
            crate::own_tree::is_on_btrfs(dir.path())
        );
        drop(cache);
    }

    #[test]
    fn legacy_file_digests_cannot_answer_raw_or_hardlink_lookups() {
        // Values from v3 before raw and relocated file digests were
        // separated. All allowed masks retain the low bucket bit.
        for mask in [1023, 65535] {
            assert_ne!(bucket_index(7, 42, mask), 0x9dfa & mask);
            assert_ne!(bucket_index(7, 42, mask), 0x9dfb & mask);
            assert_eq!(bucket_index(SWEEP_DEV, 42, mask), 0x1fe5 & mask);
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_read_must_be_settled_before_the_build_to_verify_a_later_update() {
        COARSE_TEST.set(true);
        let start = UNIX_EPOCH + std::time::Duration::from_millis(500);
        let mut stamp = Stamp {
            dev: 9,
            ino: 1,
            size: 123,
            ctime: 450_000_001,
            mtime: 1,
        };
        assert!(stamp_at_rest(stamp));
        assert!(!stamp_at_rest_by(stamp, start));
        stamp.ctime -= 1;
        assert!(stamp_at_rest_by(stamp, start));
        stamp.mtime = 500_000_000;
        assert!(!stamp_at_rest_by(stamp, start));
        COARSE_TEST.set(false);
    }

    #[test]
    fn an_aged_coarse_stamp_does_not_adopt_an_older_writers_digest() {
        let dir = tempfile::tempdir().unwrap();
        let cache = StampCache::open(dir.path()).unwrap();
        COARSE_TEST.set(true);
        for dev in [4, 4 | crate::cas::RLIB_STAMP_BIT] {
            let stamp = Stamp {
                dev,
                ino: 93,
                size: 4,
                mtime: 23,
                ctime: 43,
            };
            cache.put(&stamp, [1; 32]);
            assert_eq!(cache.get(&stamp), Some([1; 32]));
            // Simulate an entry written with the pre-upgrade device key.
            let key = shared_key(stamp).unwrap();
            let old = cache
                .bucket(dev, stamp.ino)
                .iter()
                .find(|s| read_slot(s).is_some_and(|(k, _)| k == key))
                .unwrap();
            old.dev.store(dev, Ordering::Relaxed);
            assert_eq!(cache.get(&stamp), None);
            cache.put(&stamp, [2; 32]);
            assert_eq!(cache.get(&stamp), Some([2; 32]));

            let roots = crate::roots::Roots::default();
            for encoding in [
                crate::manifest::Encoding::Text,
                crate::manifest::Encoding::CargoDep,
            ] {
                let old = marked_key(stamp, &roots, encoding);
                cache.put(&old, [1; 32]);
                let key = marked_output_key(stamp, &roots, encoding).unwrap();
                assert_ne!(key, old);
                assert_eq!(cache.get(&key), None);
                let fresh = Stamp {
                    ctime: i64::MAX,
                    ..stamp
                };
                assert!(marked_output_key(fresh, &roots, encoding).is_none());
            }
        }
        COARSE_TEST.set(false);
    }

    #[test]
    fn a_suspended_stamp_writer_keeps_its_slot_before_publishing_any_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let cache = StampCache::open(dir.path()).unwrap();
        let stamp = Stamp {
            dev: 4,
            ino: 9,
            size: 8,
            mtime: 34,
            ctime: 45,
        };
        let bucket = cache.bucket(stamp.dev, stamp.ino);
        // Pause all eight writers just after their successful CAS. In
        // particular the time and owner fields still contain zeros.
        for slot in bucket {
            slot.seq
                .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
                .unwrap();
        }
        cache.put(&stamp, [5; 32]);
        assert_eq!(cache.get(&stamp), None, "an occupied way was stolen");
        assert!(bucket.iter().all(|s| s.seq.load(Ordering::Acquire) == 1));

        // One completed writer suffices even if all others were killed.
        bucket[0].seq.store(2, Ordering::Release);
        cache.put(&stamp, [7; 32]);
        assert_eq!(cache.get(&stamp), Some([7; 32]));
        assert!(
            bucket[1..]
                .iter()
                .all(|s| s.seq.load(Ordering::Acquire) == 1)
        );
    }

    #[test]
    fn concurrent_versions_of_one_inode_never_trade_digests() {
        let dir = tempfile::tempdir().unwrap();
        let cache = StampCache::open(dir.path()).unwrap();
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for writer in 0u64..8 {
                let (barrier, cache) = (&barrier, &cache);
                scope.spawn(move || {
                    barrier.wait();
                    for round in 0..2_000 {
                        let version = writer * 2_000 + round;
                        let stamp = Stamp {
                            dev: 18,
                            ino: 23,
                            size: version,
                            mtime: 9,
                            ctime: 10,
                        };
                        let expected = [version, !version, version + 1, version ^ 9];
                        let digest = words_to_digest(expected);
                        cache.put(&stamp, digest);
                        if let Some(found) = cache.get(&stamp) {
                            assert_eq!(found, digest);
                        }
                    }
                });
            }
        });
    }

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

    #[test]
    fn one_writer_writes_the_pages_out_ahead_of_a_sync_and_the_sync_waits_for_it() {
        let dir = tempfile::tempdir().unwrap();
        let cache = StampCache::open(dir.path()).unwrap();
        let peer = StampCache::open(dir.path()).unwrap();
        let at = |ms| move || Duration::from_millis(ms);
        let ms = Duration::from_millis;
        cache.sync_at(true, at(100_000), |_| true);
        // Nothing is due within the second.
        assert!(!cache.claim_flush_at(ms(103_999)));
        // One writer of the cache takes it, and no other while it is at it.
        assert!(cache.claim_flush_at(ms(104_000)));
        assert!(!peer.claim_flush_at(ms(104_100)));
        assert!(!cache.claim_flush_at(ms(104_900)));
        // A sync that falls due meanwhile is left for a later commit.
        peer.sync_at(false, at(105_000), |_| {
            panic!("the pages are being written out")
        });
        peer.sync_at(false, at(105_500), |_| {
            panic!("the pages are being written out")
        });
        cache.flush_done_at(ms(105_600));
        let mut synced = None;
        peer.sync_at(false, at(105_601), |why| {
            synced = Some(why);
            true
        });
        assert_eq!(synced, Some("elapsed"));
        assert_eq!(cache.header().last_sync(), ms(105_601));
        assert_eq!(cache.header().txns_since_sync.load(Ordering::Relaxed), 0);

        // A writer that never says it is done holds a sync up for two
        // seconds and no longer, and then another takes the flush.
        assert!(cache.claim_flush_at(ms(109_700)));
        peer.sync_at(false, at(110_700), |_| panic!("within its patience"));
        assert!(!peer.claim_flush_at(ms(111_699)));
        let mut synced = None;
        peer.sync_at(false, at(111_700), |why| {
            synced = Some(why);
            true
        });
        assert_eq!(synced, Some("elapsed"));
        assert!(peer.claim_flush_at(ms(115_800)));
        peer.flush_done_at(ms(115_900));

        // A forced sync waits for nobody.
        assert!(cache.claim_flush_at(ms(118_000)));
        let mut synced = None;
        peer.sync_at(true, at(118_001), |why| {
            synced = Some(why);
            true
        });
        assert_eq!(synced, Some("forced"));

        // Commits bring a sync on as the clock does, and a flush ahead of
        // it: sixteen commits before the hundred and twenty-eighth.
        cache.flush_done_at(ms(118_002));
        for commit in 0..SYNC_COMMITS - FLUSH_COMMITS - 1 {
            peer.sync_at(false, at(118_010), |_| panic!("commit {commit}"));
            assert!(!peer.claim_flush_at(ms(120_100)), "commit {commit}");
        }
        peer.sync_at(false, at(118_010), |_| panic!("not yet"));
        assert!(peer.claim_flush_at(ms(120_100)));
        peer.flush_done_at(ms(120_200));
        let mut reasons = Vec::new();
        for _ in 0..FLUSH_COMMITS {
            peer.sync_at(false, at(120_300), |why| {
                reasons.push(why);
                true
            });
        }
        assert_eq!(reasons, ["commits"]);

        // A flush that began while a sync was due by its commits keeps it
        // due: the next commit makes it.
        for _ in 0..SYNC_COMMITS - 1 {
            peer.sync_at(false, at(120_400), |_| true);
        }
        assert!(cache.claim_flush_at(ms(122_300)));
        peer.sync_at(false, at(122_350), |_| {
            panic!("the pages are being written out")
        });
        cache.flush_done_at(ms(122_400));
        let mut synced = None;
        peer.sync_at(false, at(122_401), |why| {
            synced = Some(why);
            true
        });
        assert_eq!(synced, Some("retry"));

        // A clock set back makes no flush look as if it were running.
        assert!(cache.claim_flush_at(ms(127_000)));
        let mut synced = None;
        peer.sync_at(false, at(60_000), |why| {
            synced = Some(why);
            true
        });
        assert_eq!(synced, Some("elapsed"));
        // And a start that lies ahead of the clock is taken over.
        assert!(peer.claim_flush_at(ms(70_000)));
        peer.flush_done_at(ms(69_000));
        assert!(!peer.header().flush_running(ms(70_001)));
    }

    #[test]
    fn shared_sync_deadline_keeps_the_fraction_of_the_completion_second() {
        let dir = tempfile::tempdir().unwrap();
        let cache = StampCache::open(dir.path()).unwrap();
        let peer = StampCache::open(dir.path()).unwrap();
        let at = |ms| move || Duration::from_millis(ms);
        cache.sync_at(true, at(100_999), |_| true);
        peer.sync_at(false, at(105_000), |_| panic!("only four seconds elapsed"));
        peer.sync_at(false, at(105_998), |_| panic!("one millisecond early"));
        peer.sync_at(false, at(105_999), |why| {
            assert_eq!(why, "elapsed");
            true
        });
        assert_eq!(cache.header().last_sync(), Duration::from_millis(105_999));

        // An older writer updated only the whole seconds. Do not apply
        // a fraction from another commit to the new deadline.
        cache.header().last_sync_secs.store(110, Ordering::Relaxed);
        peer.sync_at(false, at(114_999), |_| {
            panic!("early after an older writer")
        });
        peer.sync_at(false, at(115_000), |why| {
            assert_eq!(why, "elapsed");
            true
        });
        assert_eq!(cache.header().last_sync(), Duration::from_secs(115));
        // A wall clock adjustment must not suppress the next sync.
        cache.sync_at(false, at(97_501), |_| true);
        assert_eq!(peer.header().last_sync(), Duration::from_millis(97_501));
    }

    #[test]
    fn slow_steady_sync_starts_the_next_interval_when_it_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let cache = StampCache::open(dir.path()).unwrap();
        let peer = StampCache::open(dir.path()).unwrap();
        let clock = std::cell::Cell::new(100);
        cache.sync_at(true, || Duration::from_secs(clock.get()), |_| true);
        clock.set(105);
        peer.sync_at(
            false,
            || Duration::from_secs(clock.get()),
            |reason| {
                assert_eq!(reason, "elapsed");
                clock.set(113);
                true
            },
        );
        assert_eq!(clock.get(), 113);
        for _ in 0..127 {
            cache.sync_at(
                false,
                || Duration::from_secs(117),
                |_| panic!("a second sync was too early"),
            );
        }
        peer.sync_at(
            false,
            || Duration::from_secs(117),
            |reason| {
                assert_eq!(reason, "commits");
                clock.set(118);
                true
            },
        );
        assert_eq!(clock.get(), 118);
        cache.sync_at(
            false,
            || Duration::from_secs(122),
            |reason| {
                assert_eq!(reason, "elapsed");
                clock.set(123);
                true
            },
        );
        assert_eq!(clock.get(), 123);
    }

    #[test]
    fn failed_sync_stays_due_for_the_next_writer_even_when_forced_early() {
        let dir = tempfile::tempdir().unwrap();
        let cache = StampCache::open(dir.path()).unwrap();
        let peer = StampCache::open(dir.path()).unwrap();
        cache.sync_at(true, || Duration::from_secs(100), |_| true);
        peer.sync_at(true, || Duration::from_secs(101), |_| false);
        assert_eq!(cache.header().last_sync_secs.load(Ordering::Relaxed), 100);
        let retries = std::cell::Cell::new(0);
        for ok in [false, true] {
            cache.sync_at(
                false,
                || Duration::from_secs(102),
                |reason| {
                    assert_eq!(reason, "retry");
                    retries.set(retries.get() + 1);
                    ok
                },
            );
        }
        assert_eq!(retries.get(), 2);
        assert_eq!(peer.header().last_sync_secs.load(Ordering::Relaxed), 102);
        peer.sync_at(
            false,
            || Duration::from_secs(106),
            |_| panic!("already synced"),
        );
    }

    #[test]
    fn direct_test_details_share_the_old_v3_header_without_moving_live_fields() {
        use std::mem::{offset_of, size_of};
        use std::os::unix::fs::FileExt;

        assert_eq!(size_of::<Header>(), 4096);
        assert_eq!(offset_of!(Header, counters), 32);
        assert_eq!(offset_of!(Header, writers), 2112);
        assert_eq!(offset_of!(Header, test_fallbacks), 3520);
        assert_eq!(size_of::<[AtomicU64; TEST_FALLBACK_SLOTS]>(), 128);
        assert_eq!(offset_of!(Header, removals), 3648);
        assert_eq!(offset_of!(Header, last_sync_ns), 4064);

        // Simulate an earlier binary using its original byte offsets.
        // Its aggregate can be older than all of the detail counts.
        let dir = tempfile::tempdir().unwrap();
        drop(StampCache::open(dir.path()).unwrap());
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(dir.path().join("stamps-v3.cache"))
            .unwrap();
        let old_guard = 32 + 127 * 8;
        let old_retire = 2112 + 16 * 64;
        let old_script_removals = 3648 + 5 * 32;
        let put = |offset, n: u64| file.write_all_at(&n.to_ne_bytes(), offset).unwrap();
        let get = |offset| {
            let mut bytes = [0; 8];
            file.read_exact_at(&mut bytes, offset).unwrap();
            u64::from_ne_bytes(bytes)
        };
        put(old_guard, 7);
        put(old_retire, 11);
        put(old_script_removals, 13);
        put(4064, 17);
        let cache = StampCache::open(dir.path()).unwrap();
        assert_eq!(cache.index_writers()["retire"].writes, 11);
        assert_eq!(cache.churn()["build script"].superseded, 13);
        assert!(
            cache
                .header()
                .test_fallbacks
                .iter()
                .all(|v| v.load(Ordering::Relaxed) == 0)
        );
        cache.note_test_fallback(TestFallback::Binding);
        cache.add_counter(counter_slot("dt_fb_guard").unwrap(), 1);
        drop(cache);
        assert_eq!(get(old_guard), 8);
        assert_eq!(get(3520 + 7 * 8), 1);
        assert_eq!(get(old_retire), 11);
        assert_eq!(get(old_script_removals), 13);
        assert_eq!(get(4064), 17);
        put(old_guard, 9);
        let cache = StampCache::open(dir.path()).unwrap();
        let counters: HashMap<_, _> = cache.read_counters().into_iter().collect();
        assert_eq!(counters["dt_fb_guard"], 9);
        assert_eq!(counters["dt_guard_binding"], 1);
    }

    #[test]
    fn counter_slots_preserve_append_only_on_disk_indices() {
        // Existing `stamps-v3.cache` files map counter values by slot index.
        // Never insert before or reorder any historical entry; append only.
        assert_eq!(counter_slot("hit"), Some(0));
        assert_eq!(counter_slot("diag_direct"), Some(63));
        assert_eq!(counter_slot("diag_rmeta_hit"), Some(78));
        assert_eq!(counter_slot("diag_inc_seeded"), Some(79));
        assert_eq!(counter_slot("coalesce_waits"), Some(80));
        assert_eq!(counter_slot("coalesce_wait_ms"), Some(81));
        assert_eq!(counter_slot("diag_fb_rustc_inc"), Some(82));
        assert_eq!(counter_slot("diag_verdict_hit"), Some(83));
        assert_eq!(counter_slot("load_throttled"), Some(84));
        assert_eq!(counter_slot("load_throttled_ms"), Some(85));
        assert_eq!(counter_slot("direct_test_direct"), Some(86));
        assert_eq!(counter_slot("direct_test_clean"), Some(87));
        assert_eq!(counter_slot("direct_test_unit_hit"), Some(88));
        assert_eq!(counter_slot("direct_test_cargo"), Some(89));
        assert_eq!(counter_slot("evicted_reasked_1h"), Some(90));
        assert_eq!(counter_slot("build_evicted_reasked_1h"), Some(91));
        assert_eq!(counter_slot("unverified_ws_dep_fallback"), Some(92));
        assert_eq!(counter_slot("state_variant_saved"), Some(93));
        assert_eq!(counter_slot("state_older_given"), Some(94));
        assert_eq!(counter_slot("state_clone_bytes"), Some(95));
        assert_eq!(counter_slot("state_warm_given"), Some(96));
        assert_eq!(counter_slot("direct_test_pipelined"), Some(97));
        assert_eq!(counter_slot("index_writes"), Some(98));
        assert_eq!(counter_slot("index_wait_us"), Some(99));
        assert_eq!(counter_slot("index_held_us"), Some(100));
        assert_eq!(counter_slot("index_commit_us"), Some(101));
        assert_eq!(counter_slot("index_sync_us"), Some(102));
        assert_eq!(counter_slot("index_long_waits"), Some(103));
        assert_eq!(counter_slot("index_long_holds"), Some(104));
        assert_eq!(counter_slot("index_publish_us"), Some(105));
        assert_eq!(counter_slot("index_syncs"), Some(106));
        assert_eq!(counter_slot("index_forced_syncs"), Some(107));
        assert_eq!(counter_slot("index_sync_failures"), Some(108));
        assert_eq!(counter_slot("left_to_cargo_edit_window"), Some(109));
        assert_eq!(counter_slot("left_to_cargo_busy"), Some(110));
        assert_eq!(counter_slot("left_to_cargo_no_prior"), Some(111));
        assert_eq!(counter_slot("left_to_cargo_diverged"), Some(112));
        assert_eq!(counter_slot("left_to_cargo_non_compiler"), Some(113));
        assert_eq!(counter_slot("left_to_cargo_evicted"), Some(114));
        assert_eq!(counter_slot("left_to_cargo_pinned"), Some(115));
        assert_eq!(counter_slot("left_to_cargo_locked"), Some(116));
        assert_eq!(counter_slot("left_to_cargo_disabled"), Some(117));
        assert_eq!(counter_slot("left_to_cargo_other"), Some(118));
        assert_eq!(counter_slot("left_to_cargo_unreadable"), Some(119));
        assert_eq!(counter_slot("left_to_cargo_no_parts"), Some(120));
        assert_eq!(counter_slot("diag_slow_goal"), Some(121));
        assert_eq!(counter_slot("scratch_swept_entries"), Some(122));
        assert_eq!(counter_slot("scratch_swept_bytes"), Some(123));
        assert_eq!(counter_slot("dt_fb_no_binding"), Some(124));
        assert_eq!(counter_slot("dt_fb_no_plan"), Some(125));
        assert_eq!(counter_slot("dt_fb_upstream_plan"), Some(126));
        assert_eq!(counter_slot("dt_fb_guard"), Some(127));
        assert_eq!(counter_slot("dt_fb_build_script"), Some(128));
        assert_eq!(counter_slot("dt_fb_proc_macro"), Some(129));
        assert_eq!(counter_slot("dt_fb_missing_cas"), Some(130));
        assert_eq!(counter_slot("dt_fb_rustc_extern"), Some(131));
        assert_eq!(counter_slot("dt_fb_rustc_inc"), Some(132));
        assert_eq!(counter_slot("dt_fb_rustc_failed"), Some(133));
        assert_eq!(counter_slot("dt_fb_other"), Some(134));
        assert_eq!(counter_slot("compiler_mark_busy"), Some(135));
        assert_eq!(counter_slot("index_begin_us"), Some(136));
        assert_eq!(counter_slot("index_claim_us"), Some(137));
        assert_eq!(counter_slot("index_check_us"), Some(138));
        assert_eq!(counter_slot("index_insert_us"), Some(139));
        assert_eq!(counter_slot("index_link_us"), Some(140));
        assert_eq!(counter_slot("index_storage_us"), Some(141));
        assert_eq!(counter_slot("index_trim_us"), Some(142));
        assert_eq!(counter_slot("index_unlinks"), Some(143));
        assert_eq!(counter_slot("index_unlink_us"), Some(144));
        assert_eq!(counter_slot("index_close_us"), Some(145));
        assert_eq!(counter_slot("index_transferred"), Some(146));
        assert_eq!(counter_slot("state_renewal_deferred"), Some(147));
        assert_eq!(counter_slot("index_reason_busy"), Some(148));
        assert_eq!(counter_slot("index_reason_batched"), Some(149));
        assert_eq!(counter_slot("tool_declined_incomplete"), Some(150));
        assert_eq!(counter_slot("tool_declined_other"), Some(156));
        assert_eq!(counter_slot("index_publish_joined"), Some(157));
        assert_eq!(counter_slot("index_publish_retry"), Some(158));
        assert_eq!(counter_slot("index_evict_rows"), Some(159));
        assert_eq!(counter_slot("index_evict_extra_rows"), Some(160));
        assert_eq!(counter_slot("index_evict_extended"), Some(161));
        assert_eq!(counter_slot("index_evict_extra_entries"), Some(162));
        assert_eq!(counter_slot("index_deferred_unlinks"), Some(163));
        assert_eq!(counter_slot("index_deferred_unlink_us"), Some(164));
        assert_eq!(counter_slot("diag_fb_targets"), Some(165));
        assert_eq!(counter_slot("diag_fb_build_script"), Some(166));
        assert_eq!(counter_slot("diag_fb_plan_graph"), Some(167));
        assert_eq!(counter_slot("diag_fb_other"), Some(168));
        assert_eq!(counter_slot("metadata_link_checks"), Some(169));
        assert_eq!(counter_slot("metadata_link_wait_us"), Some(170));
        assert_eq!(counter_slot("metadata_link_rechecks"), Some(171));
        assert_eq!(counter_slot("metadata_link_hits"), Some(172));
        assert_eq!(counter_slot("diag_fb_selection"), Some(173));
        assert_eq!(counter_slot("diag_upstream_direct_artifact"), Some(174));
        assert_eq!(counter_slot("diag_upstream_transitive_artifact"), Some(175));
        assert_eq!(counter_slot("diag_upstream_unverified_artifact"), Some(176));
        assert_eq!(counter_slot("diag_upstream_external_path"), Some(177));
        assert_eq!(
            counter_slot("diag_upstream_missing_live_artifact"),
            Some(178)
        );
        assert_eq!(counter_slot("diag_upstream_conflicting_digests"), Some(179));
        assert_eq!(counter_slot("diag_upstream_compiler_read"), Some(180));
        assert_eq!(counter_slot("index_evict_resumed"), Some(181));
        assert_eq!(counter_slot("index_plan_joined"), Some(182));
        assert_eq!(counter_slot("index_plan_retry"), Some(183));
        assert_eq!(counter_slot("index_elapsed_syncs"), Some(184));
        assert_eq!(counter_slot("index_commit_syncs"), Some(185));
        assert_eq!(counter_slot("index_sync_retries"), Some(186));
        assert_eq!(counter_slot("index_evict_deferred"), Some(187));
        assert_eq!(counter_slot("index_retire_slot_waits"), Some(188));
        assert_eq!(counter_slot("index_retire_slot_wait_us"), Some(189));
        assert_eq!(churn_start(1), 248);
        assert_eq!(recipe_miss_slot(1), 202);
        assert_eq!(recipe_miss_slot(12), 191);
        assert_eq!(
            &WRITERS[..16],
            &[
                "other",
                "publish",
                "check_plans",
                "script_inputs",
                "script_invalidate",
                "compiler_probe",
                "compiler_mark",
                "aux",
                "reason",
                "hit_usage",
                "bookkeeping",
                "target_usage",
                "prune",
                "strays",
                "remote_publish",
                "repair"
            ]
        );
        for (index, name) in COUNTER_NAMES.iter().enumerate() {
            assert_eq!(counter_slot(name), Some(index));
        }
        for (index, name) in MORE_COUNTERS.iter().enumerate() {
            assert_eq!(counter_slot(name), Some(MAX_COUNTERS + index));
        }
        assert_eq!(counter_slot("index_worker_syncs"), Some(190));
        assert_eq!(counter_slot("index_flushes"), Some(191));
        // The last one there is room for before the counts of misses.
        assert_eq!(counter_slot("hidden_again"), Some(192));
        assert_eq!(COUNTER_NAMES.len() + PRODUCERS.len(), MISSES_END);
        assert_eq!(counter_slot("build_kept_here"), Some(256));
        assert_eq!(counter_slot("kept_record_used"), Some(257));
        assert_eq!(counter_slot("index_writer_typo"), None);
        let unique: std::collections::HashSet<&str> = counter_names().collect();
        assert_eq!(unique.len(), COUNTER_NAMES.len() + MORE_COUNTERS.len());
        // Each is counted by itself, and by nothing else in the page.
        let dir = tempfile::tempdir().unwrap();
        let stamps = StampCache::open(dir.path()).unwrap();
        for (index, name) in counter_names().enumerate() {
            stamps.add_counter(counter_slot(name).unwrap(), index as u64 + 1);
        }
        stamps.add_counter(MAX_COUNTERS + MORE_SLOTS, 1);
        let read: HashMap<_, _> = stamps.read_counters().into_iter().collect();
        for (index, name) in counter_names().enumerate() {
            assert_eq!(read[name], index as u64 + 1, "{name}");
        }
        assert!(stamps.churn().values().all(|kind| kind.published == 0));
        assert!(
            stamps
                .index_writers()
                .values()
                .all(|class| class.writes == 0)
        );
    }

    #[test]
    fn deferred_sync_skips_steady_deadlines_until_ceiling_or_force() {
        let dir = tempfile::tempdir().unwrap();
        let stamps = StampCache::open(dir.path()).unwrap();
        let start = Duration::from_secs(100);
        stamps.sync_at(true, || start, |_| true);
        let later = start + SYNC_EVERY + Duration::from_secs(10);
        // Past the elapsed threshold: a deferred commit does not sync,
        // while leaving the next regular commit immediately due.
        assert_eq!(stamps.sync_due_deferred_at(false, || later), None);
        assert_eq!(stamps.sync_due_at(false, || later), Some("elapsed"));
        stamps.sync_completed_at(later);
        // Past SYNC_COMMITS: deferred commits keep advancing without syncing
        // until DEFER_SYNC_CEILING, and still honor `force = true`.
        for _ in 1..DEFER_SYNC_CEILING {
            assert_eq!(stamps.sync_due_deferred_at(false, || later), None);
        }
        assert_eq!(
            stamps.sync_due_deferred_at(false, || later),
            Some("commits")
        );
        stamps.sync_completed_at(later);
        assert_eq!(stamps.sync_due_deferred_at(true, || later), Some("forced"));
    }

    #[test]
    fn a_flush_cannot_extend_either_limit_on_deferred_syncs() {
        let dir = tempfile::tempdir().unwrap();
        let first = StampCache::open(dir.path()).unwrap();
        let peer = StampCache::open(dir.path()).unwrap();
        let ms = Duration::from_millis;
        first.sync_at(true, || ms(100_123), |_| true);
        assert!(first.claim_flush_at(ms(160_000)));
        assert_eq!(peer.sync_due_deferred_at(false, || ms(160_122)), None);
        assert_eq!(
            peer.sync_due_deferred_at(false, || ms(160_123)),
            Some("elapsed")
        );
        // The writer disappeared before confirming the sync.
        assert_eq!(
            first.sync_due_deferred_at(false, || ms(160_124)),
            Some("retry")
        );
        first.sync_completed_at(ms(160_125));
        first.flush_done_at(ms(160_126));

        // An ordinary writer deferring to the flush must keep counting too.
        for _ in 1..511 {
            assert_eq!(first.sync_due_deferred_at(false, || ms(163_000)), None);
        }
        assert!(peer.claim_flush_at(ms(163_001)));
        assert_eq!(first.sync_due_at(false, || ms(163_002)), None);
        assert_eq!(
            peer.sync_due_deferred_at(false, || ms(163_003)),
            Some("commits")
        );
        peer.sync_completed_at(ms(163_004));
        assert_eq!(
            first.sync_due_deferred_at(false, || ms(163_000)),
            Some("elapsed")
        );
        first.sync_completed_at(ms(163_005));
        peer.sync_at(true, || ms(163_010), |_| false);
        assert_eq!(
            first.sync_due_deferred_at(false, || ms(163_011)),
            Some("retry")
        );
    }

    #[test]
    fn next_state_probe_advances_across_handles_and_isolates_recipes() {
        let dir = tempfile::tempdir().unwrap();
        let a = *blake3::hash(b"recipe-a").as_bytes();
        let b = *blake3::hash(b"recipe-b").as_bytes();
        let first = StampCache::open(dir.path()).unwrap();
        let second = StampCache::open(dir.path()).unwrap();
        for expected in 1..=16u64 {
            let handle = if expected.is_multiple_of(2) {
                &second
            } else {
                &first
            };
            assert_eq!(handle.next_state_probe(&a), expected);
        }
        assert_eq!(first.next_state_probe(&b), 1);
        assert_eq!(second.next_state_probe(&b), 2);
        assert_eq!(first.next_state_probe(&a), 17);
    }
}
