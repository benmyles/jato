//! What the cache knew of the last builds made in a target directory, kept
//! in that directory.
//!
//! The cache gives a build's record up for room, or for newer builds of the
//! same command in other checkouts, often minutes after it was made. The
//! files stay in the target directory. Without the record nothing says what
//! they are, and the next command there would start from what another
//! checkout built and compile most of the workspace again.
//!
//! So each target directory keeps the record of its newest build of every
//! command it remembers, with what the cache holds beside it. It is read
//! only where the cache has none. It names files and holds none: whatever
//! starts from it finds every file in its place or has it made again.
//!
//! A target directory can come from anywhere, so a file is believed only
//! with a stamp made with a secret of the cache directory it was written
//! for. Clearing the cache makes another secret, and no file kept before
//! counts any more.
use crate::roots::{self, Roots};
use crate::scan::Digest;
use crate::wire::{Reader, Writer};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

const PREFIX: &str = ".jato-kept-";
const SECRET: &str = "kept.key";
const MAGIC: &[u8; 4] = b"JKB1";
/// A record of a build of 700 crates takes 1 to 4 MB. One that is larger
/// than this costs more to read than it could save.
const MOST: u64 = 96 << 20;

/// What the index holds of one recorded build.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kept {
    pub cost_ms: u64,
    /// The record as the index stores it. It has to say itself which
    /// command it belongs to, like any other.
    pub record: Vec<u8>,
    pub detail: Vec<u8>,
    /// Files Cargo accepted from build scripts, sealed with the record.
    pub script_files: Option<Vec<u8>>,
    /// Which test units Cargo selected for compilation, with their stamp.
    pub selection: Option<(u8, Vec<u8>)>,
}

pub fn enabled() -> bool {
    std::env::var_os("JATO_KEPT_BUILDS").is_none_or(|v| v != "0")
}

impl Kept {
    fn stamp(secret: &Digest, key: &Digest, body: &[u8]) -> Digest {
        let mut hash = blake3::Hasher::new_keyed(secret);
        hash.update(key);
        hash.update(body);
        *hash.finalize().as_bytes()
    }

    fn encode(&self, secret: &Digest, key: &Digest) -> Vec<u8> {
        const HEAD: usize = MAGIC.len() + 32;
        let mut w = Writer(Vec::with_capacity(
            HEAD + self.record.len()
                + self.detail.len()
                + self.script_files.as_ref().map_or(0, Vec::len)
                + self
                    .selection
                    .as_ref()
                    .map_or(0, |(_, payload)| payload.len())
                + 64,
        ));
        w.0.extend_from_slice(MAGIC);
        w.0.extend_from_slice(&[0; 32]);
        w.number(self.cost_ms);
        w.bytes(&self.record);
        w.bytes(&self.detail);
        w.optional(self.script_files.as_deref());
        match &self.selection {
            Some((kind, payload)) => {
                w.0.push(*kind);
                w.bytes(payload);
            }
            None => w.0.push(0),
        }
        let stamp = Self::stamp(secret, key, &w.0[HEAD..]);
        w.0[MAGIC.len()..HEAD].copy_from_slice(&stamp);
        w.0
    }

    fn decode(secret: &Digest, key: &Digest, file: &[u8]) -> Option<Self> {
        let (stamp, body) = file
            .strip_prefix(MAGIC.as_slice())?
            .split_first_chunk::<32>()?;
        if Self::stamp(secret, key, body) != *stamp {
            return None;
        }
        let mut r = Reader(body);
        let kept = Self {
            cost_ms: r.number().ok()?,
            record: r.bytes().ok()?.to_vec(),
            detail: r.bytes().ok()?.to_vec(),
            script_files: r.optional().ok()?.map(<[u8]>::to_vec),
            selection: match r.byte().ok()? {
                0 => None,
                kind => Some((kind, r.bytes().ok()?.to_vec())),
            },
        };
        r.0.is_empty().then_some(kept)
    }
}

pub(crate) fn name(key: &Digest) -> String {
    format!("{PREFIX}{}", &blake3::Hash::from(*key).to_hex()[..32])
}

/// At most a regular file of a bounded size, never a link, a device or a
/// pipe that another command left at this name.
pub(crate) fn read_bounded(path: &Path, most: u64) -> Option<Vec<u8>> {
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let info = file.metadata().ok()?;
    if !info.is_file() || info.len() > most {
        return None;
    }
    let mut bytes = Vec::with_capacity(info.len() as usize + 1);
    (&mut file).take(most + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= most).then_some(bytes)
}

/// The secret of a cache directory, made when it is first asked for. Two
/// processes that make it at once agree on the one that was there first.
fn secret(cache: &Path) -> Option<Digest> {
    let path = cache.join(SECRET);
    let read = || {
        let bytes = read_bounded(&path, 32)?;
        Digest::try_from(bytes.as_slice()).ok()
    };
    if let Some(secret) = read() {
        return Some(secret);
    }
    let mut secret: Digest = [0; 32];
    fs::File::open("/dev/urandom")
        .ok()?
        .read_exact(&mut secret)
        .ok()?;
    let mut staging = tempfile::Builder::new()
        .prefix(SECRET)
        .permissions(fs::Permissions::from_mode(0o600))
        .tempfile_in(cache)
        .ok()?;
    staging.write_all(&secret).ok()?;
    match staging.persist_noclobber(&path) {
        Ok(_) => Some(secret),
        Err(_) => read(),
    }
}

/// Nothing that was kept for this cache directory counts from now on.
#[cfg(test)]
pub(crate) fn forget_all(cache: &Path) -> std::io::Result<()> {
    match fs::remove_file(cache.join(SECRET)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Take away what is kept of any other build than these.
pub fn prune(target: &Path, wanted: &[Digest]) {
    let Ok(entries) = fs::read_dir(target) else {
        return;
    };
    let wanted: Vec<String> = wanted.iter().map(name).collect();
    for entry in entries.flatten() {
        let file = entry.file_name();
        if file.to_str().is_some_and(|file| {
            file.starts_with(PREFIX) && !wanted.iter().any(|wanted| wanted == file)
        }) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// The builds kept in the target directory a store works for.
#[derive(Default)]
pub struct Shelf {
    target: Mutex<Option<PathBuf>>,
    read: Mutex<HashMap<Digest, Arc<Kept>>>,
    secret: OnceLock<Option<Digest>>,
}

impl Shelf {
    /// Look in this target directory from now on.
    pub fn look_in(&self, roots: &Roots) {
        let target = roots.path(roots::TARGET);
        let mut here = self.target.lock().unwrap_or_else(|e| e.into_inner());
        if here.as_deref() != target {
            *here = target.map(Path::to_owned);
            self.read.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
    }

    pub fn secret(&self, cache: &Path) -> Option<Digest> {
        *self.secret.get_or_init(|| secret(cache))
    }

    fn path(&self, key: &Digest) -> Option<PathBuf> {
        let here = self.target.lock().unwrap_or_else(|e| e.into_inner());
        Some(here.as_ref()?.join(name(key)))
    }

    /// Whether a file is there under the name of this build. It is not
    /// looked into.
    pub fn has(&self, key: &Digest) -> bool {
        self.path(key)
            .is_some_and(|path| fs::symlink_metadata(path).is_ok_and(|info| info.is_file()))
    }

    /// What is kept of this build. `found` is told when it had to be read
    /// from the target directory.
    pub fn get(&self, cache: &Path, key: &Digest, found: impl FnOnce()) -> Option<Arc<Kept>> {
        if !enabled() {
            return None;
        }
        if let Some(kept) = self.read.lock().unwrap_or_else(|e| e.into_inner()).get(key) {
            return Some(Arc::clone(kept));
        }
        let bytes = read_bounded(&self.path(key)?, MOST)?;
        let kept = Arc::new(Kept::decode(&self.secret(cache)?, key, &bytes)?);
        self.remember(key, &kept);
        found();
        Some(kept)
    }

    fn remember(&self, key: &Digest, kept: &Arc<Kept>) {
        self.read
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(*key, Arc::clone(kept));
    }

    /// Script files for a build already read from this target.
    pub fn script_files(&self, exec_key: &[u8]) -> Option<Vec<u8>> {
        self.read
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(key, _)| crate::script_files::record_key(key) == exec_key)?
            .1
            .script_files
            .clone()
    }

    /// Keep this build in the target directory. Whether it is there now.
    pub fn put(&self, cache: &Path, key: &Digest, kept: Kept) -> bool {
        let written = || {
            let path = self.path(key)?;
            let bytes = kept.encode(&self.secret(cache)?, key);
            if bytes.len() as u64 > MOST {
                return None;
            }
            // Only write a name we created. An abandoned file at a
            // predictable name can belong to another command.
            let mut staging = tempfile::Builder::new()
                .prefix(PREFIX)
                .permissions(fs::Permissions::from_mode(0o666))
                .tempfile_in(path.parent()?)
                .ok()?;
            staging.write_all(&bytes).ok()?;
            staging.persist(&path).ok()?;
            Some(())
        };
        if !enabled() || written().is_none() {
            return false;
        }
        self.remember(key, &Arc::new(kept));
        true
    }

    /// Take away what is kept of a build that turned out to be of no use.
    pub fn remove(&self, key: &Digest) {
        self.read
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key);
        if let Some(path) = self.path(key) {
            let _ = fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kept() -> Kept {
        Kept {
            cost_ms: 12_345,
            record: vec![7; 3000],
            detail: b"what it printed".to_vec(),
            script_files: Some(vec![1, 2, 3]),
            selection: Some((6, vec![9; 40])),
        }
    }

    #[test]
    fn a_kept_build_is_read_back_and_nothing_else_is_believed() {
        let secret = [3; 32];
        let key = [4; 32];
        for kept in [
            kept(),
            Kept {
                script_files: None,
                selection: None,
                ..kept()
            },
        ] {
            let bytes = kept.encode(&secret, &key);
            assert_eq!(Kept::decode(&secret, &key, &bytes), Some(kept));
            assert_eq!(Kept::decode(&[5; 32], &key, &bytes), None);
            assert_eq!(Kept::decode(&secret, &[5; 32], &bytes), None);
            for at in [0, 5, 36, 40, bytes.len() / 2, bytes.len() - 1] {
                let mut other = bytes.clone();
                other[at] ^= 1;
                assert_eq!(Kept::decode(&secret, &key, &other), None, "{at}");
            }
            for len in [0, 3, 4, 20, 36, 37, bytes.len() - 1] {
                assert_eq!(Kept::decode(&secret, &key, &bytes[..len]), None, "{len}");
            }
            let longer = [bytes.as_slice(), b"x"].concat();
            assert_eq!(Kept::decode(&secret, &key, &longer), None);
        }
    }

    #[test]
    fn a_shelf_keeps_what_is_wanted_for_one_cache_until_it_is_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let [cache, other, target] = ["cache", "other", "target"].map(|name| {
            let path = dir.path().join(name);
            fs::create_dir(&path).unwrap();
            path
        });
        let roots = Roots {
            work: None,
            target: roots::Root::new(&target),
        };
        let shelf = || {
            let shelf = Shelf::default();
            shelf.look_in(&roots);
            shelf
        };
        let (one, two) = ([1; 32], [2; 32]);
        assert!(Shelf::default().get(&cache, &one, || ()).is_none());
        assert!(shelf().get(&cache, &one, || ()).is_none());
        assert!(shelf().put(&cache, &one, kept()));
        assert!(shelf().put(&cache, &two, kept()));
        assert!(shelf().has(&one));
        assert_eq!(shelf().get(&cache, &one, || ()).as_deref(), Some(&kept()));
        assert_eq!(
            shelf().get(&other, &one, || ()),
            None,
            "another cache's secret"
        );

        // A link, a directory and a damaged file are nobody's records.
        fs::write(dir.path().join("real"), b"x").unwrap();
        let path = target.join(name(&two));
        let bytes = fs::read(&path).unwrap();
        fs::rename(&path, dir.path().join("moved")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("moved"), &path).unwrap();
        assert!(!shelf().has(&two));
        assert_eq!(shelf().get(&cache, &two, || ()), None);
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert_eq!(shelf().get(&cache, &two, || ()), None);
        fs::remove_dir(&path).unwrap();
        fs::write(&path, &bytes[..bytes.len() - 7]).unwrap();
        assert_eq!(shelf().get(&cache, &two, || ()), None);
        // The same file under another build's name is not that build.
        fs::write(&path, fs::read(target.join(name(&one))).unwrap()).unwrap();
        assert_eq!(shelf().get(&cache, &two, || ()), None);

        fs::write(target.join(".jato-builds-v1"), b"stays").unwrap();
        prune(&target, &[one]);
        assert!(target.join(name(&one)).exists());
        assert!(!path.exists());
        assert!(target.join(".jato-builds-v1").exists());

        let before = shelf();
        let proof = crate::script_files::record_key(&one);
        assert!(before.script_files(&proof).is_none());
        assert!(before.get(&cache, &one, || ()).is_some());
        assert_eq!(before.script_files(&proof), kept().script_files);
        assert!(
            before
                .script_files(&crate::script_files::record_key(&two))
                .is_none()
        );
        forget_all(&cache).unwrap();
        forget_all(&cache).unwrap();
        assert_eq!(
            shelf().get(&cache, &one, || ()),
            None,
            "the cache was cleared"
        );
        assert!(shelf().put(&cache, &one, kept()));
        assert!(shelf().get(&cache, &one, || ()).is_some());
        let shelf = shelf();
        shelf.remove(&one);
        assert!(!shelf.has(&one) && shelf.get(&cache, &one, || ()).is_none());
    }

    #[test]
    fn two_that_make_a_secret_at_once_agree_on_one() {
        let dir = tempfile::tempdir().unwrap();
        let made: Vec<_> = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..8)
                .map(|_| scope.spawn(|| secret(dir.path()).unwrap()))
                .collect();
            threads.into_iter().map(|t| t.join().unwrap()).collect()
        });
        assert!(made.iter().all(|one| *one == made[0]));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
