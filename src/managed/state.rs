//! Only the index in the committed generation owns sessions. A new compiler
//! can add a private slot without changing that index or its predecessors.
//! After rollback or a crash any unreferenced slots can simply be dropped.
use crate::command::{self, Job, log};
use crate::{elsewhere, roots, scan::Digest, sweep};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

const INDEX: &str = "sessions.json";
const MAX_SLOTS: usize = 4096;
const MAX_FILES: usize = 20_000;

#[derive(Clone, Serialize, Deserialize)]
struct Slot {
    id: String,
    bytes: u64,
    saved: u64,
    stamp: String,
}

type Index = BTreeMap<String, Slot>;

pub(crate) struct Sessions {
    directory: PathBuf,
    index: Mutex<Index>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn valid_id(id: &str) -> bool {
    id.len() == 18 && id.starts_with("s-") && id[2..].bytes().all(|b| b.is_ascii_alphanumeric())
}

fn bounded(index: &mut Index) {
    let mut bytes = sweep::target_incremental_max_bytes().unwrap_or(u64::MAX);
    let mut left = MAX_SLOTS;
    let age = sweep::incremental_max_age();
    let at = now();
    let mut entries = std::mem::take(index).into_iter().collect::<Vec<_>>();
    entries.sort_unstable_by_key(|(_, slot)| std::cmp::Reverse(slot.saved));
    for (key, slot) in entries {
        if left == 0 {
            break;
        }
        if slot.bytes <= bytes
            && valid_id(&slot.id)
            && !age.is_some_and(|limit| at.saturating_sub(slot.saved) >= limit.as_secs())
        {
            bytes -= slot.bytes;
            left -= 1;
            index.insert(key, slot);
        }
    }
}

fn load(current: &Path) -> Index {
    let Ok(file) = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(current.join(INDEX))
    else {
        return Index::new();
    };
    if !file
        .metadata()
        .is_ok_and(|m| m.is_file() && m.len() <= 2 << 20)
    {
        return Index::new();
    }
    serde_json::from_reader(file.take(2 << 20)).unwrap_or_default()
}

fn real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

// The compiler owns this directory. Never seed a path from a nested Cargo,
// another target, an explicitly redirected -Cincremental, or a registry crate.
fn destination(job: &Job) -> Option<&Path> {
    let dir = job.facts.incremental.as_deref()?;
    let target = job.roots.path(roots::TARGET)?;
    let source = job.facts.source.as_deref()?;
    let relative = dir.strip_prefix(target).ok()?;
    (job.selected_by_caller
        && job.facts.compiles()
        && source.starts_with(job.roots.path(roots::WORK)?)
        && !command::in_cargo_sources(source, &job.request.env)
        && relative.ends_with("incremental")
        && matches!(relative.components().count(), 2 | 3)
        && dir.canonicalize().ok()?.as_path() == dir
        && real_dir(dir))
    .then_some(dir)
}

fn session(slot: &Path, name: &str) -> Option<PathBuf> {
    if !real_dir(slot) {
        return None;
    }
    let krate = fs::read_dir(slot).ok()?.next()?.ok()?;
    if !krate.file_type().ok()?.is_dir()
        || sweep::split_crate_hash(krate.file_name().to_str()?) != Some(name)
    {
        return None;
    }
    command::finished_session(&krate.path())
}

// The slots are private and immutable. Detect a missing, replaced or edited
// work product without reading the compiler's potentially huge query cache.
fn inventory(session: &Path) -> Result<(u64, String)> {
    let mut files = BTreeMap::new();
    let mut bytes = 0u64;
    for entry in fs::read_dir(session)? {
        let entry = entry?;
        let m = entry.metadata()?;
        ensure!(
            m.is_file() && m.nlink() == 1 && files.len() < MAX_FILES,
            "invalid session file"
        );
        bytes = bytes.saturating_add(m.len().max(m.blocks().saturating_mul(512)));
        files.insert(entry.file_name(), crate::observe::Stamp::of(&m));
    }
    let mut hash = blake3::Hasher::new();
    for (name, stamp) in files {
        command::field(&mut hash, name.as_bytes());
        for n in [
            stamp.dev,
            stamp.ino,
            stamp.size,
            stamp.ctime as u64,
            stamp.mtime as u64,
        ] {
            hash.update(&n.to_le_bytes());
        }
    }
    Ok((bytes, hash.finalize().to_hex().to_string()))
}

impl Sessions {
    pub(crate) fn location(&self) -> &Path {
        &self.directory
    }

    pub(super) fn open(root: &Path) -> Self {
        let mut index = load(&root.join("current"));
        bounded(&mut index);
        Self {
            directory: root.join("incremental"),
            index: Mutex::new(index),
        }
    }

    pub(super) fn publish(&self, current: &Path) -> Result<()> {
        let mut index = self.index.lock().unwrap();
        bounded(&mut index);
        if !index.is_empty() {
            let mut file = tempfile::NamedTempFile::new_in(current)?;
            serde_json::to_writer(file.as_file_mut(), &*index)?;
            file.persist(current.join(INDEX))?;
        }
        Ok(())
    }

    // Called with the checkout lock, and only after deciding which generation
    // survived. Never follow a link or remove anything outside our own slots.
    pub(super) fn sweep(&self) {
        if !real_dir(&self.directory) {
            return;
        }
        let index = self.index.lock().unwrap();
        let live = index
            .values()
            .map(|s| s.id.as_str())
            .collect::<BTreeSet<_>>();
        let Ok(slots) = fs::read_dir(&self.directory) else {
            return;
        };
        for entry in slots.flatten() {
            if let Some(id) = entry.file_name().to_str()
                && valid_id(id)
                && !live.contains(id)
                && let Err(e) = super::remove(&entry.path())
            {
                log("dev", format_args!("session cleanup deferred: {e}"));
            }
        }
    }

    pub(crate) fn give(&self, job: &Job, recipe: &Digest) {
        let Some(dir) = destination(job) else { return };
        let key = blake3::Hash::from(*recipe).to_hex();
        let Some(slot) = self.index.lock().unwrap().get(key.as_str()).cloned() else {
            return;
        };
        let restore = || -> Result<()> {
            ensure!(real_dir(&self.directory), "invalid session store");
            let source =
                session(&self.directory.join(&slot.id), job.name()).context("missing state")?;
            let _held = elsewhere::hold_session(&source).context("session in use")?;
            ensure!(inventory(&source)?.1 == slot.stamp, "session changed");
            elsewhere::place_session(job, dir, &source, None, None)
        };
        match restore() {
            Ok(()) => log(job.name(), "gave rustc the previous dev session"),
            Err(e) => log(job.name(), format_args!("starting without dev state: {e}")),
        }
    }

    pub(crate) fn keep(&self, job: &Job, recipe: &Digest, seen: &BTreeSet<OsString>) {
        let Some(dir) = destination(job) else { return };
        let save = || -> Result<Slot> {
            let mut names = seen
                .iter()
                .filter(|name| name.to_str().and_then(sweep::split_crate_hash) == Some(job.name()));
            let name = names.next().context("no observed crate directory")?;
            ensure!(names.next().is_none(), "ambiguous crate directory");
            let krate = dir.join(name);
            ensure!(
                real_dir(&krate) && !command::compiler_writing(&krate),
                "busy crate"
            );
            let source = command::finished_session(&krate).context("no finished session")?;
            let _held = elsewhere::hold_session(&source).context("session in use")?;
            let _ = fs::create_dir(&self.directory);
            ensure!(real_dir(&self.directory), "invalid session store");
            let slot = tempfile::Builder::new()
                .prefix("s-")
                .rand_bytes(16)
                .tempdir_in(&self.directory)?;
            let dest = slot.path().join(name);
            fs::create_dir(&dest)?;
            let saved = dest.join(source.file_name().unwrap());
            let stem = source
                .file_name()
                .unwrap()
                .to_str()
                .and_then(|s| s.rsplit_once('-'))
                .context("bad session name")?
                .0;
            File::create_new(dest.join(format!("{stem}.lock")))?;
            // A Git checkout has a bind-mounted view. A rename from that
            // mount to its parent fails with EXDEV even on the same disk.
            let target = job.roots.path(roots::TARGET).context("missing target")?;
            let physical = self
                .directory
                .with_file_name("current")
                .join("target")
                .join(source.strip_prefix(target)?);
            let here = fs::symlink_metadata(&source)?;
            let there = fs::symlink_metadata(&physical)?;
            ensure!(
                here.is_dir() && (here.dev(), here.ino()) == (there.dev(), there.ino()),
                "session changed"
            );
            fs::rename(&physical, &saved)?;
            // rustc can link metadata and debug files to the live target.
            // Break only those links. Moving the large private files was free.
            for entry in fs::read_dir(&saved)? {
                let entry = entry?;
                let meta = entry.metadata()?;
                ensure!(meta.is_file(), "unexpected session file");
                if meta.nlink() > 1 {
                    let copy = slot.path().join("copy");
                    elsewhere::take(&entry.path(), &copy)?;
                    fs::rename(copy, entry.path())?;
                }
            }
            let (bytes, stamp) = inventory(&saved)?;
            let id = slot
                .keep()
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned();
            Ok(Slot {
                id,
                saved: now(),
                bytes,
                stamp,
            })
        };
        match save() {
            Ok(slot) => {
                log(
                    job.name(),
                    format_args!("kept dev session ({} bytes)", slot.bytes),
                );
                self.index
                    .lock()
                    .unwrap()
                    .insert(blake3::Hash::from(*recipe).to_hex().to_string(), slot);
            }
            Err(e) => log(job.name(), format_args!("could not keep dev session: {e}")),
        }
    }
}
