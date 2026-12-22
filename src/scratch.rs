//! Age Jato's indexed objects in private caches under the caller's private TMPDIR.
//! A hard-linked receipt identifies a cache even if its pathname is later reused.
//! Cargo target directories never enter this registry.
use crate::index::{self, Tables};
use crate::mdbx::Env;
use crate::scan::Digest;
use std::env;
use std::ffi::OsStr;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Result, ensure};
use serde::Serialize;

const REGISTRY: &str = ".jato-scratch-caches-v1";
const MARKER: &str = ".jato-scratch-cache-v1";
const MAGIC: &[u8] = b"jato scratch cache v1\0";
const DEFAULT_AGE: u64 = 7 * 86400;
const PERIOD: Duration = Duration::from_secs(300);

#[derive(Clone, Debug, Serialize)]
pub struct Trim {
    pub path: String,
    pub entries: u64,
    pub object_bytes: u64,
}

fn private_root() -> Option<PathBuf> {
    let path = PathBuf::from(env::var_os("TMPDIR")?);
    if !path.is_absolute() {
        return None;
    }
    let path = fs::canonicalize(path).ok()?;
    private_dir(&path).then_some(path)
}

/// Whether [`register`] may want to give a file of this cache a second name
/// in the registry. Both have to be in one Btrfs subvolume for that.
pub fn is_scratch(cache: &Path) -> bool {
    private_root().is_some_and(|tmp| fs::canonicalize(cache).is_ok_and(|dir| dir.starts_with(tmp)))
}

fn private_dir(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .is_ok_and(|m| m.is_dir() && m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o077 == 0)
}

fn receipt_file(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

fn same_file(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    a.dev() == b.dev() && a.ino() == b.ino()
}

fn old(file: &File, age: Duration) -> bool {
    file.metadata()
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|elapsed| elapsed >= age)
}

fn name(file: &File) -> std::io::Result<String> {
    let m = file.metadata()?;
    Ok(format!("cache-{}-{}", m.dev(), m.ino()))
}

struct Receipt {
    relative: PathBuf,
    lifetime: u64,
    index_dev: u64,
    index_ino: u64,
    objects_dev: u64,
    objects_ino: u64,
    entries: u64,
    bytes: u64,
}

fn contents(file: &File) -> Option<Receipt> {
    let meta = file.metadata().ok()?;
    if !meta.is_file()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o077 != 0
        || meta.len() > 8192
    {
        return None;
    }
    let mut data = Vec::new();
    file.take(8193).read_to_end(&mut data).ok()?;
    let fields = data.strip_prefix(MAGIC)?;
    let lifetime = u64::from_le_bytes(fields.get(..8)?.try_into().ok()?);
    let index_dev = u64::from_le_bytes(fields.get(8..16)?.try_into().ok()?);
    let index_ino = u64::from_le_bytes(fields.get(16..24)?.try_into().ok()?);
    let objects_dev = u64::from_le_bytes(fields.get(24..32)?.try_into().ok()?);
    let objects_ino = u64::from_le_bytes(fields.get(32..40)?.try_into().ok()?);
    let entries = u64::from_le_bytes(fields.get(40..48)?.try_into().ok()?);
    let bytes = u64::from_le_bytes(fields.get(48..56)?.try_into().ok()?);
    let rel = Path::new(OsStr::from_bytes(fields.get(56..)?));
    (!rel.as_os_str().is_empty()
        && rel.components().all(|c| matches!(c, Component::Normal(_)))
        && !rel.starts_with(REGISTRY))
    .then(|| Receipt {
        relative: rel.to_owned(),
        lifetime,
        index_dev,
        index_ino,
        objects_dev,
        objects_ino,
        entries,
        bytes,
    })
}

// Create the marker atomically, before allowing retirement from another build.
// Registration is opportunistic. Unsupported filesystems simply keep their caches.
pub fn register(dir: &Path) -> Option<Lease> {
    let configured = env::var_os("JATO_CACHE_DIR")?;
    if fs::canonicalize(configured).ok()? != fs::canonicalize(dir).ok()? {
        return None;
    }
    let tmp = private_root()?;
    let dir = fs::canonicalize(dir).ok()?;
    let rel = dir.strip_prefix(&tmp).ok()?;
    if rel.as_os_str().is_empty()
        || rel.starts_with(REGISTRY)
        || fs::metadata(&dir).ok()?.uid() != unsafe { libc::geteuid() }
    {
        return None;
    }
    let index = fs::symlink_metadata(dir.join("index-v3.mdbx")).ok()?;
    if !index.is_file() {
        return None;
    }
    let registry = tmp.join(REGISTRY);
    if !private_dir(&registry) {
        let _ = DirBuilder::new().mode(0o700).create(&registry);
        if !private_dir(&registry) {
            return None;
        }
    }
    let mut temp = tempfile::NamedTempFile::new_in(&registry).ok()?;
    temp.write_all(MAGIC).ok()?;
    let lifetime = match env::var("JATO_SCRATCH_MAX_AGE") {
        Ok(s) => s.parse::<u64>().unwrap_or(0),
        Err(_) => DEFAULT_AGE,
    };
    let objects = fs::symlink_metadata(dir.join("objects")).ok()?;
    if !objects.is_dir() {
        return None;
    }
    for field in [
        lifetime,
        index.dev(),
        index.ino(),
        objects.dev(),
        objects.ino(),
        0,
        0,
    ] {
        temp.write_all(&field.to_le_bytes()).ok()?;
    }
    temp.write_all(rel.as_os_str().as_bytes()).ok()?;
    let local = dir.join(MARKER);
    match fs::hard_link(temp.path(), &local) {
        Ok(()) => (),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(_) => return None,
    }
    let marker = receipt_file(&local).ok()?;
    if !contents(&marker).is_some_and(|r| {
        r.relative == rel && r.index_dev == index.dev() && r.index_ino == index.ino()
    }) {
        return None;
    }
    let receipt = registry.join(name(&marker).ok()?);
    if fs::hard_link(&local, &receipt).is_err()
        && !fs::symlink_metadata(receipt)
            .is_ok_and(|m| marker.metadata().is_ok_and(|held| same_file(&m, &held)))
    {
        return None;
    }
    marker.lock_shared().ok()?;
    Some(Lease(marker))
}

pub struct Lease(File);

// Last observed index totals let a dry run report an idle cache without even
// opening its database. Opening a weakly synced MDBX index can require recovery.
fn save_totals(marker: &File, entries: u64, bytes: u64) -> std::io::Result<()> {
    let offset = MAGIC.len() as u64 + 40;
    let mut saved = [0u8; 16];
    marker.read_exact_at(&mut saved, offset)?;
    let mut totals = [0u8; 16];
    totals[..8].copy_from_slice(&entries.to_le_bytes());
    totals[8..].copy_from_slice(&bytes.to_le_bytes());
    if totals != saved {
        marker.write_all_at(&totals, offset)?;
    }
    Ok(())
}

impl Lease {
    pub(crate) fn remember(&self, env: &Env, tables: &Tables) {
        // Only the last cooperative user needs to update the estimate.
        if self.0.try_lock().is_err() {
            return;
        }
        let _ = (|| -> Result<()> {
            let read = env.begin_ro()?;
            let entries = index::get_counter_ro(&read, tables, b"_entry_count")?.max(0) as u64;
            let bytes = index::get_counter_ro(&read, tables, b"_stored_bytes")?.max(0) as u64;
            Ok(save_totals(&self.0, entries, bytes)?)
        })();
    }
}

pub fn lease(dir: &Path) -> std::io::Result<Option<Lease>> {
    let marker = match receipt_file(&dir.join(MARKER)) {
        Ok(file) if contents(&file).is_some() => file,
        _ => return Ok(None),
    };
    if marker.metadata()?.nlink() == 1
        && let Some(lease) = register(dir)
    {
        return Ok(Some(lease));
    }
    marker.lock_shared()?;
    if old(&marker, PERIOD) {
        marker.set_modified(SystemTime::now())?;
    }
    Ok(Some(Lease(marker)))
}

impl Drop for Lease {
    fn drop(&mut self) {
        if old(&self.0, PERIOD) {
            let _ = self.0.set_modified(SystemTime::now());
        }
    }
}

fn dir_handle(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

fn anchored(dir: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()))
}

fn candidate(tmp: &Path, receipt: &Path, dry_run: bool, automatic: bool) -> Result<Option<Trim>> {
    let file = receipt_file(receipt)?;
    let Some(saved) = contents(&file) else {
        return Ok(None);
    };
    ensure!(
        receipt.file_name() == Some(OsStr::new(&name(&file)?)),
        "scratch receipt identity changed"
    );
    if file.metadata()?.nlink() == 1 {
        if !dry_run {
            let _ = fs::remove_file(receipt);
        }
        return Ok(None);
    }
    if saved.lifetime == 0 {
        return Ok(None);
    }
    let age = Duration::from_secs(saved.lifetime).saturating_add(PERIOD);
    let rel = saved.relative;
    if !old(&file, age) || file.try_lock().is_err() || !old(&file, age) {
        return Ok(None);
    }
    // Open each ancestor without following symlinks, then keep the selected
    // directory open throughout the operation (including any concurrent rename).
    let mut handle = dir_handle(tmp)?;
    for component in rel.components() {
        handle = dir_handle(&anchored(&handle).join(component.as_os_str()))?;
    }
    let root = anchored(&handle);
    if !same_file(&file.metadata()?, &fs::symlink_metadata(root.join(MARKER))?) {
        return Ok(None);
    }
    let index = fs::symlink_metadata(root.join("index-v3.mdbx"))?;
    if index.dev() != saved.index_dev || index.ino() != saved.index_ino {
        return Ok(None);
    }
    let objects = dir_handle(&root.join("objects"))?;
    let m = objects.metadata()?;
    if m.dev() != saved.objects_dev || m.ino() != saved.objects_ino {
        return Ok(None);
    }
    let (entries, object_bytes) = if dry_run {
        (saved.entries, saved.bytes)
    } else {
        trim_idle_objects(&root, &objects, &file, automatic)?
    };
    // An interrupted first build may never have saved an estimate. Preview
    // the candidate even in that case; a live sweep always reads the index.
    Ok((dry_run || entries > 0).then(|| Trim {
        path: tmp.join(rel).display().to_string(),
        entries,
        object_bytes,
    }))
}

pub fn maintain(store: &mut crate::cas::Store, dry_run: bool, automatic: bool) -> Vec<Trim> {
    let Some(tmp) = private_root() else {
        return vec![];
    };
    let registry = tmp.join(REGISTRY);
    if !private_dir(&registry) {
        return vec![];
    }
    let Ok(guard) = dir_handle(&registry) else {
        return vec![];
    };
    if guard.try_lock().is_err() {
        return vec![];
    }
    if automatic {
        let stamp = anchored(&guard).join(".last-sweep");
        let mut options = OpenOptions::new();
        options
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        let last = match options.create_new(true).open(&stamp) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let Ok(file) = options.create_new(false).open(stamp) else {
                    return vec![];
                };
                if !file.metadata().is_ok_and(|m| m.is_file() && m.nlink() == 1)
                    || !old(&file, PERIOD)
                {
                    return vec![];
                }
                file
            }
            Err(_) => return vec![],
        };
        if last.set_modified(SystemTime::now()).is_err() {
            return vec![];
        }
    }
    let Ok(items) = fs::read_dir(anchored(&guard)) else {
        return vec![];
    };
    let mut trimmed = Vec::new();
    for item in items.flatten() {
        if !item.file_name().as_bytes().starts_with(b"cache-") {
            continue;
        }
        match candidate(&tmp, &item.path(), dry_run, automatic) {
            Ok(Some(report)) => {
                if !dry_run {
                    store.count("scratch_swept_entries", report.entries);
                    store.count("scratch_swept_bytes", report.object_bytes);
                }
                trimmed.push(report);
                if automatic {
                    break;
                }
            }
            Ok(None) => (),
            Err(error) => crate::command::log(
                "scratch",
                format_args!("skipped {}: {error:#}", item.path().display()),
            ),
        }
    }
    trimmed
}

fn trim_idle_objects(
    root: &Path,
    objects: &File,
    marker: &File,
    automatic: bool,
) -> Result<(u64, u64)> {
    // The database is opened exclusively, without creating an index or tables.
    // Older clients which predate the receipt also keep us out while in use.
    for name in ["index-v3.mdbx", "index-v3.mdbx-lck"] {
        let m = fs::symlink_metadata(root.join(name))?;
        ensure!(
            m.is_file() && m.uid() == unsafe { libc::geteuid() } && m.nlink() == 1,
            "unexpected cache index"
        );
    }
    let db = Env::open_idle(&root.join("index-v3.mdbx"))?;
    let tables = Tables::open_ro(&db.begin_ro()?)?;
    let mut removed = 0;
    let mut bytes = 0;
    loop {
        let mut write = db.begin_rw()?;
        let mut keys: Vec<Digest> = Vec::with_capacity(64);
        {
            let mut cursor = write.cursor(tables.entries)?;
            let mut row = cursor.first()?;
            while let Some((key, _)) = row {
                keys.push(key.as_slice().try_into()?);
                if keys.len() == 64 {
                    break;
                }
                row = cursor.next()?;
            }
        }
        if keys.is_empty() {
            break;
        }
        let before = removed;
        let mut orphaned = Vec::new();
        for key in keys {
            if index::remove_entry_with(&mut write, &tables, &key, |digest, object| {
                orphaned.push((*digest, *object));
                Ok(())
            })? {
                removed += 1;
            }
        }
        write.commit()?;
        for (digest, object) in orphaned {
            bytes += unlink_object(objects, &digest, &object).unwrap_or_default();
        }
        if automatic || removed == before {
            break;
        }
    }
    db.sync()?;
    let read = db.begin_ro()?;
    let left = index::get_counter_ro(&read, &tables, b"_entry_count")?.max(0) as u64;
    let stored = index::get_counter_ro(&read, &tables, b"_stored_bytes")?.max(0) as u64;
    // Updating the preview is housekeeping. Remaining entries retain their
    // original idle time so the next bounded automatic pass can continue.
    if let Ok(last_use) = marker.metadata().and_then(|m| m.modified()) {
        let _ = save_totals(marker, left, stored);
        let _ = marker.set_modified(if left == 0 {
            SystemTime::now()
        } else {
            last_use
        });
    }
    Ok((removed, bytes))
}

// Remove the single indexed object from its original shard. A directory
// replaced by a symlink cannot redirect an unlink into another cache.
fn unlink_object(objects: &File, digest: &Digest, object: &index::ObjectRow) -> Option<u64> {
    let rel = crate::cas::object_path(Path::new(""), digest, object.packed);
    let shard = dir_handle(&anchored(objects).join(rel.parent()?.file_name()?)).ok()?;
    let path = anchored(&shard).join(rel.file_name()?);
    let m = fs::symlink_metadata(&path).ok()?;
    if !m.is_file() || m.len() != object.stored || m.mode() & 0o111 != 0 {
        return None;
    }
    fs::remove_file(path).ok()?;
    Some(m.len())
}
