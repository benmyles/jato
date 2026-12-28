//! Coordinate Jato's changes to a target with Cargo, including plain Cargo
//! processes and Jato processes using a different cache directory.
use crate::manifest::Manifest;
use crate::roots::TARGET;
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};

pub fn cargo_lock(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|s| s.to_str()),
        Some(".cargo-lock" | ".cargo-build-lock" | ".cargo-artifact-lock")
    )
}

// Cargo takes .cargo-lock in each profile directory (shared in the split
// build/artifact lock layout, exclusive in the legacy layout). Identify the
// profile by observed target paths, including target/<triple>/<profile>/.
pub(crate) fn profile(path: &Path) -> Option<&Path> {
    let mut parts = path.components();
    let Component::Normal(first) = parts.next()? else {
        return None;
    };
    for depth in 0..2 {
        let rest = parts.as_path();
        let Some(Component::Normal(name)) = parts.next() else {
            return None;
        };
        if matches!(
            name.to_str(),
            Some(
                ".cargo-lock"
                    | ".cargo-build-lock"
                    | ".cargo-artifact-lock"
                    | ".fingerprint"
                    | "deps"
                    | "build"
                    | "incremental"
                    | "examples"
            )
        ) {
            // Cargo's ordinary <profile>/build/... tree can be very
            // deep. We already have the entire prefix in hand.
            if depth == 0 {
                return Some(Path::new(first));
            }
            return path.ancestors().nth(rest.components().count());
        }
    }
    None
}

// A Cargo dep-info file can name sources relative to the package. Once
// another checkout has used a target, even a later successful build can
// leave some of the other checkout's units in place (different selection,
// profile or features). A workspace stamp can only request extra checks.
// It never supplies a record or proves a cache hit.
pub(crate) const OWNER: &str = ".jato-workspace-v1";
const MIXED: &str = ".jato-mixed-v1";

#[derive(PartialEq, Debug)]
pub(crate) enum WorkspaceUse {
    New([u8; 32]),
    Same,
    Mixed,
}

impl WorkspaceUse {
    pub(crate) fn probe(work: Option<&Path>, target: &Path) -> Self {
        use std::io::Read;
        use std::os::unix::fs::MetadataExt;
        let Some(work) = work else {
            return Self::Mixed;
        };
        if !matches!(fs::symlink_metadata(target.join(MIXED)), Err(e) if e.kind() == io::ErrorKind::NotFound)
        {
            return Self::Mixed;
        }
        let Ok(meta) = fs::metadata(work) else {
            return Self::Mixed;
        };
        let mut hash = blake3::Hasher::new_derive_key("jato target workspace v1");
        hash.update(&meta.dev().to_le_bytes());
        hash.update(&meta.ino().to_le_bytes());
        hash.update(work.as_os_str().as_encoded_bytes());
        // Cargo cannot see process environment reads in procedural macros.
        // After a declared value changes, even files whose times predate
        // the last build need the same checks as a change of workspace.
        let declared = crate::command::current_declared_env();
        if let Some(key) = declared {
            hash.update(&key);
        }
        let id = *hash.finalize().as_bytes();
        match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(target.join(OWNER))
        {
            Ok(mut file) => {
                let mut bytes = [0; 32];
                if file.metadata().is_ok_and(|m| m.is_file() && m.len() == 32)
                    && file.read_exact(&mut bytes).is_ok()
                    && bytes == id
                {
                    Self::Same
                } else {
                    Self::Mixed
                }
            }
            // Before stamps were introduced a local target was normally
            // private. A populated external target has no such indication.
            Err(e)
                if e.kind() == io::ErrorKind::NotFound
                    && ((declared.is_none() && target.starts_with(work))
                        || crate::command::target_dir_is_empty(target)) =>
            {
                Self::New(id)
            }
            Err(_) => Self::Mixed,
        }
    }

    pub(crate) fn mark_mixed(target: &Path) -> io::Result<()> {
        match File::create_new(target.join(MIXED)) {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(e) => Err(e),
        }
    }

    pub(crate) fn note_owner(target: &Path, id: &[u8; 32]) {
        use std::io::Write;
        // Don't pre-create a missing target. A restore may publish it by
        // directory rename, and Cargo can fail before creating it at all.
        if fs::symlink_metadata(target.join("CACHEDIR.TAG")).is_ok_and(|m| m.is_file())
            && let Ok(mut file) = File::create_new(target.join(OWNER))
        {
            let _ = file.write_all(id);
        }
    }
}

pub struct Profiles {
    names: BTreeSet<PathBuf>,
    /// Where only a part of a build is put back, the profiles that part
    /// has files in. Any other is locked where it is and never made.
    filled: Option<BTreeSet<PathBuf>>,
}

#[derive(Default)]
pub struct CargoLocks(Vec<File>);

impl Drop for CargoLocks {
    fn drop(&mut self) {
        // Other threads may have forked just before close. Explicitly unlock
        // this open file description even if a child has yet to exec.
        for file in &self.0 {
            let _ = file.unlock();
        }
    }
}

/// Inner Cargo targets can be several levels down in a project-specific
/// directory. Their names come from observed files. Do not create anything
/// there or follow a replaced directory while deciding whether to trust it.
pub(crate) struct NestedProfiles {
    profiles: BTreeSet<PathBuf>,
    locks: CargoLocks,
}

impl NestedProfiles {
    pub(crate) fn lock(target: &Path, profiles: BTreeSet<PathBuf>) -> io::Result<Self> {
        let profiles = Profiles::named(profiles);
        let held = profiles.lock_existing(target)?;
        Ok(Self {
            profiles: profiles.names,
            locks: held,
        })
    }

    /// Hold more profiles of the same Cargo with these: the one it keeps
    /// directly below a directory its script made, for what it builds to
    /// run on this machine. By its place that profile is one of the outer
    /// Cargo's, and a caller that holds those must not ask for it twice.
    pub(crate) fn with(mut self, target: &Path, more: BTreeSet<PathBuf>) -> io::Result<Self> {
        let more = Profiles::named(more);
        let mut held = more.lock_existing(target)?;
        self.locks.0.append(&mut held.0);
        self.profiles.extend(more.names);
        Ok(self)
    }

    /// Keep every inner profile locked through the same point as the
    /// outer profiles when accepting a complete build in place.
    pub(crate) fn keep(mut self, outer: &mut CargoLocks) {
        outer.0.append(&mut self.locks.0);
    }

    pub(crate) fn contains(&self, profile: &Path) -> bool {
        self.profiles.contains(profile)
    }
}

/// A Cargo that a build script started, with a target directory inside
/// this one, keeps a lock file in each of its profiles. No record holds
/// one, and a profile without its lock is left to Cargo altogether. Where
/// a build was put back, give each such profile the empty lock that Cargo
/// would make there at once. Nothing is made where no file was put back.
pub(crate) fn make_nested_locks<'a>(target: &Path, outputs: impl Iterator<Item = &'a Path>) {
    let mut profiles = BTreeSet::new();
    for path in outputs {
        if let Some((dir, _)) = crate::command::cargo_dep_unit(path)
            && profile(path).is_none()
            && dir.components().count() > 2
            && !profiles.contains(dir)
        {
            if profiles.len() == 32 {
                return;
            }
            profiles.insert(dir.to_owned());
        }
    }
    if profiles.is_empty() {
        return;
    }
    let Ok(root) = crate::target_cleanup::Target::open(target) else {
        return;
    };
    for profile in profiles {
        // A missing profile had everything left out. A link is not ours.
        if let Ok(dir) = root.directory(&target.join(profile)) {
            let _ = OpenOptions::new()
                .write(true)
                .create_new(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(dir.anchored().join(".cargo-lock"));
        }
    }
}

impl Profiles {
    fn named(names: BTreeSet<PathBuf>) -> Self {
        Self {
            names,
            filled: None,
        }
    }

    /// Leave a profile that gets no file of this build to whoever makes
    /// it. By its place the one that a script's Cargo keeps for this
    /// machine, directly below its target directory, is one of the outer
    /// Cargo's. Made here for its lock alone, it had that Cargo find a
    /// directory somebody else made and leave it without a mark, and a
    /// script that looks for its directory find one.
    pub(crate) fn filled_by(mut self, manifest: &Manifest, left: impl Fn(usize) -> bool) -> Self {
        let mut filled = BTreeSet::new();
        for (at, output) in manifest.outputs.iter().enumerate() {
            if output.root == TARGET
                && let Some(name) = profile(&output.path)
                && !filled.contains(name)
                && !left(at)
            {
                filled.insert(name.to_owned());
            }
        }
        self.filled = Some(filled);
        self
    }

    /// An in-place hit needs intact profiles. Never repair the profile or
    /// create a lock file in a target we are only trying to verify.
    pub(crate) fn lock_existing(&self, target: &Path) -> io::Result<CargoLocks> {
        use std::os::unix::fs::MetadataExt;
        let root = crate::target_cleanup::Target::open(target)?;
        let mut held = CargoLocks::default();
        for profile in &self.names {
            let dir = root.directory(&target.join(profile))?;
            let lock = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(dir.anchored().join(".cargo-lock"))?;
            let meta = lock.metadata()?;
            if !meta.is_file() || meta.nlink() != 1 {
                return Err(io::Error::other("invalid Cargo profile lock"));
            }
            lock.try_lock().map_err(io::Error::from)?;
            held.0.push(lock);
        }
        Ok(held)
    }

    pub fn new<'a>(paths: impl Iterator<Item = &'a Path>) -> Self {
        // A single script can write thousands of files under the
        // same profile. Only allocate a name for a distinct lock.
        let mut profiles = BTreeSet::new();
        for name in paths.filter_map(profile) {
            if !profiles.contains(name) {
                profiles.insert(name.to_owned());
            }
        }
        Self::named(profiles)
    }

    pub(crate) fn contains(&self, profile: &Path) -> bool {
        self.names.contains(profile)
    }

    pub fn manifest(manifest: &Manifest) -> Self {
        Self::new(
            manifest
                .outputs
                .iter()
                .filter(|out| out.root == TARGET)
                .map(|out| out.path.as_path())
                .chain(
                    manifest
                        .inputs
                        .iter()
                        .filter(|input| input.root == TARGET)
                        .map(|input| input.path.as_path()),
                )
                .chain(
                    manifest
                        .removed
                        .iter()
                        .filter(|(root, _)| *root == TARGET)
                        .map(|(_, p)| p.as_path()),
                ),
        )
    }

    /// Never wait on a second profile while holding a first. A busy target
    /// is left to Cargo; this also handles Cargo invoked from a build script.
    pub fn lock(&self, target: &Path) -> io::Result<CargoLocks> {
        let mut held = CargoLocks::default();
        for profile in &self.names {
            let dir = target.join(profile);
            // Check the existing prefix before making a cross-target profile.
            // A symlink at target/<triple> must not redirect mkdir outside.
            fs::create_dir_all(target)?;
            let root = target.canonicalize()?;
            let ancestor = dir
                .ancestors()
                .find(|p| p.exists())
                .ok_or_else(|| io::Error::other("Cargo target disappeared"))?;
            if !ancestor.canonicalize()?.starts_with(&root) {
                return Err(io::Error::other("Cargo profile resolves outside target"));
            }
            if self.filled.as_ref().is_some_and(|f| !f.contains(profile))
                && matches!(fs::symlink_metadata(&dir), Err(e) if e.kind() == io::ErrorKind::NotFound)
            {
                continue;
            }
            fs::create_dir_all(&dir)?;
            if !dir.canonicalize()?.starts_with(&root) {
                return Err(io::Error::other("Cargo profile resolves outside target"));
            }
            let path = dir.join(".cargo-lock");
            let lock = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&path)?;
            lock.try_lock().map_err(|e| {
                io::Error::new(
                    io::Error::from(e).kind(),
                    format!("Cargo target lock unavailable at {}", path.display()),
                )
            })?;
            held.0.push(lock);
        }
        Ok(held)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn deep_script_outputs_keep_the_exact_cargo_profile() {
        use std::os::unix::ffi::OsStrExt;
        let non_utf8 = Path::new(std::ffi::OsStr::from_bytes(b"dev\xff"));
        let mut files = Vec::new();
        for base in [
            Path::new("dev"),
            Path::new("aarch64-unknown-linux-musl//./release"),
            non_utf8,
        ] {
            for member in [
                "build",
                ".fingerprint",
                "deps",
                "examples",
                "incremental",
                ".cargo-lock",
                ".cargo-build-lock",
                ".cargo-artifact-lock",
            ] {
                let file = base
                    .join("./")
                    .join(member)
                    .join("pkg/deep/out/include/openssl/a/header.h");
                assert_eq!(
                    profile(&file).unwrap().as_os_str(),
                    base.as_os_str(),
                    "{file:?}"
                );
                files.push(file);
            }
        }
        for file in [
            "/dev/build/lib",
            "./dev/deps/lib",
            "../dev/build/lib",
            "dev/../build/lib",
            "dev/inner/other/deps/lib",
            ".jato-retired/r21_e9/s-abc-def-final/dep-graph.bin",
            "dev",
        ] {
            assert_eq!(profile(Path::new(file)), None, "{file}");
        }
        let paths = files.iter().map(PathBuf::as_path);
        let profiles = Profiles::new(paths.clone().chain(paths));
        assert_eq!(profiles.names.len(), 3);
    }

    #[test]
    fn nested_profiles_only_lock_existing_regular_files() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target");
        let host = PathBuf::from("tools/inner/release");
        let cross = PathBuf::from("tools/inner/triple/release");
        let lock = || NestedProfiles::lock(&target, BTreeSet::from([host.clone(), cross.clone()]));
        fs::create_dir_all(target.join(&host)).unwrap();
        let a = target.join(&host).join(".cargo-lock");
        let b = target.join(&cross).join(".cargo-lock");
        assert!(lock().is_err());
        assert!(!a.exists());
        let host_lock = File::create_new(&a).unwrap();
        assert!(lock().is_err());
        assert!(!b.parent().unwrap().exists());
        fs::create_dir_all(b.parent().unwrap()).unwrap();
        let other = File::create_new(&b).unwrap();
        other.try_lock().unwrap();
        assert!(lock().is_err());
        host_lock.try_lock().unwrap();
        host_lock.unlock().unwrap();
        other.unlock().unwrap();
        let held = lock().unwrap();
        assert!(held.contains(&host) && held.contains(&cross));
        assert!(host_lock.try_lock().is_err() && other.try_lock().is_err());
        let mut outer = CargoLocks::default();
        held.keep(&mut outer);
        assert!(host_lock.try_lock().is_err() && other.try_lock().is_err());
        drop(outer);
        host_lock.try_lock().unwrap();
        host_lock.unlock().unwrap();
        fs::remove_file(&b).unwrap();
        symlink(&a, &b).unwrap();
        assert!(lock().is_err());
        fs::remove_file(&b).unwrap();
        let moved = temp.path().join("elsewhere");
        fs::rename(b.parent().unwrap(), &moved).unwrap();
        File::create_new(moved.join(".cargo-lock")).unwrap();
        symlink(moved, b.parent().unwrap()).unwrap();
        assert!(lock().is_err());
    }

    #[test]
    fn a_mixed_target_stays_mixed_even_without_a_new_successful_build() {
        use WorkspaceUse::{Mixed, New, Same};
        let root = tempfile::tempdir().unwrap();
        let a = root.path().join("a");
        let b = root.path().join("b");
        let target = a.join("target");
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        let probe = |path: &Path| WorkspaceUse::probe(Some(path), &target);
        let New(id) = probe(&a) else {
            panic!("expected a new target")
        };
        WorkspaceUse::note_owner(&target, &id);
        assert!(!target.exists());
        fs::create_dir(&target).unwrap();
        fs::write(target.join("CACHEDIR.TAG"), []).unwrap();
        WorkspaceUse::note_owner(&target, &id);
        assert_eq!(probe(&a), Same);
        assert_eq!(probe(&b), Mixed);
        WorkspaceUse::mark_mixed(&target).unwrap();
        WorkspaceUse::note_owner(&target, &id);
        assert_eq!(probe(&a), Mixed);
        assert_eq!(probe(&b), Mixed);
    }

    #[test]
    fn workspace_stamps_reject_links_and_unrecognized_owners() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("t");
        let work = root.path().join("w");
        fs::create_dir(&target).unwrap();
        fs::create_dir(&work).unwrap();
        let probe = || WorkspaceUse::probe(Some(&work), &target);
        let WorkspaceUse::New(id) = probe() else {
            panic!("expected a new target")
        };
        fs::create_dir(target.join("debug")).unwrap();
        assert_eq!(probe(), WorkspaceUse::Mixed);
        let other = root.path().join("unrelated");
        fs::write(target.join("CACHEDIR.TAG"), []).unwrap();
        fs::write(&other, id).unwrap();
        symlink(&other, target.join(OWNER)).unwrap();
        assert_eq!(probe(), WorkspaceUse::Mixed);
        WorkspaceUse::note_owner(&target, &[0; 32]);
        assert_eq!(fs::read(&other).unwrap(), id);
        fs::remove_file(target.join(OWNER)).unwrap();
        fs::write(target.join(OWNER), &id[..31]).unwrap();
        assert_eq!(probe(), WorkspaceUse::Mixed);
    }

    #[test]
    fn live_verification_never_creates_a_profile_or_its_lock() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        let profiles = Profiles::new(std::iter::once(Path::new("debug/deps/libx.rmeta")));
        assert!(profiles.lock_existing(&target).is_err());
        assert!(!target.exists());
        fs::create_dir_all(target.join("debug")).unwrap();
        let path = target.join("debug/.cargo-lock");
        assert!(profiles.lock_existing(&target).is_err());
        assert!(!path.exists());
        let active = File::create_new(path).unwrap();
        active.try_lock().unwrap();
        assert!(profiles.lock_existing(&target).is_err());
        // Another test can fork between lock and close. Release the
        // shared open file description explicitly, just as CargoLocks
        // does. Keep a duplicate to exercise the fork window every time.
        let inherited = active.try_clone().unwrap();
        active.unlock().unwrap();
        drop(active);
        let guard = profiles.lock_existing(&target).unwrap();
        let held = guard.0[0].try_clone().unwrap();
        assert!(profiles.lock(&target).is_err());
        drop(guard);
        profiles.lock(&target).unwrap();
        drop((inherited, held));
    }

    #[test]
    fn a_cross_target_lock_cannot_create_a_profile_outside_the_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        let foreign = dir.path().join("foreign");
        fs::create_dir(&target).unwrap();
        fs::create_dir(&foreign).unwrap();
        symlink(&foreign, target.join("triple")).unwrap();
        let profiles = Profiles::new(std::iter::once(Path::new("triple/debug/deps/libx.rmeta")));
        assert!(profiles.lock(&target).is_err());
        assert!(!foreign.join("debug").exists());
    }

    /// Where a build starts from a record, a profile that gets no file is
    /// left to whoever makes it, with the directory above. One that is
    /// there is locked, because what is left out is taken out of it.
    #[test]
    fn a_profile_that_gets_nothing_is_not_made() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target");
        let output = |path: &str| crate::manifest::Output {
            root: TARGET,
            path: PathBuf::from(path),
            digest: [0; 32],
            size: 1,
            mode: 0o644,
            encoding: crate::manifest::Encoding::Raw,
        };
        let manifest = Manifest {
            outputs: vec![
                output("debug/deps/libx.rmeta"),
                output("inside/debug/build/inner/0123456789abcdef/out/inner"),
                output("inside/debug/deps/libinner.rlib"),
            ],
            ..Manifest::default()
        };
        let profiles =
            |left: [bool; 3]| Profiles::manifest(&manifest).filled_by(&manifest, |at| left[at]);
        let held = profiles([false, true, true]).lock(&target).unwrap();
        assert_eq!(held.0.len(), 1);
        assert!(target.join("debug/.cargo-lock").is_file());
        assert!(!target.join("inside").exists());
        drop(held);
        fs::create_dir_all(target.join("inside/debug")).unwrap();
        let held = profiles([false, true, true]).lock(&target).unwrap();
        assert_eq!(held.0.len(), 2);
        drop(held);
        fs::remove_dir_all(target.join("inside")).unwrap();
        // A link that leads nowhere is no missing profile.
        fs::create_dir(target.join("inside")).unwrap();
        symlink("nowhere", target.join("inside/debug")).unwrap();
        assert!(profiles([false, true, true]).lock(&target).is_err());
        fs::remove_dir_all(target.join("inside")).unwrap();
        drop(profiles([false, true, false]).lock(&target).unwrap());
        assert!(target.join("inside/debug/.cargo-lock").is_file());
        fs::remove_dir_all(target.join("inside")).unwrap();
        // A build that is put back whole has all of its profiles.
        drop(Profiles::manifest(&manifest).lock(&target).unwrap());
        assert!(target.join("inside/debug/.cargo-lock").is_file());
    }

    /// The profile a script's Cargo keeps for this machine, directly
    /// below the directory its script made, is held with the profiles
    /// further down and let go with them. A Cargo at work in it keeps it
    /// from being taken, and one without its lock is no profile to go by.
    #[test]
    fn a_host_profile_is_held_with_the_nested_ones() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target");
        let host = PathBuf::from("carried/release");
        let cross = PathBuf::from("carried/triple/release");
        for profile in [&host, &cross] {
            fs::create_dir_all(target.join(profile)).unwrap();
            File::create_new(target.join(profile).join(".cargo-lock")).unwrap();
        }
        let theirs = File::open(target.join(&host).join(".cargo-lock")).unwrap();
        let both = || {
            NestedProfiles::lock(&target, BTreeSet::from([cross.clone()]))
                .unwrap()
                .with(&target, BTreeSet::from([host.clone()]))
        };
        let held = both().unwrap();
        assert!(held.contains(&host) && held.contains(&cross));
        assert!(theirs.try_lock().is_err());
        drop(held);
        theirs.try_lock().unwrap();
        assert!(both().is_err());
        theirs.unlock().unwrap();
        drop(both().unwrap());
        fs::remove_file(target.join(&host).join(".cargo-lock")).unwrap();
        assert!(both().is_err());
    }

    #[test]
    fn a_nested_profile_that_was_put_back_gets_the_lock_cargo_makes() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target");
        let foreign = temp.path().join("foreign");
        let marker = |profile: &str, name: &str| {
            PathBuf::from(format!(
                "{profile}/.fingerprint/{name}-0123456789abcdef/dep-bin-{name}"
            ))
        };
        let nested = marker("tools/inner/release", "inner");
        let cross = marker("tools/inner/triple/release", "inner");
        let outer = marker("debug", "app");
        let left_out = marker("tools/other/release", "other");
        let linked = marker("tools/linked/release", "linked");
        for dir in ["tools/inner/release", "tools/inner/triple/release", "debug"] {
            fs::create_dir_all(target.join(dir)).unwrap();
        }
        fs::create_dir_all(foreign.join("release")).unwrap();
        symlink(&foreign, target.join("tools/linked")).unwrap();
        let make = || {
            let paths = [&nested, &cross, &outer, &left_out, &linked];
            make_nested_locks(&target, paths.into_iter().map(|path| path.as_path()));
        };
        make();
        let lock = target.join("tools/inner/release/.cargo-lock");
        assert_eq!(fs::read(&lock).unwrap(), b"");
        assert!(
            target
                .join("tools/inner/triple/release/.cargo-lock")
                .is_file()
        );
        // Cargo's own profiles have a lock of Jato's taking, nothing is made
        // where nothing was put back, and a link leads nowhere.
        assert!(!target.join("debug/.cargo-lock").exists());
        assert!(!target.join("tools/other").exists());
        assert!(!foreign.join("release/.cargo-lock").exists());
        let profiles = BTreeSet::from([
            PathBuf::from("tools/inner/release"),
            PathBuf::from("tools/inner/triple/release"),
        ]);
        drop(NestedProfiles::lock(&target, profiles).unwrap());
        // A lock that is there is left as it is.
        fs::write(&lock, "theirs").unwrap();
        make();
        assert_eq!(fs::read(&lock).unwrap(), b"theirs");
    }
}
