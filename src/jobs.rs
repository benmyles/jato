//! Share the machine's processors among builds.
//!
//! Cargo runs as many compilers at once as there are processors. Five
//! builds started together run five times that, each compiler gets a
//! fifth of a processor and all of its memory, and every build takes far
//! longer than five in a row would have. Compilers started through Jato
//! take a place first. There are as many places as processors, shared by
//! every build that uses the same cache, so the builds queue for the
//! machine instead of dividing it.
//!
//! A place is a lock on a file, which the kernel gives up when its holder
//! ends in any way. Waiting compilers register kernel-leased tickets. Each newly freed
//! place goes to the waiting build with the fewest occupied places, with
//! the oldest waiter breaking ties. One wrapper per waiting build polls.
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, TryLockError};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{FileExt, FileTypeExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Set for a compiler that holds a place, so that a compiler it starts in
/// turn does not wait for a second one.
pub const HELD: &str = "JATO_JOB";

/// Scheduling class for global compiler slots.
///
/// Metadata-only checks (`cargo check`, `clippy`, `jato diag`) are short,
/// mostly single-threaded front-end passes that shouldn't stall for seconds
/// behind multi-core LLVM/linker jobs. On multi-core hosts they get a bounded
/// fast-lane overflow pool (`fast-0..fast-{k-1}`) plus priority on ties, while
/// still enforcing global fair sharing and anti-starvation across builds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Priority {
    Normal,
    FastMetadata,
    /// Heavy executable/test/dylib link with a multi-threaded parallel linker
    /// (`mold`/`lld`): bounded concurrency across builds plus dynamic thread
    /// scaling so parallel linkers never oversubscribe the machine.
    HeavyLink,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slot {
    Normal(usize),
    Fast(usize),
}

impl Slot {
    fn marker(self, fd: RawFd) -> String {
        match self {
            Slot::Normal(n) => format!("slot:{n}:{fd}"),
            Slot::Fast(n) => format!("slot:fast-{n}:{fd}"),
        }
    }
}

fn fast_lane_slots(limit: usize) -> usize {
    if limit < 4 {
        0
    } else {
        (limit / 8).clamp(2, 8)
    }
}

/// Bounded concurrent heavy-link compiler slots (`2..=24` scaling as
/// `limit / 3` on >=4-core hosts, e.g. 21 on 64-core, 10 on 32-core, 5 on
/// 16-core, 2 on 4..8-core): wide enough that workspace `cargo test` builds
/// run LLVM codegen in parallel instead of choking behind 4 slots, while
/// capping worst-case concurrent link memory and combining with dynamic
/// `mold --threads=N` scaling to prevent CPU oversubscription.
pub fn link_slots(limit: usize) -> usize {
    if limit < 4 {
        0
    } else {
        (limit / 3).clamp(2, 24)
    }
}

/// Host CPU / I/O / memory pressure sampled read-only from Linux `/proc`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HostPressure {
    /// 1-minute load average (`/proc/loadavg` field 1, runnable + D-state tasks).
    pub load1: f64,
    /// 10-second CPU PSI `some avg10` (`0.0..=100.0`).
    pub cpu_psi10: f64,
    /// 10-second I/O PSI `some avg10` (`0.0..=100.0`).
    pub io_psi10: f64,
    /// 10-second memory PSI `some avg10` (`0.0..=100.0`).
    pub mem_psi10: f64,
}

fn parse_loadavg_1m(text: &str) -> f64 {
    text.split_whitespace()
        .next()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(0.0)
}

fn parse_psi_some_avg10(text: &str) -> f64 {
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("some ") else {
            continue;
        };
        for tok in rest.split_whitespace() {
            if let Some(raw) = tok.strip_prefix("avg10=") {
                return raw
                    .parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .unwrap_or(0.0);
            }
        }
    }
    0.0
}

/// Sample live Linux host pressure (`/proc/loadavg` + `/proc/pressure/*`).
/// Returns zero pressure on non-Linux or when `/proc` is unavailable.
pub fn sample_host_pressure() -> HostPressure {
    #[cfg(target_os = "linux")]
    {
        let load1 = fs::read_to_string("/proc/loadavg")
            .map(|s| parse_loadavg_1m(&s))
            .unwrap_or(0.0);
        let cpu_psi10 = fs::read_to_string("/proc/pressure/cpu")
            .map(|s| parse_psi_some_avg10(&s))
            .unwrap_or(0.0);
        let io_psi10 = fs::read_to_string("/proc/pressure/io")
            .map(|s| parse_psi_some_avg10(&s))
            .unwrap_or(0.0);
        let mem_psi10 = fs::read_to_string("/proc/pressure/memory")
            .map(|s| parse_psi_some_avg10(&s))
            .unwrap_or(0.0);
        HostPressure {
            load1,
            cpu_psi10,
            io_psi10,
            mem_psi10,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        HostPressure::default()
    }
}

fn cached_host_pressure() -> HostPressure {
    static LAST: OnceLock<Mutex<Option<(Instant, HostPressure)>>> = OnceLock::new();
    let lock = LAST.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = lock.lock()
        && let Some((at, sample)) = *guard
        && at.elapsed() < Duration::from_millis(250)
    {
        return sample;
    }
    let fresh = sample_host_pressure();
    if let Ok(mut guard) = lock.lock() {
        *guard = Some((Instant::now(), fresh));
    }
    fresh
}

/// Whether PSI-driven compiler slot throttling is active for this process.
///
/// Opt-in on Linux via `JATO_LOAD_AWARE=1` (default off so non-compiler load on
/// shared hosts never silently caps compiler concurrency before measurement).
pub fn load_aware_enabled() -> bool {
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
    #[cfg(target_os = "linux")]
    {
        std::env::var("JATO_LOAD_AWARE").is_ok_and(|raw| raw.trim() == "1")
    }
}

/// Compute the smooth PSI-driven effective normal compiler slot cap from the
/// configured slot `limit` and live `HostPressure`.
///
/// - Never throttles tiny hosts (`limit < 4`) or hosts whose combined 10-second
///   Linux CPU/I/O/memory PSI (`cpu + io + 2*mem`) is within the 15% deadband,
///   regardless of whole-host `load1` (which counts unrelated services and
///   uninterruptible test/database threads).
/// - Above 15% combined PSI, smoothly scales normal slots down toward a
///   guaranteed floor (`(limit / 4).clamp(2, 16)`, e.g. 16 on 64-core) at 85%
///   combined PSI, leaving the `FastMetadata` fast-lane open so interactive
///   `jato diag` stays responsive.
pub fn effective_slot_limit(limit: usize, pressure: HostPressure) -> usize {
    if limit < 4 {
        return limit;
    }
    let floor = (limit / 4).clamp(2, 16);
    let combined_psi = pressure.cpu_psi10 + pressure.io_psi10 + 2.0 * pressure.mem_psi10;
    if combined_psi <= 15.0 {
        return limit;
    }
    let frac = (1.0 - (combined_psi - 15.0) / 70.0).clamp(0.0, 1.0);
    (floor + ((limit - floor) as f64 * frac).round() as usize).clamp(floor, limit)
}

fn record_load_throttle(cache: &Path, waited: Duration) {
    let millis = waited.as_millis() as u64;
    if millis < 20 {
        return;
    }
    if let Ok(stamps) = crate::stamps::StampCache::open(cache) {
        if let Some(slot) = crate::stamps::counter_slot("load_throttled") {
            stamps.add_counter(slot, 1);
        }
        if let Some(slot) = crate::stamps::counter_slot("load_throttled_ms") {
            stamps.add_counter(slot, millis);
        }
    }
}

/// A compiler wrapper reserves a slot with flock. Just before exec the
/// actual compiler converts that reservation to a process-owned POSIX lock.
pub struct Place {
    slot: Option<(Slot, std::sync::Arc<File>)>,
    link_slot: Option<std::sync::Arc<File>>,
    pub heavy_link: bool,
    pub held: usize,
    pub limit: usize,
    pub effective_limit: usize,
    pub load_throttled: bool,
    pub waited: Duration,
}

pub fn limit() -> usize {
    match std::env::var("JATO_JOBS") {
        Ok(value) => value.trim().parse().unwrap_or(0),
        Err(_) => std::thread::available_parallelism().map_or(0, |n| n.get()),
    }
}

fn lock(file: &File) -> io::Result<()> {
    loop {
        match file.lock() {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
            done => return done,
        }
    }
}

fn slot_lock(fd: RawFd, op: libc::c_int) -> io::Result<libc::flock> {
    let mut l: libc::flock = unsafe { std::mem::zeroed() };
    l.l_type = libc::F_WRLCK as _;
    l.l_whence = libc::SEEK_SET as _;
    loop {
        if unsafe { libc::fcntl(fd, op, &raw mut l) } != -1 {
            return Ok(l);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

// Only explicit diagnostic deadlines need interruptible locks. Ordinary
// builds and diagnostics keep the blocking kernel queue, including the
// single polling representative per build.
fn lock_until(file: &File, deadline: Option<Instant>) -> io::Result<()> {
    let Some(end) = deadline else {
        return lock(file);
    };
    loop {
        if Instant::now() >= end {
            return Err(io::ErrorKind::TimedOut.into());
        }
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(TryLockError::Error(e)) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(TryLockError::Error(e)) => return Err(e),
            Err(TryLockError::WouldBlock) => std::thread::sleep(
                end.saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(8)),
            ),
        }
    }
}

pub fn take_metadata(cache: &Path, deadline: Option<Instant>) -> io::Result<Place> {
    take_one_of_priority(cache, limit(), Priority::FastMetadata, deadline)
}

pub fn take_with_priority(cache: &Path, priority: Priority) -> io::Result<Place> {
    take_one_of_priority(cache, limit(), priority, None)
}

fn take_one_of_priority(
    cache: &Path,
    limit: usize,
    priority: Priority,
    deadline: Option<Instant>,
) -> io::Result<Place> {
    let dir = cache.join("locks/jobs");
    if let Some(marker) = std::env::var_os(HELD)
        && inherited_slot(&dir, &marker)
    {
        return Ok(Place::free());
    }
    let group = std::env::var("JATO_BUILD_GROUP")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| unsafe { libc::getppid() as u32 });
    let load_aware = load_aware_enabled();
    if priority == Priority::HeavyLink {
        take_heavy_link_for_group_inner(cache, limit, link_slots(limit), group, load_aware, None)
    } else {
        take_for_group_with_priority_inner(
            cache, limit, group, priority, load_aware, None, deadline,
        )
    }
}

#[cfg(test)]
fn take_heavy_link_for_group(
    cache: &Path,
    limit: usize,
    max_links: usize,
    group: u32,
) -> io::Result<Place> {
    take_heavy_link_for_group_inner(cache, limit, max_links, group, false, None)
}

/// Acquire a bounded heavy-link slot first (fair-shared by build group), then
/// acquire a normal compiler slot, strictly following `link_slot -> normal_slot`
/// so a queued linker never wastes a compiler slot while waiting to link.
fn take_heavy_link_for_group_inner(
    cache: &Path,
    limit: usize,
    max_links: usize,
    group: u32,
    load_aware: bool,
    pressure_override: Option<HostPressure>,
) -> io::Result<Place> {
    if limit == 0 {
        return Ok(Place::free());
    }
    let begun = Instant::now();
    let mut link_throttled = false;
    let link_slot = if max_links > 0 {
        let (slot, throttled) = take_link_slot(
            cache,
            limit,
            max_links,
            group,
            load_aware,
            pressure_override,
        )?;
        link_throttled = throttled;
        Some(slot)
    } else {
        None
    };
    let mut place = take_for_group_with_priority_inner(
        cache,
        limit,
        group,
        Priority::Normal,
        load_aware,
        pressure_override,
        None,
    )?;
    let dir = cache.join("locks/jobs");
    place.link_slot = link_slot;
    place.heavy_link = true;
    place.limit = limit;
    place.held = held_slots(&dir, limit).unwrap_or(1).max(1);
    let was_already_throttled = place.load_throttled;
    place.load_throttled |= link_throttled;
    place.waited = begun.elapsed();
    if link_throttled && !was_already_throttled {
        record_load_throttle(cache, place.waited);
    }
    Ok(place)
}

fn take_link_slot(
    cache: &Path,
    normal_limit: usize,
    max_links: usize,
    group: u32,
    load_aware: bool,
    pressure_override: Option<HostPressure>,
) -> io::Result<(std::sync::Arc<File>, bool)> {
    let dir = cache.join("locks/jobs");
    let queue = dir.join("link-waiting");
    fs::create_dir_all(&queue)?;
    let admission = open_lock(&dir.join("link-admission.lock"))?;
    let gate_path = queue.join(format!("group-{group}"));
    let mut gate: Option<File> = None;
    let mut ticket: Option<tempfile::NamedTempFile> = None;
    let mut ever_throttled = false;

    lock(&admission)?;
    loop {
        let eff_links = if let Some(p) = pressure_override {
            link_slots(effective_slot_limit(normal_limit, p)).clamp(1, max_links)
        } else if load_aware {
            link_slots(effective_slot_limit(normal_limit, cached_host_pressure()))
                .clamp(1, max_links)
        } else {
            max_links
        };
        let throttled = eff_links < max_links;
        let mut demand = waiters(&queue)?;
        let any_waiting = !demand.normal.is_empty();
        let mut held: BTreeMap<u32, usize> = BTreeMap::new();
        let mut link_held_count = 0usize;
        let mut free_link: Option<File> = None;
        let first = std::process::id() as usize % max_links;
        for i in (first..max_links).chain(0..first) {
            let mut file = open_lock(&dir.join(format!("link-{i}")))?;
            if file.as_raw_fd() == crate::command::HELD_FD {
                file = file.try_clone()?;
            }
            let occupied = match file.try_lock() {
                Ok(()) => {
                    slot_lock(file.as_raw_fd(), libc::F_GETLK)?.l_type != libc::F_UNLCK as i16
                }
                Err(TryLockError::WouldBlock) => true,
                Err(TryLockError::Error(e)) => return Err(e),
            };
            if occupied {
                link_held_count += 1;
                let mut owner = [0; 4];
                if any_waiting && file.read_at(&mut owner, 0)? == owner.len() {
                    *held.entry(u32::from_le_bytes(owner)).or_default() += 1;
                }
            } else if free_link.is_none() {
                free_link = Some(file);
                if !any_waiting && !throttled {
                    break;
                }
            }
        }
        demand.normal.entry(group).or_insert((u128::MAX, 0));
        let winner = demand
            .normal
            .iter()
            .min_by_key(|(g, (time, _))| (held.get(g).copied().unwrap_or(0), *time))
            .map(|(&g, _)| g);
        let under_cap = link_held_count < eff_links;
        if free_link.is_some() && !under_cap {
            ever_throttled = true;
        }
        let won = if winner == Some(group) && under_cap {
            free_link.take()
        } else {
            None
        };
        drop(free_link);
        if let Some(file) = won {
            file.write_all_at(&group.to_le_bytes(), 0)?;
            drop(ticket);
            if demand.normal[&group].1 == 1 && gate.is_some() {
                let _ = fs::remove_file(&gate_path);
            }
            return Ok((file.into(), ever_throttled));
        }
        if ticket.is_none() {
            let now_ns = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let prefix = format!("{group}-{now_ns}-");
            let f = tempfile::Builder::new()
                .prefix(&prefix)
                .tempfile_in(&queue)?;
            lock(f.as_file())?;
            ticket = Some(f);
            let file = open_lock(&gate_path)?;
            admission.unlock()?;
            lock(&file)?;
            gate = Some(file);
        } else {
            admission.unlock()?;
            std::thread::sleep(Duration::from_millis(if throttled { 25 } else { 8 }));
        }
        lock(&admission)?;
    }
}

/// Auto-tuned thread count for `mold` based on live compiler permit pressure
/// and load-aware effective slot cap: uses full 32 threads on an idle host and
/// scales smoothly down to 4..16 threads under heavy contention or external
/// host oversubscription so concurrent links + rustc + tests never thrash.
pub fn recommended_mold_threads(place: Option<&Place>) -> Option<usize> {
    if let Ok(raw) = std::env::var("JATO_LINKER_THREADS") {
        let trimmed = raw.trim();
        if trimmed == "0" {
            return None;
        }
        if let Ok(n) = trimmed.parse::<usize>()
            && n > 0
        {
            return Some(n);
        }
    }
    let p = place?;
    if !p.heavy_link || p.limit <= 4 {
        return None;
    }
    let cap = if p.effective_limit > 0 {
        p.effective_limit.min(p.limit)
    } else {
        p.limit
    };
    if cap == p.limit && p.held <= cap / 4 {
        Some(cap.min(32))
    } else {
        let avail = cap.saturating_sub(p.held);
        Some(((avail + 8) / 2).clamp(4, 16))
    }
}

fn open_lock(path: &Path) -> io::Result<File> {
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true);
    match options.open(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            options.create(true).truncate(false).open(path)
        }
        opened => opened,
    }
}

struct Waiters {
    normal: BTreeMap<u32, (u128, usize)>,
    fast: BTreeMap<u32, (u128, usize)>,
}

impl Waiters {
    fn is_empty(&self) -> bool {
        self.normal.is_empty() && self.fast.is_empty()
    }

    fn total_waiting(&self) -> usize {
        self.normal.values().map(|(_, n)| *n).sum::<usize>()
            + self.fast.values().map(|(_, n)| *n).sum::<usize>()
    }
}

// Under the admission lock, an unlocked ticket belongs to a dead waiter.
// The oldest live ticket breaks ties between equally served builds.
fn waiters(dir: &Path) -> io::Result<Waiters> {
    let mut normal = BTreeMap::new();
    let mut fast = BTreeMap::new();
    let mut expired = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some((is_fast, group, time)) = name.to_str().and_then(|s| {
            let (is_fast, rest) = match s.strip_prefix("f-") {
                Some(rest) => (true, rest),
                None => (false, s),
            };
            let mut f = rest.split('-');
            Some((
                is_fast,
                f.next()?.parse::<u32>().ok()?,
                f.next()?.parse::<u128>().ok()?,
            ))
        }) else {
            continue;
        };
        let file = File::open(entry.path())?;
        match file.try_lock() {
            Ok(()) => {
                fs::remove_file(entry.path())?;
                expired.push((is_fast, group));
            }
            Err(TryLockError::WouldBlock) => {
                let map = if is_fast { &mut fast } else { &mut normal };
                let (oldest, count) = map.entry(group).or_insert((time, 0));
                *oldest = (*oldest).min(time);
                *count += 1;
            }
            Err(TryLockError::Error(e)) => return Err(e),
        }
    }
    for (is_fast, group) in expired {
        if is_fast {
            if !fast.contains_key(&group) {
                let _ = fs::remove_file(dir.join(format!("fast-group-{group}")));
            }
        } else if !normal.contains_key(&group) {
            let _ = fs::remove_file(dir.join(format!("group-{group}")));
        }
    }
    Ok(Waiters { normal, fast })
}

#[cfg(test)]
fn take_one_of(cache: &Path, limit: usize) -> io::Result<Place> {
    take_one_of_priority(cache, limit, Priority::Normal, None)
}

#[cfg(test)]
fn take_for_group(cache: &Path, limit: usize, group: u32) -> io::Result<Place> {
    take_for_group_with_priority_inner(cache, limit, group, Priority::Normal, false, None, None)
}

#[cfg(test)]
fn take_for_group_with_priority(
    cache: &Path,
    limit: usize,
    group: u32,
    priority: Priority,
) -> io::Result<Place> {
    take_for_group_with_priority_inner(cache, limit, group, priority, false, None, None)
}

fn take_for_group_with_priority_inner(
    cache: &Path,
    limit: usize,
    group: u32,
    priority: Priority,
    load_aware: bool,
    pressure_override: Option<HostPressure>,
    deadline: Option<Instant>,
) -> io::Result<Place> {
    // Anti-starvation window: a normal build holding 0 slots that has waited
    // at least 200 ms competes on equal footing with fast-lane metadata jobs
    // on normal slots so continuous metadata traffic can never starve builds.
    const STARVE_NS: u128 = 200_000_000;
    if limit == 0 {
        return Ok(Place::free());
    }
    let begun = Instant::now();
    let dir = cache.join("locks/jobs");
    let queue = dir.join("waiting");
    fs::create_dir_all(&queue)?;
    let admission = open_lock(&dir.join("admission.lock"))?;
    lock_until(&admission, deadline)?;
    let fast_limit = fast_lane_slots(limit);
    let is_fast = priority == Priority::FastMetadata;
    let mut ticket = None;
    let mut gate = None;
    let mut ever_throttled = false;
    let gate_path = queue.join(if is_fast {
        format!("fast-group-{group}")
    } else {
        format!("group-{group}")
    });
    loop {
        let eff_limit = if let Some(p) = pressure_override {
            effective_slot_limit(limit, p)
        } else if load_aware {
            effective_slot_limit(limit, cached_host_pressure())
        } else {
            limit
        };
        let throttled = eff_limit < limit;
        // A poller already owns a live ticket. Scan slots first so a full
        // pool does not require opening every waiting compiler's file on
        // every poll. Fresh arrivals still check the queue before picking
        // the first free slot.
        let demand = ticket.is_none().then(|| waiters(&queue)).transpose()?;
        let any_waiting = demand.as_ref().is_none_or(|q| !q.is_empty());
        // On the uncontended, unthrottled path we can stop at the first free slot.
        // Under contention or load-aware throttling count actual kernel holders,
        // including reservations, across all slots.
        let mut free_normal = None;
        let mut free_fast = None;
        let mut normal_held_count = 0usize;
        let mut held = BTreeMap::<u32, usize>::new();
        let first = std::process::id() as usize % limit;
        for i in (first..limit).chain(0..first) {
            let mut file = open_lock(&dir.join(i.to_string()))?;
            if file.as_raw_fd() == crate::command::HELD_FD {
                file = file.try_clone()?;
            }
            let occupied = match file.try_lock() {
                Ok(()) => {
                    slot_lock(file.as_raw_fd(), libc::F_GETLK)?.l_type != libc::F_UNLCK as i16
                }
                Err(TryLockError::WouldBlock) => true,
                Err(TryLockError::Error(e)) => return Err(e),
            };
            if occupied {
                normal_held_count += 1;
                let mut owner = [0; 4];
                if any_waiting && file.read_at(&mut owner, 0)? == owner.len() {
                    *held.entry(u32::from_le_bytes(owner)).or_default() += 1;
                }
            } else if free_normal.is_none() {
                free_normal = Some((i, file));
                if !any_waiting && !throttled {
                    break;
                }
            }
        }
        let normal_under_cap = normal_held_count < eff_limit;
        if fast_limit > 0
            && (any_waiting || (is_fast && (!normal_under_cap || free_normal.is_none())))
        {
            let fast_first = std::process::id() as usize % fast_limit;
            for i in (fast_first..fast_limit).chain(0..fast_first) {
                let mut file = open_lock(&dir.join(format!("fast-{i}")))?;
                if file.as_raw_fd() == crate::command::HELD_FD {
                    file = file.try_clone()?;
                }
                let occupied = match file.try_lock() {
                    Ok(()) => {
                        slot_lock(file.as_raw_fd(), libc::F_GETLK)?.l_type != libc::F_UNLCK as i16
                    }
                    Err(TryLockError::WouldBlock) => true,
                    Err(TryLockError::Error(e)) => return Err(e),
                };
                if occupied {
                    let mut owner = [0; 4];
                    if any_waiting && file.read_at(&mut owner, 0)? == owner.len() {
                        *held.entry(u32::from_le_bytes(owner)).or_default() += 1;
                    }
                } else if is_fast && free_fast.is_none() {
                    free_fast = Some((i, file));
                    if !any_waiting {
                        break;
                    }
                }
            }
        }
        if ticket.is_some() && (!normal_under_cap || free_normal.is_none()) && free_fast.is_none() {
            if !is_fast && free_normal.is_some() && !normal_under_cap {
                ever_throttled = true;
            }
            drop(free_normal);
            admission.unlock()?;
            std::thread::sleep(Duration::from_millis(if throttled && !is_fast {
                25
            } else {
                8
            }));
            lock_until(&admission, deadline)?;
            continue;
        }
        let mut demand = match demand {
            Some(q) => q,
            None => waiters(&queue)?,
        };
        // New arrivals count too, but cannot leapfrog a queued build on a tie.
        if is_fast {
            demand.fast.entry(group).or_insert((u128::MAX, 0));
        } else {
            demand.normal.entry(group).or_insert((u128::MAX, 0));
        }
        let now_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        #[cfg(test)]
        let now_ns = tests::queue_time(now_ns);
        // Normal pool winner: global fair share by total held slots (normal +
        // fast), breaking ties in favor of FastMetadata unless a Normal group
        // with 0 held slots has waited past STARVE_NS.
        let normal_winner = demand
            .fast
            .iter()
            .map(|(&g, &(time, _))| ((held.get(&g).copied().unwrap_or(0), 0u8, time), (g, true)))
            .chain(demand.normal.iter().map(|(&g, &(time, _))| {
                let h = held.get(&g).copied().unwrap_or(0);
                let starved =
                    h == 0 && time != u128::MAX && now_ns.saturating_sub(time) >= STARVE_NS;
                let prio = if starved { 0u8 } else { 1u8 };
                ((h, prio, time), (g, false))
            }))
            .min_by_key(|(key, _)| *key)
            .map(|(_, winner)| winner);
        let fast_winner = if is_fast {
            demand
                .fast
                .iter()
                .min_by_key(|(g, (time, _))| (held.get(g).copied().unwrap_or(0), *time))
                .map(|(&g, _)| g)
        } else {
            None
        };
        if !is_fast && free_normal.is_some() && !normal_under_cap {
            ever_throttled = true;
        }
        let won =
            if normal_winner == Some((group, is_fast)) && normal_under_cap && free_normal.is_some()
            {
                free_normal.take().map(|(i, f)| (Slot::Normal(i), f))
            } else if is_fast && fast_winner == Some(group) && free_fast.is_some() {
                free_fast.take().map(|(i, f)| (Slot::Fast(i), f))
            } else {
                None
            };
        // Release any speculatively locked free slots BEFORE dropping admission
        // or sleeping so the winning waiter can actually acquire them!
        drop(free_normal);
        drop(free_fast);
        if let Some((slot, file)) = won {
            file.write_all_at(&group.to_le_bytes(), 0)?;
            if let Some(ticket) = ticket {
                drop(ticket);
            }
            let my_count = if is_fast {
                demand.fast[&group].1
            } else {
                demand.normal[&group].1
            };
            if my_count == 1 && gate.is_some() {
                let _ = fs::remove_file(&gate_path);
            }
            let waited = begun.elapsed();
            if ever_throttled {
                record_load_throttle(cache, waited);
            }
            return Ok(Place {
                slot: Some((slot, file.into())),
                link_slot: None,
                heavy_link: false,
                held: normal_held_count.saturating_add(1),
                limit,
                effective_limit: eff_limit,
                load_throttled: ever_throttled,
                waited,
            });
        }
        if ticket.is_none() {
            let prefix = if is_fast {
                format!("f-{group}-{now_ns}-")
            } else {
                format!("{group}-{now_ns}-")
            };
            let f = tempfile::Builder::new()
                .prefix(&prefix)
                .tempfile_in(&queue)?;
            lock_until(f.as_file(), deadline)?;
            ticket = Some(f);
            let file = open_lock(&gate_path)?;
            #[cfg(test)]
            tests::ticket_ready();
            admission.unlock()?;
            // One poller per waiting build per priority class. Followers wait on this lock.
            lock_until(&file, deadline)?;
            gate = Some(file);
        } else {
            admission.unlock()?;
            std::thread::sleep(Duration::from_millis(if throttled && !is_fast {
                25
            } else {
                8
            }));
        }
        lock_until(&admission, deadline)?;
    }
}

impl Place {
    fn free() -> Self {
        Self {
            slot: None,
            link_slot: None,
            heavy_link: false,
            held: 0,
            limit: 0,
            effective_limit: 0,
            load_throttled: false,
            waited: Duration::ZERO,
        }
    }

    /// The flock bridges fork to exec. The record lock survives exec in
    /// this PID but is never inherited by a forked linker or daemon. The
    /// parent may die before or after handoff without duplicating a slot.
    pub fn attach(place: Option<&Self>, cmd: &mut Command) {
        if let Some(threads) = recommended_mold_threads(place)
            && let Some([a, b]) = crate::facts::mold_thread_args_for_cmd(cmd, threads)
        {
            cmd.arg(a).arg(b);
        }
        let Some((slot, file)) = place.and_then(|p| p.slot.as_ref()) else {
            return;
        };
        let file = file.clone();
        let link_file = place.and_then(|p| p.link_slot.clone());
        cmd.env(HELD, slot.marker(file.as_raw_fd()));
        unsafe {
            cmd.pre_exec(move || {
                let fd = file.as_raw_fd();
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                slot_lock(fd, libc::F_SETLKW)?;
                // Same open description as the wrapper. From now on only
                // the process lock counts, even if the wrapper is still
                // draining a pipe a grandchild kept open.
                file.unlock()?;
                if let Some(ref lf) = link_file {
                    let lfd = lf.as_raw_fd();
                    if libc::fcntl(lfd, libc::F_SETFD, 0) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    slot_lock(lfd, libc::F_SETLKW)?;
                    lf.unlock()?;
                }
                Ok(())
            });
        }
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        if let Some((_, file)) = &self.slot {
            let _ = file.unlock();
        }
        if let Some(file) = &self.link_slot {
            let _ = file.unlock();
        }
    }
}

// Verify the compiler owner, even if an intermediate helper closed its
// inherited descriptors. Reading fdinfo cannot release this process's own
// POSIX locks (opening and closing a second fd on the inode would).
fn inherited_slot(dir: &Path, marker: &OsStr) -> bool {
    use std::os::unix::fs::MetadataExt;
    let expected = marker
        .to_str()
        .and_then(|m| m.strip_prefix("slot:")?.split_once(':'))
        .and_then(|(n, fd)| {
            let slot_name = if let Some(rest) = n.strip_prefix("fast-") {
                format!("fast-{}", rest.parse::<usize>().ok()?)
            } else {
                n.parse::<usize>().ok()?.to_string()
            };
            Some((
                dir.join(slot_name).metadata().ok()?,
                fd.parse::<RawFd>().ok()?,
            ))
        });
    if expected.is_none() && marker != "1" {
        return false;
    }
    let mut pid = std::process::id();
    while pid > 1 {
        let proc = PathBuf::from(format!("/proc/{pid}"));
        let owns = |fd: &OsStr, kind: &str| {
            fs::read_to_string(proc.join("fdinfo").join(fd)).is_ok_and(|info| {
                info.lines().any(|line| {
                    let mut f = line.split_whitespace();
                    f.next() == Some("lock:")
                        && f.next().is_some()
                        && f.next() == Some(kind)
                        && f.next() == Some("ADVISORY")
                        && f.next() == Some("WRITE")
                        && f.next().and_then(|s| s.parse().ok()) == Some(pid)
                })
            })
        };
        if let Some((meta, fd)) = &expected {
            let name = fd.to_string();
            if proc
                .join("fd")
                .join(&name)
                .metadata()
                .is_ok_and(|m| (m.dev(), m.ino()) == (meta.dev(), meta.ino()))
                && owns(OsStr::new(&name), "POSIX")
            {
                return true;
            }
        } else if let Ok(fds) = fs::read_dir(proc.join("fd")) {
            // A compiler launched before the rolling upgrade.
            if fds.flatten().any(|fd| {
                fs::read_link(fd.path()).is_ok_and(|p| {
                    p.parent() == Some(dir)
                        && p.file_name()
                            .and_then(OsStr::to_str)
                            .is_some_and(|s| s.parse::<usize>().is_ok())
                }) && owns(&fd.file_name(), "FLOCK")
            }) {
                return true;
            }
        }
        let Ok(stat) = fs::read_to_string(proc.join("stat")) else {
            break;
        };
        let Some(parent) = stat
            .rsplit_once(')')
            .and_then(|(_, fields)| fields.split_whitespace().nth(1)?.parse::<u32>().ok())
        else {
            break;
        };
        pid = parent;
    }
    false
}

// Query the actual inode. Btrfs can expose a different device number in
// /proc/locks from the one returned by stat on a subvolume.
fn held_slots(dir: &Path, limit: usize) -> io::Result<usize> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    let mut held = 0;
    for entry in entries {
        let entry = entry?;
        if entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<usize>().ok())
            .is_none_or(|n| n >= limit)
        {
            continue;
        }
        let file = File::open(entry.path())?;
        held += match file.try_lock_shared() {
            Ok(()) => usize::from(
                slot_lock(file.as_raw_fd(), libc::F_GETLK)?.l_type != libc::F_UNLCK as i16,
            ),
            Err(TryLockError::WouldBlock) => 1,
            Err(TryLockError::Error(e)) => return Err(e),
        };
    }
    Ok(held)
}

fn held_fast_slots(dir: &Path, fast_limit: usize) -> io::Result<usize> {
    if fast_limit == 0 {
        return Ok(0);
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    let mut held = 0;
    for entry in entries {
        let entry = entry?;
        if entry
            .file_name()
            .to_str()
            .and_then(|s| s.strip_prefix("fast-")?.parse::<usize>().ok())
            .is_none_or(|n| n >= fast_limit)
        {
            continue;
        }
        let file = File::open(entry.path())?;
        held += match file.try_lock_shared() {
            Ok(()) => usize::from(
                slot_lock(file.as_raw_fd(), libc::F_GETLK)?.l_type != libc::F_UNLCK as i16,
            ),
            Err(TryLockError::WouldBlock) => 1,
            Err(TryLockError::Error(e)) => return Err(e),
        };
    }
    Ok(held)
}

fn held_link_slots(dir: &Path, link_limit: usize) -> io::Result<usize> {
    if link_limit == 0 {
        return Ok(0);
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    let mut held = 0;
    for entry in entries {
        let entry = entry?;
        if entry
            .file_name()
            .to_str()
            .and_then(|s| s.strip_prefix("link-")?.parse::<usize>().ok())
            .is_none_or(|n| n >= link_limit)
        {
            continue;
        }
        let file = File::open(entry.path())?;
        held += match file.try_lock_shared() {
            Ok(()) => usize::from(
                slot_lock(file.as_raw_fd(), libc::F_GETLK)?.l_type != libc::F_UNLCK as i16,
            ),
            Err(TryLockError::WouldBlock) => 1,
            Err(TryLockError::Error(e)) => return Err(e),
        };
    }
    Ok(held)
}

#[derive(serde::Serialize)]
pub struct PermitStats {
    pub minted: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_limit: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_load1: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_cpu_psi10: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_io_psi10: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_mem_psi10: Option<f64>,
    pub in_pipe: usize,
    pub held: Option<usize>,
    pub available: Option<usize>,
    pub waiting: Option<usize>,
    pub legacy_pipe_bytes: Option<usize>,
    pub fast_minted: usize,
    pub fast_held: Option<usize>,
    pub link_minted: usize,
    pub link_held: Option<usize>,
    pub link_waiting: Option<usize>,
}

// Counting waiters can remove abandoned tickets. Take admission just as a
// compiler would, without ever queueing a report behind a compiler or a
// linker. A busy pool has no sample. The other pool can still report.
fn sample_pool<T>(
    dir: &Path,
    prefix: &str,
    held: impl FnOnce() -> io::Result<T>,
) -> Option<(T, usize)> {
    let queue = dir.join(format!("{prefix}waiting"));
    if !queue.try_exists().ok()? {
        return Some((held().ok()?, 0));
    }
    let guard = open_lock(&dir.join(format!("{prefix}admission.lock"))).ok()?;
    guard.try_lock().ok()?;
    Some((held().ok()?, waiters(&queue).ok()?.total_waiting()))
}

pub fn stats(cache: &Path) -> PermitStats {
    let dir = cache.join("locks/jobs");
    let minted = limit();
    let pressure = sample_host_pressure();
    let effective_limit = if minted > 0 && load_aware_enabled() {
        Some(effective_slot_limit(minted, pressure))
    } else {
        None
    };
    let fast_minted = fast_lane_slots(minted);
    let link_minted = link_slots(minted);
    let (link_held, link_waiting) =
        sample_pool(&dir, "link-", || held_link_slots(&dir, link_minted)).unzip();
    let (held_and_fast, waiting) = sample_pool(&dir, "", || {
        Ok((
            held_slots(&dir, minted)?,
            held_fast_slots(&dir, fast_minted)?,
        ))
    })
    .unzip();
    let (held, fast_held) = held_and_fast.unzip();
    let legacy_pipe_bytes = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(dir.join("tokens-shared"))
        .ok()
        .and_then(|fifo| {
            let mut n: libc::c_int = 0;
            (fifo.metadata().ok()?.file_type().is_fifo()
                && unsafe { libc::ioctl(fifo.as_raw_fd(), libc::FIONREAD, &raw mut n) } == 0)
                .then_some(n as usize)
        });
    let has_pressure = cfg!(target_os = "linux");
    PermitStats {
        minted,
        effective_limit,
        host_load1: has_pressure.then_some(pressure.load1),
        host_cpu_psi10: has_pressure.then_some(pressure.cpu_psi10),
        host_io_psi10: has_pressure.then_some(pressure.io_psi10),
        host_mem_psi10: has_pressure.then_some(pressure.mem_psi10),
        in_pipe: 0,
        waiting,
        held,
        available: held.map(|n| effective_limit.unwrap_or(minted).saturating_sub(n)),
        legacy_pipe_bytes,
        fast_minted,
        fast_held,
        link_minted,
        link_held,
        link_waiting,
    }
}

/// The variables in which a build is told of the tokens its compilers
/// share, as make tells its own: Cargo's first.
pub const TOLD_IN: [&str; 3] = ["CARGO_MAKEFLAGS", "MAKEFLAGS", "MFLAGS"];

/// The pipe a build's tokens are in, if it is one with a name: a file
/// that every compiler opens, reads and writes, and no input of any.
pub fn named_pipe(value: &OsStr) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let value = value.as_bytes();
    const SAYS: &[u8] = b"--jobserver-auth=fifo:";
    let at = memchr::memmem::rfind(value, SAYS)? + SAYS.len();
    let rest = &value[at..];
    let end = rest
        .iter()
        .position(u8::is_ascii_whitespace)
        .unwrap_or(rest.len());
    (end > 0).then(|| PathBuf::from(OsStr::from_bytes(&rest[..end])))
}

/// Each Cargo process has a private GNU jobserver. Its scheduling bytes
/// have no claim on the global compiler slots.
pub struct Tokens {
    path: PathBuf,
    pipe: std::sync::Arc<File>,
}

impl Drop for Tokens {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn acquire_private_fifo(dir: &Path, jobs: usize) -> Option<Tokens> {
    use std::io::Write;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    let coord = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("local-coord.lock"))
        .ok()?;
    lock(&coord).ok()?;
    // A SIGKILL can leave a name behind. The FIFO lease is inherited by
    // Cargo, so a surviving Cargo can still pass its name to new children.
    for entry in fs::read_dir(dir).ok()?.flatten() {
        if !entry.file_name().as_bytes().starts_with(b"tokens-local-") {
            continue;
        }
        if let Ok(f) = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(entry.path())
            && f.metadata().is_ok_and(|m| m.file_type().is_fifo())
            && f.try_lock().is_ok()
        {
            let _ = fs::remove_file(entry.path());
        }
    }
    let path = dir.join(format!("tokens-local-{}-{nanos:x}", std::process::id()));
    let name = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    if unsafe { libc::mkfifo(name.as_ptr(), 0o600) } != 0 {
        return None;
    }
    let tokens = (|| {
        let mut pipe = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)
            .ok()?;
        // Cargo holds one itself, as make's rules have it.
        pipe.lock_shared().ok()?;
        let fill = [b'|'; 4096];
        let mut left = jobs - 1;
        while left > 0 {
            let batch = left.min(fill.len());
            pipe.write_all(&fill[..batch]).ok()?;
            left -= batch;
        }
        Some(Tokens {
            path: path.clone(),
            pipe: pipe.into(),
        })
    })();
    if tokens.is_none() {
        let _ = fs::remove_file(&path);
    }
    tokens
}

/// Give the Cargo that `cmd` starts its tokens in a pipe with a name.
///
/// Cargo hands a token to every compiler it runs at once, and makes the
/// pipe for them itself unless it is given one. Its own has no name: the
/// compilers inherit it, and to have them inherit it Cargo starts each as
/// a copy of itself that then becomes the compiler. The copy is of all
/// the memory Cargo has in use for the workspace, made and dropped again
/// for every compiler, one at a time. A build that has two thousand
/// compilers to start and an answer ready for each spends most of its
/// time there. A pipe with a name is found by that name, nothing has to
/// be inherited, and Cargo starts a compiler without a copy of itself.
///
/// The FIFO schedules parallel work within this Cargo invocation. Global
/// admission happens only when a compiler actually runs.
///
/// The number of tokens is the one Cargo would have chosen (or `JATO_JOBS`),
/// and only where nothing says another: no option, variable or configuration
/// file. A make older than 4.4 stops at a pipe with a name, so none is given
/// where a build script would find such a make.
pub fn offer(cmd: &mut Command, cache: &Path) -> Option<Tokens> {
    use std::os::unix::ffi::OsStrExt;
    let asked = std::env::var_os("JATO_JOBSERVER");
    if asked.as_deref() == Some(OsStr::new("0")) {
        return None;
    }
    let cap = limit();
    let unlimited = std::env::var("JATO_JOBS")
        .ok()
        .is_some_and(|v| v.trim() == "0");
    let jobs = if unlimited {
        std::thread::available_parallelism().ok()?.get()
    } else {
        cap
    };
    if jobs < 2 || says_how_many(cmd) {
        return None;
    }
    if asked.as_deref() != Some(OsStr::new("1")) && !every_make_takes_a_name() {
        return None;
    }
    let dir = cache.join("locks").join("jobs");
    // The name is read up to the first space.
    if dir
        .as_os_str()
        .as_bytes()
        .iter()
        .any(u8::is_ascii_whitespace)
    {
        return None;
    }
    fs::create_dir_all(&dir).ok()?;
    let tokens = acquire_private_fifo(&dir, jobs)?;
    let lease = tokens.pipe.clone();
    unsafe {
        cmd.pre_exec(move || {
            if libc::fcntl(lease.as_raw_fd(), libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut said = OsString::from(format!("-j{jobs} --jobserver-auth=fifo:"));
    said.push(&tokens.path);
    cmd.env(TOLD_IN[0], said);
    Some(tokens)
}

/// Take back what `offer` told a command that is started without it.
pub fn withdraw(cmd: &mut Command, tokens: Option<Tokens>) {
    if tokens.is_some() {
        cmd.env_remove(TOLD_IN[0]);
    }
}

/// Whether anything tells the Cargo that `cmd` starts how many compilers
/// to run at once, or where its tokens are. Anything that might is taken
/// to: the setting is the person's.
fn says_how_many(cmd: &Command) -> bool {
    let set = |name: &str| {
        cmd.get_envs()
            .find(|(known, _)| *known == OsStr::new(name))
            .map_or_else(
                || std::env::var_os(name).is_some(),
                |(_, value)| value.is_some(),
            )
    };
    if set("CARGO_BUILD_JOBS") || TOLD_IN.iter().any(|name| set(name)) {
        return true;
    }
    let args: Vec<&OsStr> = cmd.get_args().take_while(|arg| *arg != "--").collect();
    if args_say_how_many(&args) {
        return true;
    }
    let cwd = match cmd.get_current_dir() {
        Some(dir) => dir.to_owned(),
        None => match std::env::current_dir() {
            Ok(dir) => dir,
            Err(_) => return true,
        },
    };
    let home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".cargo")));
    let dirs = cwd.ancestors().map(|dir| dir.join(".cargo")).chain(home);
    for dir in dirs {
        for file in ["config.toml", "config"] {
            match fs::read(dir.join(file)) {
                Ok(text) if settings_say_how_many(&text) => return true,
                Ok(_) => (),
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                // Not a directory, for one: then it is no setting either.
                Err(e) if e.raw_os_error() == Some(libc::ENOTDIR) => (),
                Err(_) => return true,
            }
        }
    }
    false
}

/// Whether Cargo's arguments say how many, or might: by `-j`, by a
/// setting given on the command line, or from another directory, whose
/// settings would then be the ones that count.
fn args_say_how_many(args: &[&OsStr]) -> bool {
    use std::os::unix::ffi::OsStrExt;
    args.iter().any(|arg| {
        let arg = arg.as_bytes();
        arg.starts_with(b"-j")
            || arg.starts_with(b"--jobs")
            || arg.starts_with(b"--config")
            || arg == b"-C"
            || arg.starts_with(b"-Z")
    })
}

/// Whether a configuration file of Cargo's says how many, or might: a
/// line that is no comment and has `jobs` in it, which is also how an
/// alias would say it in full, or `-j`, or that takes in other files.
fn settings_say_how_many(text: &[u8]) -> bool {
    text.split(|byte| *byte == b'\n').any(|line| {
        let line = line.trim_ascii_start();
        !line.starts_with(b"#")
            && [&b"jobs"[..], b"-j", b"include"]
                .iter()
                .any(|word| memchr::memmem::find(line, word).is_some())
    })
}

/// Whether each `make` a build script would find along PATH is one that
/// takes tokens from a pipe with a name. With none there, none will be
/// started by that name.
fn every_make_takes_a_name() -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    ["make", "gmake"].iter().all(|name| {
        let found = std::env::split_paths(&path)
            .map(|dir| dir.join(name))
            .find(|program| program.is_file());
        let Some(program) = found else {
            return true;
        };
        Command::new(program)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .is_ok_and(|said| said.status.success() && make_takes_a_name(&said.stdout))
    })
}

/// Whether a make that says this of its version is GNU make 4.4 or later.
fn make_takes_a_name(said: &[u8]) -> bool {
    let line = said.split(|byte| *byte == b'\n').next().unwrap_or_default();
    let Some(version) = line.strip_prefix(b"GNU Make ") else {
        return false;
    };
    let mut numbers = version
        .split(|byte| !byte.is_ascii_digit())
        .map(|digits| std::str::from_utf8(digits).ok()?.parse::<u32>().ok());
    match (numbers.next().flatten(), numbers.next().flatten()) {
        (Some(major), Some(minor)) => (major, minor) >= (4, 4),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn a_pipe_with_a_name_is_made_out_where_a_build_is_told_of_one() {
        let pipe = |said: &str| named_pipe(OsStr::new(said));
        assert_eq!(
            pipe("-j8 --jobserver-auth=fifo:/run/user/1/tokens-7"),
            Some(PathBuf::from("/run/user/1/tokens-7"))
        );
        assert_eq!(
            pipe("-j --jobserver-fds=fifo:/old --jobserver-auth=fifo:/new -- X=1"),
            Some(PathBuf::from("/new"))
        );
        assert_eq!(pipe("-j --jobserver-fds=8,9 --jobserver-auth=8,9"), None);
        assert_eq!(pipe("--jobserver-auth=fifo:"), None);
        assert_eq!(pipe(""), None);
    }

    #[test]
    fn what_says_how_many_compilers_to_run_is_left_to_say_it() {
        let args = |line: &str| {
            let words: Vec<&OsStr> = line.split(' ').map(OsStr::new).collect();
            args_say_how_many(&words)
        };
        assert!(!args("build --release -p app"));
        assert!(!args("+nightly check --workspace --message-format=json"));
        for line in [
            "build -j4",
            "build -j 4",
            "check --jobs=2",
            "check --jobs 2",
            "build --config build.jobs=3",
            "build --config=other.toml",
            "-C elsewhere build",
            "build -Zunstable-options",
        ] {
            assert!(args(line), "{line}");
        }
        let settings = |text: &str| settings_say_how_many(text.as_bytes());
        assert!(!settings(
            "# jobs = 2 would be too few\n[build]\nrustflags = [\"-Clink-arg=-fuse-ld=mold\"]\n\n[env]\nCC = \"cc\"\n"
        ));
        assert!(settings("[build]\njobs = 4\n"));
        assert!(settings("build.jobs = \"default\"\n"));
        assert!(settings("[alias]\nb = \"build -j2\"\n"));
        assert!(settings("  include = \"more.toml\"\n"));
        assert!(!settings(""));
    }

    #[test]
    fn a_make_is_asked_its_version_before_it_is_given_a_name() {
        let takes = |said: &str| make_takes_a_name(said.as_bytes());
        assert!(takes("GNU Make 4.4.1\nBuilt for x86_64-pc-linux-gnu\n"));
        assert!(takes("GNU Make 4.4\n"));
        assert!(takes("GNU Make 5.0\n"));
        assert!(!takes("GNU Make 4.3\nBuilt for x86_64-pc-linux-gnu\n"));
        assert!(!takes("GNU Make 3.81\n"));
        assert!(!takes("bmake 20240108\n"));
        assert!(!takes(""));
    }

    #[test]
    fn sigkill_releases_a_wrapper_reservation_before_exec() {
        const CHILD: &str = "JATO_TEST_RESERVATION_CHILD";
        if let Some(dir) = std::env::var_os(CHILD) {
            let dir = Path::new(&dir);
            let _place = take_one_of(dir, 1).unwrap();
            fs::write(dir.join("ready"), []).unwrap();
            loop {
                std::thread::park();
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "jobs::tests::sigkill_releases_a_wrapper_reservation_before_exec",
            ])
            .env(CHILD, dir.path())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let begun = Instant::now();
        while !dir.path().join("ready").exists() {
            assert!(begun.elapsed() < Duration::from_secs(30));
            assert!(child.try_wait().unwrap().is_none());
            std::thread::sleep(Duration::from_millis(5));
        }
        let jobs = dir.path().join("locks/jobs");
        assert_eq!(held_slots(&jobs, 1).unwrap(), 1);
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(held_slots(&jobs, 1).unwrap(), 0);
        assert!(take_one_of(dir.path(), 1).unwrap().slot.is_some());
    }

    #[test]
    fn waiting_builds_receive_their_share_as_running_compilers_finish() {
        let cache = tempfile::tempdir().unwrap();
        let cache = cache.path();
        let mut large: Vec<_> = (0..4)
            .map(|_| take_for_group(cache, 4, 11).unwrap())
            .collect();
        std::thread::scope(|scope| {
            let (send, recv) = mpsc::channel();
            for group in [11, 11, 22, 22] {
                let send = send.clone();
                scope.spawn(move || {
                    send.send((group, take_for_group(cache, 4, group).unwrap()))
                        .unwrap()
                });
            }
            let start = Instant::now();
            while stats(cache).waiting != Some(4) {
                assert!(start.elapsed() < Duration::from_secs(10));
                std::thread::sleep(Duration::from_millis(5));
            }
            let mut small = Vec::new();
            for _ in 0..2 {
                large.pop();
                let (group, slot) = recv.recv_timeout(Duration::from_secs(5)).unwrap();
                assert_eq!(group, 22);
                small.push(slot);
            }
            drop(large);
            for _ in 0..2 {
                assert_eq!(recv.recv_timeout(Duration::from_secs(5)).unwrap().0, 11);
            }
            drop(small);
        });
        // A program another test is starting holds a copy of every open
        // file, the admission lock among them, until it runs. A busy pool
        // has no sample.
        let start = Instant::now();
        let waiting = loop {
            match stats(cache).waiting {
                None if start.elapsed() < Duration::from_secs(10) => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                waiting => break waiting,
            }
        };
        assert_eq!(waiting, Some(0));
    }

    #[test]
    fn no_more_than_the_limit_hold_a_place_and_the_next_gets_one_freed() {
        let dir = tempfile::tempdir().unwrap();
        let first = take_one_of(dir.path(), 2).unwrap();
        let second = take_one_of(dir.path(), 2).unwrap();
        assert!(first.slot.is_some() && second.slot.is_some());
        let (sent, got) = mpsc::channel();
        let cache = dir.path().to_owned();
        let waiter = std::thread::spawn(move || {
            let third = take_one_of(&cache, 2).unwrap();
            sent.send(third.waited).unwrap();
            third
        });
        assert!(got.recv_timeout(Duration::from_millis(150)).is_err());
        drop(first);
        let waited = got.recv_timeout(Duration::from_secs(20)).unwrap();
        assert!(waited >= Duration::from_millis(100), "{waited:?}");
        let third = waiter.join().unwrap();
        assert!(third.slot.is_some());
        // No limit, and no directory to keep locks in, both mean go ahead.
        assert!(take_one_of(dir.path(), 0).unwrap().slot.is_none());
        assert!(take_one_of(Path::new("/proc/nowhere"), 2).is_err());
        drop((second, third));
        assert!(take_one_of(dir.path(), 1).unwrap().slot.is_some());
    }

    // Probing waiters() outside admission.lock can unlink a ticket between
    // creation and flock. Signal after locking it instead. The small-host
    // test controls the age of the ticket independently of worker delays.
    thread_local! {
        static QUEUED: std::cell::Cell<Option<mpsc::Sender<()>>> = const { std::cell::Cell::new(None) };
        static CLOCK: std::cell::OnceCell<std::sync::Arc<std::sync::atomic::AtomicU64>> = const { std::cell::OnceCell::new() };
    }

    pub(super) fn ticket_ready() {
        if let Some(sender) = QUEUED.take() {
            sender.send(()).unwrap();
        }
    }

    pub(super) fn queue_time(real: u128) -> u128 {
        CLOCK.with(|clock| {
            clock.get().map_or(real, |now| {
                u128::from(now.load(std::sync::atomic::Ordering::SeqCst))
            })
        })
    }

    #[test]
    fn fast_metadata_lane_bypasses_saturated_normal_pool_and_shares_fairly() {
        let cache = tempfile::tempdir().unwrap();
        let cache = cache.path();
        // limit = 4 => fast_lane_slots(4) == 2.
        let normal_held: Vec<_> = (0..4)
            .map(|_| take_for_group_with_priority(cache, 4, 10, Priority::Normal).unwrap())
            .collect();
        // Even with all 4 normal slots saturated, two concurrent FastMetadata
        // jobs get immediate overflow slots (`fast-0`, `fast-1`) without waiting.
        let fast_a = take_for_group_with_priority(cache, 4, 20, Priority::FastMetadata).unwrap();
        let fast_b = take_for_group_with_priority(cache, 4, 20, Priority::FastMetadata).unwrap();
        assert!(matches!(fast_a.slot, Some((Slot::Fast(_), _))));
        assert!(matches!(fast_b.slot, Some((Slot::Fast(_), _))));
        assert_eq!(held_fast_slots(&cache.join("locks/jobs"), 2).unwrap(), 2);

        // Now both fast-lane slots are full (group 20 holds 2). Group 20 and
        // group 30 (holds 0) both queue FastMetadata waiters: group 30 must win
        // the first freed fast-lane slot via global fair sharing.
        std::thread::scope(|scope| {
            let (send, recv) = mpsc::channel();
            for group in [20u32, 30u32] {
                let send = send.clone();
                let (ready, queued) = mpsc::channel();
                scope.spawn(move || {
                    QUEUED.set(Some(ready));
                    let p = take_for_group_with_priority(cache, 4, group, Priority::FastMetadata)
                        .unwrap();
                    send.send((group, p)).unwrap();
                });
                queued.recv().unwrap();
            }
            drop(send);
            drop(fast_a);
            let (winner, p1) = recv.recv().unwrap();
            assert_eq!(winner, 30, "less-served fast group should win first");
            drop(fast_b);
            let (second, p2) = recv.recv().unwrap();
            assert_eq!(second, 20);
            drop((p1, p2));
        });
        drop(normal_held);
        assert_eq!(held_slots(&cache.join("locks/jobs"), 4).unwrap(), 0);
        assert_eq!(held_fast_slots(&cache.join("locks/jobs"), 2).unwrap(), 0);
    }

    #[test]
    fn fast_metadata_wins_tie_on_small_host_without_starving_normal() {
        let cache = tempfile::tempdir().unwrap();
        let cache = cache.path();
        // limit = 2 => fast_lane_slots(2) == 0, so both classes share normal slots.
        let mut held: Vec<_> = (0..2)
            .map(|_| take_for_group_with_priority(cache, 2, 10, Priority::Normal).unwrap())
            .collect();
        std::thread::scope(|scope| {
            let (send, recv) = mpsc::channel();
            use std::sync::{
                Arc,
                atomic::{AtomicU64, Ordering},
            };
            let clock = Arc::new(AtomicU64::new(1));
            let enqueue = |group, priority| {
                let (ready, queued) = mpsc::channel();
                let clock = clock.clone();
                let send = send.clone();
                scope.spawn(move || {
                    CLOCK.with(|cell| cell.set(clock).unwrap());
                    QUEUED.set(Some(ready));
                    let p = take_for_group_with_priority(cache, 2, group, priority).unwrap();
                    send.send((group, p)).unwrap();
                });
                queued.recv().unwrap();
            };
            enqueue(20, Priority::Normal);
            clock.store(200_000_000, Ordering::SeqCst);
            enqueue(30, Priority::FastMetadata);
            // One nanosecond before the anti-starvation threshold.
            held.pop();
            let (first, p1) = recv.recv().unwrap();
            assert_eq!(
                first, 30,
                "FastMetadata should win tie when normal is fresh"
            );

            // At exactly 200 ms, the older normal request wins the tie.
            clock.store(200_000_001, Ordering::SeqCst);
            enqueue(40, Priority::FastMetadata);
            drop(send);
            held.pop();
            let (second, p2) = recv.recv().unwrap();
            assert_eq!(
                second, 20,
                "starved Normal group holding 0 slots must not be starved by fresh FastMetadata"
            );
            drop((p1, p2));
            let (third, p3) = recv.recv().unwrap();
            assert_eq!(third, 40);
            drop(p3);
        });
    }

    #[test]
    fn sigkill_releases_fast_lane_slot() {
        const CHILD: &str = "JATO_TEST_FAST_RESERVATION_CHILD";
        if let Some(dir) = std::env::var_os(CHILD) {
            let dir = Path::new(&dir);
            let _normal: Vec<_> = (0..4)
                .map(|_| take_for_group_with_priority(dir, 4, 1, Priority::Normal).unwrap())
                .collect();
            let _fast = take_for_group_with_priority(dir, 4, 2, Priority::FastMetadata).unwrap();
            assert!(matches!(_fast.slot, Some((Slot::Fast(_), _))));
            fs::write(dir.join("ready"), []).unwrap();
            loop {
                std::thread::park();
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "jobs::tests::sigkill_releases_fast_lane_slot"])
            .env(CHILD, dir.path())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let begun = Instant::now();
        while !dir.path().join("ready").exists() {
            assert!(begun.elapsed() < Duration::from_secs(30));
            assert!(child.try_wait().unwrap().is_none());
            std::thread::sleep(Duration::from_millis(5));
        }
        let jobs = dir.path().join("locks/jobs");
        assert_eq!(held_fast_slots(&jobs, 2).unwrap(), 1);
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(held_fast_slots(&jobs, 2).unwrap(), 0);
    }

    #[test]
    fn heavy_link_gate_caps_concurrency_and_sigkill_releases_link_slot() {
        const CHILD: &str = "JATO_TEST_LINK_RESERVATION_CHILD";
        if let Some(dir) = std::env::var_os(CHILD) {
            let dir = Path::new(&dir);
            let place = take_heavy_link_for_group(dir, 8, 1, 7).unwrap();
            let mut cmd = Command::new("/bin/sleep");
            cmd.arg("60");
            Place::attach(Some(&place), &mut cmd);
            let mut sleeper = cmd.spawn().unwrap();
            drop(place);
            let tmp_pid = dir.join("child-pid.tmp");
            fs::write(&tmp_pid, sleeper.id().to_string()).unwrap();
            fs::rename(&tmp_pid, dir.join("child-pid")).unwrap();
            let _ = sleeper.wait();
            return;
        }
        assert_eq!(link_slots(64), 21);
        assert_eq!(link_slots(32), 10);
        assert_eq!(link_slots(16), 5);
        assert_eq!(link_slots(4), 2);
        assert_eq!(link_slots(2), 0);

        let idle = Place {
            slot: None,
            link_slot: None,
            heavy_link: true,
            held: 2,
            limit: 64,
            effective_limit: 64,
            load_throttled: false,
            waited: Duration::ZERO,
        };
        let busy = Place {
            slot: None,
            link_slot: None,
            heavy_link: true,
            held: 52,
            limit: 64,
            effective_limit: 64,
            load_throttled: false,
            waited: Duration::ZERO,
        };
        let load_capped = Place {
            slot: None,
            link_slot: None,
            heavy_link: true,
            held: 10,
            limit: 64,
            effective_limit: 24,
            load_throttled: true,
            waited: Duration::ZERO,
        };
        assert_eq!(recommended_mold_threads(Some(&idle)), Some(32));
        assert_eq!(recommended_mold_threads(Some(&busy)), Some(10));
        assert_eq!(recommended_mold_threads(Some(&load_capped)), Some(11));

        let dir = tempfile::tempdir().unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "jobs::tests::heavy_link_gate_caps_concurrency_and_sigkill_releases_link_slot",
            ])
            .env(CHILD, dir.path())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let begun = Instant::now();
        let pid_path = dir.path().join("child-pid");
        while !pid_path.exists() {
            assert!(begun.elapsed() < Duration::from_secs(30));
            assert!(child.try_wait().unwrap().is_none());
            std::thread::sleep(Duration::from_millis(5));
        }
        let sleeper_pid: i32 = fs::read_to_string(&pid_path)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let jobs = dir.path().join("locks/jobs");
        assert_eq!(held_link_slots(&jobs, 1).unwrap(), 1);
        assert_eq!(held_slots(&jobs, 8).unwrap(), 1);

        // SIGKILL the exec'd child directly -> kernel must release BOTH slots.
        unsafe { libc::kill(sleeper_pid, libc::SIGKILL) };
        child.wait().unwrap();
        assert_eq!(held_link_slots(&jobs, 1).unwrap(), 0);
        assert_eq!(held_slots(&jobs, 8).unwrap(), 0);
    }

    #[test]
    fn load_aware_slot_cap_scales_smoothly_and_preserves_fast_lane() {
        // Parsers handle real Linux /proc payloads and empty/malformed inputs cleanly.
        assert!((parse_loadavg_1m("78.60 78.89 86.23 71/16939 4148296\n") - 78.60).abs() < 1e-6);
        assert_eq!(parse_loadavg_1m(""), 0.0);
        assert!(
            (parse_psi_some_avg10(
                "some avg10=12.70 avg60=10.20 avg300=10.91 total=36366\nfull avg10=0.00\n"
            ) - 12.70)
                .abs()
                < 1e-6
        );
        assert_eq!(parse_psi_some_avg10("malformed"), 0.0);

        // Small hosts (< 4 cores) are never throttled.
        let extreme = HostPressure {
            load1: 200.0,
            cpu_psi10: 90.0,
            io_psi10: 50.0,
            mem_psi10: 30.0,
        };
        assert_eq!(effective_slot_limit(2, extreme), 2);
        assert_eq!(effective_slot_limit(3, extreme), 3);

        // High whole-host load1 (e.g. unrelated services/tests) with low kernel
        // PSI stays at full 64 slots instead of starving compilers.
        assert_eq!(
            effective_slot_limit(
                64,
                HostPressure {
                    load1: 120.0,
                    cpu_psi10: 8.0,
                    io_psi10: 4.0,
                    mem_psi10: 1.0,
                }
            ),
            64
        );

        // Moderate PSI backs off gently without pinching to the floor.
        let moderate = effective_slot_limit(
            64,
            HostPressure {
                load1: 88.8,
                cpu_psi10: 20.0,
                io_psi10: 10.0,
                mem_psi10: 2.5,
            },
        );
        assert!((48..=54).contains(&moderate), "moderate={moderate}");

        // Severe PSI clamps at the guaranteed floor (16 on 64-core).
        assert_eq!(effective_slot_limit(64, extreme), 16);

        // Sudden 10-second CPU/memory PSI burst scales slots down cleanly.
        let burst = effective_slot_limit(
            64,
            HostPressure {
                load1: 50.0,
                cpu_psi10: 45.0,
                io_psi10: 15.0,
                mem_psi10: 15.0,
            },
        );
        assert_eq!(burst, 16);

        // Live admission enforces effective_limit < limit on Normal builds while
        // still admitting FastMetadata immediately via fast-lane overflow slots.
        let cache = tempfile::tempdir().unwrap();
        let cache = cache.path();
        // On limit = 8, floor = (8/4).clamp(2, 16) = 2; extreme pressure caps normal slots at 2.
        let p1 = take_for_group_with_priority_inner(
            cache,
            8,
            10,
            Priority::Normal,
            true,
            Some(extreme),
            None,
        )
        .unwrap();
        let p2 = take_for_group_with_priority_inner(
            cache,
            8,
            10,
            Priority::Normal,
            true,
            Some(extreme),
            None,
        )
        .unwrap();
        assert_eq!(p1.effective_limit, 2);
        assert_eq!(p2.effective_limit, 2);

        // FastMetadata still gets an immediate overflow slot (`fast-0`) despite
        // normal pool being capped at 2 of 8!
        let fast = take_for_group_with_priority_inner(
            cache,
            8,
            20,
            Priority::FastMetadata,
            true,
            Some(extreme),
            None,
        )
        .unwrap();
        assert!(matches!(fast.slot, Some((Slot::Fast(_), _))));

        // A 3rd Normal job must block until one of the 2 held slots is released,
        // even though 6 physical normal slot files (2..8) are unlocked.
        let (tx, rx) = mpsc::channel();
        let cache_owned = cache.to_path_buf();
        let waiter = std::thread::spawn(move || {
            let p3 = take_for_group_with_priority_inner(
                &cache_owned,
                8,
                30,
                Priority::Normal,
                true,
                Some(extreme),
                None,
            )
            .unwrap();
            tx.send((p3.load_throttled, p3.waited)).unwrap();
            p3
        });
        assert!(rx.recv_timeout(Duration::from_millis(120)).is_err());
        drop(p1);
        let (throttled, waited) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(throttled, "3rd normal job should record load throttling");
        assert!(waited >= Duration::from_millis(80), "{waited:?}");
        let p3 = waiter.join().unwrap();
        drop((p2, p3, fast));
    }
}
