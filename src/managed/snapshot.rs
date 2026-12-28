//! Only an exact whole hit may use a snapshot. The previous target is
//! writable, so freeze a copy first and check the entire copy against the
//! winning manifest. No target from this path ever seeds Cargo on a miss.
use crate::cas::{self, Candidate, Restored, Store};
use crate::manifest::{Manifest, Output};
use crate::observe::Stamp;
use crate::roots::{Roots, TARGET};
use crate::target_lock::{self, CargoLocks, Profiles};
use crate::{command, own_tree};
use anyhow::{Result, ensure};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const STAGE: &str = ".jato-snapshot";

pub(crate) fn eligible(manifest: &Manifest) -> bool {
    // Creating a Btrfs snapshot can commit a transaction. Don't pay
    // that fixed cost to put back a handful of files.
    match std::env::var_os("JATO_SUBVOLUME").as_deref() {
        Some(v) if v == "0" => false,
        Some(v) if v == "1" => true,
        _ => manifest.outputs.len() >= 1024,
    }
}

pub(super) fn remove_child(path: &Path) -> io::Result<()> {
    if let Some(name) = path.file_name() {
        let staging = name == STAGE;
        if (staging || name == "target" || name.as_bytes().starts_with(b"target.jato-"))
            && own_tree::is_subvolume(path)
        {
            if own_tree::destroy_subvolume(path).is_ok() {
                return Ok(());
            }
            // Without user_subvol_rm_allowed an unprivileged owner can
            // still empty the tree and remove it with rmdir. A supervisor
            // can die while its staged snapshot is still read-only.
            if staging {
                own_tree::set_readonly(path, false)?;
            }
        }
    }
    super::remove(path)
}

pub(crate) fn remove_generation(dir: &Path) -> io::Result<()> {
    if dir.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
        for entry in fs::read_dir(dir)? {
            remove_child(&entry?.path())?;
        }
    }
    super::remove(dir)
}

pub(crate) fn restore(
    previous: &Path,
    roots: &Roots,
    store: &mut Store,
    candidate: &Candidate,
    manifest: &Manifest,
    before: libc::timespec,
) -> Result<Option<Restored>> {
    let started = Instant::now();
    let Some(target) = roots.path(TARGET) else {
        return Ok(None);
    };
    if !matches!(target.symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound) {
        return Ok(None);
    }
    let Some((detail, cost)) = store.verified_detail(candidate, manifest) else {
        return Ok(None);
    };
    let Some((0, stdout, stderr)) = command::decode_detail(&detail) else {
        return Ok(None);
    };
    if roots.unmark(stdout).is_none() || roots.unmark(stderr).is_none() {
        return Ok(None);
    }
    let stage = target.with_file_name(STAGE);
    if let Err(e) = own_tree::snapshot(previous, &stage, true) {
        command::log("cargo", format_args!("Btrfs snapshot unavailable: {e}"));
        return Ok(None);
    }
    let install = || -> Result<CargoLocks> {
        let profiles = Profiles::manifest(manifest);
        let auxiliary = check_copy(&stage, previous, roots, store, manifest, &profiles, before)?;
        own_tree::set_readonly(&stage, false)?;
        // Never inherit the old target's bookkeeping as evidence of a hit.
        for path in auxiliary {
            fs::remove_file(path)?;
        }
        let locks = profiles.lock(&stage)?;
        fs::rename(&stage, target)?;
        Ok(locks)
    };
    let locks = match install() {
        Ok(locks) => locks,
        Err(e) => {
            command::log("cargo", format_args!("Btrfs snapshot declined: {e}"));
            remove_child(&stage)?;
            return Ok(None);
        }
    };
    store.touch_hit(candidate);
    let elapsed = started.elapsed();
    let line = format!(
        "verified Btrfs snapshot of {} files in {} ms",
        manifest.outputs.len(),
        elapsed.as_millis()
    );
    command::log("cargo", &line);
    crate::why::build_event("cargo", &line);
    Ok(Some(Restored::in_place(
        locks,
        detail,
        cost,
        elapsed,
        (0, Duration::ZERO),
    )))
}

// The kernel copies the file's inode and timestamps, but gives the
// subvolume a new device number. Reuse the old digest only for the same
// stamp on the source. Otherwise check the frozen bytes themselves.
fn check_output(
    store: &Store,
    roots: &Roots,
    output: &Output,
    path: &Path,
    meta: &fs::Metadata,
    previous: &Path,
    source_dev: u64,
) -> Result<()> {
    ensure!(
        meta.mode() & 0o7777 == output.mode & 0o777,
        "changed file mode"
    );
    ensure!(
        meta.nlink() == 1
            || output.can_share_inode()
            || output.has_state_link() && meta.nlink() == 2,
        "unexpected link"
    );
    let stamp = Stamp::of(meta);
    let source = Stamp {
        dev: source_dev,
        ..stamp
    };
    if !output.encoding.is_marked()
        && stamp.size == output.size
        && store.stamps().get(&source) == Some(output.digest)
        && crate::target_cleanup::link_free_metadata(&previous.join(&output.path))
            .is_some_and(|m| m.is_file() && Stamp::of(&m) == source)
    {
        store.stamps().put(&stamp, output.digest);
    } else {
        let (result, _) =
            cas::holds_readonly(output, path, Some(meta), roots, store.stamps(), None);
        result.map_err(anyhow::Error::msg)?;
    }
    Ok(())
}

// An ordinary restore gives a file no capability, access list or user
// attribute from its predecessor. Reject a snapshot carrying one.
#[cfg(target_os = "linux")]
fn check_attributes(path: &Path) -> Result<()> {
    let mut names = [0u8; 64];
    let len = rustix::fs::llistxattr(path, &mut names)?;
    ensure!(
        len == 0 || &names[..len] == b"security.selinux\0",
        "unexpected extended attributes"
    );
    Ok(())
}

fn check_copy(
    stage: &Path,
    previous: &Path,
    roots: &Roots,
    store: &Store,
    manifest: &Manifest,
    profiles: &Profiles,
    before: libc::timespec,
) -> Result<Vec<PathBuf>> {
    let mask = command::umask();
    let original = previous.symlink_metadata()?;
    let frozen = stage.symlink_metadata()?;
    #[cfg(target_os = "linux")]
    check_attributes(stage)?;
    ensure!(frozen.mode() & 0o7777 == 0o777 & !mask, "changed root mode");
    let mut files = HashMap::with_capacity(manifest.outputs.len());
    let mut aliases = HashMap::new();
    let mut dirs = HashSet::new();
    let mut parents = |path: &Path| {
        for dir in path.ancestors().skip(1) {
            if !dirs.insert(dir.to_owned()) {
                break;
            }
        }
    };
    for output in &manifest.outputs {
        ensure!(
            output.root == TARGET && files.insert(output.path.as_path(), output).is_none(),
            "unexpected output"
        );
        parents(&output.path);
        if output.has_state_link()
            && let Some(profile) = output.metadata_profile()
        {
            let key = blake3::hash(output.path.as_os_str().as_bytes()).to_hex();
            let alias = profile
                .join("incremental")
                .join(cas::META_ALIASES)
                .join(key.as_str());
            parents(&alias);
            aliases.insert(alias, &output.path);
        }
    }
    let key = manifest
        .verified_key
        .ok_or_else(|| anyhow::anyhow!("unverified record"))?;
    let kept = crate::kept::name(&key);
    let mut auxiliary = Vec::new();
    let mut todo = vec![PathBuf::new()];
    while let Some(dir) = todo.pop() {
        for entry in fs::read_dir(stage.join(&dir))? {
            let entry = entry?;
            let rel = dir.join(entry.file_name());
            let meta = entry.metadata()?;
            #[cfg(target_os = "linux")]
            check_attributes(&entry.path())?;
            ensure!(
                meta.dev() == frozen.dev() && meta.uid() == frozen.uid(),
                "foreign file"
            );
            if meta.is_dir() {
                ensure!(
                    meta.ino() != 2 && meta.mode() & 0o7777 == 0o777 & !mask && dirs.contains(&rel),
                    "unexpected directory"
                );
                todo.push(rel);
                continue;
            }
            ensure!(meta.is_file(), "unexpected file type");
            if let Some(output) = files.remove(rel.as_path()) {
                ensure!(
                    (meta.mtime(), meta.mtime_nsec()) <= (before.tv_sec, before.tv_nsec),
                    "future timestamp"
                );
                check_output(
                    store,
                    roots,
                    output,
                    &entry.path(),
                    &meta,
                    previous,
                    original.dev(),
                )?;
            } else if let Some(other) = aliases.remove(&rel) {
                ensure!(
                    meta.nlink() == 2 && meta.ino() == stage.join(other).symlink_metadata()?.ino(),
                    "changed metadata link"
                );
            } else if [command::BUILDS, target_lock::OWNER, &kept]
                .iter()
                .any(|name| rel == Path::new(name))
            {
                ensure!(meta.nlink() == 1, "linked bookkeeping");
                auxiliary.push(entry.path());
            } else {
                ensure!(
                    entry.file_name() == ".cargo-lock"
                        && profiles.contains(&dir)
                        && meta.size() == 0
                        && meta.nlink() == 1
                        && meta.mode() & 0o7777 == 0o666 & !mask,
                    "unexpected file"
                );
            }
        }
    }
    ensure!(
        files.is_empty() && aliases.is_empty(),
        "incomplete snapshot"
    );
    Ok(auxiliary)
}
