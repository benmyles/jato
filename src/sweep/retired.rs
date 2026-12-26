//! Only the sweep can decide that a crate may go. Give it a private
//! name under the same locks as for immediate removal. Any later build
//! can finish the unlinks without ever entering a Cargo profile.
use super::{SweepLock, SweepSummary};
use crate::target_cleanup::Directory;
use std::fs::{self, File};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

pub(super) const NAME: &str = ".jato-retired";

// The device can change on remount. The directory and its parent must
// still be on the same one, and a copy under the old name does not count.
fn name(meta: &fs::Metadata) -> String {
    let (_, ino, born) = crate::own_tree::directory_id(meta);
    format!("r{ino:x}_{born:x}")
}

#[derive(Default)]
pub(super) struct Batch {
    stage: std::cell::OnceCell<Option<(Directory, SweepLock)>>,
    pub dirs: u64,
    pub bytes: u64,
}

impl Batch {
    pub fn take(&self, target: &Path, path: &Path) -> Option<()> {
        let meta = fs::symlink_metadata(path).ok()?;
        if !meta.is_dir() || meta.dev() != fs::symlink_metadata(target).ok()?.dev() {
            return None;
        }
        let (stage, _) = self
            .stage
            .get_or_init(|| {
                // At most one batch per target, even if no build has had
                // time to drain it. On any failure remove as before.
                let root = Directory::open(target).ok()?;
                let path = root.anchored().join(NAME);
                let dir = root.child_or_create(NAME).ok()?;
                let lock = SweepLock::acquire(File::open(dir.anchored()).ok()?)?;
                (dir.still_named(&path) && dir.entries().ok()?.next().is_none())
                    .then_some((dir, lock))
            })
            .as_ref()?;
        // A bind mount can have the same device number. Let rename
        // decide, with no copy across mounts or subvolumes.
        fs::rename(path, stage.anchored().join(name(&meta))).ok()
    }
}

/// A crate holds only notes, session locks and flat sessions. Open
/// each directory without following links. A killed worker leaves the
/// same crate under the same name with fewer files.
fn files(
    dir: &Directory,
    in_session: bool,
    remove: bool,
    stop: &impl Fn() -> bool,
    bytes: &mut u64,
) {
    let Ok(entries) = dir.entries() else { return };
    for entry in entries.flatten() {
        if stop() {
            break;
        }
        let Ok(meta) = entry.metadata() else { continue };
        let path = entry.path();
        if meta.is_file() {
            let file = entry.file_name();
            let bytes_of_name = file.as_encoded_bytes();
            if matches!(bytes_of_name, b"CACHEDIR.TAG" | b".cargo-lock")
                || (!in_session
                    && !(bytes_of_name.starts_with(b"s-") && bytes_of_name.ends_with(b".lock"))
                    && !crate::diag::INC_NOTES.iter().any(|note| file == **note))
            {
                continue;
            }
            if !remove || dir.remove_file(&path).is_ok() {
                *bytes = bytes.saturating_add(meta.blocks().saturating_mul(512));
            }
        } else if !in_session
            && meta.is_dir()
            && entry.file_name().as_encoded_bytes().starts_with(b"s-")
            && let Ok(session) = Directory::open(&path)
        {
            files(&session, true, remove, stop, bytes);
            if remove && !stop() && session.still_named(&path) {
                let _ = fs::remove_dir(path);
            }
        }
    }
}

pub(super) fn visit(target: &Path, remove: bool, stop: impl Fn() -> bool) -> SweepSummary {
    let mut result = SweepSummary::default();
    let Ok(root) = Directory::open(target) else {
        return result;
    };
    let path = root.anchored().join(NAME);
    let Ok(dir) = root.child(NAME) else {
        return result;
    };
    let Ok(metadata) = fs::metadata(dir.anchored()) else {
        return result;
    };
    let _lock;
    if remove {
        let Some(lock) = File::open(dir.anchored()).ok().and_then(SweepLock::acquire) else {
            return result;
        };
        _lock = lock;
    }
    let Ok(entries) = dir.entries() else {
        return result;
    };
    for entry in entries.flatten() {
        if stop() {
            return result;
        }
        let path = entry.path();
        let Ok(krate) = Directory::open(&path) else {
            continue;
        };
        let Ok(meta) = fs::metadata(krate.anchored()) else {
            continue;
        };
        if meta.dev() != metadata.dev() || entry.file_name() != name(&meta).as_str() {
            continue;
        }
        files(&krate, false, remove, &stop, &mut result.reclaimed_bytes);
        if !remove || (!stop() && krate.still_named(&path) && fs::remove_dir(path).is_ok()) {
            result.removed_dirs += 1;
        }
    }
    if remove && result.removed_dirs > 0 && !stop() && dir.still_named(&path) {
        let _ = fs::remove_dir(path);
    }
    result
}

#[cfg(target_os = "linux")]
pub(crate) fn tend(store: &crate::cas::Store, stop: &std::sync::atomic::AtomicBool) {
    use std::sync::atomic::Ordering;
    crate::attic::step_back();
    let stopped = || stop.load(Ordering::Acquire);
    let Ok(Some(_one)) = crate::ofd_lock::OfdLock::try_lock(&store.dir, "plans", 2) else {
        return;
    };
    if stopped() {
        return;
    }
    for target in store.tracked_target_paths().unwrap_or_default() {
        if stopped() {
            break;
        }
        let done = visit(&target, true, stopped);
        if done.removed_dirs > 0 || done.reclaimed_bytes > 0 {
            store.count_now("incremental_swept_dirs", done.removed_dirs);
            store.count_now("incremental_swept_bytes", done.reclaimed_bytes);
        }
    }
}
