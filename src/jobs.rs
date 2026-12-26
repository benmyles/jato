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
//! ends in any way. One wrapper of each waiting build looks for a free place
//! and the others of that build wait behind it in the kernel. There is no
//! lock all of them share and nothing is written to any file: who is looking,
//! and which build has how many places, is read from the locks themselves.
//!
//! A build that finds a free place leaves it to a waiting build that has
//! fewer, but not for long. A place that stays free is worse than one that
//! went to the wrong build, and a compiler too many for a moment costs
//! nothing: with a lock that kept all of this exact, eight hundred waiting
//! compilers once left nine places in ten empty.
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, TryLockError};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

/// Set for a compiler that holds a place, so that a compiler it starts in
/// turn does not wait for a second one.
pub const HELD: &str = "JATO_JOB";

/// Where the files are that stand for places. An earlier Jato keeps its own
/// in `locks/jobs`, where the pipes of tokens still are, and counts those
/// alone: a build it started goes on beside the new ones until it is done.
const PLACES: &str = "locks/permits";
/// The files on which builds take turns at looking for a place.
const QUEUE: &str = "queue";
const LINK_QUEUE: &str = "link-queue";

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
    slot: Option<(Slot, Reserved)>,
    link_slot: Option<Reserved>,
    /// The build it is for.
    group: u32,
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

/// One `fcntl` about the bytes from `at` on, all there are if `len` is 0.
fn record_lock(
    fd: RawFd,
    op: libc::c_int,
    kind: libc::c_int,
    at: i64,
    len: i64,
) -> io::Result<libc::flock> {
    let mut l: libc::flock = unsafe { std::mem::zeroed() };
    l.l_type = kind as _;
    l.l_whence = libc::SEEK_SET as _;
    l.l_start = at as _;
    l.l_len = len as _;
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
    if let Some(marker) = std::env::var_os(HELD)
        && inherited_slot(&cache.join(PLACES), &marker)
    {
        return Ok(Place::free());
    }
    let group = std::env::var("JATO_BUILD_GROUP")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| unsafe { libc::getppid() as u32 });
    let load_aware = load_aware_enabled();
    if priority == Priority::HeavyLink {
        let links = link_slots(limit);
        take_heavy_link_for_group_inner(cache, limit, links, group, load_aware, None, PATIENCE)
    } else {
        take_for_group_with_priority_inner(
            cache, limit, group, priority, load_aware, None, deadline, PATIENCE,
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
    let patience = tests::PATIENCE;
    take_heavy_link_for_group_inner(cache, limit, max_links, group, false, None, patience)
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
    patience: Duration,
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
            patience,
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
        patience,
    )?;
    place.link_slot = link_slot;
    place.heavy_link = true;
    place.limit = limit;
    place.held = held_slots(&cache.join(PLACES), limit).unwrap_or(1).max(1);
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
    patience: Duration,
) -> io::Result<(Reserved, bool)> {
    let dir = cache.join(PLACES);
    let mut queue = Queue::open(&dir, LINK_QUEUE, NORMAL, group)?;
    let mut links = Pool::new(&dir, "link-", max_links);
    let mut patience = Patience::new(patience);
    let mut ever_throttled = false;
    loop {
        let cap = match pressure_override {
            Some(p) => link_slots(effective_slot_limit(normal_limit, p)).clamp(1, max_links),
            None if load_aware => {
                link_slots(effective_slot_limit(normal_limit, cached_host_pressure()))
                    .clamp(1, max_links)
            }
            None => max_links,
        };
        let throttled = cap < max_links;
        links.start_over();
        links.look(throttled)?;
        let full = throttled && links.taken.len() >= cap;
        let mut left = false;
        if links.free.is_empty() || full {
            ever_throttled |= !links.free.is_empty();
            patience.used();
        } else if patience.left() && queue.goes_after(&mut links, None, false)? {
            left = true;
        } else if let Some((_, seat)) = links.reserve(group)? {
            return Ok((seat, ever_throttled));
        }
        if !queue.turn {
            links.close();
            queue.wait_for_turn(None)?;
        } else if left {
            patience.wait();
        } else {
            pause(if throttled { 25 } else { POLL_MS }, None)?;
        }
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
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir)?;
            }
            options.create(true).truncate(false).open(path)
        }
        opened => opened,
    }
}

/// How long a build that found no free place waits before it looks again.
/// Only one wrapper of a build looks, and on a full machine that is one
/// question to the kernel for each place.
const POLL_MS: u64 = 4;
/// How long a build goes on leaving a free place to one that has fewer. That
/// one looks every few milliseconds. If it has not come by then it waits for a
/// processor itself, and somebody who is running does more with the place.
const PATIENCE: Duration = Duration::from_millis(30);
/// How long a compiler can be passed over for a check of a build that has no
/// more places than its own.
const CHECKS_FIRST: Duration = Duration::from_millis(200);

/// The classes, in the order in which equally served builds go.
const FAST: u8 = 0;
const NORMAL: u8 = 1;

/// Where the wrappers of a build wait that found no place for one class of
/// its compilers. One of them has the turn to go on looking, and the others
/// wait for it in the kernel, in the order they came. The turn is a lock on
/// one byte of a file, and where the byte is says which class and build it is
/// for: whoever finds a place asks the kernel who else is looking.
struct Queue {
    file: File,
    class: u8,
    group: u32,
    since: Instant,
    turn: bool,
}

impl Queue {
    fn open(dir: &Path, name: &str, class: u8, group: u32) -> io::Result<Self> {
        Ok(Self {
            file: open_lock(&dir.join(name))?,
            class,
            group,
            since: Instant::now(),
            turn: false,
        })
    }

    fn wait_for_turn(&mut self, deadline: Option<Instant>) -> io::Result<()> {
        let at = i64::from(self.class) << 32 | i64::from(self.group);
        let lock = |op| record_lock(self.file.as_raw_fd(), op, libc::F_WRLCK as _, at, 1);
        if deadline.is_none() {
            lock(libc::F_OFD_SETLKW)?;
        } else {
            // Only explicit diagnostic deadlines need a wait that ends.
            while let Err(e) = lock(libc::F_OFD_SETLK) {
                if !matches!(e.raw_os_error(), Some(libc::EAGAIN | libc::EACCES)) {
                    return Err(e);
                }
                pause(POLL_MS, deadline)?;
            }
        }
        self.turn = true;
        Ok(())
    }

    /// Whether another build that looks for such a place should have it: one
    /// that has fewer, or as many and wants it for a check.
    fn goes_after(
        &self,
        pool: &mut Pool,
        mut other: Option<&mut Pool>,
        checks_only: bool,
    ) -> io::Result<bool> {
        let mut looking = lookers(&self.file)?;
        looking.retain(|&(class, group)| group != self.group && (class == FAST || !checks_only));
        if looking.is_empty() {
            return Ok(false);
        }
        pool.look(true)?;
        if let Some(other) = other.as_deref_mut() {
            other.look(true)?;
        }
        let served = |build: u32| {
            let of = |pool: &Pool| pool.taken.iter().filter(|&&by| by == Some(build)).count();
            of(pool) + other.as_deref().map_or(0, of)
        };
        let class = if self.since.elapsed() < CHECKS_FIRST {
            self.class
        } else {
            FAST
        };
        let own = (served(self.group), class);
        Ok(looking
            .iter()
            .any(|&(class, group)| (served(group), class) < own))
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        // Closing gives the turn up too, but a child that another thread is
        // starting has a copy of every open file until it runs its program.
        if self.turn {
            give_up_records(&self.file);
        }
    }
}

/// Give up every lock on bytes of a file that was taken through this open
/// file or a copy of it.
fn give_up_records(file: &File) {
    let _ = record_lock(
        file.as_raw_fd(),
        libc::F_OFD_SETLK,
        libc::F_UNLCK as _,
        0,
        0,
    );
}

/// The class and build of each turn that anybody has, but for the one taken
/// through this open file. The kernel names one lock among some bytes at a
/// time, so what is before and what is after it is asked about again.
fn lookers(file: &File) -> io::Result<Vec<(u8, u32)>> {
    let mut found = Vec::new();
    let mut parts = vec![(0, i64::from(NORMAL + 1) << 32)];
    while let Some((from, to)) = parts.pop() {
        if from >= to {
            continue;
        }
        let l = record_lock(
            file.as_raw_fd(),
            libc::F_OFD_GETLK,
            libc::F_WRLCK as _,
            from,
            to - from,
        )?;
        if l.l_type == libc::F_UNLCK as i16 {
            continue;
        }
        if l.l_len != 1 {
            // Nobody's turn: somebody has locked the file.
            break;
        }
        found.push(((l.l_start >> 32) as u8, l.l_start as u32));
        parts.extend([(from, l.l_start), (l.l_start + 1, to)]);
    }
    Ok(found)
}

/// A file that stands for a place. A process opens each only once at a time,
/// for all of its threads. Closing any descriptor of a file gives up the
/// locks a process has on it, and a compiler closes what it was left of
/// another thread's when it starts: it would lose its place there.
struct Seat {
    file: File,
    /// Whether a thread of this process has it. To the kernel they are one.
    ours: AtomicBool,
}

/// Where in the file of a place its holder says which build it is for: a
/// wrapper that has reserved it, and the compiler it is then handed to. Both
/// are there for a moment, so they are not the same byte.
const RESERVED_FOR: i64 = 1 << 32;
const RUNS_FOR: i64 = 2 << 32;

impl Seat {
    fn open(path: PathBuf) -> io::Result<Arc<Self>> {
        static OPEN: Mutex<BTreeMap<PathBuf, Weak<Seat>>> = Mutex::new(BTreeMap::new());
        let mut open = OPEN.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(seat) = open.get(&path).and_then(Weak::upgrade) {
            return Ok(seat);
        }
        let mut file = open_lock(&path)?;
        if file.as_raw_fd() == crate::command::HELD_FD {
            file = file.try_clone()?;
        }
        let seat = Arc::new(Self {
            file,
            ours: AtomicBool::new(false),
        });
        open.retain(|_, seat| seat.strong_count() > 0);
        open.insert(path, Arc::downgrade(&seat));
        Ok(seat)
    }

    /// The build this place is taken by.
    fn holder(&self) -> io::Result<Option<u32>> {
        let l = record_lock(
            self.file.as_raw_fd(),
            libc::F_GETLK,
            libc::F_WRLCK as _,
            0,
            0,
        )?;
        Ok((l.l_type != libc::F_UNLCK as i16).then_some(l.l_start as u32))
    }

    /// Take it for a build, unless somebody else was quicker.
    fn reserve(self: Arc<Self>, group: u32) -> io::Result<Option<Reserved>> {
        if self.ours.swap(true, Ordering::AcqRel) {
            return Ok(None);
        }
        // From here on it is given up again unless it is returned.
        let reserved = Reserved(self);
        match reserved.0.file.try_lock() {
            Ok(()) => (),
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(e)) => return Err(e),
        }
        // A compiler takes its lock before its wrapper's goes. Only now can
        // no wrapper hand the place to one any more.
        if reserved.0.holder()?.is_some() {
            return Ok(None);
        }
        record_lock(
            reserved.0.file.as_raw_fd(),
            libc::F_OFD_SETLK,
            libc::F_WRLCK as _,
            RESERVED_FOR | i64::from(group),
            1,
        )?;
        Ok(Some(reserved))
    }

    /// Give up what a wrapper has of it. Whoever has a copy of the open file
    /// can do that, and the compiler does once it has its own lock.
    fn release(&self) {
        let _ = self.file.unlock();
        give_up_records(&self.file);
    }
}

/// A place that a wrapper has taken and not handed to a compiler yet.
struct Reserved(Arc<Seat>);

impl Drop for Reserved {
    fn drop(&mut self) {
        self.0.release();
        self.0.ours.store(false, Ordering::Release);
    }
}

/// One kind of place, and what the present look at them has come to.
struct Pool {
    dir: PathBuf,
    prefix: &'static str,
    seats: Vec<Option<Arc<Seat>>>,
    /// Wrappers that look at one moment begin at different places.
    first: usize,
    looked: usize,
    free: Vec<usize>,
    /// The taken ones, each by the build that has it where that is known.
    taken: Vec<Option<u32>>,
}

impl Pool {
    fn new(dir: &Path, prefix: &'static str, size: usize) -> Self {
        Self {
            dir: dir.to_owned(),
            prefix,
            seats: vec![None; size],
            first: std::process::id() as usize,
            looked: 0,
            free: Vec::new(),
            taken: Vec::new(),
        }
    }

    fn start_over(&mut self) {
        self.looked = 0;
        self.free.clear();
        self.taken.clear();
    }

    /// Keep no file open while waiting for a turn.
    fn close(&mut self) {
        self.seats.fill(None);
    }

    /// Go on looking to the first free place, or at all that are left.
    fn look(&mut self, all: bool) -> io::Result<()> {
        while self.looked < self.seats.len() && (all || self.free.is_empty()) {
            let i = (self.first + self.looked) % self.seats.len();
            self.looked += 1;
            let seat = match &self.seats[i] {
                Some(seat) => seat,
                None => {
                    let path = self.dir.join(format!("{}{i}", self.prefix));
                    match Seat::open(path) {
                        Ok(seat) => self.seats[i].insert(seat),
                        // No more files for this process. It makes do with
                        // the places it could open.
                        Err(e)
                            if e.raw_os_error() == Some(libc::EMFILE)
                                && self.seats.iter().any(Option::is_some) =>
                        {
                            self.taken.push(None);
                            continue;
                        }
                        Err(e) => return Err(e),
                    }
                }
            };
            match seat.holder()? {
                Some(build) => self.taken.push(Some(build)),
                None => self.free.push(i),
            }
        }
        Ok(())
    }

    /// Take the first of the free ones that is so still.
    fn reserve(&mut self, group: u32) -> io::Result<Option<(usize, Reserved)>> {
        for &i in &self.free {
            let seat = self.seats[i].clone().expect("looked at");
            if let Some(reserved) = seat.reserve(group)? {
                return Ok(Some((i, reserved)));
            }
        }
        Ok(None)
    }
}

/// For how much longer a free place is left to others.
struct Patience {
    most: Duration,
    since: Option<Instant>,
}

impl Patience {
    fn new(most: Duration) -> Self {
        Self { most, since: None }
    }

    fn left(&self) -> bool {
        self.since.is_none_or(|since| since.elapsed() < self.most)
    }

    fn wait(&mut self) {
        self.since.get_or_insert_with(Instant::now);
        std::thread::sleep(Duration::from_millis(2));
    }

    /// No place is free: somebody took the one that was left.
    fn used(&mut self) {
        self.since = None;
    }
}

/// Wait a moment, unless the time a diagnostic was given is over.
fn pause(ms: u64, deadline: Option<Instant>) -> io::Result<()> {
    let mut wait = Duration::from_millis(ms);
    if let Some(end) = deadline {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        wait = wait.min(left);
    }
    std::thread::sleep(wait);
    Ok(())
}

#[cfg(test)]
fn take_one_of(cache: &Path, limit: usize) -> io::Result<Place> {
    take_one_of_priority(cache, limit, Priority::Normal, None)
}

#[cfg(test)]
fn take_for_group(cache: &Path, limit: usize, group: u32) -> io::Result<Place> {
    take_for_group_with_priority(cache, limit, group, Priority::Normal)
}

#[cfg(test)]
fn take_for_group_with_priority(
    cache: &Path,
    limit: usize,
    group: u32,
    priority: Priority,
) -> io::Result<Place> {
    let patience = tests::PATIENCE;
    take_for_group_with_priority_inner(cache, limit, group, priority, false, None, None, patience)
}

#[allow(clippy::too_many_arguments)]
fn take_for_group_with_priority_inner(
    cache: &Path,
    limit: usize,
    group: u32,
    priority: Priority,
    load_aware: bool,
    pressure_override: Option<HostPressure>,
    deadline: Option<Instant>,
    patience: Duration,
) -> io::Result<Place> {
    if limit == 0 {
        return Ok(Place::free());
    }
    let begun = Instant::now();
    let dir = cache.join(PLACES);
    let is_fast = priority == Priority::FastMetadata;
    let class = if is_fast { FAST } else { NORMAL };
    let mut queue = Queue::open(&dir, QUEUE, class, group)?;
    let mut normal = Pool::new(&dir, "", limit);
    let mut fast = Pool::new(&dir, "fast-", fast_lane_slots(limit));
    let mut patience = Patience::new(patience);
    let mut ever_throttled = false;
    loop {
        let eff_limit = match pressure_override {
            Some(p) => effective_slot_limit(limit, p),
            None if load_aware => effective_slot_limit(limit, cached_host_pressure()),
            None => limit,
        };
        let throttled = eff_limit < limit;
        normal.start_over();
        fast.start_over();
        normal.look(throttled)?;
        let full = throttled && normal.taken.len() >= eff_limit;
        ever_throttled |= full && !is_fast && !normal.free.is_empty();
        // A check has places of its own beside the others.
        let beside = is_fast && (full || normal.free.is_empty());
        let (pool, other) = if beside {
            fast.look(false)?;
            (&mut fast, &mut normal)
        } else {
            (&mut normal, &mut fast)
        };
        let mut left = false;
        if pool.free.is_empty() || (full && !beside) {
            patience.used();
        } else if patience.left() && queue.goes_after(pool, Some(other), beside)? {
            left = true;
        } else if let Some((i, seat)) = pool.reserve(group)? {
            let slot = if beside {
                Slot::Fast(i)
            } else {
                Slot::Normal(i)
            };
            let waited = begun.elapsed();
            if ever_throttled {
                record_load_throttle(cache, waited);
            }
            return Ok(Place {
                slot: Some((slot, seat)),
                link_slot: None,
                group,
                heavy_link: false,
                held: normal.taken.len() + 1,
                limit,
                effective_limit: eff_limit,
                load_throttled: ever_throttled,
                waited,
            });
        }
        if !queue.turn {
            normal.close();
            fast.close();
            queue.wait_for_turn(deadline)?;
        } else if left {
            patience.wait();
        } else {
            pause(if throttled && !is_fast { 25 } else { POLL_MS }, deadline)?;
        }
    }
}

impl Place {
    fn free() -> Self {
        Self {
            slot: None,
            link_slot: None,
            group: 0,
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
        let Some(place) = place else { return };
        let Some((slot, seat)) = place.slot.as_ref() else {
            return;
        };
        cmd.env(HELD, slot.marker(seat.0.file.as_raw_fd()));
        let runs_for = RUNS_FOR | i64::from(place.group);
        let seats = [Some(seat), place.link_slot.as_ref()].map(|seat| seat.map(|s| s.0.clone()));
        unsafe {
            cmd.pre_exec(move || {
                for seat in seats.iter().flatten() {
                    let fd = seat.file.as_raw_fd();
                    if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    // Another compiler of the build can have it only where
                    // this place was handed on before, to a program that
                    // then did not start. One too many is no reason to wait.
                    match record_lock(fd, libc::F_SETLK, libc::F_WRLCK as _, runs_for, 1) {
                        Err(e)
                            if !matches!(e.raw_os_error(), Some(libc::EAGAIN | libc::EACCES)) =>
                        {
                            return Err(e);
                        }
                        _ => (),
                    }
                    // Same open description as the wrapper. From now on only
                    // the process lock counts, even if the wrapper is still
                    // draining a pipe a grandchild kept open.
                    seat.release();
                }
                Ok(())
            });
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

/// How many places of a kind are taken, and none where there are no files
/// for them yet. A place without a holder is reserved for an instant to see:
/// a wrapper may have it and not have said so yet.
fn held(dir: &Path, prefix: &str, limit: usize) -> io::Result<usize> {
    let mut held = 0;
    for i in 0..limit {
        let path = dir.join(format!("{prefix}{i}"));
        if path.try_exists()? {
            let seat = Seat::open(path)?;
            held += usize::from(seat.holder()?.is_some() || seat.reserve(0)?.is_none());
        }
    }
    Ok(held)
}

fn held_slots(dir: &Path, limit: usize) -> io::Result<usize> {
    held(dir, "", limit)
}

/// How many builds are looking for a place.
fn waiting(dir: &Path, queue: &str) -> io::Result<usize> {
    let file = match File::open(dir.join(queue)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        opened => opened?,
    };
    let mut builds: Vec<u32> = lookers(&file)?
        .into_iter()
        .map(|(_, build)| build)
        .collect();
    builds.sort_unstable();
    builds.dedup();
    Ok(builds.len())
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
    /// Builds with a compiler that waits for a place.
    pub waiting: Option<usize>,
    pub legacy_pipe_bytes: Option<usize>,
    pub fast_minted: usize,
    pub fast_held: Option<usize>,
    pub link_minted: usize,
    pub link_held: Option<usize>,
    pub link_waiting: Option<usize>,
}

pub fn stats(cache: &Path) -> PermitStats {
    let dir = cache.join(PLACES);
    let minted = limit();
    let pressure = sample_host_pressure();
    let effective_limit = if minted > 0 && load_aware_enabled() {
        Some(effective_slot_limit(minted, pressure))
    } else {
        None
    };
    let fast_minted = fast_lane_slots(minted);
    let link_minted = link_slots(minted);
    let link_held = held(&dir, "link-", link_minted).ok();
    let link_waiting = waiting(&dir, LINK_QUEUE).ok();
    let fast_held = held(&dir, "fast-", fast_minted).ok();
    let held = held_slots(&dir, minted).ok();
    let waiting = waiting(&dir, QUEUE).ok();
    let legacy_pipe_bytes = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(cache.join("locks/jobs/tokens-shared"))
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
            let text = fs::read(dir.join(file));
            match text.map(|text| crate::settings::to_look_through(&dir, text)) {
                Ok((text, more)) if more || settings_say_how_many(&text) => return true,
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
/// alias would say it in full, or `-j`, or a letter written by its number.
fn settings_say_how_many(text: &[u8]) -> bool {
    text.split(|byte| *byte == b'\n').any(|line| {
        let line = line.trim_ascii_start();
        !line.starts_with(b"#")
            && [&b"jobs"[..], b"-j", b"\\"]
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
        assert!(settings("[build]\n\"jo\\u0062s\" = 2\n"));
        assert!(!settings("[alias]\nlint = \"test -- --include-ignored\"\n"));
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
        let places = dir.path().join(PLACES);
        assert_eq!(held_slots(&places, 1).unwrap(), 1);
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(held_slots(&places, 1).unwrap(), 0);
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
            let mut small = Vec::new();
            for _ in 0..2 {
                until_looking(cache, 2);
                assert_eq!(stats(cache).waiting, Some(2));
                // Whoever waits leaves no file for others to go through.
                let files = fs::read_dir(cache.join(PLACES)).unwrap().count();
                assert!(files <= 4 + fast_lane_slots(4) + 1, "{files}");
                large.pop();
                let (group, slot) = recv.recv_timeout(Duration::from_secs(60)).unwrap();
                assert_eq!(group, 22);
                small.push(slot);
            }
            drop(large);
            for _ in 0..2 {
                assert_eq!(recv.recv_timeout(Duration::from_secs(60)).unwrap().0, 11);
            }
            drop(small);
        });
        assert_eq!(stats(cache).waiting, Some(0));
    }

    /// One process that does not go on, for whatever reason, is one build's
    /// trouble. All builds once waited for a lock that any of them had.
    #[test]
    fn a_wrapper_that_does_not_run_keeps_no_other_build_from_a_place() {
        const CHILD: &str = "JATO_TEST_STOPPED_CHILD";
        if let Some(dir) = std::env::var_os(CHILD) {
            let _place = take_for_group(Path::new(&dir), 2, 7).unwrap();
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path();
        let first = take_for_group(cache, 2, 8).unwrap();
        let other = take_for_group(cache, 2, 9).unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "jobs::tests::a_wrapper_that_does_not_run_keeps_no_other_build_from_a_place",
            ])
            .env(CHILD, cache)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        until_looking(cache, 1);
        let pid = child.id() as i32;
        assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
        let begun = Instant::now();
        while !fs::read_to_string(format!("/proc/{pid}/stat"))
            .unwrap()
            .contains(") T ")
        {
            assert!(begun.elapsed() < Duration::from_secs(60));
            std::thread::sleep(Duration::from_millis(1));
        }
        drop(other);
        // The stopped one has fewer places and is left this one, for a while.
        let patience = Duration::from_millis(40);
        let second = take_for_group_with_priority_inner(
            cache,
            2,
            8,
            Priority::Normal,
            false,
            None,
            None,
            patience,
        )
        .unwrap();
        assert!(second.waited >= patience, "{:?}", second.waited);
        assert_eq!(held_slots(&cache.join(PLACES), 2).unwrap(), 2);
        // Once it runs again it gets the next.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGCONT) }, 0);
        drop(first);
        assert!(child.wait().unwrap().success());
    }

    /// A compiler closes whatever its process had open when it starts. That
    /// must not be a second descriptor of the file it has its place by.
    #[test]
    fn a_compiler_keeps_its_place_while_another_thread_looks_at_all_of_them() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path();
        let places = cache.join(PLACES);
        let mut looks = Pool::new(&places, "", 3);
        looks.look(true).unwrap();
        let mut compilers = Vec::new();
        for n in 1..=3 {
            let place = take_for_group(cache, 3, 5).unwrap();
            let mut cmd = Command::new("/bin/sleep");
            cmd.arg("60");
            Place::attach(Some(&place), &mut cmd);
            compilers.push(cmd.spawn().unwrap());
            drop(place);
            assert_eq!(held_slots(&places, 3).unwrap(), n);
            looks.start_over();
            looks.look(true).unwrap();
            assert_eq!(looks.taken, vec![Some(5); n]);
        }
        for mut compiler in compilers {
            compiler.kill().unwrap();
            compiler.wait().unwrap();
        }
        assert_eq!(held_slots(&places, 3).unwrap(), 0);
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

    /// As long as a build on a busy machine may take to come by: these say
    /// which build a place is left for, not for how long.
    pub(super) const PATIENCE: Duration = Duration::from_secs(60);

    /// Wait until so many turns at looking for a place are taken. Nobody
    /// looks while one of a build has just gone and the next is waking up.
    fn until_looking(cache: &Path, turns: usize) {
        let begun = Instant::now();
        let queue = cache.join(PLACES).join(QUEUE);
        while !File::open(&queue).is_ok_and(|f| lookers(&f).unwrap().len() == turns) {
            assert!(begun.elapsed() < Duration::from_secs(60));
            std::thread::sleep(Duration::from_millis(1));
        }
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
        assert_eq!(held(&cache.join(PLACES), "fast-", 2).unwrap(), 2);

        // Now both fast-lane slots are full (group 20 holds 2). Group 20 and
        // group 30 (holds 0) both queue FastMetadata waiters: group 30 must win
        // the first freed fast-lane slot via global fair sharing.
        std::thread::scope(|scope| {
            let (send, recv) = mpsc::channel();
            for group in [20u32, 30u32] {
                let send = send.clone();
                scope.spawn(move || {
                    let p = take_for_group_with_priority(cache, 4, group, Priority::FastMetadata)
                        .unwrap();
                    send.send((group, p)).unwrap();
                });
            }
            until_looking(cache, 2);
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
        assert_eq!(held_slots(&cache.join(PLACES), 4).unwrap(), 0);
        assert_eq!(held(&cache.join(PLACES), "fast-", 2).unwrap(), 0);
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
            let enqueue = |group, priority| {
                let send = send.clone();
                scope.spawn(move || {
                    let p = take_for_group_with_priority(cache, 2, group, priority).unwrap();
                    send.send((group, p)).unwrap();
                });
            };
            enqueue(20, Priority::Normal);
            enqueue(30, Priority::FastMetadata);
            until_looking(cache, 2);
            held.pop();
            let (first, p1) = recv.recv().unwrap();
            if first == 20 {
                // Only a compiler that has waited is not passed over.
                assert!(p1.waited >= CHECKS_FIRST, "{:?}", p1.waited);
            }
            drop(p1);
            let (second, p2) = recv.recv().unwrap();
            assert_eq!(first + second, 50);
            drop(p2);

            // Checks of builds that have no place keep coming. A compiler of
            // another such build still gets one before long.
            let mut place = take_for_group(cache, 2, 50).unwrap();
            enqueue(20, Priority::Normal);
            let begun = Instant::now();
            for check in 100.. {
                enqueue(check, Priority::FastMetadata);
                until_looking(cache, 2);
                drop(place);
                let (group, next) = recv.recv().unwrap();
                place = next;
                if group == 20 {
                    break;
                }
                assert!(begun.elapsed() < Duration::from_secs(60));
            }
            drop(place);
            drop(send);
            while recv.recv().is_ok() {}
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
        let places = dir.path().join(PLACES);
        assert_eq!(held(&places, "fast-", 2).unwrap(), 1);
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(held(&places, "fast-", 2).unwrap(), 0);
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
            group: 0,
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
            group: 0,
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
            group: 0,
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
        let places = dir.path().join(PLACES);
        assert_eq!(held(&places, "link-", 1).unwrap(), 1);
        assert_eq!(held_slots(&places, 8).unwrap(), 1);

        // SIGKILL the exec'd child directly -> kernel must release BOTH slots.
        unsafe { libc::kill(sleeper_pid, libc::SIGKILL) };
        child.wait().unwrap();
        assert_eq!(held(&places, "link-", 1).unwrap(), 0);
        assert_eq!(held_slots(&places, 8).unwrap(), 0);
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
            PATIENCE,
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
            PATIENCE,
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
            PATIENCE,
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
                PATIENCE,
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

    /// How many of 64 places are in use while more compilers want one. To be
    /// run by hand, in a release build, where the cache will be.
    #[test]
    #[ignore = "a measurement"]
    fn places_are_in_use_while_hundreds_wait() {
        const PLACES: usize = 64;
        for (builds, each) in [(2, 20), (8, 16), (30, 27)] {
            let cache = tempfile::tempdir().unwrap();
            let cache = cache.path();
            let begun = Instant::now();
            let ended = || begun.elapsed() > Duration::from_secs(8);
            let ran: Vec<(usize, u32)> = std::thread::scope(|scope| {
                let compilers: Vec<_> = (0..builds * each)
                    .map(|n| {
                        scope.spawn(move || {
                            let mut runs = 0;
                            while !ended() {
                                let _place = take_for_group_with_priority_inner(
                                    cache,
                                    PLACES,
                                    1 + (n % builds) as u32,
                                    Priority::Normal,
                                    false,
                                    None,
                                    None,
                                    super::PATIENCE,
                                )
                                .unwrap();
                                std::thread::sleep(Duration::from_millis(300));
                                runs += 1;
                            }
                            (n % builds, runs)
                        })
                    })
                    .collect();
                compilers.into_iter().map(|c| c.join().unwrap()).collect()
            });
            let took = begun.elapsed().as_secs_f64();
            let mut of = vec![0; builds];
            for (build, runs) in ran {
                of[build] += runs;
            }
            let runs: u32 = of.iter().sum();
            println!(
                "{} compilers of {builds} builds: {:.1} of {PLACES} places in use, {} to {} runs a build",
                builds * each,
                f64::from(runs) * 0.3 / took,
                of.iter().min().unwrap(),
                of.iter().max().unwrap(),
            );
        }
    }
}
