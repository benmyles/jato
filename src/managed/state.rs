//! A new compiler adds a private slot without changing the committed
//! session index. A completed test compiler can also supply state
//! after a live test failure. A fallback never replaces a committed slot and
//! can never supply a test pass. Recovery removes unreferenced slots.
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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const INDEX: &str = "sessions.json";
const TEST_COMPILERS: &str = "test-compilers.json";
const MAX_SLOTS: usize = 4096;
const MAX_FILES: usize = 20_000;

#[derive(Clone, Serialize, Deserialize)]
struct Slot {
    id: String,
    bytes: u64,
    saved: u64,
    stamp: String,
    #[serde(default)]
    used: u64,
    #[serde(default)]
    spared: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    harness: Option<String>,
    // Membership in the separate fallback index is the only source of
    // this flag. Never accept it from another supervisor or a slot.
    #[serde(skip)]
    fallback: bool,
    #[serde(skip)]
    new: bool,
    #[serde(skip)]
    reused: bool,
}

type Index = BTreeMap<String, Slot>;

pub(crate) struct Sessions {
    directory: PathBuf,
    index: OnceLock<Mutex<Index>>,
    compiler_failed: AtomicBool,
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
    let bytes = sweep::target_incremental_max_bytes().unwrap_or(u64::MAX);
    let age = sweep::incremental_max_age();
    let at = now();
    index.retain(|_, s| {
        valid_id(&s.id) && !age.is_some_and(|d| at.saturating_sub(s.saved) >= d.as_secs())
    });
    retain(index, bytes);
}

// A single invocation larger than the entire budget is a poor predictor
// of the next edit. Let the previous working set survive one such pass.
// Repeated requests (including compiler hits) take priority. A second
// oversized pass can replace anything the intervening work didn't use.
fn retain(index: &mut Index, mut bytes: u64) {
    let size = |new_only: bool| {
        index
            .values()
            .filter(|s| !new_only || s.new && !s.fallback)
            .map(|s| u128::from(s.bytes))
            .sum::<u128>()
    };
    if index.len() <= MAX_SLOTS && size(false) <= u128::from(bytes) {
        return;
    }
    let scan = size(true) > u128::from(bytes)
        || index.values().filter(|s| s.new && !s.fallback).count() > MAX_SLOTS;
    let mut entries = std::mem::take(index).into_iter().collect::<Vec<_>>();
    let before = entries.len();
    entries.sort_unstable_by_key(|(_, s)| {
        std::cmp::Reverse((
            !s.fallback,
            s.reused,
            scan && !s.new && !s.spared,
            s.used.max(s.saved),
            s.new,
        ))
    });
    for (key, mut slot) in entries {
        if slot.bytes <= bytes && index.len() < MAX_SLOTS {
            if scan && !slot.new && !slot.reused {
                slot.spared = true;
            }
            bytes -= slot.bytes;
            index.insert(key, slot);
        } else if let Some(name) = &slot.harness {
            let reason = if index.len() >= MAX_SLOTS {
                "session count limit"
            } else {
                "checkout byte limit"
            };
            log(
                name,
                format_args!(
                    "discarded test compiler session ({} bytes) for {reason}",
                    slot.bytes
                ),
            );
        }
    }
    log(
        "dev",
        format_args!(
            "dev session retention kept {} of {before} sessions within the checkout budget",
            index.len()
        ),
    );
}

fn read_index(path: &Path) -> Index {
    let Ok(file) = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    else {
        return Index::new();
    };
    if !file
        .metadata()
        .is_ok_and(|m| m.is_file() && m.len() <= 2 << 20)
    {
        return Index::new();
    }
    let mut index: Index = serde_json::from_reader(file.take(2 << 20)).unwrap_or_default();
    for slot in index.values_mut() {
        if slot
            .harness
            .as_deref()
            .is_some_and(|s| s.len() > 192 || s.contains(char::is_control))
        {
            slot.harness = None;
        }
    }
    index
}

fn load(generation: &Path) -> Index {
    let mut index = read_index(&generation.join(INDEX));
    for (key, mut slot) in read_index(&generation.join(TEST_COMPILERS)) {
        if slot.harness.is_some() {
            slot.fallback = true;
            index.entry(key).or_insert(slot);
        }
    }
    index
}

fn write_index(index: &Index, fallback: bool, staging: &Path, into: &Path) -> Result<()> {
    if !index.values().any(|s| s.fallback == fallback) && !into.try_exists()? {
        return Ok(());
    }
    let mut file = tempfile::NamedTempFile::new_in(staging)?;
    if !fallback && !index.values().any(|s| s.fallback) {
        serde_json::to_writer(file.as_file_mut(), index)?;
    } else {
        let entries = index
            .iter()
            .filter(|(_, s)| s.fallback == fallback)
            .collect::<BTreeMap<_, _>>();
        serde_json::to_writer(file.as_file_mut(), &entries)?;
    }
    file.persist(into)?;
    Ok(())
}

fn publish_indexes(index: &Index, current: &Path) -> Result<()> {
    write_index(index, false, current, &current.join(INDEX))?;
    write_index(index, true, current, &current.join(TEST_COMPILERS))
}

fn real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

// A second Cargo can have its own profile inside the locked target.
// Require its actual output directory and incremental directory to
// belong to the same marked Cargo layout, including cross builds.
fn nested_profile(job: &Job, target: &Path, dir: &Path) -> Option<()> {
    let profile = dir.parent()?;
    let parent = profile.parent()?;
    let out = job.facts.hint.as_deref()?;
    let rel = out.strip_prefix(profile).ok()?;
    if parent == target
        || !parent.starts_with(target)
        || !matches!(
            rel.components().next()?.as_os_str().as_bytes(),
            b"build" | b"deps" | b"examples"
        )
        || out.canonicalize().ok()? != out
        || !parent
            .join("CACHEDIR.TAG")
            .symlink_metadata()
            .ok()?
            .is_file()
        || !profile
            .join(".cargo-lock")
            .symlink_metadata()
            .ok()?
            .is_file()
    {
        return None;
    }
    Some(())
}

// Never seed another target, a redirected -Cincremental or a registry crate.
fn destination(job: &Job) -> Option<&Path> {
    let dir = job.facts.incremental.as_deref()?;
    let target = job.roots.path(roots::TARGET)?;
    let source = job.facts.source.as_deref()?;
    let relative = dir.strip_prefix(target).ok()?;
    (job.facts.compiles()
        && !job.tool
        && source.starts_with(job.roots.path(roots::WORK)?)
        && !command::in_cargo_sources(source, &job.request.env)
        && relative.ends_with("incremental")
        && (if job.selected_by_caller {
            matches!(relative.components().count(), 2 | 3)
        } else {
            nested_profile(job, target, dir).is_some()
        })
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
    // A managed live script has its own observer. Only load the index if
    // it really starts a compiler with incremental state. The parent owns
    // the checkout lock and the only index that can ever be published.
    pub(crate) fn nested(directory: PathBuf) -> Self {
        Self {
            directory,
            index: OnceLock::new(),
            compiler_failed: AtomicBool::new(false),
        }
    }
    fn index(&self) -> &Mutex<Index> {
        self.index.get_or_init(|| {
            let mut index = load(&self.directory.with_file_name("previous"));
            bounded(&mut index);
            Mutex::new(index)
        })
    }

    pub(crate) fn updates(&self) -> Option<Vec<u8>> {
        let mut index = self.index.get()?.lock().unwrap();
        bounded(&mut index);
        let changes: Vec<_> = index
            .iter()
            .filter(|(_, s)| s.new || s.reused)
            .map(|(key, slot)| (key, slot, slot.new, slot.reused))
            .collect();
        if changes.is_empty() {
            return None;
        }
        serde_json::to_vec(&changes)
            .ok()
            .filter(|bytes| bytes.len() <= 2 << 20)
    }

    pub(crate) fn merge(&self, bytes: &[u8]) {
        if bytes.len() > 2 << 20 {
            return;
        }
        let Ok(changes) = serde_json::from_slice::<Vec<(String, Slot, bool, bool)>>(bytes) else {
            return;
        };
        let mut index = self.index().lock().unwrap();
        for (key, mut slot, new, reused) in changes.into_iter().take(MAX_SLOTS) {
            if !valid_id(&slot.id) || key.len() != 64 || !key.bytes().all(|b| b.is_ascii_hexdigit())
            {
                continue;
            }
            if new {
                // Only test compilers from the outer Cargo are eligible.
                slot.harness = None;
                slot.new = true;
                slot.reused = reused || index.contains_key(&key);
                index.insert(key, slot);
            } else if let Some(here) = index.get_mut(&key)
                && here.id == slot.id
            {
                here.used = here.used.max(slot.used);
                here.reused = true;
                here.spared = false;
            }
        }
    }

    fn find(&self, job: &Job, recipe: &Digest, hit: bool) -> Option<Slot> {
        let mut index = self.index().lock().unwrap();
        for key in std::iter::once(*recipe).chain(job.earlier_recipes()) {
            if let Some(slot) = index.get_mut(blake3::Hash::from(key).to_hex().as_str()) {
                if hit {
                    slot.used = now();
                    slot.fallback = false;
                    slot.spared = false;
                    slot.reused = true;
                    return None;
                }
                return Some(slot.clone());
            }
        }
        None
    }

    pub(crate) fn location(&self) -> &Path {
        &self.directory
    }

    pub(super) fn open(root: &Path) -> Self {
        let current = root.join("current");
        let mut index = load(&current);
        let before = index.len();
        bounded(&mut index);
        // Rollback and direct exports keep this generation. Persist any
        // trim before sweeping its files, or a later increase in the limit
        // would make deleted slots look like committed sessions again.
        if before != index.len()
            && real_dir(&current)
            && let Err(e) = publish_indexes(&index, &current)
        {
            log("dev", format_args!("could not update session limits: {e}"));
        }
        Self {
            directory: root.join("incremental"),
            index: OnceLock::from(Mutex::new(index)),
            compiler_failed: AtomicBool::new(false),
        }
    }

    pub(super) fn publish(&self, current: &Path) -> Result<()> {
        let mut index = self.index().lock().unwrap();
        bounded(&mut index);
        publish_indexes(&index, current)
    }

    pub(crate) fn compiler_failed(&self) {
        self.compiler_failed.store(true, Ordering::Relaxed);
    }

    // Cargo also exits 101 if a later compilation failed before any test ran.
    // Preserve only verified test compiler work with no last-good match.
    // Write the separate index atomically before rollback, from a temporary
    // file in the generation that is about to be discarded.
    pub(crate) fn save_test_compilers(&self) -> Result<()> {
        if self.compiler_failed.load(Ordering::Relaxed) {
            return Ok(());
        }
        let staged = self.index().lock().unwrap();
        let mut tests = staged
            .iter()
            .filter(|(_, s)| s.new)
            .filter_map(|(k, s)| Some((k, s, s.harness.as_deref()?)))
            .peekable();
        if tests.peek().is_none() {
            return Ok(());
        }
        let previous = self.directory.with_file_name("previous");
        let current = self.directory.with_file_name("current");
        ensure!(
            real_dir(&previous) && real_dir(&current),
            "invalid checkout generation"
        );
        let mut committed = load(&previous);
        bounded(&mut committed);
        let mut changed = false;
        for (key, slot, name) in tests {
            if committed.get(key).is_some_and(|s| !s.fallback) {
                log(
                    name,
                    "test command failed, keeping the last committed test session",
                );
                continue;
            }
            let mut fallback = slot.clone();
            fallback.fallback = true;
            committed.insert(key.clone(), fallback);
            changed = true;
        }
        if !changed {
            return Ok(());
        }
        bounded(&mut committed);
        // A larger edit may no longer fit. Keep the prior fallback if
        // there is no new state to publish.
        if !committed.values().any(|s| s.new && s.fallback) {
            return Ok(());
        }
        write_index(&committed, true, &current, &previous.join(TEST_COMPILERS))?;
        for s in committed.values().filter(|s| s.new && s.fallback) {
            if let Some(name) = &s.harness {
                log(
                    name,
                    format_args!(
                        "retained completed test compiler session after failed command ({} bytes)",
                        s.bytes
                    ),
                );
            }
        }
        Ok(())
    }

    // Called with the checkout lock, and only after deciding which generation
    // survived. Never follow a link or remove anything outside our own slots.
    pub(super) fn sweep(&self) {
        if !real_dir(&self.directory) {
            return;
        }
        let index = self.index().lock().unwrap();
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
        let Some(slot) = self.find(job, recipe, false) else {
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
            Ok(()) if slot.fallback => log(
                job.name(),
                "gave rustc the previous dev session (test compiler from a failed command)",
            ),
            Ok(()) => log(job.name(), "gave rustc the previous dev session"),
            Err(e) => log(job.name(), format_args!("starting without dev state: {e}")),
        }
    }

    pub(crate) fn hit(&self, job: &Job, recipe: &Digest) {
        if job.facts.incremental.is_some() {
            self.find(job, recipe, true);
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
                harness: (job.selected_by_caller && job.facts.test_harness)
                    .then(|| job.name().chars().take(48).collect()),
                fallback: false,
                used: 0,
                spared: false,
                new: true,
                reused: false,
            })
        };
        match save() {
            Ok(mut slot) => {
                log(
                    job.name(),
                    format_args!(
                        "kept dev session ({} bytes) pending command result",
                        slot.bytes
                    ),
                );
                let mut index = self.index().lock().unwrap();
                let key = blake3::Hash::from(*recipe).to_hex().to_string();
                slot.reused = index.contains_key(&key);
                for old in job.earlier_recipes() {
                    slot.reused |= index
                        .remove(blake3::Hash::from(old).to_hex().as_str())
                        .is_some();
                }
                index.insert(key, slot);
            }
            Err(e) => log(job.name(), format_args!("could not keep dev session: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(saved: u64) -> Slot {
        Slot {
            id: format!("s-{saved:016x}"),
            bytes: 1 << 30,
            saved,
            stamp: String::new(),
            harness: None,
            fallback: false,
            used: 0,
            spared: false,
            new: true,
            reused: false,
        }
    }

    fn next_command(index: &mut Index) {
        *index = serde_json::from_slice(&serde_json::to_vec(index).unwrap()).unwrap();
    }

    #[test]
    fn test_compiler_fallback_uses_only_room_left_by_committed_state() {
        let mut index = Index::from([("lib".into(), slot(1))]);
        next_command(&mut index);
        let mut test = slot(2);
        test.fallback = true;
        test.reused = true;
        index.insert("test".into(), test);
        retain(&mut index, 1 << 30);
        assert_eq!(index.keys().collect::<Vec<_>>(), ["lib"]);
        assert!(!index["lib"].spared);
    }

    #[test]
    fn one_oversized_selection_spares_the_previous_sessions_once() {
        let mut index = Index::from([("lib".into(), slot(1)), ("test".into(), slot(2))]);
        for (start, expected) in [(3, ["lib", "test"]), (6, ["b", "c"])] {
            next_command(&mut index);
            for (offset, name) in ["a", "b", "c"].into_iter().enumerate() {
                index.insert(name.into(), slot(start + offset as u64));
            }
            retain(&mut index, 2 << 30);
            assert_eq!(index.keys().collect::<Vec<_>>(), expected);
        }
    }

    #[test]
    fn the_slot_limit_applies_even_without_a_byte_limit() {
        let mut index = Index::from([("lib".into(), slot(1))]);
        next_command(&mut index);
        for i in 0..=MAX_SLOTS {
            index.insert(i.to_string(), slot(2 + i as u64));
        }
        retain(&mut index, u64::MAX);
        assert_eq!(index.len(), MAX_SLOTS);
        assert!(index.contains_key("lib"));
    }

    #[test]
    fn a_compiler_hit_and_an_edit_take_priority_over_first_compilations() {
        let mut index = Index::from([("hit".into(), slot(1)), ("idle".into(), slot(2))]);
        next_command(&mut index);
        let hit = index.get_mut("hit").unwrap();
        hit.used = 4;
        hit.reused = true;
        let mut edit = slot(3);
        edit.reused = true;
        index.insert("edit".into(), edit);
        index.insert("new".into(), slot(5));
        retain(&mut index, 2 << 30);
        assert_eq!(index.keys().collect::<Vec<_>>(), ["edit", "hit"]);

        // Only the time of the hit survives into the next command.
        next_command(&mut index);
        index.insert("next".into(), slot(6));
        retain(&mut index, 2 << 30);
        assert_eq!(index.keys().collect::<Vec<_>>(), ["hit", "next"]);
    }
}
