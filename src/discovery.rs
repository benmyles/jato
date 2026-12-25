//! Inputs Cargo consulted when discovering the members and targets of a workspace.
//! A new wildcard match can invalidate a command even if the selected
//! package and all its dependencies are unchanged.

use crate::cas::Store;
use crate::diag::{
    GuardCheck, GuardFile, digest_stamped_file, program_stamp, resolve_program_path,
};
use crate::observe::{self, Kind, Report};
use crate::roots::{Root, Roots};
use crate::scan::Digest;
use serde::{Deserialize, Serialize};
use std::env;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ExternalManifest {
    path: PathBuf,
    resolved: PathBuf,
    digest: Digest,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WorkspaceDiscovery {
    /// Cargo can read a sibling package even for metadata --no-deps.
    /// The observed absolute search belongs to this checkout only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    external: Option<(PathBuf, Vec<ExternalManifest>)>,
    pub(crate) identity: Digest,
    guards: Vec<GuardFile>,
    probes: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub(crate) declarations: std::collections::BTreeMap<PathBuf, crate::diag::Declarations>,
}

impl WorkspaceDiscovery {
    pub(crate) fn identity(
        work: &Path,
        cwd: &Path,
        toolchain: Option<&str>,
        config: &crate::overlay::CargoConfig,
    ) -> Option<Digest> {
        let mut hash = blake3::Hasher::new_derive_key(crate::command::DISCOVERY_EPOCH);
        let (program, _) = crate::cargo_program().ok()?;
        let search = ["PATH", crate::tools::DIRECTORY]
            .into_iter()
            .filter_map(|key| env::var_os(key).map(|value| (OsString::from(key), value)))
            .collect();
        let exe = resolve_program_path(&program, cwd, &search);
        crate::command::field(
            &mut hash,
            cwd.strip_prefix(work).ok()?.as_os_str().as_bytes(),
        );
        crate::command::field(&mut hash, exe.as_os_str().as_bytes());
        for part in program_stamp(&exe)? {
            hash.update(&part.to_le_bytes());
        }
        crate::command::field(&mut hash, toolchain.unwrap_or("").as_bytes());
        hash.update(&config.digest);
        // Cargo starts nothing but a toolchain's programs for this.
        let search = env::var_os("PATH");
        let mut by_finds = hash.clone();
        by_finds.update(b"by finds");
        if crate::command::hash_cargo_build_env_by_finds(&mut by_finds, search.as_deref()).is_some()
        {
            hash = by_finds;
        } else {
            crate::command::hash_cargo_build_env(&mut hash);
        }
        Some(*hash.finalize().as_bytes())
    }

    pub(crate) fn config(work: &Path, store: &Store) -> observe::Config {
        observe::Config {
            roots: Roots {
                work: Root::new(work),
                target: None,
            },
            test_event_limit: Some(250_000),
            fast: observe::fast_library(&store.dir),
            ..Default::default()
        }
    }

    pub(crate) fn from_report(
        work: &Path,
        store: &Store,
        identity: Digest,
        report: Report,
    ) -> Option<Self> {
        if report.network
            || report.incomplete.is_some()
            || report.survivors
            || !report.sockets.is_empty()
        {
            return None;
        }
        let mut snapshot = Self {
            identity,
            ..Self::default()
        };
        let mut root_manifest = false;
        // Cap optional parsing by observed input bytes. Larger inventories
        // can read any missing declarations when a plan actually needs them.
        let mut remaining = 4 << 20;
        for (path, access) in report.paths {
            let relative = path.strip_prefix(work);
            if path.file_name() == Some(OsStr::new("Cargo.toml"))
                && access.read
                && relative
                    .as_ref()
                    .ok()
                    .is_none_or(|p| p.components().any(|c| c == std::path::Component::ParentDir))
            {
                if !path.is_absolute()
                    || access.written
                    || access.appeared
                    || access.removed
                    || access.kind != Kind::File
                    || access.link.is_some()
                {
                    return None;
                }
                let (_, files) = snapshot
                    .external
                    .get_or_insert_with(|| (work.to_owned(), Vec::new()));
                if files.len() >= 4096 {
                    return None;
                }
                files.push(ExternalManifest {
                    resolved: path.canonicalize().ok()?,
                    digest: digest_stamped_file(&path, access.stamp?, store.stamps())?,
                    path,
                });
                continue;
            }
            let Ok(relative) = relative else { continue };
            if (relative.as_os_str().is_empty() && access.listing.is_none())
                || relative.starts_with(".git")
            {
                continue;
            }
            if access.written
                || access.appeared
                || access.removed
                || snapshot.guards.len() + snapshot.probes.len() >= 32768
            {
                return None;
            }
            if access.kind == Kind::File
                && let Some(link) = &access.link
            {
                snapshot.guards.push(GuardFile {
                    rel_path: relative.to_owned(),
                    check: GuardCheck::Link,
                    digest: Some(*blake3::hash(link.as_os_str().as_bytes()).as_bytes()),
                });
            }
            let (check, digest) = match access.kind {
                Kind::File if access.read => {
                    root_manifest |= relative == Path::new("Cargo.toml");
                    (
                        GuardCheck::Contents,
                        Some(digest_stamped_file(&path, access.stamp?, store.stamps())?),
                    )
                }
                Kind::File => {
                    snapshot.probes.push(relative.to_owned());
                    continue;
                }
                Kind::Dir => {
                    GuardFile::directory(access.listing.map(observe::listing_digest), access.mode)
                }
                Kind::Absent => (GuardCheck::Observed, None),
                Kind::Failed(cause) => GuardFile::lookup_failure(cause),
                Kind::Other => return None,
            };
            if matches!(check, GuardCheck::Contents)
                && relative.file_name() == Some(OsStr::new("Cargo.toml"))
                && let Some(expected) = digest
                && let Some(size) = access.stamp.map(|s| s.size)
                && size <= remaining
                && let Some(parent) = relative.parent()
                && let Some(declared) = crate::diag::Declarations::read(&path, Some(expected))
            {
                remaining -= size;
                snapshot.declarations.insert(parent.to_owned(), declared);
            }
            // Manifest declarations use the raw digest. Other
            // observations include link and referent together.
            let link = if check == GuardCheck::Contents {
                None
            } else {
                access.link.as_ref().map(|p| p.as_os_str().as_bytes())
            };
            snapshot
                .guards
                .push(GuardFile::observation(relative, check, digest, link));
        }
        snapshot.guards.sort_unstable_by(|a, b| {
            (&a.rel_path, a.check as u8).cmp(&(&b.rel_path, b.check as u8))
        });
        snapshot.probes.sort_unstable();
        (root_manifest && snapshot.holds(work, store)).then_some(snapshot)
    }

    /// Use Cargo's actual workspace discovery even for recursive or
    /// character-class member globs. Only a manifest Cargo read counts.
    pub(crate) fn manifests(&self) -> impl Iterator<Item = (&Path, Digest)> {
        self.guards.iter().filter_map(|guard| {
            if matches!(guard.check, GuardCheck::Contents)
                && guard.rel_path.file_name() == Some(OsStr::new("Cargo.toml"))
            {
                return Some((guard.rel_path.as_path(), guard.digest?));
            }
            None
        })
    }

    pub(crate) fn manifest_dirs(&self, work: &Path) -> impl Iterator<Item = PathBuf> {
        self.manifests()
            .filter_map(move |(path, _)| Some(work.join(path.parent()?)))
    }

    pub(crate) fn holds(&self, work: &Path, store: &Store) -> bool {
        let local = |path: &Path| {
            path.components()
                .all(|part| matches!(part, std::path::Component::Normal(_)))
        };
        if self.guards.is_empty()
            || !self.external.as_ref().is_none_or(|(origin, files)| {
                origin == work
                    && files.iter().all(|file| {
                        file.path.is_absolute()
                            && file.path.ends_with("Cargo.toml")
                            && file
                                .path
                                .canonicalize()
                                .is_ok_and(|live| live == file.resolved)
                            && crate::diag::digest_file_fast(&file.path, store.stamps())
                                == Some(file.digest)
                    })
            })
        {
            return false;
        }
        let check = |guards: &[GuardFile]| {
            guards.iter().all(|guard| {
                if !local(&guard.rel_path) {
                    return false;
                }
                let path = work.join(&guard.rel_path);
                // A newly created target or directory already invalidates
                // an absence probe. Never walk or hash its contents here.
                if guard.digest.is_none() {
                    return matches!(path.try_exists(), Ok(false));
                }
                guard.current(&path, store.stamps()).ok() == Some(guard.digest)
            })
        };
        let probes = || {
            self.probes
                .iter()
                .all(|path| local(path) && work.join(path).is_file())
        };
        if self.guards.len() < 512
            || std::thread::available_parallelism().map_or(true, |n| n.get() < 4)
        {
            return check(&self.guards) && probes();
        }
        // Cargo can check a dozen names per package, even when selecting
        // one file. Check both halves of a large inventory concurrently.
        let (head, tail) = self.guards.split_at(self.guards.len() / 2);
        std::thread::scope(|scope| {
            let Ok(task) = std::thread::Builder::new().spawn_scoped(scope, || check(tail)) else {
                return check(&self.guards) && probes();
            };
            let held = check(head) && probes();
            task.join().unwrap_or(false) && held
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_discovery_checks_both_halves_and_every_probe() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let store = Store::open_at(root.join("cache")).unwrap();
        let discovery = WorkspaceDiscovery {
            guards: (0..800)
                .map(|n| GuardFile {
                    rel_path: format!("missing-{n}").into(),
                    check: GuardCheck::Observed,
                    digest: None,
                })
                .collect(),
            probes: vec!["main.rs".into()],
            ..WorkspaceDiscovery::default()
        };
        assert!(!discovery.holds(root, &store));
        std::fs::write(root.join("main.rs"), "fn main() {}").unwrap();
        assert!(discovery.holds(root, &store));
        for n in [0, 399, 400, 799] {
            let path = root.join(format!("missing-{n}"));
            std::fs::write(&path, "new").unwrap();
            assert!(!discovery.holds(root, &store));
            std::fs::remove_file(path).unwrap();
            assert!(discovery.holds(root, &store));
        }
    }
}
