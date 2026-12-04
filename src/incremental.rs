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
use std::path::{Component, Path};

pub const VARIANTS: usize = 3;
pub const PRODUCER: &str = "ranked saved state";
const MAX_INPUTS: usize = 4096;
const MAX_PROBES: usize = 128;
const HASH_BYTES: u64 = 16 << 20;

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
        && matches!(input.state, State::File(_))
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
fn rank(entries: &mut [(Candidate, Manifest)], roots: &Roots, store: &Store) {
    if entries.len() < 2 || entries.len() > VARIANTS {
        return;
    }
    let mut paths = BTreeMap::new();
    for (index, (_, m)) in entries.iter().enumerate() {
        for input in m.inputs.iter().take(MAX_INPUTS) {
            if observed_file(input)
                && let State::File(digest) = input.state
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
            let Some(left) = budget.checked_sub(meta.len()) else {
                continue;
            };
            budget = left;
            let Ok((digest, _, _)) =
                crate::cas::digest_for_check(&path, stamp, root == TARGET, roots, stamps, None)
            else {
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
    // Stable sort keeps the newer candidate first when scores tie.
    let by_key: BTreeMap<_, _> = entries
        .iter()
        .zip(scores)
        .map(|((c, _), score)| (c.key, score))
        .collect();
    entries.sort_by_key(|(c, _)| Reverse(by_key[&c.key]));
}

pub fn candidates(
    store: &Store,
    base: &Digest,
    roots: &Roots,
    local: Option<&Path>,
) -> Vec<(Candidate, Manifest)> {
    if std::env::var_os("JATO_SAVED_STATE").is_some_and(|v| v == "0") {
        return Vec::new();
    }
    let mut ranked = Vec::new();
    if crate::accelerated() {
        ranked = load(store, &recipe(base));
        // A populated target already has rustc's preferred session. Avoid
        // hashing branch differences when the compiler will use it anyway.
        let own = local.filter(|dir| dir.is_dir()).and_then(|dir| {
            ranked.iter().position(|(_, m)| {
                let Some(first) = m.saved.first() else {
                    return false;
                };
                let Some(path) = roots.join(first.root, &first.path) else {
                    return false;
                };
                path.parent().and_then(Path::parent).is_some_and(|krate| {
                    krate.parent() == Some(dir) && crate::command::finished_session(krate).is_some()
                })
            })
        });
        if let Some(index) = own {
            ranked.swap(0, index)
        } else {
            rank(&mut ranked, roots, store)
        }
    }
    ranked.extend(load(store, base));
    ranked
}
