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
    if !matches!(parts.next(), Some(Component::Normal(_))) {
        return None;
    }
    for _ in 0..2 {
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
            return path.ancestors().nth(rest.components().count());
        }
    }
    None
}

pub struct Profiles(BTreeSet<PathBuf>);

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

impl Profiles {
    pub fn new<'a>(paths: impl Iterator<Item = &'a Path>) -> Self {
        Self(paths.filter_map(profile).map(Path::to_owned).collect())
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
        for profile in &self.0 {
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
}
