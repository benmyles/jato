//! Files of debugging information that nothing in a target directory names
//! any more.
//!
//! With `split-debuginfo=unpacked` rustc puts the debugging information of
//! every codegen unit into a file of its own beside the library or program,
//! under a name that holds a number of that one run. No later run takes it
//! away: rustc doesn't know what an earlier one left, and Cargo doesn't know
//! of these files at all. An edit in a crate of 256 units leaves up to 256
//! of them, and as many for each crate above it. On one host 25 worktrees
//! held 300 GB of such files that nothing named, up to 100,000 to a target
//! directory, and every compiler reads the names in those directories.
//!
//! What a debugger opens is named by the object the program was linked
//! from. So a file is needed as long as an object in a library names it, a
//! program, a shared library or an object rustc saved for its next run. All
//! of these are read here, and a file that none of them names goes, once it
//! is older than two hours. A program that was copied out of the target
//! directory before that finds its lines no more.
//!
//! The last files rustc wrote for a crate stay in any case. A record made by
//! an earlier Jato lists all of them, also those that only repeat what
//! another one holds, and would have the missing ones put back.
//!
//! This is done while Cargo runs, by a thread that gives way to everything
//! else, and only below a profile that this build's own Cargo has locked.
//! Nobody else writes there then but the compilers of this build and Jato
//! itself where it puts files back, and that takes turns with it. rustc
//! gives the file of a unit it takes over from its last run a second name,
//! with the time it always had, and writes the library that names it at the
//! end, for which it reads all of them once more. So a run stays that got
//! every one of its names since a compiler that is still at work on the crate
//! was started (`compiled_below`), or within the two hours.
//!
//! The same thread sees to large programs nobody has linked for an hour.
//! mold reserves their room before it writes them, and Btrfs never
//! compresses what is written into reserved room (`own_tree::pack`).
use crate::split_debug::{crate_stem, unit_name};
use anyhow::{Context, Result, bail, ensure};
use object::read::elf::{FileHeader, SectionHeader};
use object::{Endianness, FileKind, ReadCache, ReadRef, elf};
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{RwLock, RwLockReadGuard, TryLockError};
use std::time::{Duration, Instant, SystemTime};

/// How old a file has to be before it can go.
const GRACE: Duration = Duration::from_secs(2 * 3600);
/// How long after a look at everything below a profile nobody looks again.
const AGAIN: Duration = Duration::from_secs(3600);
/// A compiler takes this long at most between its first file and its last.
const ONE_RUN: Duration = Duration::from_secs(180);
/// How often one build looks at a crate that is made while it does.
const LOOKS: u32 = 4;
/// Files that go without anybody else getting a turn.
const BATCH: usize = 16;
/// And how many times in a second. Every file is a change to several trees
/// that all of a filesystem shares: three processes that took away 1,900 a
/// second had 30 compilers of one host wait for room to note theirs.
const BATCHES: u32 = 15;
/// How much earlier than a compiler's own a file's times may say it is.
const LEEWAY: Duration = Duration::from_secs(2);
/// How long after it was linked a program is compressed.
const IDLE: Duration = Duration::from_secs(3600);
/// And how much of them in a second, in bytes.
const PACKED: f64 = 100e6;
/// What every name ends in, with the byte that ends a string.
const END: &[u8] = b".rcgu.dwo\0";

static PUTTING_BACK: RwLock<()> = RwLock::new(());

/// Held by whoever goes by what it finds in a target directory while it puts
/// files there: a file that is already right is left as it is, and has to be
/// there still when the library that names it is.
pub fn putting_back() -> RwLockReadGuard<'static, ()> {
    PUTTING_BACK.read().unwrap_or_else(|e| e.into_inner())
}

fn seconds(name: &str, or: Duration) -> Duration {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .map_or(or, Duration::from_secs)
}

pub fn wanted() -> bool {
    std::env::var_os("JATO_DEBUG_LEFTOVERS").is_none_or(|v| v != "0")
}

/// One codegen unit's file.
struct Unit {
    name: OsString,
    ino: u64,
    modified: i128,
    /// When the file last got a name or lost one, and never before it got
    /// this one.
    changed: i128,
    /// When the first file of the run that is still there did.
    earliest: i128,
    bytes: u64,
    named: bool,
}

/// What rustc left of one crate in one directory, by run.
type Runs = HashMap<String, Vec<Unit>>;

/// The library or program of a crate and the state saved for its next run,
/// as they were when they were read. While they are the same, no file that
/// nothing named then is named now.
#[derive(PartialEq, Eq)]
struct Witness {
    made: [Option<(u64, u64, i128, i128)>; 4],
    state: Vec<OsString>,
}

impl Witness {
    fn of(profile: &Path, dir: &Path, krate: &str) -> io::Result<Self> {
        let look = |name: String| match fs::symlink_metadata(dir.join(name)) {
            Ok(m) => Ok(Some((m.ino(), m.len(), time(&m), changed(&m)))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        };
        let mut state = Vec::new();
        for directory in states(profile, krate)? {
            state.extend(entries(&directory)?);
        }
        state.retain(|name| is_session(name));
        state.sort();
        let [library, shared, archive, program] = made(krate);
        Ok(Self {
            made: [
                look(library)?,
                look(shared)?,
                look(archive)?,
                look(program)?,
            ],
            state,
        })
    }
}

/// What the library or program of a crate can be called.
fn made(krate: &str) -> [String; 4] {
    [
        format!("lib{krate}.rlib"),
        format!("lib{krate}.so"),
        format!("lib{krate}.a"),
        krate.to_owned(),
    ]
}

/// Where rustc saves its runs of a crate of this name.
fn states(profile: &Path, krate: &str) -> io::Result<Vec<PathBuf>> {
    let saved = profile.join("incremental");
    let stem = crate_stem(krate);
    let mut directories = entries(&saved)?;
    directories.retain(|directory| {
        directory.to_str().is_some_and(|name| {
            crate::sweep::split_crate_hash(name) == Some(stem)
                || name.rsplit_once('-').is_some_and(|(name, _)| name == stem)
        })
    });
    Ok(directories.iter().map(|name| saved.join(name)).collect())
}

/// A time as a file's is given here.
fn nanos(time: Option<SystemTime>) -> i128 {
    time.and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |time| time.as_nanos() as i128)
}

fn time(meta: &fs::Metadata) -> i128 {
    i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec())
}

fn changed(meta: &fs::Metadata) -> i128 {
    i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec())
}

/// A directory rustc saved a run in, finished or not.
fn is_session(name: &OsStr) -> bool {
    let name = name.as_bytes();
    name.starts_with(b"s-") && !name.ends_with(b".lock")
}

/// The names in a directory, none where it is not there.
fn entries(dir: &Path) -> io::Result<Vec<OsString>> {
    match fs::read_dir(dir) {
        Ok(entries) => entries.map(|e| e.map(|e| e.file_name())).collect(),
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound) => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// The names of codegen units' files that somebody has.
#[derive(Default)]
struct Names(HashSet<Box<[u8]>>);

impl Names {
    fn take(&mut self, strings: &[u8]) {
        for end in memchr::memmem::find_iter(strings, END) {
            let begin = memchr::memrchr2(0, b'/', &strings[..end]).map_or(0, |at| at + 1);
            let name = &strings[begin..end + END.len() - 1];
            if !self.0.contains(name) {
                self.0.insert(name.into());
            }
        }
    }

    fn has(&self, name: &OsStr) -> bool {
        self.0.contains(name.as_bytes())
    }

    /// Take the names in an object, a program or a shared library. The
    /// skeleton of a unit's debugging information has its file's name in the
    /// table of strings.
    fn of_elf<'d, H, R>(&mut self, data: R) -> Result<()>
    where
        H: FileHeader<Endian = Endianness>,
        R: ReadRef<'d>,
    {
        let header = H::parse(data)?;
        let endian = header.endian()?;
        let sections = header.sections(endian, data)?;
        for table in [&b".debug_str"[..], b".debug_line_str"] {
            let Some((_, section)) = sections.section_by_name(endian, table) else {
                continue;
            };
            ensure!(
                section.compression(endian, data)?.is_none(),
                "its table of strings is compressed"
            );
            self.take(section.data(endian, data)?);
        }
        Ok(())
    }

    fn of_data<'d, R: ReadRef<'d>>(&mut self, data: R) -> Result<()> {
        match FileKind::parse(data) {
            Ok(FileKind::Elf64) => self.of_elf::<elf::FileHeader64<Endianness>, _>(data),
            Ok(FileKind::Elf32) => self.of_elf::<elf::FileHeader32<Endianness>, _>(data),
            // A script, a page of text or a library's metadata.
            _ => Ok(()),
        }
    }

    fn of_file(&mut self, path: &Path) -> Result<()> {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => file,
            // Gone since it was listed.
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let size = file.metadata()?.len();
        let mut magic = [0; 8];
        if size < 64 || file.read_exact_at(&mut magic, 0).is_err() {
            return Ok(());
        }
        if &magic == b"!<arch>\n" {
            return self.of_archive(&file, size);
        }
        ensure!(&magic != b"!<thin>\n", "its objects are somewhere else");
        if magic.starts_with(&elf::ELFMAG) {
            return self.of_data(&ReadCache::new(&file));
        }
        Ok(())
    }

    fn of_archive(&mut self, file: &File, size: u64) -> Result<()> {
        let mut at = 8;
        let mut head = [0; 60];
        while at + 60 <= size {
            file.read_exact_at(&mut head, at)?;
            let length: u64 = std::str::from_utf8(&head[48..58])
                .ok()
                .map(str::trim_ascii)
                .and_then(|n| n.parse().ok())
                .filter(|_| head[58..] == *b"`\n")
                .context("not an archive")?;
            at += 60;
            ensure!(at + length <= size, "an archive that is cut short");
            // What comes before the objects are tables of names.
            if head[0] != b'/' || head[1].is_ascii_digit() {
                self.of_data(ReadCache::new(file).range(at, length))?;
            }
            at += length + length % 2;
        }
        Ok(())
    }
}

/// Everything below one profile that has a say.
struct Look<'a> {
    profile: &'a Path,
    stop: &'a AtomicBool,
    names: Names,
    /// What rustc left, by directory and crate.
    left: HashMap<(PathBuf, String), Runs>,
    read: HashSet<(u64, u64)>,
}

/// What a file is called that can hold no object and is no program.
fn holds_no_name(name: &OsStr) -> bool {
    const KINDS: [&str; 14] = [
        "rmeta",
        "d",
        "json",
        "txt",
        "rs",
        "timestamp",
        "lock",
        "a",
        "h",
        "c",
        "cc",
        "cpp",
        "dwo",
        "dwp",
    ];
    Path::new(name)
        .extension()
        .and_then(OsStr::to_str)
        .is_some_and(|kind| KINDS.contains(&kind))
}

impl<'a> Look<'a> {
    fn go_on(&self) -> Result<()> {
        ensure!(!self.stop.load(Ordering::Acquire), "the build is over");
        Ok(())
    }

    /// Whether there is anything to look for: a crate with the files of more
    /// than one run.
    fn list(profile: &'a Path, stop: &'a AtomicBool) -> Result<(Self, Vec<PathBuf>)> {
        let mut look = Self {
            profile,
            stop,
            names: Names::default(),
            left: HashMap::new(),
            read: HashSet::new(),
        };
        let mut others = Vec::new();
        let mut waiting = vec![profile.to_owned()];
        while let Some(dir) = waiting.pop() {
            look.go_on()?;
            let listed = match fs::read_dir(&dir) {
                Ok(listed) => listed,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e).with_context(|| format!("listing {}", dir.display())),
            };
            for entry in listed {
                let entry = entry?;
                let (kind, name) = (entry.file_type()?, entry.file_name());
                if kind.is_dir() {
                    if dir != profile || name != "incremental" {
                        waiting.push(dir.join(name));
                    }
                } else if !kind.is_file() {
                    continue;
                } else if let Some((krate, _)) = unit_name(Path::new(&name)) {
                    let run = session(&name).to_owned();
                    let unit = Unit {
                        ino: 0,
                        modified: 0,
                        changed: 0,
                        earliest: 0,
                        bytes: 0,
                        named: false,
                        name: name.clone(),
                    };
                    let krate = krate.to_owned();
                    let runs = look.left.entry((dir.clone(), krate)).or_default();
                    runs.entry(run).or_default().push(unit);
                } else if !holds_no_name(&name) {
                    others.push(dir.join(name));
                }
            }
        }
        look.left.retain(|_, runs| runs.len() > 1);
        Ok((look, others))
    }

    /// Read every library, program and object there is.
    fn read(&mut self, others: &[PathBuf]) -> Result<()> {
        for path in others {
            self.go_on()?;
            let meta = match fs::symlink_metadata(path) {
                Ok(meta) => meta,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            let kind = path.extension();
            let library = kind == Some(OsStr::new("rlib")) || kind == Some(OsStr::new("o"));
            if (library || meta.mode() & 0o111 != 0) && self.read.insert((meta.dev(), meta.ino())) {
                self.names
                    .of_file(path)
                    .with_context(|| format!("reading {}", path.display()))?;
            }
        }
        // Of the archives C compilers use as well only what rustc made.
        for (dir, krate) in self.left.keys() {
            self.names
                .of_file(&dir.join(format!("lib{krate}.a")))
                .with_context(|| format!("reading lib{krate}.a in {}", dir.display()))?;
        }
        let saved = self.profile.join("incremental");
        for directory in entries(&saved)? {
            self.saved(&saved.join(directory))?;
        }
        Ok(())
    }

    /// Read once more what one crate has made and saved.
    fn again(&mut self, dir: &Path, krate: &str) -> Result<()> {
        for name in made(krate) {
            self.names
                .of_file(&dir.join(&name))
                .with_context(|| format!("reading {name} in {}", dir.display()))?;
        }
        for directory in states(self.profile, krate)? {
            self.saved(&directory)?;
        }
        Ok(())
    }

    /// Read what rustc saved of one crate. It moves a run to another name
    /// when it is done and takes away the one before it.
    fn saved(&mut self, directory: &Path) -> Result<()> {
        'again: for _ in 0..5 {
            let mut runs = match entries(directory) {
                Ok(runs) => runs,
                Err(e) if e.kind() == io::ErrorKind::NotADirectory => return Ok(()),
                Err(e) => return Err(e.into()),
            };
            runs.retain(|name| is_session(name));
            for run in &runs {
                let run = directory.join(run);
                for name in entries(&run)? {
                    self.go_on()?;
                    if Path::new(&name).extension() == Some(OsStr::new("o")) {
                        let path = run.join(name);
                        let Ok(meta) = fs::symlink_metadata(&path) else {
                            continue 'again;
                        };
                        if self.read.insert((meta.dev(), meta.ino())) {
                            self.names
                                .of_file(&path)
                                .with_context(|| format!("reading {}", path.display()))?;
                        }
                    }
                }
                if !run.is_dir() {
                    continue 'again;
                }
            }
            return Ok(());
        }
        bail!("{} keeps changing", directory.display())
    }

    /// Leave only what can go, as of `now`.
    fn choose(&mut self, now: SystemTime, ages: Ages) {
        let before = nanos(now.checked_sub(ages.file));
        let given = nanos(now.checked_sub(ages.names));
        for ((dir, _), runs) in &mut self.left {
            let mut newest = 0;
            let mut in_use = 0;
            for units in runs.values_mut() {
                for unit in units.iter_mut() {
                    let Ok(meta) = fs::symlink_metadata(dir.join(&unit.name)) else {
                        unit.named = true;
                        continue;
                    };
                    unit.ino = meta.ino();
                    unit.modified = time(&meta);
                    unit.changed = changed(&meta);
                    unit.bytes = meta.blocks() * 512 / meta.nlink().max(1);
                    unit.named = self.names.has(&unit.name);
                }
                let last = units.iter().map(|unit| unit.modified).max().unwrap_or(0);
                newest = newest.max(last);
                if units.iter().any(|unit| unit.named) {
                    in_use = in_use.max(last);
                }
            }
            let of_newest = newest - ages.one_run.as_nanos() as i128;
            runs.retain(|_, units| {
                let last = units.iter().map(|unit| unit.modified).max().unwrap_or(0);
                let first = units.iter().map(|unit| unit.changed).min().unwrap_or(0);
                let keep = last >= of_newest || (in_use != 0 && last == in_use) || first >= given;
                for unit in units.iter_mut() {
                    unit.earliest = first;
                }
                units.retain(|unit| !keep && !unit.named && unit.modified < before);
                !units.is_empty()
            });
        }
        self.left.retain(|_, runs| !runs.is_empty());
    }
}

fn session(name: &OsStr) -> &str {
    name.to_str()
        .and_then(|name| name.strip_suffix(".rcgu.dwo"))
        .and_then(|name| name.rsplit_once('.'))
        .map_or("", |(_, session)| session)
}

/// What one look through a target directory came to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tally {
    pub files: u64,
    pub bytes: u64,
    /// Whether all there was to do is done.
    pub whole: bool,
}

/// How old things have to be.
#[derive(Clone, Copy)]
struct Ages {
    /// A file that goes.
    file: Duration,
    /// The names of a run, of which one at least is as old.
    names: Duration,
    /// The last file of a run, to be no part of the newest.
    one_run: Duration,
}

/// What is asked before the first file goes.
struct AtWork<'a> {
    /// Whether nobody but this build is at work in a profile.
    ours: &'a dyn Fn(&Path) -> bool,
    /// The crates this build is compiling, and since when.
    crates: &'a dyn Fn() -> Result<HashMap<String, SystemTime>>,
}

/// Take away what nothing in the profile names.
fn sweep(
    mut look: Look<'_>,
    others: &[PathBuf],
    ages: Ages,
    at_work: &AtWork<'_>,
) -> Result<Tally> {
    let (profile, stop) = (look.profile, look.stop);
    let mut tally = Tally::default();
    let begun = SystemTime::now();
    if look.left.is_empty() {
        tally.whole = true;
        return Ok(tally);
    }
    // As it was before anything was read, or it says nothing of that.
    let mut witnesses = HashMap::new();
    for (dir, krate) in look.left.keys() {
        let witness = Witness::of(profile, dir, krate)?;
        witnesses.insert((dir.clone(), krate.clone()), witness);
    }
    look.read(others)?;
    look.choose(begun, ages);
    if look.left.is_empty() {
        tally.whole = true;
        return Ok(tally);
    }
    if !(at_work.ours)(profile) {
        return Ok(tally);
    }
    // A compiler that was at work when its files were listed is still, or
    // has ended since its library and state were looked at, and they are
    // others now. What starts later gives its files names of its own.
    let compiled = (at_work.crates)()?;
    look.left.retain(|(_, krate), runs| {
        if let Some(since) = compiled.get(krate) {
            let since = nanos(since.checked_sub(LEEWAY));
            runs.retain(|_, units| units.iter().any(|unit| unit.earliest < since));
        }
        !runs.is_empty()
    });
    tally.whole = true;
    let started = Instant::now();
    let mut batches = 0;
    for ((dir, krate), runs) in std::mem::take(&mut look.left) {
        let mut units: Vec<Unit> = runs.into_values().flatten().collect();
        let place = (dir, krate);
        let mut witness = witnesses.remove(&place);
        let (dir, krate) = place;
        let mut looks = 1;
        while !units.is_empty() {
            if stop.load(Ordering::Acquire) {
                tally.whole = false;
                return Ok(tally);
            }
            let now = {
                // Whoever waits for its turn would have everybody after it
                // wait as well.
                let _alone = loop {
                    match PUTTING_BACK.try_write() {
                        Ok(alone) => break alone,
                        Err(TryLockError::Poisoned(e)) => break e.into_inner(),
                        Err(TryLockError::WouldBlock) if stop.load(Ordering::Acquire) => {
                            tally.whole = false;
                            return Ok(tally);
                        }
                        Err(TryLockError::WouldBlock) => {
                            std::thread::park_timeout(Duration::from_millis(5));
                        }
                    }
                };
                let now = Some(Witness::of(profile, &dir, &krate)?);
                if now == witness {
                    for unit in units.drain(..BATCH.min(units.len())) {
                        let path = dir.join(&unit.name);
                        let same = fs::symlink_metadata(&path)
                            .is_ok_and(|m| m.ino() == unit.ino && time(&m) == unit.modified);
                        if same && fs::remove_file(&path).is_ok() {
                            tally.files += 1;
                            tally.bytes += unit.bytes;
                        }
                    }
                }
                now
            };
            if now != witness {
                // Compiled or put back since. A program that was linked from
                // it since names nothing else than what is there now.
                if looks == LOOKS {
                    tally.whole = false;
                    break;
                }
                looks += 1;
                look.again(&dir, &krate)?;
                units.retain(|unit| !look.names.has(&unit.name));
                witness = now;
                continue;
            }
            batches += 1;
            let ahead = Duration::from_secs(1) * batches / BATCHES;
            if let Some(ahead) = ahead.checked_sub(started.elapsed()) {
                std::thread::park_timeout(ahead);
            }
        }
    }
    Ok(tally)
}

/// Have the programs in `files` compressed that were linked a while ago.
/// Whoever links a program again within the hour has it written once.
/// Returns how many, their length, and whether that was all.
#[cfg(target_os = "linux")]
fn pack(
    files: &[PathBuf],
    way: u32,
    idle: Duration,
    stamps: &crate::stamps::StampCache,
    stop: &AtomicBool,
) -> (u64, u64, bool) {
    let (mut count, mut bytes) = (0, 0);
    let mut seen = HashSet::new();
    let begun = Instant::now();
    for path in files {
        if stop.load(Ordering::Acquire) {
            return (count, bytes, false);
        }
        let Ok(meta) = fs::symlink_metadata(path) else {
            continue;
        };
        let is_idle = |time: io::Result<SystemTime>| {
            time.is_ok_and(|time| time.elapsed().is_ok_and(|age| age >= idle))
        };
        if meta.len() < crate::own_tree::LARGE
            || meta.mode() & 0o111 == 0
            // mold writes into the file that is there, and that is as old as
            // it was. Whoever puts one back gives it any time.
            || !is_idle(meta.created())
            || !is_idle(meta.modified())
            || !seen.insert((meta.dev(), meta.ino()))
            // Most of it may be what can't be compressed.
            || stamps.get(&crate::stamps::tried_key(&meta)).is_some()
        {
            continue;
        }
        let packed = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .and_then(|file| {
                crate::own_tree::pack(&file, way, &mut |done| {
                    let due = Duration::from_secs(1).mul_f64((bytes + done) as f64 / PACKED);
                    while let Some(ahead) = due.checked_sub(begun.elapsed())
                        && !stop.load(Ordering::Acquire)
                    {
                        std::thread::park_timeout(ahead);
                    }
                    // This build may have linked it again.
                    !stop.load(Ordering::Acquire)
                        && file.metadata().is_ok_and(|meta| meta.nlink() != 0)
                })
            });
        match packed {
            Ok(0) => (),
            Ok(done) => {
                count += 1;
                bytes += done;
                if done >= meta.len() {
                    stamps.put(&crate::stamps::tried_key(&meta), [1; 32]);
                }
            }
            Err(e) => crate::command::log(
                "leftovers",
                format_args!("{} is not compressed: {e}", path.display()),
            ),
        }
    }
    (count, bytes, !stop.load(Ordering::Acquire))
}

/// The profiles the process `pid`, or one it started, has locked. The file
/// is open to whoever waits for it as well, so the kernel is asked what is
/// held through it.
#[cfg(target_os = "linux")]
fn locked_by(pid: u32) -> Vec<PathBuf> {
    let mut profiles = Vec::new();
    let mut look = |pid: &str| {
        let own = Path::new("/proc").join(pid);
        for fd in entries(&own.join("fd")).unwrap_or_default() {
            let Ok(file) = fs::read_link(own.join("fd").join(&fd)) else {
                continue;
            };
            let name = file.file_name().map_or(&b""[..], OsStr::as_bytes);
            if !name.starts_with(b".cargo-") || !name.ends_with(b"lock") {
                continue;
            }
            let held = fs::read_to_string(own.join("fdinfo").join(&fd)).is_ok_and(|info| {
                info.lines()
                    .any(|line| line.starts_with("lock:") && line.contains(" WRITE "))
            });
            if let (true, Some(profile)) = (held, file.parent())
                && !profiles.iter().any(|known| known == profile)
            {
                profiles.push(profile.to_owned());
            }
        }
    };
    let pid = pid.to_string();
    look(&pid);
    // `cargo clippy` starts a Cargo of its own.
    let children = fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"));
    for child in children.unwrap_or_default().split_ascii_whitespace() {
        look(child);
    }
    profiles
}

/// The crates that are being compiled below the process `pid`, by the names
/// their files begin with, and when the first process that has to do with it
/// was started. An error where that can't be told.
#[cfg(target_os = "linux")]
fn compiled_below(pid: u32) -> Result<HashMap<String, SystemTime>> {
    let mut crates = HashMap::new();
    for process in entries(Path::new("/proc")).context("listing the processes")? {
        let Some(one) = process.to_str().and_then(|name| name.parse().ok()) else {
            continue;
        };
        // Gone since, or not a program at all.
        let Ok(line) = fs::read(Path::new("/proc").join(&process).join("cmdline")) else {
            continue;
        };
        let Some(krate) = compiled_by(&line) else {
            continue;
        };
        let Some(age) = age_below(one, pid) else {
            continue;
        };
        let krate = krate.context("a compiler has its arguments in a file")?;
        let since = SystemTime::now()
            .checked_sub(age)
            .context("a compiler older than time")?;
        let first = crates.entry(krate).or_insert(since);
        *first = since.min(*first);
    }
    Ok(crates)
}

/// The crate a compiler with these arguments makes, or a wrapper that starts
/// it, with nothing in it where they don't say.
fn compiled_by(line: &[u8]) -> Option<Option<String>> {
    let mut arguments = line.split(|byte| *byte == 0);
    let (mut krate, mut hash, mut elsewhere) = (None, &b""[..], false);
    while let Some(argument) = arguments.next() {
        if argument == b"--crate-name" {
            krate = arguments.next();
        } else if let Some(name) = argument.strip_prefix(b"--crate-name=") {
            krate = Some(name);
        } else if let Some(at) = memchr::memmem::find(argument, b"extra-filename=") {
            hash = &argument[at + b"extra-filename=".len()..];
        } else if argument.starts_with(b"@") {
            elsewhere = true;
        }
    }
    match krate {
        Some(krate) => {
            let name = [krate, hash].concat();
            Some(Some(String::from_utf8_lossy(&name).into_owned()))
        }
        None => elsewhere.then_some(None),
    }
}

/// How long the process `one` has been there, if `pid` started it or whoever
/// did.
#[cfg(target_os = "linux")]
fn age_below(one: u32, pid: u32) -> Option<Duration> {
    let mut age = None;
    let mut at = one;
    for _ in 0..64 {
        let stat = fs::read_to_string(format!("/proc/{at}/stat")).ok()?;
        // The name before them can have anything in it.
        let (_, fields) = stat.rsplit_once(')')?;
        let mut fields = fields.split_ascii_whitespace().skip(1);
        let parent: u32 = fields.next()?.parse().ok()?;
        if age.is_none() {
            let started: u64 = fields.nth(17)?.parse().ok()?;
            let mut now = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // SAFETY: both only fill in what they are given.
            let ticks = unsafe {
                libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut now);
                libc::sysconf(libc::_SC_CLK_TCK)
            };
            let now = Duration::new(now.tv_sec as u64, now.tv_nsec as u32);
            let started = Duration::from_secs_f64(started as f64 / ticks.max(1) as f64);
            age = Some(now.saturating_sub(started));
        }
        if at == pid || parent == pid {
            return age;
        }
        if parent <= 1 {
            return None;
        }
        at = parent;
    }
    None
}

/// Look through the profiles a build works in while Cargo runs, each if
/// nobody has for an hour. `cargo` is the process this build started.
#[cfg(target_os = "linux")]
pub fn tend_until(store: &mut crate::cas::Store, target: &Path, cargo: u32, stop: &AtomicBool) {
    let Ok(target) = target.canonicalize() else {
        return;
    };
    let way = crate::own_tree::way_to_pack(&target);
    if !wanted() && way.is_none() {
        return;
    }
    // Cargo reads its manifests before it locks anything.
    let mut patience = Duration::from_millis(50);
    let profiles = loop {
        std::thread::park_timeout(patience);
        if stop.load(Ordering::Acquire) {
            return;
        }
        let mut locked = locked_by(cargo);
        locked.retain(|profile| profile.starts_with(&target));
        if !locked.is_empty() {
            break locked;
        }
        patience = (patience * 2).min(Duration::from_secs(5));
    };
    // One build of all that share the cache.
    let _one = loop {
        match crate::ofd_lock::OfdLock::try_lock(&store.dir, "plans", 1) {
            Ok(Some(lock)) => break lock,
            Ok(None) => std::thread::park_timeout(Duration::from_secs(5)),
            Err(_) => return,
        }
        if stop.load(Ordering::Acquire) {
            return;
        }
    };
    for profile in profiles {
        if stop.load(Ordering::Acquire) {
            return;
        }
        tend(store, &profile, cargo, way, stop);
    }
}

#[cfg(target_os = "linux")]
fn tend(
    store: &mut crate::cas::Store,
    profile: &Path,
    cargo: u32,
    way: Option<u32>,
    stop: &AtomicBool,
) {
    use crate::stamps::{leftovers_key, packed_key};
    let again = seconds("JATO_DEBUG_LEFTOVERS_EVERY", AGAIN);
    let now = || {
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |t| t.as_secs())
    };
    let due = |key: &crate::observe::Stamp| {
        let last = store.stamps().get(key);
        let last = last.map_or(0, |raw| u64::from_le_bytes(raw[..8].try_into().unwrap()));
        now().saturating_sub(last) >= again.as_secs()
    };
    let files = leftovers_key(profile).filter(|key| wanted() && due(key));
    let programs = way.and_then(|way| Some((packed_key(profile).filter(due)?, way)));
    let done = |store: &crate::cas::Store, key: &crate::observe::Stamp| {
        let mut said = [0; 32];
        said[..8].copy_from_slice(&now().to_le_bytes());
        store.stamps().put(key, said);
    };
    if files.is_none() && programs.is_none() {
        return;
    }
    let left_as_it_is = |e: &anyhow::Error| {
        crate::command::log(
            "leftovers",
            format_args!("{} is left as it is: {e:#}", profile.display()),
        );
    };
    let begun = Instant::now();
    let (look, others) = match Look::list(profile, stop) {
        Ok(found) => found,
        Err(_) if stop.load(Ordering::Acquire) => return,
        Err(e) => return left_as_it_is(&e),
    };
    if let Some(key) = &files {
        let grace = seconds("JATO_DEBUG_LEFTOVERS_AGE", GRACE);
        let ages = Ages {
            file: grace,
            names: grace,
            one_run: ONE_RUN.min(grace),
        };
        let at_work = AtWork {
            ours: &|profile| locked_by(cargo).iter().any(|locked| locked == profile),
            crates: &|| compiled_below(cargo),
        };
        let tally = match sweep(look, &others, ages, &at_work) {
            Ok(tally) => tally,
            Err(_) if stop.load(Ordering::Acquire) => return,
            Err(e) => {
                left_as_it_is(&e);
                // And it will be the same in the next build.
                Tally {
                    whole: true,
                    ..Tally::default()
                }
            }
        };
        if tally.whole {
            done(store, key);
        }
        if tally.files != 0 {
            crate::command::log(
                "leftovers",
                format_args!(
                    "{} files of debugging information that nothing named any more, {:.1} MiB, taken out of {} in {} ms",
                    tally.files,
                    tally.bytes as f64 / f64::from(1 << 20),
                    profile.display(),
                    begun.elapsed().as_millis()
                ),
            );
            store.count("debug_leftovers", tally.files);
            store.count("debug_leftovers_bytes", tally.bytes);
        }
    }
    if let Some((key, way)) = &programs {
        let begun = Instant::now();
        let idle = seconds("JATO_PACK_PROGRAMS_AGE", IDLE);
        let (count, bytes, whole) = pack(&others, *way, idle, store.stamps(), stop);
        if whole {
            done(store, key);
        }
        if count != 0 {
            crate::command::log(
                "leftovers",
                format_args!(
                    "{count} programs of {:.1} MiB in {}, linked a while ago, compressed in {} ms",
                    bytes as f64 / f64::from(1 << 20),
                    profile.display(),
                    begun.elapsed().as_millis()
                ),
            );
            store.count("programs_packed", count);
            store.count("programs_packed_bytes", bytes);
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// An object of the smallest kind whose table of strings holds these.
    fn object(strings: &[&str]) -> Vec<u8> {
        let mut table = vec![0];
        for string in strings {
            table.extend_from_slice(string.as_bytes());
            table.push(0);
        }
        let names = b"\0.shstrtab\0.debug_str\0";
        let mut out = vec![0; 64];
        out[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        out[16..18].copy_from_slice(&1u16.to_le_bytes());
        out[18..20].copy_from_slice(&62u16.to_le_bytes());
        out[20..24].copy_from_slice(&1u32.to_le_bytes());
        out[52..54].copy_from_slice(&64u16.to_le_bytes());
        out[58..60].copy_from_slice(&64u16.to_le_bytes());
        out[60..62].copy_from_slice(&3u16.to_le_bytes());
        out[62..64].copy_from_slice(&1u16.to_le_bytes());
        let at_names = out.len();
        out.extend_from_slice(names);
        let at_table = out.len();
        out.extend_from_slice(&table);
        out.resize(out.len().next_multiple_of(8), 0);
        let headers = out.len() as u64;
        out[40..48].copy_from_slice(&headers.to_le_bytes());
        let mut section = |name: u32, kind: u32, flags: u64, at: usize, size: usize| {
            let begin = out.len();
            out.resize(begin + 64, 0);
            let head = &mut out[begin..];
            head[..4].copy_from_slice(&name.to_le_bytes());
            head[4..8].copy_from_slice(&kind.to_le_bytes());
            head[8..16].copy_from_slice(&flags.to_le_bytes());
            head[24..32].copy_from_slice(&(at as u64).to_le_bytes());
            head[32..40].copy_from_slice(&(size as u64).to_le_bytes());
            head[48..56].copy_from_slice(&1u64.to_le_bytes());
        };
        section(0, 0, 0, 0, 0);
        section(1, 3, 0, at_names, names.len());
        section(11, 1, 0x30, at_table, table.len());
        out
    }

    fn archive(members: &[Vec<u8>]) -> Vec<u8> {
        let mut out = b"!<arch>\n".to_vec();
        let mut member = |name: &str, bytes: &[u8]| {
            let head = format!(
                "{name:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
                0,
                0,
                0,
                644,
                bytes.len()
            );
            assert_eq!(head.len(), 60);
            out.extend_from_slice(head.as_bytes());
            out.extend_from_slice(bytes);
            if bytes.len() % 2 == 1 {
                out.push(b'\n');
            }
        };
        member("/", b"\0\0\0\0");
        member("//", b"a.long.name.of.an.object.rcgu.o/\n");
        member("lib.rmeta/", b"no object at all");
        for bytes in members {
            member("/0", bytes);
        }
        out
    }

    const KRATE: &str = "leaf-0123456789abcdef";

    fn unit(unit: &str, run: &str) -> String {
        format!("{KRATE}.{unit}.{run}.rcgu.dwo")
    }

    struct Bench {
        _tmp: tempfile::TempDir,
        profile: PathBuf,
        out: PathBuf,
    }

    const HOUR: Duration = Duration::from_secs(3600);
    /// Every name in these tests has just been given.
    const AGES: Ages = Ages {
        file: GRACE,
        names: Duration::ZERO,
        one_run: ONE_RUN,
    };

    impl Bench {
        /// Four runs of one crate, five to eight hours old.
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let profile = tmp.path().join("debug");
            let out = profile.join("build/leaf/0123456789abcdef/out");
            let state = profile.join("incremental/leaf-1abc/s-one-two-three");
            fs::create_dir_all(&out).unwrap();
            fs::create_dir_all(&state).unwrap();
            let bench = Self {
                _tmp: tmp,
                profile,
                out,
            };
            for (hours, run) in [
                (8, "aaaaaaa"),
                (7, "bbbbbbb"),
                (6, "ccccccc"),
                (5, "ddddddd"),
            ] {
                for name in ["one", "two", "three"] {
                    bench.put(&unit(name, run), hours);
                }
            }
            bench
        }

        fn put(&self, name: &str, hours: u32) {
            let path = self.out.join(name);
            fs::write(&path, b"what a debugger reads").unwrap();
            File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(SystemTime::now() - HOUR * hours)
                .unwrap();
        }

        fn archive(&self, names: &[String]) {
            let members: Vec<_> = names
                .iter()
                .map(|name| object(&["/some/where", &format!("deps/{name}"), "not.rcgu.dw"]))
                .collect();
            fs::write(self.out.join(format!("lib{KRATE}.rlib")), archive(&members)).unwrap();
        }

        fn program(&self, at: &str, names: &[String]) {
            let path = self.profile.join(at);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let names: Vec<_> = names.iter().map(String::as_str).collect();
            fs::write(&path, object(&names)).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }

        fn state(&self, name: &str) {
            let session = self.profile.join("incremental/leaf-1abc/s-one-two-three");
            fs::write(session.join("three.o"), object(&[name])).unwrap();
            fs::write(session.join("dep-graph.bin"), b"RSIC").unwrap();
        }

        fn sweep(&self) -> Result<Tally> {
            self.sweep_when(&AtomicBool::new(false), &|_| true)
        }

        fn sweep_when(&self, stop: &AtomicBool, ours: &dyn Fn(&Path) -> bool) -> Result<Tally> {
            let (look, others) = Look::list(&self.profile, stop)?;
            let crates = &|| Ok(HashMap::new());
            sweep(look, &others, AGES, &AtWork { ours, crates })
        }

        fn left(&self) -> Vec<String> {
            let mut names: Vec<_> = entries(&self.out)
                .unwrap()
                .into_iter()
                .map(|name| name.into_string().unwrap())
                .filter(|name| name.ends_with(".dwo"))
                .collect();
            names.sort();
            names
        }
    }

    #[test]
    fn only_what_nothing_names_goes() {
        let bench = Bench::new();
        // The library has a unit of the third run and one that every later
        // run took over from the second. A program was linked before that,
        // and the saved state still has the first.
        bench.archive(&[unit("one", "ccccccc"), unit("two", "bbbbbbb")]);
        bench.program("deps/app-1", &[unit("one", "bbbbbbb")]);
        bench.state(&unit("three", "aaaaaaa"));
        let expected = {
            let mut names = vec![
                unit("one", "bbbbbbb"),
                unit("two", "bbbbbbb"),
                unit("three", "aaaaaaa"),
            ];
            // The last run stays whole, and so does the last that is used.
            for run in ["ccccccc", "ddddddd"] {
                names.extend(["one", "two", "three"].map(|name| unit(name, run)));
            }
            names.sort();
            names
        };
        let tally = bench.sweep().unwrap();
        assert_eq!((tally.files, tally.whole), (3, true));
        assert_eq!(bench.left(), expected);
        // There is nothing more to do, and it is known to be done.
        let tally = bench.sweep().unwrap();
        assert_eq!((tally.files, tally.whole), (0, true));
        assert_eq!(bench.left(), expected);
        // With the program goes what only it named.
        fs::remove_file(bench.profile.join("deps/app-1")).unwrap();
        assert_eq!(bench.sweep().unwrap().files, 1);
        assert!(!bench.left().contains(&unit("one", "bbbbbbb")));
    }

    #[test]
    fn a_young_file_stays_and_so_does_everything_while_in_doubt() {
        let bench = Bench::new();
        bench.archive(&[unit("one", "ddddddd")]);
        bench.put(&unit("one", "aaaaaaa"), 1);
        bench.put(&unit("one", "eeeeeee"), 0);
        let all = bench.left();
        // The build is over.
        let over = AtomicBool::new(true);
        assert!(bench.sweep_when(&over, &|_| true).is_err());
        // Another Cargo is at work there.
        let tally = bench.sweep_when(&AtomicBool::new(false), &|_| false);
        assert_eq!(tally.unwrap(), Tally::default());
        // A program that can't be read.
        let mut packed = object(&[&unit("one", "bbbbbbb")]);
        let flags = packed.len() - 64 + 8;
        packed[flags..flags + 8].copy_from_slice(&0x800u64.to_le_bytes());
        fs::write(bench.profile.join("app"), &packed).unwrap();
        fs::set_permissions(bench.profile.join("app"), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(bench.sweep().is_err());
        assert_eq!(bench.left(), all);
        fs::remove_file(bench.profile.join("app")).unwrap();
        assert!(bench.sweep().unwrap().whole);
        let left = bench.left();
        assert!(left.contains(&unit("one", "aaaaaaa")), "{left:?}");
        assert!(left.contains(&unit("one", "eeeeeee")), "{left:?}");
        assert!(!left.contains(&unit("one", "bbbbbbb")), "{left:?}");
    }

    #[test]
    fn a_new_main_session_alone_protects_its_debug_object() {
        let bench = Bench::new();
        let needed = unit("two", "bbbbbbb");
        let unreferenced = unit("one", "aaaaaaa");
        let tally = bench
            .sweep_when(&AtomicBool::new(false), &|_| {
                let state = bench
                    .profile
                    .join("incremental/leaf-0krreagrrriel-main/s-now-this-final");
                fs::create_dir_all(&state).unwrap();
                fs::write(state.join("two.o"), object(&[&needed])).unwrap();
                true
            })
            .unwrap();
        assert!(tally.whole && tally.files > 0);
        let left = bench.left();
        assert!(left.contains(&needed), "{left:?}");
        assert!(!left.contains(&unreferenced), "{left:?}");
    }

    #[test]
    fn what_is_made_during_the_look_has_a_say() {
        let bench = Bench::new();
        bench.archive(&[unit("one", "ddddddd")]);
        // The library is put back while it is looked at, and state comes
        // from another checkout.
        let tally = bench.sweep_when(&AtomicBool::new(false), &|_| {
            bench.archive(&[unit("one", "aaaaaaa")]);
            let state = bench.profile.join("incremental/leaf-1abc/s-two-two-three");
            fs::create_dir(&state).unwrap();
            fs::write(state.join("two.o"), object(&[&unit("two", "bbbbbbb")])).unwrap();
            true
        });
        let tally = tally.unwrap();
        assert_eq!((tally.files, tally.whole), (7, true));
        let left = bench.left();
        assert!(left.contains(&unit("one", "aaaaaaa")), "{left:?}");
        assert!(left.contains(&unit("two", "bbbbbbb")), "{left:?}");
        // It can't be read any more.
        bench.put(&unit("three", "aaaaaaa"), 8);
        let tally = bench.sweep_when(&AtomicBool::new(false), &|_| {
            let library = bench.out.join(format!("lib{KRATE}.rlib"));
            fs::write(
                library,
                b"!<thin>\nand so many more bytes that it is looked at and not passed over",
            )
            .unwrap();
            true
        });
        assert!(tally.is_err());
        assert!(bench.left().contains(&unit("three", "aaaaaaa")));
    }

    /// A compiler takes over the files of its last run first, and they are as
    /// old as they were.
    #[test]
    fn what_a_compiler_at_work_took_over_stays() {
        let bench = Bench::new();
        bench.archive(&[unit("one", "ddddddd")]);
        let give = |run: &str| {
            for (name, from) in [("one", "aaaaaaa"), ("two", "bbbbbbb")] {
                let (old, new) = (unit(name, from), unit(name, run));
                fs::hard_link(bench.out.join(old), bench.out.join(new)).unwrap();
            }
        };
        let stop = AtomicBool::new(false);
        let sweep = |names: Duration, compiled: &[(&str, SystemTime)]| {
            let (look, others) = Look::list(&bench.profile, &stop).unwrap();
            let at_work = AtWork {
                ours: &|_| true,
                crates: &|| {
                    let compiled = compiled.iter().map(|(krate, at)| (krate.to_string(), *at));
                    Ok(compiled.collect())
                },
            };
            sweep(look, &others, Ages { names, ..AGES }, &at_work).unwrap()
        };
        // Whoever compiles it, all of its names are new.
        give("eeeeeee");
        let all = bench.left();
        let tally = sweep(HOUR, &[]);
        assert_eq!((tally.files, tally.whole), (0, true));
        assert_eq!(bench.left(), all);
        // One that was at work before any of them was given can have given
        // them all. That is so for every run here, and for no other crate.
        let before = SystemTime::now() - HOUR;
        let other = "another-0123456789abcdef";
        let tally = sweep(Duration::ZERO, &[(KRATE, before)]);
        assert_eq!((tally.files, tally.whole), (0, true));
        assert_eq!(bench.left(), all);
        // What was there already is not its.
        std::thread::sleep(LEEWAY + Duration::from_millis(200));
        let begun = SystemTime::now();
        give("fffffff");
        let tally = sweep(Duration::ZERO, &[(KRATE, begun), (other, before)]);
        // Two of the files that go have a name of its run as well, and that
        // was given just now: the others of their runs say how old those are.
        assert_eq!((tally.files, tally.whole), (9, true));
        let left = bench.left();
        assert_eq!(left.len(), 7, "{left:?}");
        assert!(left.contains(&unit("one", "fffffff")), "{left:?}");
        assert!(left.contains(&unit("two", "fffffff")), "{left:?}");
        // Nobody compiles it any more, and nothing came of that.
        let tally = sweep(Duration::ZERO, &[(other, before)]);
        assert_eq!((tally.files, tally.whole), (4, true));
        assert_eq!(bench.left().len(), 3);
    }

    #[test]
    fn a_compiler_is_told_by_its_arguments() {
        let line = |arguments: &[&str]| compiled_by(arguments.join("\0").as_bytes());
        let whole = |name: &str| Some(Some(name.to_owned()));
        assert_eq!(
            line(&[
                "jato",
                "/bin/rustc",
                "--crate-name",
                "leaf",
                "-C",
                "extra-filename=-12"
            ]),
            whole("leaf-12")
        );
        assert_eq!(
            line(&[
                "rustc",
                "--crate-name=leaf",
                "-Cextra-filename=-12",
                "@more"
            ]),
            whole("leaf-12")
        );
        assert_eq!(line(&["rustc", "--crate-name", "leaf"]), whole("leaf"));
        assert_eq!(line(&["rustc", "@arguments"]), Some(None));
        assert_eq!(line(&["cargo", "build", "-p", "leaf"]), None);
        assert_eq!(line(&[""]), None);
    }

    #[test]
    fn whoever_compiles_below_a_process_is_found() {
        let me = std::process::id();
        let begun = SystemTime::now();
        let mut child = std::process::Command::new("sh")
            .args(["-c", "sleep 600 & read line; kill $!", "sh"])
            .args(["--crate-name", "leaf", "-C", "extra-filename=-0123"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let found = |pid| compiled_below(pid).unwrap().remove("leaf-0123");
        // The new program is there a moment after the process.
        let since = (0..200).find_map(|_| {
            std::thread::sleep(Duration::from_millis(20));
            found(me)
        });
        let since = since.unwrap();
        assert!(since + LEEWAY > begun && since < SystemTime::now() + LEEWAY);
        assert!(found(child.id()).is_some());
        assert!(found(u32::MAX).is_none());
        drop(child.stdin.take());
        child.wait().unwrap();
        assert!(found(me).is_none());
    }

    #[test]
    fn one_run_alone_is_nothing_to_look_for() {
        let bench = Bench::new();
        for run in ["aaaaaaa", "bbbbbbb", "ccccccc"] {
            for name in ["one", "two", "three"] {
                fs::remove_file(bench.out.join(unit(name, run))).unwrap();
            }
        }
        // Nobody reads what would be an error.
        fs::write(
            bench.out.join("lib.rlib"),
            b"!<arch>\nand no archive at all, however long it is made to be here",
        )
        .unwrap();
        let tally = bench.sweep_when(&AtomicBool::new(false), &|_| unreachable!());
        assert!(tally.unwrap().whole);
        assert_eq!(bench.left().len(), 3);
    }

    /// Nothing is said of the filesystem the tests run on, so this is about
    /// what is not looked at.
    #[test]
    fn only_large_programs_that_were_linked_a_while_ago_are_compressed() {
        let bench = Bench::new();
        let stop = AtomicBool::new(false);
        let stamps = crate::stamps::StampCache::open(&bench.profile).unwrap();
        let path = bench.profile.join("app");
        let make = |mode: u32, length: u64| {
            let file = File::create(&path).unwrap();
            file.set_len(length).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        };
        let look = || Look::list(&bench.profile, &stop).unwrap().1;
        for (mode, length, idle) in [
            (0o755, crate::own_tree::LARGE, HOUR),
            (0o644, crate::own_tree::LARGE, Duration::ZERO),
            (0o755, crate::own_tree::LARGE - 1, Duration::ZERO),
        ] {
            make(mode, length);
            assert!(look().contains(&path));
            let done = pack(&look(), 3, idle, &stamps, &stop);
            assert_eq!(done, (0, 0, true), "{mode:o} {length}");
        }
        // One with nothing in it has nothing that could be compressed.
        make(0o755, crate::own_tree::LARGE);
        let done = pack(&look(), 3, Duration::ZERO, &stamps, &stop);
        assert_eq!(done, (0, 0, true));
        stop.store(true, Ordering::Release);
        let files = std::slice::from_ref(&path);
        let done = pack(files, 3, Duration::ZERO, &stamps, &stop);
        assert_eq!(done, (0, 0, false));
    }

    /// An archive for a C program has the same objects as the library, and
    /// one that keeps none names where they were.
    #[test]
    fn a_static_library_has_a_say() {
        let bench = Bench::new();
        let archive = |members: &[Vec<u8>]| {
            fs::write(bench.out.join(format!("lib{KRATE}.a")), archive(members)).unwrap();
        };
        archive(&[object(&[&unit("two", "bbbbbbb")])]);
        assert_eq!(bench.sweep().unwrap().files, 6);
        assert!(bench.left().contains(&unit("two", "bbbbbbb")));
        archive(&[]);
        assert_eq!(bench.sweep().unwrap().files, 3);
        bench.put(&unit("two", "bbbbbbb"), 7);
        let mut thin = b"!<thin>\n".to_vec();
        thin.resize(100, b' ');
        fs::write(bench.out.join(format!("lib{KRATE}.rlib")), thin).unwrap();
        assert!(bench.sweep().is_err());
        assert!(bench.left().contains(&unit("two", "bbbbbbb")));
    }

    #[test]
    fn a_profile_is_ours_while_our_cargo_has_its_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().canonicalize().unwrap();
        let has_locked = |pid| locked_by(pid).contains(&profile);
        let file = File::create(profile.join(".cargo-lock")).unwrap();
        let me = std::process::id();
        assert!(!has_locked(me));
        file.lock().unwrap();
        assert!(has_locked(me));
        assert!(!has_locked(1));
        file.unlock().unwrap();
        assert!(!has_locked(me));
    }
}
