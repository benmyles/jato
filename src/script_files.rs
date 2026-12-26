//! Files a whole build can keep where Cargo already accepted them.
//! These observations are stored beside the build and verified against
//! its exact outputs, removals and diagnostics.

use crate::cas::Store;
use crate::command::{EXEC_APPLIED_EPOCH, EXEC_ENV_EPOCH, EXEC_LEFT_EPOCH, LeftFile, field};
use crate::manifest::Manifest;
use crate::scan::Digest;
use serde::{Deserialize, Serialize};
use std::os::unix::ffi::OsStrExt;

/// Rows under this prefix in `check_plans` expire with their build.
pub(crate) const SCOPE_SCRIPT_FILES: u8 = 2;
const MAX_RECORD: usize = 16 << 20;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScriptFiles {
    #[serde(skip_serializing_if = "Option::is_none")]
    applied_paths: Option<Digest>,
    /// Replaced files by position among the build's recorded inputs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    left: Vec<LeftFile>,
}

impl ScriptFiles {
    fn magic(&self) -> Option<&'static [u8; 4]> {
        if self.left.is_empty() {
            self.applied_paths.as_ref().map(|_| EXEC_APPLIED_EPOCH)
        } else {
            Some(EXEC_LEFT_EPOCH)
        }
    }
}

/// Keep the index derivation stable so evicting a build can always
/// remove its row. The build key includes the observation generation.
pub(crate) fn record_key(build: &Digest) -> [u8; 33] {
    let mut key = [0u8; 33];
    key[0] = SCOPE_SCRIPT_FILES;
    key[1..].copy_from_slice(&blake3::derive_key("jato ready exec v10", build));
    key
}

/// Republishing the same recipe and inputs may replace the outputs.
fn stamp(build: &Digest, manifest: &Manifest, encoded: &[u8]) -> Digest {
    let mut h = blake3::Hasher::new_keyed(build);
    h.update(EXEC_ENV_EPOCH.as_bytes());
    h.update(&manifest.detail);
    field(&mut h, encoded);
    h.update(&(manifest.removed.len() as u64).to_le_bytes());
    for (root, rel) in &manifest.removed {
        h.update(&[*root]);
        field(&mut h, rel.as_os_str().as_bytes());
    }
    for out in &manifest.outputs {
        h.update(&[out.root, out.encoding as u8]);
        h.update(&out.size.to_le_bytes());
        field(&mut h, out.path.as_os_str().as_bytes());
        h.update(&out.digest);
        h.update(&out.mode.to_le_bytes());
    }
    *h.finalize().as_bytes()
}

pub(crate) fn seal(build: &Digest, manifest: &Manifest, encoded: &[u8]) -> Vec<u8> {
    [encoded, &stamp(build, manifest, encoded)].concat()
}

pub(crate) fn prepare(applied_paths: Option<Digest>, left: Vec<LeftFile>) -> Option<Vec<u8>> {
    let files = ScriptFiles {
        applied_paths,
        left,
    };
    let magic = files.magic()?;
    let raw = serde_json::to_vec(&files).ok()?;
    if raw.len() > MAX_RECORD {
        return None;
    }
    let compressed = zstd::bulk::compress(&raw, 1).ok()?;
    Some([magic.as_slice(), &compressed].concat())
}

fn open(manifest: &Manifest, data: &[u8]) -> Option<ScriptFiles> {
    let (encoded, stored) = data.split_last_chunk::<32>()?;
    if stamp(&manifest.verified_key?, manifest, encoded) != *stored {
        return None;
    }
    let (magic, compressed) = encoded.split_first_chunk::<4>()?;
    if !matches!(magic, EXEC_APPLIED_EPOCH | EXEC_LEFT_EPOCH) {
        return None;
    }
    let raw = crate::wire::decompress_record(compressed, MAX_RECORD).ok()?;
    let files: ScriptFiles = serde_json::from_slice(&raw).ok()?;
    (files.magic()? == magic).then_some(files)
}

pub(crate) fn applied_paths(store: &Store, manifest: &Manifest) -> Option<Digest> {
    let raw = store.get_check_plan(&record_key(&manifest.verified_key?))?;
    open(manifest, &raw)?.applied_paths
}

pub(crate) fn left(store: &Store, manifest: &Manifest) -> Vec<LeftFile> {
    manifest
        .verified_key
        .and_then(|key| store.get_check_plan(&record_key(&key)))
        .filter(|raw| raw.starts_with(EXEC_LEFT_EPOCH))
        .and_then(|raw| open(manifest, &raw))
        .map(|stored| stored.left)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::roots;

    #[test]
    fn obsolete_rows_are_found_for_eviction_only() {
        let build = [3; 32];
        let manifest = Manifest {
            verified_key: Some(build),
            ..Default::default()
        };
        assert_eq!(
            record_key(&build)[1..],
            blake3::derive_key("jato ready exec v10", &build)
        );
        let mut encoded = prepare(Some([7; 32]), vec![]).unwrap();
        for old in [b"JEX2", b"JEX3", EXEC_LEFT_EPOCH] {
            encoded[..4].copy_from_slice(old);
            assert!(open(&manifest, &seal(&build, &manifest, &encoded)).is_none());
        }
    }

    #[test]
    fn script_files_require_the_verified_build_and_the_original_record() {
        let mut manifest = Manifest::default();
        let key = [1; 32];
        let encoded = prepare(Some([7; 32]), vec![]).unwrap();
        let mut sealed = seal(&key, &manifest, &encoded);
        assert!(open(&manifest, &sealed).is_none());
        manifest.verified_key = Some(key);
        assert!(open(&manifest, &sealed).is_some());
        manifest.verified_key = Some([2; 32]);
        assert!(open(&manifest, &sealed).is_none());
        manifest.verified_key = Some(key);
        manifest.detail[0] ^= 1;
        assert!(open(&manifest, &sealed).is_none());
        manifest.detail[0] ^= 1;
        sealed[5] ^= 1;
        assert!(open(&manifest, &sealed).is_none());
        assert!(open(&manifest, &sealed[..15]).is_none());
    }

    #[test]
    fn a_script_path_witness_requires_the_same_data_files_and_removals() {
        let key = [1; 32];
        let mut manifest = Manifest {
            verified_key: Some(key),
            outputs: vec![crate::manifest::Output {
                root: roots::TARGET,
                path: "generated/item".into(),
                digest: [3; 32],
                size: 4,
                mode: 0o644,
                encoding: crate::manifest::Encoding::Raw,
            }],
            ..Default::default()
        };
        assert!(prepare(None, Vec::new()).is_none());
        let paths = Some([5; 32]);
        let encoded = prepare(paths, Vec::new()).unwrap();
        assert!(encoded.starts_with(EXEC_APPLIED_EPOCH));
        let sealed = seal(&key, &manifest, &encoded);
        let record = open(&manifest, &sealed).unwrap();
        assert_eq!(record.applied_paths, paths);
        assert!(record.left.is_empty());
        manifest.detail[0] ^= 1;
        assert!(open(&manifest, &sealed).is_none());
        manifest.detail[0] ^= 1;
        manifest.outputs[0].digest[0] ^= 1;
        assert!(open(&manifest, &sealed).is_none());
        manifest.outputs[0].digest[0] ^= 1;
        manifest
            .removed
            .push((roots::TARGET, "generated/old".into()));
        assert!(open(&manifest, &sealed).is_none());
    }

    #[test]
    fn script_files_identify_the_files_each_script_replaced() {
        let key = [1; 32];
        let replaced = |name: &str, state| crate::manifest::Input {
            root: roots::TARGET,
            path: format!("carried/{name}").into(),
            link: None,
            state,
        };
        let mut manifest = Manifest {
            verified_key: Some(key),
            inputs: vec![
                replaced(".rustc_info.json", crate::manifest::State::Replaced),
                replaced("stamp", crate::manifest::State::Absent),
            ],
            ..Default::default()
        };
        let left = vec![LeftFile {
            at: 0,
            digest: [6; 32],
            size: 42,
            mode: 0o644,
            nested_cargo: true,
        }];
        // It is a form of its own only where there is something to say.
        let plain = prepare(Some([5; 32]), Vec::new()).unwrap();
        assert!(plain.starts_with(EXEC_APPLIED_EPOCH));
        let encoded = prepare(Some([5; 32]), left.clone()).unwrap();
        assert!(encoded.starts_with(EXEC_LEFT_EPOCH));
        let sealed = seal(&key, &manifest, &encoded);
        let record = open(&manifest, &sealed).unwrap();
        assert_eq!(record.left, left);
        assert_eq!(record.applied_paths, Some([5; 32]));
        // A replaced file can be recorded even without an applied path.
        let alone = prepare(None, left.clone()).unwrap();
        let record = open(&manifest, &seal(&key, &manifest, &alone)).unwrap();
        assert_eq!((record.left, record.applied_paths), (left, None));
        // It belongs to this build and to no other.
        let other = Manifest {
            verified_key: Some([2; 32]),
            ..manifest.clone()
        };
        assert!(open(&other, &sealed).is_none());
        manifest.detail[0] ^= 1;
        assert!(open(&manifest, &sealed).is_none());
    }
}
