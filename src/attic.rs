//! What the cache gives up, kept for longer in a second directory.
//!
//! On a busy machine the cache has room for a few hours of work, and much of
//! what goes is asked for again the next day: the release builds of last
//! night, the dependencies of another branch. A second directory, on a disk
//! that has room and little to do, gets a copy of every result that is worth
//! one while the cache still has it. A command whose result the cache has
//! given up is answered from there.
//!
//! It is laid out and read like a shared cache in a directory (`remote.rs`),
//! so everything that is taken back is verified as if another machine had
//! made it. Whole builds aren't kept there, nor is rustc's saved state: a
//! build is put together again from its compilers' results.
//!
//! No command waits for a copy to be made. The supervisor of a build makes
//! them while Cargo runs, one process at a time. It goes through the
//! cache's results in the order they were last used and remembers how far
//! it came. When the directory is full, what nobody used
//! for longest goes first.
//!
//! Nothing here is written to the disk with care. What a crash leaves half
//! written doesn't verify when it is asked for, and is removed then.
use crate::cas::Store;
use crate::remote::{Backend, Remote};
use crate::scan::Digest;
use crate::target_cleanup::Directory;
use anyhow::{Context, Result, ensure};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

/// A result is worth a copy where making it again takes ten milliseconds or
/// more for each megabyte: reading it back takes one or two.
const WORTH_MS_PER_MIB: u64 = 10;
/// How stale the time of a file may get before it is set again.
const TOUCHED: Duration = Duration::from_secs(3600);
/// Files below this stay four times as long. They are most of the files,
/// a small part of the room, and dependencies more often than not.
const SMALL: u64 = 4 << 20;
/// Results are numbered by the time they were last used, and two writers can
/// overtake one another. The next look begins this much earlier.
const AGAIN_US: u64 = 120 * 1_000_000;
/// Rows of the index looked at in one snapshot.
const ROWS: usize = 64;
const DEFAULT_MOST: u64 = 200 << 30;
/// Files are spread by their digests over this many directories.
const SHARDS: usize = 256;
/// So this many files, from a few of them, say how large all are together,
/// and how old.
const SAMPLE: usize = 4096;
const KINDS: [&str; 3] = ["objects", "entries", "recipes"];
const OWNER: &str = ".jato-attic";

#[derive(Clone, Debug)]
pub struct Attic {
    dir: PathBuf,
    most: u64,
    /// The same identity earlier versions used for the copy cursor.
    cache: String,
}

/// One result of the cache, as far as the attic has to know it.
pub struct Row {
    /// Its place in the order of last use.
    pub at: [u8; 16],
    pub key: Digest,
    pub recipe: Digest,
    pub cost_ms: u64,
    pub stored: u64,
    pub producer: &'static str,
    pub objects: Vec<Digest>,
}

/// What a tender did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tally {
    pub seen: u64,
    pub results: u64,
    pub bytes: u64,
    pub removed: u64,
}

/// A file of the attic, with the age it is given up by.
struct Kept {
    age: Duration,
    bytes: u64,
}

enum Put {
    /// It has a copy already, or isn't worth one, or the cache gave it up.
    Nothing,
    Copied(u64),
    /// The build is over.
    Stopped,
}

fn wanted(row: &Row) -> bool {
    matches!(
        row.producer,
        "Rust compiler"
            | "Rust test harness"
            | "native tool"
            | "build script"
            | "compiler probe"
            | "test run"
    ) && (row.stored < 1 << 20
        || row.cost_ms.saturating_mul(1 << 20) >= row.stored.saturating_mul(WORTH_MS_PER_MIB))
}

/// An odd step comes by every directory once.
fn nth_shard(first: usize, i: usize) -> usize {
    (first + i * 101) % SHARDS
}

fn rand_byte() -> u8 {
    use std::hash::{BuildHasher, RandomState};
    RandomState::new().hash_one(()) as u8
}

fn older_than(meta: &fs::Metadata, age: Duration) -> bool {
    meta.modified()
        .ok()
        .and_then(|at| SystemTime::now().duration_since(at).ok())
        .is_some_and(|since| since > age)
}

/// Whether `path` is there, with a time that says it is in use.
fn in_use(path: &Path) -> bool {
    let Ok(file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    else {
        return false;
    };
    match file.metadata() {
        Ok(meta) if own_file(&meta) => {
            if older_than(&meta, TOUCHED) {
                let _ = file.set_modified(SystemTime::now());
            }
            true
        }
        _ => false,
    }
}

#[cfg(test)]
fn make_directory(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

fn ours(meta: &fs::Metadata) -> bool {
    // SAFETY: geteuid takes no arguments and always succeeds.
    meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o022 == 0
}

fn own_file(meta: &fs::Metadata) -> bool {
    meta.is_file() && meta.nlink() == 1 && ours(meta)
}

/// Keep the parent open through every write or unlink. Neither an old
/// shard nor one substituted while copying may redirect an operation.
fn child(dir: &Directory, name: &str, create: bool) -> io::Result<Directory> {
    let found = match dir.child(name) {
        Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
            match fs::DirBuilder::new()
                .mode(0o700)
                .create(dir.anchored().join(name))
            {
                Ok(()) => (),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
                Err(e) => return Err(e),
            }
            dir.child(name)?
        }
        other => other?,
    };
    if !ours(&fs::metadata(found.anchored())?) {
        return Err(io::Error::other("unrecognized attic directory"));
    }
    Ok(found)
}

fn item(
    data: &Directory,
    kind: &str,
    digest: &Digest,
    create: bool,
) -> io::Result<(Directory, PathBuf)> {
    let hex = blake3::Hash::from(*digest).to_hex();
    let dir = child(&child(data, kind, create)?, &hex[..2], create)?;
    let mut path = dir.anchored().join(hex.as_str());
    if kind != "recipes" {
        path.set_extension("zst");
    }
    Ok((dir, path))
}

/// Only the names put there by `item` are candidates for eviction.
fn generated(kind: &str, shard: &str, name: &str) -> bool {
    let hex = if kind == "recipes" {
        name
    } else if let Some(hex) = name.strip_suffix(".zst") {
        hex
    } else {
        return false;
    };
    hex.len() == 64
        && hex.starts_with(shard)
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn visit(
    bucket: &Directory,
    kind: &str,
    shard: &str,
    mut inspect: impl FnMut(&Path, &fs::Metadata),
) -> io::Result<()> {
    for entry in bucket.entries()? {
        let entry = entry?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| generated(kind, shard, name))
            && let Ok(meta) = entry.metadata()
            && own_file(&meta)
        {
            inspect(&entry.path(), &meta);
        }
    }
    Ok(())
}

fn stored_size(data: &Directory) -> Option<u64> {
    let path = data.anchored().join("size");
    let bytes = crate::kept::read_bounded(&path, 20)?;
    std::str::from_utf8(&bytes).ok()?.parse().ok()
}

/// Have a file written under a name nobody sees, and give it its own when
/// all of it is there. `None` where the build ended first.
fn put_file(to: &Path, write: impl FnOnce(&mut File) -> Result<bool>) -> Result<Option<u64>> {
    let parent = to.parent().context("no directory to write to")?;
    if let Ok(meta) = fs::symlink_metadata(to) {
        ensure!(own_file(&meta), "unexpected file at {}", to.display());
    }
    let mut builder = tempfile::Builder::new();
    builder.permissions(fs::Permissions::from_mode(0o600));
    let mut staging = builder.tempfile_in(parent)?;
    if !write(staging.as_file_mut())? {
        return Ok(None);
    }
    let bytes = staging.as_file().metadata()?.len();
    staging.persist(to)?;
    Ok(Some(bytes))
}

fn put_bytes(to: &Path, bytes: &[u8]) -> Result<u64> {
    let written = put_file(to, |file| {
        file.write_all(bytes)?;
        Ok(true)
    })?;
    Ok(written.unwrap_or(0))
}

/// Room to read and pack one file after another in.
struct Copier {
    chunk: Vec<u8>,
    packed: Vec<u8>,
    whole: zstd::bulk::Compressor<'static>,
}

impl Copier {
    const CHUNK: usize = 1 << 20;

    fn new() -> Result<Self> {
        Ok(Self {
            chunk: vec![0; Self::CHUNK],
            packed: Vec::new(),
            whole: zstd::bulk::Compressor::new(1)?,
        })
    }

    fn copy(
        &mut self,
        mut from: File,
        to: &Path,
        pack: bool,
        stop: &AtomicBool,
    ) -> Result<Option<u64>> {
        if pack && from.metadata()?.len() <= Self::CHUNK as u64 {
            // Most files are small. They are packed in one go.
            self.chunk.clear();
            from.read_to_end(&mut self.chunk)?;
            self.packed.clear();
            self.packed
                .reserve(zstd::zstd_safe::compress_bound(self.chunk.len()));
            self.whole
                .compress_to_buffer(&self.chunk, &mut self.packed)?;
            return put_bytes(to, &self.packed).map(Some);
        }
        self.chunk.resize(Self::CHUNK, 0);
        let chunk = &mut self.chunk[..];
        let mut copy = |to: &mut dyn Write| -> Result<bool> {
            loop {
                if stop.load(Ordering::Acquire) {
                    return Ok(false);
                }
                let n = from.read(chunk)?;
                if n == 0 {
                    return Ok(true);
                }
                to.write_all(&chunk[..n])?;
            }
        };
        put_file(to, |file| {
            if !pack {
                return copy(file);
            }
            let mut encoder = zstd::stream::write::Encoder::new(file, 1)?;
            let done = copy(&mut encoder)?;
            encoder.finish()?;
            Ok(done)
        })
    }
}

impl Attic {
    pub fn new(dir: &str, most: Option<u64>, cache: &Path) -> Result<Self> {
        let dir = PathBuf::from(dir);
        ensure!(
            dir.is_absolute() && dir.parent().is_some(),
            "the directory must be given in full: {}",
            dir.display()
        );
        Ok(Self {
            dir,
            most: most.unwrap_or(DEFAULT_MOST),
            cache: blake3::hash(cache.as_os_str().as_encoded_bytes()).to_hex()[..32].to_owned(),
        })
    }

    pub fn directory(&self) -> &Path {
        &self.dir
    }

    pub fn most(&self) -> u64 {
        self.most
    }

    /// The same directory, to be read like a shared cache.
    pub fn source(&self) -> Remote {
        Remote {
            url: format!("file://{}", self.dir.display()),
            backend: Backend::File(self.dir.clone()),
            readonly: true,
        }
    }

    #[cfg(test)]
    fn place(&self, kind: &str, digest: &Digest) -> PathBuf {
        let hex = blake3::Hash::from(*digest).to_hex();
        let mut name = hex.to_string();
        if kind != "recipes" {
            name.push_str(".zst");
        }
        self.dir.join("v1").join(kind).join(&hex[..2]).join(name)
    }

    fn root(&self) -> Result<Directory> {
        let root = Directory::open(&self.dir)
            .with_context(|| format!("{} can't be used", self.dir.display()))?;
        ensure!(
            ours(&fs::metadata(root.anchored())?),
            "{} can be written to by others",
            self.dir.display()
        );
        Ok(root)
    }

    /// The directory name and uid alone cannot distinguish an attic
    /// from somebody's project or a file remote. An older attic has
    /// the empty writer lock and a 16-byte cursor named for this cache.
    fn existing(&self, root: &Directory) -> Result<Option<Directory>> {
        let lock = root.anchored().join("lock");
        let old_lock = || fs::symlink_metadata(&lock).is_ok_and(|m| own_file(&m) && m.len() == 0);
        let data = match child(root, "v1", false) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                for entry in root.entries()? {
                    ensure!(
                        entry?.file_name() == "lock" && old_lock(),
                        "choose an empty directory for the attic at {}",
                        self.dir.display()
                    );
                }
                return Ok(None);
            }
            other => other?,
        };
        let mark = data.anchored().join(OWNER);
        let recognized = match fs::symlink_metadata(&mark) {
            Ok(meta) => {
                own_file(&meta)
                    && crate::kept::read_bounded(&mark, 32).as_deref()
                        == Some(self.cache.as_bytes())
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound && old_lock() => {
                child(&data, "cursors", false).is_ok_and(|cursors| {
                    let cursor = cursors.anchored().join(&self.cache);
                    fs::symlink_metadata(cursor).is_ok_and(|m| own_file(&m) && m.len() == 16)
                })
            }
            _ => false,
        };
        ensure!(
            recognized,
            "no attic for this cache at {}",
            self.dir.display()
        );
        Ok(Some(data))
    }

    fn data(&self) -> Result<Directory> {
        self.existing(&self.root()?)?.context("the attic is empty")
    }

    /// Only an existing attic can supply results. Never initialize a
    /// missing directory during a build, e.g. when a disk isn't mounted.
    pub fn check(&self) -> Result<()> {
        self.data().map(drop)
    }

    #[cfg(test)]
    pub fn create(&self) -> Result<()> {
        make_directory(&self.dir)?;
        if self.lock()?.is_none() {
            self.check()?;
        }
        Ok(())
    }

    fn writer(root: &Directory) -> Result<Option<File>> {
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(root.anchored().join("lock"))?;
        let meta = lock.metadata()?;
        ensure!(own_file(&meta) && meta.len() == 0, "not an attic lock");
        // SAFETY: the descriptor is open.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let error = io::Error::last_os_error();
            return match error.kind() {
                io::ErrorKind::WouldBlock => Ok(None),
                _ => Err(error.into()),
            };
        }
        Ok(Some(lock))
    }

    /// Serialize initialization with the same lock older writers take.
    fn lock(&self) -> Result<Option<(File, Directory)>> {
        let root = self.root()?;
        self.existing(&root)?;
        let Some(lock) = Self::writer(&root)? else {
            return Ok(None);
        };
        let data = match self.existing(&root)? {
            Some(data) => data,
            None => {
                // Never adopt a tree another program supplied since we
                // checked for an empty attic.
                fs::DirBuilder::new()
                    .mode(0o700)
                    .create(root.anchored().join("v1"))?;
                child(&root, "v1", false)?
            }
        };
        let mark = data.anchored().join(OWNER);
        if matches!(fs::symlink_metadata(&mark), Err(e) if e.kind() == io::ErrorKind::NotFound) {
            let mut tmp = tempfile::NamedTempFile::new_in(data.anchored())?;
            tmp.write_all(self.cache.as_bytes())?;
            tmp.persist_noclobber(mark)?;
        }
        Ok(Some((lock, data)))
    }

    pub fn size(&self) -> Option<u64> {
        let data = self.data().ok()?;
        stored_size(&data)
    }

    /// Whether the copy of a file takes half its size or less.
    pub fn halves(&self, digest: &Digest, size: u64) -> bool {
        let Ok(data) = self.data() else { return false };
        let Ok((_dir, file)) = item(&data, "objects", digest, false) else {
            return false;
        };
        fs::symlink_metadata(file).is_ok_and(|m| own_file(&m) && m.len() <= size / 2)
    }

    fn discard(&self, kind: &str, digest: &Digest) {
        if let Ok(data) = self.data()
            && let Ok((dir, path)) = item(&data, kind, digest, false)
            && fs::symlink_metadata(&path).is_ok_and(|m| own_file(&m))
        {
            let _ = dir.remove_file(&path);
        }
    }

    pub fn drop_entry(&self, key: &Digest) {
        self.discard("entries", key);
    }

    pub fn drop_object(&self, digest: &Digest) {
        self.discard("objects", digest);
    }

    /// Only remove recognized files. A private directory can contain
    /// unrelated data even after it was initialized by Jato.
    #[cfg(test)]
    pub fn clear(&self) -> Result<()> {
        let Ok(root) = self.root() else { return Ok(()) };
        let Ok(Some(data)) = self.existing(&root) else {
            return Ok(());
        };
        let idle = Self::writer(&root)?;
        for kind in KINDS {
            let Ok(dir) = child(&data, kind, false) else {
                continue;
            };
            for n in 0..SHARDS {
                let shard = format!("{n:02x}");
                let Ok(bucket) = child(&dir, &shard, false) else {
                    continue;
                };
                visit(&bucket, kind, &shard, |path, _| {
                    let _ = bucket.remove_file(path);
                })?;
                if idle.is_some() {
                    let _ = fs::remove_dir(dir.anchored().join(shard));
                }
            }
            if idle.is_some() {
                let _ = fs::remove_dir(data.anchored().join(kind));
            }
        }
        // A running writer checks that its result is still in the
        // cache before publishing. Do not take away its open directories.
        if idle.is_none() {
            return Ok(());
        }
        if let Ok(cursors) = child(&data, "cursors", false) {
            let cursor = cursors.anchored().join(&self.cache);
            if fs::symlink_metadata(&cursor).is_ok_and(|m| own_file(&m) && m.len() == 16) {
                cursors.remove_file(&cursor)?;
            }
            let _ = fs::remove_dir(data.anchored().join("cursors"));
        }
        if stored_size(&data).is_some() {
            data.remove_file(Path::new("size"))?;
        }
        if data
            .entries()?
            .all(|e| e.is_ok_and(|entry| entry.file_name() == OWNER))
            && data.still_named(&root.anchored().join("v1"))
        {
            let _ = data.remove_file(Path::new(OWNER));
            let _ = fs::remove_dir(root.anchored().join("v1"));
        }
        Ok(())
    }

    fn put_away(
        &self,
        data: &Directory,
        store: &Store,
        row: &Row,
        copier: &mut Copier,
        stop: &AtomicBool,
    ) -> Result<Put> {
        if !wanted(row) {
            return Ok(Put::Nothing);
        }
        let (_entry_dir, entry) = item(data, "entries", &row.key, true)?;
        let there = fs::symlink_metadata(&entry).ok();
        if there
            .as_ref()
            .is_some_and(|meta| !older_than(meta, TOUCHED))
        {
            return Ok(Put::Nothing);
        }
        let Some((manifest, detail, packed)) = store.attic_entry(row)? else {
            return Ok(Put::Nothing);
        };
        let mut bytes = 0;
        for (digest, packed) in row.objects.iter().zip(packed) {
            let (_object_dir, to) = item(data, "objects", digest, true)?;
            if in_use(&to) {
                continue;
            }
            // Given up since the row was read.
            let Ok(from) = store.open_object(digest, packed) else {
                return Ok(Put::Nothing);
            };
            match copier.copy(from, &to, !packed, stop)? {
                Some(size) => bytes += size,
                None => return Ok(Put::Stopped),
            }
        }
        if there.is_none() || !in_use(&entry) {
            let frame = crate::remote::encode_entry_frame(row.cost_ms, &manifest, &detail)?;
            let frame = zstd::bulk::compress(&frame, 1)?;
            bytes += put_bytes(&entry, &frame)?;
            // The cache may have been cleared since, and this directory with
            // it. Nothing says so but that the result is gone.
            if !store.has_entry(&row.key)? {
                self.drop_entry(&row.key);
                return Ok(Put::Nothing);
            }
        }
        Self::name(data, row)?;
        Ok(if there.is_some() && bytes == 0 {
            Put::Nothing
        } else {
            Put::Copied(bytes)
        })
    }

    /// Say which command line the result is of, the newest first.
    fn name(data: &Directory, row: &Row) -> Result<()> {
        let (_dir, path) = item(data, "recipes", &row.recipe, true)?;
        let hex = blake3::Hash::from(row.key).to_hex();
        let known = crate::kept::read_bounded(&path, 64 << 10).unwrap_or_default();
        let known = String::from_utf8_lossy(&known);
        if known.lines().any(|line| line == hex.as_str()) && in_use(&path) {
            return Ok(());
        }
        put_bytes(
            &path,
            crate::remote::merge_recipe_lines(&hex, &known).as_bytes(),
        )?;
        Ok(())
    }

    /// The room its files may take: what it was given, as long as the disk
    /// keeps a twentieth of its own room and at least 20 GiB.
    fn room(&self, used: u64) -> u64 {
        let Some((total, free)) = crate::cas::filesystem_room(&self.dir) else {
            return self.most;
        };
        let spare = free.saturating_sub((total / 20).max(20 << 30).min(total / 2));
        self.most.min(used.saturating_add(spare))
    }

    fn files(data: &Directory, shard: usize, mut each: impl FnMut(&Path, Kept)) {
        let now = SystemTime::now();
        let shard = format!("{shard:02x}");
        for kind in KINDS {
            let Ok(dir) = child(data, kind, false).and_then(|dir| child(&dir, &shard, false))
            else {
                continue;
            };
            let _ = visit(&dir, kind, &shard, |path, meta| {
                let age = meta
                    .modified()
                    .ok()
                    .and_then(|at| now.duration_since(at).ok())
                    .unwrap_or_default();
                each(
                    path,
                    Kept {
                        age: if meta.len() < SMALL { age / 4 } else { age },
                        bytes: meta.blocks() * 512,
                    },
                );
            });
        }
    }

    /// The files of a few directories from `first` on, or of all of them
    /// where there are few files, and how many directories that were.
    fn sample(data: &Directory, first: usize) -> (Vec<Kept>, usize) {
        let mut files = Vec::new();
        for i in 0..SHARDS {
            Self::files(data, nth_shard(first, i), |_, file| files.push(file));
            if files.len() >= SAMPLE {
                return (files, i + 1);
            }
        }
        (files, SHARDS)
    }

    /// The room its files take.
    fn estimate(data: &Directory) -> u64 {
        let (files, shards) = Self::sample(data, rand_byte().into());
        files.iter().map(|file| file.bytes).sum::<u64>() / shards as u64 * SHARDS as u64
    }

    /// Take away what was used longest ago until the rest fits. A build that
    /// ends stops it, and what it has done by then is done. Returns how many
    /// files went and what is left.
    fn trim(data: &Directory, size: u64, room: u64, stop: &AtomicBool) -> Result<(u64, u64)> {
        let excess = size.saturating_sub(room / 100 * 95);
        let first = usize::from(rand_byte());
        let (mut sample, _) = Self::sample(data, first);
        sample.sort_unstable_by_key(|file| std::cmp::Reverse(file.age));
        let sampled: u64 = sample.iter().map(|file| file.bytes).sum();
        let share = sampled as f64 * (excess as f64 / size.max(1) as f64);
        let mut oldest = Duration::ZERO;
        let mut gone = 0;
        for file in sample {
            if gone as f64 >= share {
                break;
            }
            gone += file.bytes;
            oldest = file.age;
        }
        let (mut removed, mut freed, mut left) = (0, 0, 0);
        for i in 0..SHARDS {
            Self::files(data, nth_shard(first, i), |path, file| {
                if file.age >= oldest && freed < excess && fs::remove_file(path).is_ok() {
                    freed += file.bytes;
                    removed += 1;
                } else {
                    left += file.bytes;
                }
            });
            if stop.load(Ordering::Acquire) {
                left = size.saturating_sub(freed);
                break;
            }
        }
        put_bytes(&data.anchored().join("size"), left.to_string().as_bytes())?;
        Ok((removed, left))
    }

    /// Copy what the cache has and this directory has not, until the build
    /// is over, or with `once` until there is nothing left to look at.
    /// `None` where another process does it.
    fn tend(&self, store: &Store, stop: &AtomicBool, once: bool) -> Result<Option<Tally>> {
        let Some((_lock, data)) = self.lock()? else {
            return Ok(None);
        };
        let mut tally = Tally::default();
        let cursors = child(&data, "cursors", true)?;
        let cursor = cursors.anchored().join(&self.cache);
        let mut at: [u8; 16] = crate::kept::read_bounded(&cursor, 16)
            .and_then(|bytes| bytes.try_into().ok())
            .unwrap_or([0; 16]);
        let mut size = stored_size(&data).unwrap_or_else(|| Self::estimate(&data));
        let mut copier = Copier::new()?;
        while !stop.load(Ordering::Acquire) {
            let room = self.room(size);
            if size > room {
                let (removed, left) = Self::trim(&data, size, room, stop)?;
                tally.removed += removed;
                size = left;
                if size > self.room(size) {
                    // Something else fills the disk.
                    if once {
                        break;
                    }
                    std::thread::park_timeout(Duration::from_secs(30));
                    continue;
                }
            }
            let rows = store.attic_rows(at, ROWS)?;
            let done = rows.is_empty();
            let before = (at, size);
            for row in &rows {
                match self.put_away(&data, store, row, &mut copier, stop)? {
                    Put::Nothing => (),
                    Put::Copied(bytes) => {
                        tally.results += 1;
                        tally.bytes += bytes;
                        size += bytes;
                    }
                    Put::Stopped => break,
                }
                if stop.load(Ordering::Acquire) {
                    break;
                }
                tally.seen += 1;
                at = row.at;
                if size > self.most {
                    break;
                }
            }
            if size != before.1 {
                put_bytes(&data.anchored().join("size"), size.to_string().as_bytes())?;
            }
            if at != before.0 {
                // Whoever goes on from here looks at the last minutes again.
                let used = u64::from_be_bytes(*at.first_chunk().unwrap());
                let now = store.attic_time();
                let mut from = [0; 16];
                from[..8].copy_from_slice(&used.min(now.saturating_sub(AGAIN_US)).to_be_bytes());
                put_bytes(&cursor, &from)?;
            }
            if done {
                if once {
                    break;
                }
                std::thread::park_timeout(Duration::from_secs(2));
            }
        }
        Ok(Some(tally))
    }
}

/// Make copies while a build runs. One process does at a time. The others
/// ask now and then, because its build may be over before theirs.
#[cfg(target_os = "linux")]
pub fn tend_until(store: &mut Store, stop: &AtomicBool) {
    let Some(attic) = store.attic().cloned() else {
        return;
    };
    while !stop.load(Ordering::Acquire) {
        match attic.tend(store, stop, false) {
            Ok(Some(tally)) => {
                report(store, &tally);
                return;
            }
            Ok(None) => std::thread::park_timeout(Duration::from_secs(5)),
            Err(e) => {
                crate::command::log("attic", format_args!("left as it is: {e:#}"));
                return;
            }
        }
    }
}

/// Copy all there is to copy now, whoever else is at it.
#[cfg(test)]
pub fn fill(store: &mut Store) -> Result<Tally> {
    let attic = store.attic().cloned().context("no attic is set")?;
    let never = AtomicBool::new(false);
    loop {
        if let Some(tally) = attic.tend(store, &never, true)? {
            report(store, &tally);
            return Ok(tally);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn report(store: &mut Store, tally: &Tally) {
    if tally.results == 0 && tally.removed == 0 {
        return;
    }
    crate::command::log(
        "attic",
        format_args!(
            "looked at {} results, copied {} of {} bytes, removed {} files",
            tally.seen, tally.results, tally.bytes, tally.removed
        ),
    );
    store.count("attic_stored", tally.results);
    store.count("attic_stored_bytes", tally.bytes);
    store.count("attic_removed", tally.removed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{Encoding, Env, Here, Manifest, Output};
    use crate::roots::Roots;

    struct Bench {
        _tmp: tempfile::TempDir,
        store: Store,
        attic: Attic,
        out: PathBuf,
    }

    fn bench() -> Result<Bench> {
        let tmp = tempfile::tempdir()?;
        let mut store = Store::at(tmp.path().join("cache"))?;
        let dir = tmp.path().join("attic");
        store.set_attic(Some((dir.to_str().unwrap(), Some(1 << 30))))?;
        let attic = store.attic().unwrap().clone();
        let out = tmp.path().join("out");
        Ok(Bench {
            _tmp: tmp,
            store,
            attic,
            out,
        })
    }

    impl Bench {
        /// A result of `producer` that wrote files of these bytes.
        fn result(&mut self, producer: &str, recipe: u8, files: &[Vec<u8>]) -> Result<Digest> {
            let roots = Roots::default();
            let mut staged = Vec::new();
            let mut outputs = Vec::new();
            for (i, bytes) in files.iter().enumerate() {
                fs::write(&self.out, bytes)?;
                let one = self.store.stage(&self.out, &roots)?;
                outputs.push(Output {
                    root: crate::roots::TARGET,
                    path: format!("out-{i}").into(),
                    digest: one.digest,
                    size: bytes.len() as u64,
                    mode: 0o644,
                    encoding: Encoding::Raw,
                });
                staged.push(one);
            }
            let detail = crate::command::encode_detail(0, b"said", b"");
            let manifest = Manifest {
                outputs,
                detail: *blake3::hash(&detail).as_bytes(),
                ..Default::default()
            };
            Ok(self
                .store
                .commit(
                    producer,
                    &[recipe; 32],
                    &manifest,
                    &detail,
                    90_000,
                    &mut staged,
                )?
                .unwrap())
        }

        /// `Attic::tend` once the lock is free. A process that another test
        /// starts has the descriptor of a lock given up here, and with it
        /// the lock, until it runs its own program.
        fn tend(&self, stop: &AtomicBool, all: bool) -> Result<Tally> {
            let begun = std::time::Instant::now();
            loop {
                if let Some(tally) = self.attic.tend(&self.store, stop, all)? {
                    return Ok(tally);
                }
                anyhow::ensure!(begun.elapsed().as_secs() < 30, "still locked");
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        fn pull(&mut self, recipe: u8) -> bool {
            let roots = Roots::default();
            let env = Env::new();
            let mut here = Here::new(&roots, &env, &[], None, false);
            self.store
                .pull_remote(&[recipe; 32], &mut here, &roots, false, "Rust compiler")
        }

        fn counted(&self, name: &str) -> u64 {
            let counters = self.store.stats(false).unwrap().counters;
            counters.get(name).copied().unwrap_or(0)
        }

        fn row(&self, key: &Digest) -> Option<Row> {
            let rows = self.store.attic_rows([0; 16], 100).unwrap();
            rows.into_iter().find(|row| row.key == *key)
        }
    }

    /// Make a file look unused for this long.
    fn age(path: &Path, hours: u64) -> Result<()> {
        let at = SystemTime::now() - Duration::from_secs(hours * 3600);
        File::options().write(true).open(path)?.set_modified(at)?;
        Ok(())
    }

    #[test]
    fn a_private_directory_with_a_v1_tree_is_not_an_attic() -> Result<()> {
        let mut b = bench()?;
        let project = b.out.join("project");
        make_directory(&project.join("v1"))?;
        let keep = project.join("v1/keep");
        fs::write(&keep, "my work")?;
        let path = project.to_str().unwrap();
        assert!(b.store.set_attic(Some((path, None))).is_err());
        assert_eq!(b.store.attic().unwrap().directory(), b.attic.directory());
        // An environment override or an old setting can name the same
        // directory without passing through the configuration command.
        let other = Attic::new(path, Some(0), &b.store.dir)?;
        assert!(other.check().is_err());
        assert!(other.tend(&b.store, &AtomicBool::new(false), true).is_err());
        other.clear()?;
        assert_eq!(fs::read(&keep)?, b"my work");
        assert!(!project.join("lock").exists());
        assert!(!project.join("v1").join(OWNER).exists());
        Ok(())
    }

    #[test]
    fn an_old_attic_belongs_to_the_cache_named_by_its_cursor() -> Result<()> {
        let mut b = bench()?;
        let key = b.result("Rust compiler", 1, &[b"kept".to_vec()])?;
        fill(&mut b.store)?;
        let owner = b.attic.dir.join("v1").join(OWNER);
        fs::remove_file(&owner)?;
        let other = Attic::new(b.attic.dir.to_str().unwrap(), None, &b.out)?;
        assert!(other.create().is_err());
        other.clear()?;
        b.store.retire(&key);
        assert!(b.pull(1));
        fill(&mut b.store)?;
        assert_eq!(fs::read(&owner)?, b.attic.cache.as_bytes());
        assert!(other.check().is_err());
        other.clear()?;
        // A damaged marker cannot be downgraded to a cursor-only attic.
        fs::write(&owner, b"damaged")?;
        assert!(b.attic.check().is_err());
        b.attic.clear()?;
        assert!(b.attic.place("entries", &key).is_file());
        fs::write(&owner, b.attic.cache.as_bytes())?;
        // A local budget of zero can still use the larger store.
        b.store.set_budget(Some(0))?;
        b.store.prune(None)?;
        assert!(b.attic.place("entries", &key).is_file());
        b.store.prune(Some(0))?;
        assert!(!owner.exists());
        Ok(())
    }

    #[test]
    fn clearing_during_a_copy_keeps_the_writers_open_directories() -> Result<()> {
        let mut b = bench()?;
        let key = b.result("Rust compiler", 1, &[b"file".to_vec()])?;
        fill(&mut b.store)?;
        let (_lock, data) = b.attic.lock()?.unwrap();
        let (shard, path) = item(&data, "entries", &key, false)?;
        assert!(path.is_file());
        b.store.prune(Some(0))?;
        assert!(!path.exists());
        assert!(shard.still_named(b.attic.place("entries", &key).parent().unwrap()));
        b.attic.check()?;
        Ok(())
    }

    #[test]
    fn eviction_and_clear_preserve_unknown_files_and_never_follow_a_shard() -> Result<()> {
        use std::os::unix::fs::symlink;
        let b = bench()?;
        let data = b.attic.data()?;
        let object = b.attic.place("objects", &[1; 32]);
        let shard = object.parent().unwrap();
        make_directory(shard)?;
        put_bytes(&object, &b"object".repeat(8192))?;
        let user = shard.join("user-data");
        fs::write(&user, b"keep")?;
        let outside = b.out.join("elsewhere");
        make_directory(&outside)?;
        let redirected = b.attic.place("objects", &[2; 32]);
        symlink(&outside, redirected.parent().unwrap())?;
        fs::write(&redirected, b"also keep")?;
        assert!(item(&data, "objects", &[2; 32], true).is_err());
        b.attic.drop_object(&[2; 32]);
        let size = Attic::estimate(&data);
        Attic::trim(&data, size, 0, &AtomicBool::new(false))?;
        assert!(!object.exists());
        b.attic.clear()?;
        assert_eq!(fs::read(user)?, b"keep");
        assert_eq!(fs::read(redirected)?, b"also keep");
        Ok(())
    }

    #[test]
    fn what_the_cache_gives_up_comes_back() -> Result<()> {
        let mut b = bench()?;
        let small = b"a small file".to_vec();
        let large: Vec<u8> = (0..9u32 << 18)
            .flat_map(|n| (n / 64).to_le_bytes())
            .collect();
        let key = b.result("Rust compiler", 1, &[small.clone(), large.clone()])?;
        // Nobody asks for these by the command that made them.
        for (recipe, producer) in [(2, "whole build"), (3, "saved state")] {
            b.result(producer, recipe, &[vec![recipe; 100]])?;
        }
        let tally = fill(&mut b.store)?;
        assert_eq!((tally.seen, tally.results), (3, 1), "{tally:?}");
        assert!(
            tally.bytes > 0 && b.attic.size() == Some(tally.bytes),
            "{tally:?}"
        );
        let again = fill(&mut b.store)?;
        assert_eq!((again.results, again.bytes), (0, 0), "{again:?}");

        b.store.retire(&key);
        assert!(b.store.candidates(&[1; 32])?.is_empty());
        assert!(b.pull(1));
        assert_eq!(b.store.candidates(&[1; 32])?[0].key, key);
        let row = b.row(&key).unwrap();
        assert_eq!((row.producer, row.cost_ms), ("Rust compiler", 90_000));
        for (digest, bytes) in row.objects.iter().zip([&small, &large]) {
            assert_eq!(digest, blake3::hash(bytes).as_bytes());
            let to = b.out.with_extension("back");
            let size = bytes.len() as u64;
            assert!(b.store.materialize_raw_object(digest, size, 0o644, &to)?);
            assert!(fs::read(&to)? == *bytes);
            fs::remove_file(to)?;
        }
        // It takes no more room than a compiler's own would.
        assert!(row.stored < large.len() as u64, "{}", row.stored);
        assert_eq!((b.counted("attic_hit"), b.counted("remote_hit")), (1, 0));
        assert_eq!(b.counted("attic_saved_ms"), 90_000);
        // Nothing was made twice.
        assert_eq!(b.store.stats(false)?.counters.get("_regrets"), None);

        // A cleared cache is cleared here as well.
        b.store.prune(Some(0))?;
        assert!(!b.pull(1));
        assert_eq!(b.attic.size(), None);
        assert_eq!(fs::read_dir(b.attic.directory())?.count(), 1, "the lock");
        Ok(())
    }

    #[test]
    fn a_damaged_copy_is_a_miss_and_is_made_again() -> Result<()> {
        let mut b = bench()?;
        let files = [b"one".repeat(9000), b"two".repeat(9000)];
        let key = b.result("native tool", 1, &files)?;
        fill(&mut b.store)?;
        let entry = b.attic.place("entries", &key);
        let object = b.attic.place("objects", blake3::hash(&files[1]).as_bytes());
        let frame = fs::read(&entry)?;

        for damage in ["another file", "cut short", "gone", "an entry cut short"] {
            b.store.retire(&key);
            let whole = fs::read(&object)?;
            match damage {
                "another file" => fs::write(&object, zstd::bulk::compress(b"other", 1)?)?,
                "cut short" => fs::write(&object, &whole[..whole.len() / 2])?,
                "gone" => fs::remove_file(&object)?,
                _ => fs::write(&entry, &frame[..frame.len() / 2])?,
            }
            assert!(!b.pull(1), "{damage}");
            assert!(b.store.candidates(&[1; 32])?.is_empty(), "{damage}");
            // Whatever can't be used is out of the way.
            let object_stays = damage == "an entry cut short";
            assert_eq!(object.exists(), object_stays, "{damage}");
            let entry_stays = matches!(damage, "another file" | "cut short");
            assert_eq!(entry.exists(), entry_stays, "{damage}");

            assert_eq!(b.result("native tool", 1, &files)?, key);
            if entry_stays {
                // It was looked at a moment ago and isn't looked at again
                // for an hour.
                assert_eq!(fill(&mut b.store)?.results, 0, "{damage}");
                age(&entry, 2)?;
                put_bytes(
                    &b.attic.dir.join("v1/cursors").join(&b.attic.cache),
                    &[0; 16],
                )?;
            }
            assert_eq!(fill(&mut b.store)?.results, 1, "{damage}");
            b.store.retire(&key);
            assert!(b.pull(1), "{damage}");
        }
        Ok(())
    }

    #[test]
    fn what_was_used_longest_ago_goes_first() -> Result<()> {
        let b = bench()?;
        let data = b.attic.data()?;
        let never = AtomicBool::new(false);
        let put = |n: u16, len: usize, hours: u64| -> Result<PathBuf> {
            let digest = *blake3::hash(&n.to_le_bytes()).as_bytes();
            let path = b.attic.place("objects", &digest);
            make_directory(path.parent().unwrap())?;
            put_bytes(&path, &vec![0x5a; len])?;
            age(&path, hours)?;
            Ok(path)
        };
        let large = SMALL as usize;
        let mut old = Vec::new();
        let mut new = Vec::new();
        for n in 0..40 {
            old.push(put(n, large, 40 + u64::from(n))?);
            new.push(put(100 + n, large, u64::from(n) / 2)?);
        }
        // A small one counts as a quarter of its age.
        let small = put(200, 9000, 60)?;
        let mut all = 0u64;
        for i in 0..SHARDS {
            Attic::files(&data, i, |_, file| all += file.bytes);
        }
        assert!(all.abs_diff(Attic::estimate(&data)) <= SHARDS as u64);
        let room = all / 2;
        let (removed, left) = Attic::trim(&data, all, room, &never)?;
        assert!(removed >= 40 && left <= room, "{removed} {left} {room}");
        assert_eq!(b.attic.size(), Some(left));
        assert!(new.iter().filter(|path| path.exists()).count() >= 36);
        assert!(old.iter().filter(|path| path.exists()).count() <= 4);
        assert!(small.exists());
        // A build that is over stops it, and the size stays what is known.
        let over = AtomicBool::new(true);
        let (_, left) = Attic::trim(&data, left, room / 2, &over)?;
        assert_eq!(b.attic.size(), Some(left));
        assert!(new.iter().any(|path| path.exists()));
        Ok(())
    }

    #[test]
    fn one_process_makes_copies_and_only_in_a_directory_that_is_the_callers() -> Result<()> {
        let mut b = bench()?;
        let key = b.result("Rust compiler", 1, &[b"file".to_vec()])?;
        let never = AtomicBool::new(false);
        let held = b.attic.lock()?.unwrap();
        assert_eq!(b.attic.tend(&b.store, &never, true)?, None);
        drop(held);
        fs::set_permissions(&b.attic.dir, fs::Permissions::from_mode(0o770))?;
        assert!(b.attic.tend(&b.store, &never, true).is_err());
        fs::set_permissions(&b.attic.dir, fs::Permissions::from_mode(0o700))?;
        assert_eq!(b.tend(&never, true)?.results, 1);
        fs::set_permissions(&b.attic.dir, fs::Permissions::from_mode(0o770))?;
        b.store.retire(&key);
        assert!(!b.pull(1));
        // Where the disk isn't mounted, nothing takes its place.
        fs::rename(&b.attic.dir, b.attic.dir.with_extension("away"))?;
        assert!(b.attic.tend(&b.store, &never, true).is_err());
        assert!(!b.pull(1));
        assert!(!b.attic.dir.exists());
        // A build that is over has nothing copied.
        fs::rename(b.attic.dir.with_extension("away"), &b.attic.dir)?;
        fs::set_permissions(&b.attic.dir, fs::Permissions::from_mode(0o700))?;
        assert!(b.pull(1));
        let over = AtomicBool::new(true);
        assert_eq!(b.tend(&over, false)?, Tally::default());
        Ok(())
    }
}
