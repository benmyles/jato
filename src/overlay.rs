//! Worktree overlays for direct diagnostics and tests. Hold the same OFD
//! byte throughout use and cleanup, including for concurrent temporary runs.
//! A process ID cannot identify an owner in another PID namespace.
use crate::ofd_lock::{OfdLock, key_offset};
use crate::roots::{Roots, TARGET};
use crate::scan::Digest;
use crate::sweep;
use anyhow::{Result, bail, ensure};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

/// Both direct paths cache the name rustc chose for one subdirectory of
/// incremental/. Check it before using it for staging or cleanup.
pub(crate) struct IncIdentity {
    pub dir_name: String,
    pub header: Vec<u8>,
    pub mark: [u8; 8],
}

impl IncIdentity {
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 4 {
            return None;
        }
        let dlen = u16::from_le_bytes([bytes[0], bytes[1]]) as usize;
        let rest = bytes.get(2..)?;
        let dir_name = std::str::from_utf8(rest.get(..dlen)?).ok()?.to_owned();
        if dir_name.as_bytes().contains(&0)
            || Path::new(&dir_name).file_name() != Some(OsStr::new(&dir_name))
        {
            return None;
        }
        let rest = rest.get(dlen..)?;
        if rest.len() < 2 {
            return None;
        }
        let hlen = u16::from_le_bytes([rest[0], rest[1]]) as usize;
        let rest = rest.get(2..)?;
        if rest.len() != hlen + 8 || hlen < 7 || rest.get(..4) != Some(b"RSIC") {
            return None;
        }
        Some(Self {
            dir_name,
            header: rest[..hlen].to_vec(),
            mark: rest[hlen..].try_into().ok()?,
        })
    }

    pub fn encode(&self) -> Option<Vec<u8>> {
        let dbytes = self.dir_name.as_bytes();
        if dbytes.len() > u16::MAX as usize || self.header.len() > u16::MAX as usize {
            return None;
        }
        let mut buf = Vec::with_capacity(4 + dbytes.len() + self.header.len() + 8);
        buf.extend_from_slice(&(dbytes.len() as u16).to_le_bytes());
        buf.extend_from_slice(dbytes);
        buf.extend_from_slice(&(self.header.len() as u16).to_le_bytes());
        buf.extend_from_slice(&self.header);
        buf.extend_from_slice(&self.mark);
        Some(buf)
    }
}

pub(crate) struct Pool {
    pub folder: &'static str,
    pub locks: &'static str,
    pub domain: &'static str,
    pub max_dirs: usize,
    pub max_age: Duration,
    pub inc_bytes: u64,
    pub cache_bytes: u64,
    pub prune_shared: fn(&Path, SystemTime, Duration),
}

pub(crate) struct Overlay {
    pub dir: PathBuf,
    _lock: OfdLock,
    ephemeral: bool,
}

impl Drop for Overlay {
    fn drop(&mut self) {
        if self.ephemeral {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

fn ensure_dir(path: &Path) -> io::Result<()> {
    match fs::create_dir(path) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && sweep::is_real_dir(path) => Ok(()),
        result => result,
    }
}

/// Prepare a clean compiler search directory under the live overlay lock.
/// A warm leaf verdict often leaves the directory completely empty. Keep
/// that directory and propagate cleanup errors before rustc can use it.
pub(crate) fn reset_dir(path: &Path) -> io::Result<()> {
    ensure_dir(path)?;
    if fs::read_dir(path)?.next().transpose()?.is_some() {
        fs::remove_dir_all(path)?;
        fs::create_dir(path)?;
    }
    Ok(())
}

pub(crate) struct GeneratedFile<'a> {
    pub rel: &'a Path,
    pub digest: Digest,
    pub rlib_digest: Option<Digest>,
    pub size: u64,
    pub mode: u32,
}

/// Build scripts may export an observed file as an absolute rustc-env
/// value. Keep unrelated paths, path lists and other text unchanged.
pub(crate) fn compiler_env(
    cmd: &mut Command,
    env: &[(Vec<u8>, Vec<u8>)],
    live: &Roots,
    overlay: &Roots,
    redirected: Option<&Path>,
    observed: impl Fn(&Path) -> bool,
) {
    for (key, marked) in env {
        let original = live.unmark(marked);
        let value = original.as_deref().unwrap_or(marked);
        let redirect = redirected.is_some_and(|out| {
            if key == b"OUT_DIR" {
                return true;
            }
            let (root, rel) = live.split(Path::new(OsStr::from_bytes(value)));
            root == TARGET && rel.starts_with(out) && observed(rel)
        });
        let replacement = redirect.then(|| overlay.unmark(marked)).flatten();
        cmd.env(
            OsStr::from_bytes(key),
            OsStr::from_bytes(replacement.as_deref().unwrap_or(value)),
        );
    }
}

/// Redirecting OUT_DIR to a restored file hides even the siblings that
/// passed verification in the real target. Complete the directory after
/// all plans have staged their missing files, regardless of visit order.
/// Copy only observed inputs. Never link the live target into the overlay.
pub(crate) fn complete_out_dir<'a>(
    out: Option<&Path>,
    inputs: impl Iterator<Item = GeneratedFile<'a>>,
    live: &Path,
    overlay: &Path,
    restored: &mut HashMap<PathBuf, Digest>,
) -> Result<bool, PathBuf> {
    let Some(out) = out else { return Ok(false) };
    if !restored.keys().any(|p| p.starts_with(out)) {
        return Ok(false);
    }
    for input in inputs.filter(|i| i.rel.starts_with(out)) {
        let rel = input.rel;
        let expected = input.rlib_digest.unwrap_or(input.digest);
        if let Some(&known) = restored.get(rel) {
            if known != expected {
                return Err(rel.to_owned());
            }
            continue;
        }
        if out.as_os_str().is_empty()
            || !rel.components().all(|c| matches!(c, Component::Normal(_)))
            || !copy_generated(&input, &live.join(rel), &overlay.join(rel)).unwrap_or(false)
        {
            return Err(rel.to_owned());
        }
        restored.insert(rel.to_owned(), expected);
    }
    Ok(true)
}

fn copy_generated(input: &GeneratedFile<'_>, src: &Path, dest: &Path) -> io::Result<bool> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(src)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() != input.size {
        return Ok(false);
    }
    fs::create_dir_all(dest.parent().unwrap())?;
    let mut copy = fs::File::create_new(dest)?;
    if crate::cas::clone_file(&file, &copy).is_err() {
        io::copy(&mut file.take(input.size), &mut copy)?;
    }
    let (digest, stamp, _) = crate::scan::digest_file(dest, &[])?;
    if stamp.size != input.size || digest != input.digest {
        return Ok(false);
    }
    copy.set_permissions(fs::Permissions::from_mode(input.mode & 0o777))?;
    Ok(true)
}

fn mark(path: &Path) -> io::Result<()> {
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?
        .set_modified(SystemTime::now())
}

fn last_use(dir: &Path) -> Option<SystemTime> {
    let meta = fs::symlink_metadata(dir.join(".last-used")).ok()?;
    if !meta.is_file() {
        return None;
    }
    meta.modified().ok()
}

pub(crate) fn hex_name(name: &str, len: usize) -> bool {
    name.len() == len && name.bytes().all(|c| c.is_ascii_hexdigit())
}

impl Pool {
    fn try_lock(&self, cache: &Path, name: &str) -> Result<Option<OfdLock>> {
        OfdLock::try_lock(cache, self.locks, key_offset(self.domain, name.as_bytes()))
    }

    pub fn acquire(&self, cache: &Path, name: &str) -> Result<Overlay> {
        ensure!(hex_name(name, 16), "invalid overlay key");
        let root = cache.join(self.folder);
        ensure_dir(&root)?;
        let overlay = if let Some(lock) = self.try_lock(cache, name)? {
            let dir = root.join(name);
            ensure_dir(&dir)?;
            Overlay {
                dir,
                _lock: lock,
                ephemeral: false,
            }
        } else {
            self.temporary(cache, &root)?
        };
        mark(&overlay.dir.join(".last-used"))?;
        // Stale dependency metadata or a previously materialized target
        // can shadow the verified files in the user's real target.
        reset_dir(&overlay.dir.join("deps"))?;
        let target = overlay.dir.join("target");
        match fs::symlink_metadata(&target) {
            Ok(meta) if meta.is_dir() => fs::remove_dir_all(target)?,
            Ok(_) => bail!("invalid overlay target at {}", target.display()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        for subdir in ["inc", "cache"] {
            ensure_dir(&overlay.dir.join(subdir))?;
        }
        if !overlay.ephemeral {
            let now = SystemTime::now();
            self.sweep_one(&overlay.dir, now);
            self.prune(cache, Some(name));
        }
        Ok(overlay)
    }

    fn temporary(&self, cache: &Path, root: &Path) -> Result<Overlay> {
        // Time selects a candidate. The lock and exclusive mkdir establish
        // ownership even if two machines choose the same candidate.
        let first = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)?
            .as_nanos();
        for i in 0..32 {
            let name = format!("tmp-v2-{:032x}", first + i);
            let Some(lock) = self.try_lock(cache, &name)? else {
                continue;
            };
            let dir = root.join(name);
            match fs::create_dir(&dir) {
                Ok(()) => {
                    return Ok(Overlay {
                        dir,
                        _lock: lock,
                        ephemeral: true,
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        }
        bail!("could not reserve a temporary {} overlay", self.folder)
    }

    fn sweep_one(&self, dir: &Path, now: SystemTime) {
        if !sweep::overlay_sweep_due(dir, sweep::sweep_interval(), now) {
            return;
        }
        let grace = sweep::incremental_grace();
        let max_age = sweep::incremental_max_age();
        let keep = usize::from(sweep::keep_incremental() > 0);
        if keep > 0 || max_age.is_some() {
            sweep::sweep_incremental_dir_at(
                &dir.join("inc"),
                keep,
                grace,
                max_age,
                Some(self.inc_bytes),
                now,
            );
            sweep::sweep_overlay_cache_at(
                &dir.join("cache"),
                keep.max(1),
                grace,
                max_age,
                self.cache_bytes,
                now,
            );
        }
        let _ = mark(&dir.join(".last-swept"));
    }

    /// Explicit maintenance passes None and can run before the next interval.
    /// Automatic callers skip scanning the shared shards on every request.
    pub fn prune(&self, cache: &Path, current: Option<&str>) {
        let root = cache.join(self.folder);
        let now = SystemTime::now();
        let interval = sweep::sweep_interval().min(self.max_age);
        let due = || current.is_none() || sweep::overlay_sweep_due(&root, interval, now);
        if !sweep::is_real_dir(&root) || !due() {
            return;
        }
        let Ok(Some(_scan)) = self.try_lock(cache, "prune") else {
            return;
        };
        if !due() {
            return;
        }
        let Ok(entries) = fs::read_dir(&root) else {
            return;
        };
        let mut persistent = Vec::new();
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if current == Some(&name) || !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let dir = entry.path();
            if name
                .strip_prefix("tmp-v2-")
                .is_some_and(|key| hex_name(key, 32))
            {
                if let Ok(Some(_lock)) = self.try_lock(cache, &name)
                    && sweep::is_real_dir(&dir)
                    && last_use(&dir).is_some()
                {
                    let _ = fs::remove_dir_all(&dir);
                }
            } else if hex_name(&name, 16)
                && let Some(used) = last_use(&dir)
            {
                persistent.push((used, name, dir));
            }
            // Old tmp-<pid>-<serial> overlays have no lock we can verify.
        }
        persistent.sort_by_key(|row| std::cmp::Reverse(row.0));
        let budget = self.max_dirs.saturating_sub(usize::from(current.is_some()));
        for (idx, (used, name, dir)) in persistent.into_iter().enumerate() {
            let expired =
                idx >= budget || now.duration_since(used).unwrap_or_default() >= self.max_age;
            if !expired && !sweep::overlay_sweep_due(&dir, sweep::sweep_interval(), now) {
                continue;
            }
            let Ok(Some(_lock)) = self.try_lock(cache, &name) else {
                continue;
            };
            // It could have been selected or replaced after the directory scan.
            if !sweep::is_real_dir(&dir) || last_use(&dir) != Some(used) {
                continue;
            }
            if expired {
                let _ = fs::remove_dir_all(&dir);
            } else {
                self.sweep_one(&dir, now);
            }
        }
        let shared = root.join("shared");
        if sweep::is_real_dir(&shared) {
            (self.prune_shared)(&shared, now, self.max_age);
        }
        let _ = mark(&root.join(".last-swept"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    const NAME: &str = "0123456789abcdef";

    #[test]
    fn cached_incremental_name_must_be_a_single_directory_entry() {
        for name in [
            "", ".", "..", "/tmpname", "path/", "a/b", "../other", "a\0b",
        ] {
            let bad = IncIdentity {
                dir_name: name.to_owned(),
                header: b"RSIC123".to_vec(),
                mark: [0; 8],
            };
            assert!(
                IncIdentity::decode(&bad.encode().unwrap()).is_none(),
                "{name:?}"
            );
        }
    }

    #[test]
    fn only_redirect_exact_observed_generated_paths_in_the_compiler_environment() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let private = tmp.path().join("private");
        let roots = |dir| Roots {
            work: None,
            target: crate::roots::Root::target(dir),
        };
        let live = roots(&target);
        let out = Path::new("debug/build/app-123/out");
        let rel = out.join("data");
        let path = target.join(&rel);
        let prefix = target.join("debug/build/app-123/out-other/data");
        let list = format!("{}:{}", path.display(), prefix.display());
        let env = [
            ("OUT_DIR", target.join(out)),
            ("FILE", path.clone()),
            ("SIBLING", target.join(out).join("unread")),
            ("OTHER", prefix.clone()),
            ("LIST", PathBuf::from(&list)),
        ]
        .map(|(key, value)| {
            (
                key.as_bytes().to_vec(),
                live.mark_os(value.as_os_str()).into_owned(),
            )
        });
        for redirect in [false, true] {
            let mut cmd = Command::new("rustc");
            compiler_env(
                &mut cmd,
                &env,
                &live,
                &roots(&private),
                redirect.then_some(out),
                |p| p == rel || p == prefix.strip_prefix(&target).unwrap(),
            );
            let vars: HashMap<_, _> = cmd.get_envs().map(|(k, v)| (k, v.unwrap())).collect();
            let base = if redirect { &private } else { &target };
            assert_eq!(vars[OsStr::new("OUT_DIR")], base.join(out).as_os_str());
            assert_eq!(vars[OsStr::new("FILE")], base.join(&rel).as_os_str());
            assert_eq!(
                vars[OsStr::new("SIBLING")],
                target.join(out).join("unread").as_os_str()
            );
            assert_eq!(vars[OsStr::new("OTHER")], prefix.as_os_str());
            assert_eq!(vars[OsStr::new("LIST")], OsStr::new(&list));
        }
    }

    #[test]
    fn redirected_out_dir_copies_only_verified_siblings_and_rejects_conflicts() {
        use std::os::unix::fs::MetadataExt;

        let temp = tempfile::tempdir().unwrap();
        let live = temp.path().join("live");
        let overlay = temp.path().join("overlay");
        let out = Path::new("debug/build/app-123/out");
        let rel = out.join("live.rs");
        let source = live.join(&rel);
        fs::create_dir_all(live.join(out)).unwrap();
        fs::write(&source, "good").unwrap();
        fs::write(live.join(out).join("other"), "unobserved").unwrap();
        let mut restored = HashMap::new();
        let fill = |restored: &mut HashMap<_, _>, path: &Path, value: &[u8]| {
            let file = GeneratedFile {
                rel: path,
                digest: *blake3::hash(value).as_bytes(),
                rlib_digest: None,
                size: 4,
                mode: 0o640,
            };
            complete_out_dir(Some(out), std::iter::once(file), &live, &overlay, restored)
        };
        assert!(!fill(&mut restored, &rel, b"good").unwrap());
        assert!(!overlay.exists());
        restored.insert(out.join("missing.rs"), [1; 32]);
        assert!(fill(&mut restored, &rel, b"good").unwrap());
        let copy = overlay.join(&rel);
        assert_eq!(fs::read(&copy).unwrap(), b"good");
        assert_ne!(
            copy.metadata().unwrap().ino(),
            source.metadata().unwrap().ino()
        );
        assert_eq!(copy.metadata().unwrap().mode() & 0o777, 0o640);
        assert!(!overlay.join(out).join("other").exists());
        assert!(fill(&mut restored, &rel, b"evil").is_err());
        assert!(fill(&mut restored, &out.join("../escape"), b"good").is_err());
        let linked = out.join("link.rs");
        symlink(&source, live.join(&linked)).unwrap();
        assert!(fill(&mut restored, &linked, b"good").is_err());
        fs::write(&source, "evil").unwrap();
        assert_eq!(fs::read(&copy).unwrap(), b"good");
        fs::remove_file(copy).unwrap();
        restored.remove(&rel);
        assert!(fill(&mut restored, &rel, b"good").is_err());
        assert!(!restored.contains_key(&rel));
    }

    #[test]
    fn warm_overlay_reuses_empty_deps_and_clears_stale_search_paths() {
        use std::os::unix::fs::MetadataExt;

        let tmp = tempfile::tempdir().unwrap();
        for pool in [crate::diag::OVERLAYS, crate::direct_test::overlays()] {
            let acquire = || pool.acquire(tmp.path(), NAME);
            let overlay = acquire().unwrap();
            let deps = overlay.dir.join("deps");
            let target = overlay.dir.join("target");
            let inc = overlay.dir.join("inc/session");
            let cache = overlay.dir.join("cache/kept");
            fs::write(&inc, b"state").unwrap();
            fs::write(&cache, b"kept").unwrap();
            let original = fs::File::open(&deps).unwrap();
            drop(overlay);

            let overlay = acquire().unwrap();
            assert_eq!(
                original.metadata().unwrap().ino(),
                deps.metadata().unwrap().ino()
            );
            fs::create_dir(deps.join("old")).unwrap();
            fs::write(deps.join("old/stale.rmeta"), b"stale").unwrap();
            fs::create_dir(&target).unwrap();
            fs::write(target.join("stale.rlib"), b"stale").unwrap();
            drop(overlay);

            let overlay = acquire().unwrap();
            assert!(fs::read_dir(&deps).unwrap().next().is_none());
            assert!(!target.exists());
            assert!(inc.is_file() && cache.is_file());
            // An obstruction must stop the fast path instead of silently
            // keeping part of an old target in the compiler search path.
            fs::write(&target, b"obstruction").unwrap();
            drop(overlay);
            assert!(acquire().is_err());
            assert!(target.is_file());
        }
    }

    #[test]
    fn prune_obeys_overlay_locks_and_leaves_unowned_directories_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path();
        for mut pool in [crate::diag::OVERLAYS, crate::direct_test::overlays()] {
            let root = cache.join(pool.folder);
            let normal = pool.acquire(cache, NAME).unwrap();
            let mut other = pool.acquire(cache, NAME).unwrap();
            let third = pool.acquire(cache, NAME).unwrap();
            assert_ne!(other.dir, normal.dir);
            assert_ne!(third.dir, other.dir);
            let live_path = third.dir.clone();
            let abandoned = other.dir.clone();
            let owned = normal.dir.clone();
            let unmarked = root.join("0000000000000001");
            let legacy = root.join("tmp-2147483646-0");
            let foreign = root.join("my-files");
            for dir in [&unmarked, &legacy, &foreign] {
                fs::create_dir(dir).unwrap();
            }
            mark(&foreign.join(".last-used")).unwrap();
            pool.max_age = Duration::ZERO;
            pool.prune(cache, None);
            assert!(normal.dir.is_dir() && other.dir.is_dir() && third.dir.is_dir());

            // Simulate a crashed process by releasing the lock without cleanup.
            other.ephemeral = false;
            drop(other);
            drop(third);
            assert!(!live_path.exists());
            assert!(abandoned.exists());
            pool.prune(cache, None);
            assert!(!abandoned.exists());
            assert!(owned.is_dir());
            drop(normal);
            pool.prune(cache, None);
            assert!(!owned.exists());
            assert!(legacy.is_dir() && unmarked.is_dir() && foreign.is_dir());
        }
    }

    #[test]
    fn warm_requests_skip_global_scan_and_explicit_maintenance_still_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path();
        for pool in [crate::diag::OVERLAYS, crate::direct_test::overlays()] {
            let root = cache.join(pool.folder);
            drop(pool.acquire(cache, NAME).unwrap());
            let other = root.join("1111111111111111");
            fs::create_dir(&other).unwrap();
            fs::File::create(other.join(".last-used"))
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH)
                .unwrap();
            if !sweep::sweep_interval().is_zero() && !pool.max_age.is_zero() {
                drop(pool.acquire(cache, NAME).unwrap());
                assert!(other.exists());
            }
            let scan = pool.try_lock(cache, "prune").unwrap().unwrap();
            pool.prune(cache, None);
            assert!(other.exists());
            drop(scan);
            pool.prune(cache, None);
            assert!(!other.exists());
        }
    }

    #[test]
    fn overlay_pruning_does_not_follow_links_or_consume_unrecognized_names() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path();
        for mut pool in [crate::diag::OVERLAYS, crate::direct_test::overlays()] {
            let root = cache.join(pool.folder);
            let safe = root.join("other");
            fs::create_dir_all(&safe).unwrap();
            symlink(&safe, root.join(NAME)).unwrap();
            assert!(pool.acquire(cache, NAME).is_err());
            assert!(!safe.join(".last-used").exists());
            let shared = root.join("shared");
            fs::create_dir(&shared).unwrap();
            symlink(&safe, shared.join("ab")).unwrap();
            let item = |shard: &Path, key: &str| {
                let path = shard.join(key);
                if pool.folder == "diag" {
                    let file = path.with_extension("rmeta");
                    fs::write(&file, b"data").unwrap();
                    file
                } else {
                    fs::create_dir(&path).unwrap();
                    fs::write(path.join("unit.meta"), b"data").unwrap();
                    path
                }
            };
            let linked = item(&safe, &"ab".repeat(32));
            let shard = shared.join("cd");
            fs::create_dir(&shard).unwrap();
            let foreign = item(&shard, "unrelated");
            let managed = item(&shard, &"cd".repeat(32));
            pool.max_age = Duration::ZERO;
            pool.prune(cache, None);
            assert!(!managed.exists());
            assert!(linked.exists() && foreign.exists());
        }
    }
}
