//! Selection among intact rustc incremental sessions. File similarity is only
//! a hint about compile cost. The normal recipe, placement and compiler checks
//! still decide whether the selected session can be used.
use crate::cas::{Candidate, Store};
use crate::manifest::{Input, Manifest, State};
use crate::observe::Stamp;
use crate::roots::{Roots, TARGET, WORK};
use crate::scan::Digest;
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

pub const VARIANTS: usize = 3;
pub const PRODUCER: &str = "ranked saved state";
const MAX_INPUTS: usize = 4096;
const MAX_PROBES: usize = 128;
const HASH_BYTES: u64 = 16 << 20;

/// The sweep already enumerates each profile's incremental root. Keeping
/// unpublished sessions together lets it reclaim a killed publisher even
/// while the corresponding crate stays hot.
pub const STAGING: &str = ".jato-saved-state";

fn open_directory(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

struct EmptyPortal(PathBuf);

impl Drop for EmptyPortal {
    fn drop(&mut self) {
        // Another publisher may already hold a stage here.
        let _ = fs::remove_dir(&self.0);
    }
}

pub struct Stage {
    directory: tempfile::TempDir,
    _owner: File,
    // Fields drop in order. Remove the portal after the unpublished stage.
    _portal: EmptyPortal,
}

impl Stage {
    pub fn path(&self) -> &Path {
        self.directory.path()
    }
}

pub fn staging_directory(incremental: &Path) -> Option<Stage> {
    let parent = incremental.join(STAGING);
    for _ in 0..2 {
        match fs::create_dir(&parent) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                match fs::symlink_metadata(&parent) {
                    Ok(meta) if meta.is_dir() => {
                        crate::sweep::reap_saved_stages(&parent, std::time::SystemTime::now(), 1);
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    _ => return None,
                }
            }
            Err(_) => return None,
        }
        let portal = EmptyPortal(parent.clone());
        let directory = match tempfile::Builder::new()
            .prefix(&format!("p{}-", std::process::id()))
            .rand_bytes(12)
            .tempdir_in(&parent)
        {
            Ok(dir) => dir,
            // The last concurrent publisher just removed the empty portal.
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        let owner = open_directory(directory.path()).ok()?;
        owner.try_lock().ok()?;
        let held = owner.metadata().ok()?;
        let named = fs::symlink_metadata(directory.path()).ok()?;
        if held.dev() == named.dev() && held.ino() == named.ino() {
            return Some(Stage {
                directory,
                _owner: owner,
                _portal: portal,
            });
        }
    }
    None
}

/// Read at most the admitted number of bytes from the file actually opened.
/// This speculative lookup may lose a race with an editor. It must never
/// wait for a writer on a FIFO or follow a replacement symbolic link.
pub fn workspace_digest(path: &Path, stamp: Stamp, budget: &mut u64) -> Option<Digest> {
    let limit = stamp.size.checked_add(1)?;
    if limit > *budget {
        return None;
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || Stamp::of(&meta) != stamp {
        return None;
    }
    *budget -= limit;
    let mut hash = blake3::Hasher::new();
    let size = io::copy(&mut (&file).take(limit), &mut hash).ok()?;
    (size == stamp.size && Stamp::of(&file.metadata().ok()?) == stamp)
        .then(|| *hash.finalize().as_bytes())
}

/// A distinct epoch lets old and new processes safely share the same store.
pub fn recipe(base: &Digest) -> Digest {
    blake3::derive_key(crate::command::RANKED_STATE_EPOCH, base)
}

fn relative(path: &Path) -> bool {
    !path.as_os_str().is_empty() && path.components().all(|c| matches!(c, Component::Normal(_)))
}

fn observed_file(input: &Input) -> bool {
    (input.root == WORK
        || (input.root == TARGET
            && matches!(
                input.path.extension().and_then(|s| s.to_str()),
                Some("rlib" | "rmeta" | "so" | "rs")
            )))
        && input.link.is_none()
        && matches!(input.state, State::File(..))
        && relative(&input.path)
}

pub fn inputs(unit: &Manifest) -> Vec<Input> {
    let mut files: Vec<_> = unit
        .inputs
        .iter()
        .filter(|input| observed_file(input))
        .collect();
    if files.len() > MAX_INPUTS {
        // Same sample in two worktrees, even when a branch adds a file.
        files.select_nth_unstable_by_key(MAX_INPUTS, |i| {
            *blake3::hash(i.path.as_os_str().as_encoded_bytes()).as_bytes()
        });
        files.truncate(MAX_INPUTS);
    }
    files.sort_unstable_by_key(|i| (i.root, &i.path));
    files.into_iter().cloned().collect()
}

fn load(store: &Store, key: &Digest) -> Vec<(Candidate, Manifest)> {
    let mut entries: Vec<_> = store
        .candidates(key)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|c| {
            let m = Manifest::decode_verified(&store.record(&c)?, key, &c.key).ok()?;
            Some((c, m))
        })
        .collect();
    entries.sort_by_key(|(c, m)| Reverse((m.saved_at, c.used)));
    entries
}

/// Check only observations on which snapshots disagree. Common source files
/// cannot change their relative ordering. Charge uncached bytes to one budget
/// for the entire decision; unknown observations contribute no score.
fn scores(entries: &[(Candidate, Manifest)], roots: &Roots, store: &Store) -> [i32; VARIANTS] {
    if entries.len() < 2 || entries.len() > VARIANTS {
        return [0; VARIANTS];
    }
    let mut paths = BTreeMap::new();
    for (index, (_, m)) in entries.iter().enumerate() {
        for input in m.inputs.iter().take(MAX_INPUTS) {
            if observed_file(input)
                && let State::File(digest, _, _) = input.state
            {
                paths
                    .entry((input.root, &input.path))
                    .or_insert([None; VARIANTS])[index] = Some(digest);
            }
        }
    }
    let mut scores = [0_i32; VARIANTS];
    let mut budget = HASH_BYTES;
    for ((root, path), values) in paths
        .into_iter()
        .filter(|(_, v)| v[1..entries.len()].iter().any(|d| d != &v[0]))
        .take(MAX_PROBES)
    {
        let Some(path) = roots.join(root, path) else {
            continue;
        };
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let stamp = Stamp::of(&meta);
        let stamps = store.stamps();
        let cached = if root == TARGET && path.extension().is_some_and(|e| e == "rlib") {
            stamps
                .get(&Stamp {
                    dev: stamp.dev | crate::cas::RLIB_STAMP_BIT,
                    ..stamp
                })
                .or_else(|| {
                    stamps
                        .get(&stamp)
                        .and_then(|raw| stamps.get(&crate::stamps::rlib_by_raw_key(&raw)))
                })
        } else {
            stamps.get(&stamp)
        };
        let digest = if let Some(digest) = cached {
            digest
        } else {
            // A cold target artifact may require parsing and normalizing a
            // large archive. Let normal manifest validation populate its digest.
            if root == TARGET {
                continue;
            }
            let Some(digest) = workspace_digest(&path, stamp, &mut budget) else {
                continue;
            };
            digest
        };
        for (score, seen) in scores.iter_mut().zip(values) {
            if let Some(seen) = seen {
                *score += if seen == digest { 1 } else { -1 };
            }
        }
    }
    scores
}

#[derive(Default)]
pub struct Selection {
    pub records: Vec<(Candidate, Manifest)>,
    /// A strictly better, genuinely newer session, and the existing local
    /// session it was compared with. Both keep their original rustc names.
    pub warm: Option<(Digest, PathBuf)>,
}

fn session_path(manifest: &Manifest, roots: &Roots, inc: &Path) -> Option<PathBuf> {
    let first = manifest.saved.first()?;
    let path = roots.join(first.root, &first.path)?;
    let session = path.parent()?;
    (session.parent()?.parent()? == inc).then(|| session.to_owned())
}

fn order_variants(
    records: &mut [(Candidate, Manifest)],
    roots: &Roots,
    store: &Store,
    local: Option<(&Path, &Digest)>,
) -> Option<(Digest, PathBuf)> {
    if records.len() < 2 || records.len() > VARIANTS {
        return None;
    }
    if let Some((inc, here)) = local.filter(|(inc, _)| inc.is_dir()) {
        let paths: Vec<_> = records
            .iter()
            .map(|(_, m)| session_path(m, roots, inc))
            .collect();
        for path in paths.iter().flatten() {
            let Some(parent) = path.parent() else {
                continue;
            };
            let Some(own) = crate::command::finished_session(parent) else {
                continue;
            };
            let Some(current) = records.iter().enumerate().position(|(i, (_, m))| {
                m.saved_in == *here && paths[i].as_deref() == Some(own.as_path())
            }) else {
                // A locally completed session with unknown provenance gets
                // priority without scanning any workspace files.
                return None;
            };
            let newer: Vec<_> = paths
                .iter()
                .enumerate()
                .filter_map(|(i, p)| {
                    let candidate = p.as_deref()?;
                    (candidate.parent() == Some(parent) && candidate.file_name() > own.file_name())
                        .then_some(i)
                })
                .collect();
            if !newer.is_empty() {
                let overlap = scores(records, roots, store);
                if let Some(best) = newer
                    .into_iter()
                    .filter(|&i| overlap[i] > overlap[current])
                    .max_by_key(|&i| (overlap[i], Reverse(i)))
                {
                    records.swap(0, best);
                    return Some((records[0].0.key, own));
                }
            }
            records.swap(0, current);
            return None;
        }
    }
    let by_key: BTreeMap<_, _> = records
        .iter()
        .zip(scores(records, roots, store))
        .map(|((c, _), s)| (c.key, s))
        .collect();
    records.sort_by_key(|(c, _)| Reverse(by_key[&c.key]));
    None
}

pub fn candidates(
    store: &Store,
    base: &Digest,
    roots: &Roots,
    local: Option<(&Path, &Digest)>,
) -> Selection {
    if std::env::var_os("JATO_SAVED_STATE").is_some_and(|v| v == "0") {
        return Selection::default();
    }
    let mut selection = Selection::default();
    if crate::accelerated() {
        selection.records = load(store, &recipe(base));
        selection.warm = order_variants(&mut selection.records, roots, store, local);
    }
    selection.records.extend(load(store, base));
    selection
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speculative_hash_is_bounded_and_requires_the_same_regular_file() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        fs::write(&source, b"data").unwrap();
        let stamp = Stamp::of(&fs::metadata(&source).unwrap());
        let mut small = 4;
        assert!(workspace_digest(&source, stamp, &mut small).is_none());
        assert_eq!(small, 4);
        let mut enough = 5;
        assert_eq!(
            workspace_digest(&source, stamp, &mut enough),
            Some(*blake3::hash(b"data").as_bytes())
        );
        assert_eq!(enough, 0);
        let changed = temp.path().join("changed");
        fs::rename(&source, &changed).unwrap();
        std::os::unix::fs::symlink(&changed, &source).unwrap();
        assert!(workspace_digest(&source, stamp, &mut 99).is_none());
        fs::write(&changed, b"more data").unwrap();
        assert!(workspace_digest(&changed, stamp, &mut 99).is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_retry_and_the_sweeper_reclaim_only_unlocked_abandoned_sessions() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target");
        let inc = target.join("debug/incremental");
        fs::create_dir_all(&inc).unwrap();
        let active = staging_directory(&inc).unwrap();
        fs::write(active.path().join("dep-graph.bin"), b"live").unwrap();
        let parent = inc.join(STAGING);
        // Simulate a holder in a different PID namespace. Its directory lock
        // is still visible and excludes both the normal retry and maintenance.
        let absent_pid = i32::MAX;
        let foreign = parent.join(format!("p{absent_pid}-abcdefghijkl"));
        fs::create_dir(&foreign).unwrap();
        let owner = open_directory(&foreign).unwrap();
        owner.try_lock().unwrap();
        fs::write(foreign.join("dep-graph.bin"), b"foreign").unwrap();
        let unowned = parent.join("somebody-else");
        fs::create_dir(&unowned).unwrap();
        let link = parent.join(format!("p{absent_pid}-mnopqrstuvwx"));
        std::os::unix::fs::symlink(&unowned, &link).unwrap();
        let sweep = || {
            crate::sweep::sweep_target_incremental_at(
                &target,
                2,
                std::time::Duration::ZERO,
                std::time::SystemTime::now(),
            )
        };
        assert_eq!(sweep().removed_dirs, 0);
        assert!(staging_directory(&inc).is_some());
        assert!(foreign.is_dir());
        // A sibling test can fork while this file is open. Its descriptor
        // shares the lock until exec, even after we close our own copy.
        let inherited = owner.try_clone().unwrap();
        drop(owner);
        assert!(staging_directory(&inc).is_some());
        assert!(foreign.join("dep-graph.bin").is_file());
        assert_eq!(sweep().removed_dirs, 0);
        // Explicit unlock affects every copy of this open file description.
        inherited.unlock().unwrap();
        let retry = staging_directory(&inc).unwrap();
        assert!(!foreign.exists());
        fs::create_dir(&foreign).unwrap();
        assert_eq!(sweep().removed_dirs, 1);
        assert!(retry.path().is_dir());
        assert!(active.path().join("dep-graph.bin").is_file());
        assert!(unowned.is_dir() && link.is_symlink());
        let recycled = parent.join(format!("p{}-zyxwvutsrqpo", std::process::id()));
        fs::create_dir(&recycled).unwrap();
        let future = std::time::SystemTime::now() + std::time::Duration::from_secs(7200);
        assert_eq!(
            crate::sweep::reap_saved_stages(&parent, future, 8).removed_dirs,
            1
        );
        assert!(!recycled.exists() && active.path().exists() && retry.path().exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn killed_snapshot_writer_releases_its_stage_for_the_next_build() {
        use std::io::{BufRead, Write};
        use std::process::{Command, Stdio};
        const CHILD: &str = "JATO_TEST_KILLED_SNAPSHOT_WRITER";
        const READY: &str = "Jato snapshot stage is ready";
        if let Some(root) = std::env::var_os(CHILD) {
            let root = Path::new(&root);
            let stage = staging_directory(root).unwrap();
            fs::write(stage.path().join("query-cache.bin"), vec![42_u8; 65536]).unwrap();
            fs::write(
                root.join("published-name"),
                stage.path().file_name().unwrap().as_encoded_bytes(),
            )
            .unwrap();
            println!("{READY}");
            io::stdout().flush().unwrap();
            let _ = io::stdin().read(&mut [0]);
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "incremental::tests::killed_snapshot_writer_releases_its_stage_for_the_next_build",
                "--nocapture",
            ])
            .env(CHILD, dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let ready = io::BufReader::new(child.stdout.take().unwrap())
            .lines()
            .map_while(Result::ok)
            .any(|line| line.contains(READY));
        assert!(ready, "the child exited before staging the snapshot");
        let stage = dir
            .path()
            .join(STAGING)
            .join(fs::read_to_string(dir.path().join("published-name")).unwrap());
        assert!(stage.join("query-cache.bin").is_file());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(
            stage.is_dir(),
            "the killed process cannot run TempDir's destructor"
        );
        let _next = staging_directory(dir.path()).unwrap();
        assert!(!stage.exists());
    }
}
