//! Keep equivalent launch spellings for tools that read PATH directly.
//! Otherwise verify observed lookups, including programs that were absent.
//! The hint contains directory numbers, never a path to add to a launch.
use crate::manifest::Env;
use crate::observe::Stamp;
use crate::scan::Digest;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;
use std::sync::OnceLock;

// The original inherited search path and, where available, its equivalent
// spelling chosen for the build. Never treat a PATH supplied by a script
// as the launcher's merely because it is absolute.
static INHERITED: OnceLock<Vec<OsString>> = OnceLock::new();

pub(super) fn remember(raw: &OsStr, chosen: Option<&OsStr>) {
    let _ = INHERITED.set(
        std::iter::once(raw)
            .chain(chosen)
            .map(OsStr::to_owned)
            .collect(),
    );
}

fn without_tools(env: &Env) -> Option<&OsStr> {
    let path = env.get(OsStr::new("PATH"))?;
    if let Some(dir) = env.get(OsStr::new(crate::tools::DIRECTORY))
        && let Some(rest) = path.as_bytes().strip_prefix(dir.as_bytes())
        && let Some(rest) = rest.strip_prefix(b":")
    {
        return Some(OsStr::from_bytes(rest));
    }
    Some(path)
}

// Cargo or rustup can put the user's Cargo bin directory first.
fn inherited_suffix<'a>(env: &Env, path: &'a OsStr) -> Option<&'a OsStr> {
    let home = env.get(OsStr::new("CARGO_HOME"))?;
    let rest = path
        .as_bytes()
        .strip_prefix(Path::new(home).join("bin").as_os_str().as_bytes())?;
    Some(OsStr::from_bytes(rest.strip_prefix(b":")?))
}

pub(super) fn inherited(env: &Env) -> bool {
    let Some(paths) = INHERITED.get() else {
        return false;
    };
    let Some(path) = without_tools(env) else {
        return false;
    };
    let known = |name: &OsStr| paths.iter().any(|raw| name == raw);
    known(path) || inherited_suffix(env, path).is_some_and(known)
}

// Pass only hashes to the test runner and live script supervisor. A
// project can even set PATH through cargo:rustc-env. Such a replacement
// has to remain in the key for the process that receives it.
pub(super) fn send(w: &mut crate::wire::Writer) {
    let paths = INHERITED.get().map_or(&[][..], Vec::as_slice);
    w.number(paths.len() as u64);
    for path in paths {
        w.0.extend_from_slice(blake3::hash(path.as_bytes()).as_bytes());
    }
}

pub(super) fn receive(r: &mut crate::wire::Reader<'_>, env: &Env) -> anyhow::Result<()> {
    let path = without_tools(env);
    for _ in 0..r.count()? {
        let digest = r.digest()?;
        let matches = |value: &OsStr| *blake3::hash(value.as_bytes()).as_bytes() == digest;
        if let Some(path) = path
            && (matches(path) || inherited_suffix(env, path).is_some_and(matches))
        {
            remember(path, None);
        }
    }
    Ok(())
}

const LIMIT: usize = 256;
const MAX_BYTES: usize = 32 << 10;
const MAX_MOVED: usize = 8;
const MAX_NAMES: usize = 2048;

pub(super) struct Layout<'a> {
    dirs: Vec<&'a [u8]>,
    pub order: Vec<u8>,
}

impl<'a> Layout<'a> {
    pub fn parse(raw: &'a OsStr) -> Option<Self> {
        if raw.len() > MAX_BYTES {
            return None;
        }
        let entries = raw.as_bytes().split(|&b| b == b':');
        let mut dirs = Vec::new();
        for dir in entries.clone() {
            // Empty components are the working directory, which changes
            // between compilers, scripts and the tools they start.
            if !dir.starts_with(b"/") || dirs.len() == LIMIT {
                return None;
            }
            dirs.push(dir);
        }
        dirs.sort_unstable();
        dirs.dedup();
        let order = entries
            .map(|d| dirs.binary_search(&d).unwrap() as u8)
            .collect();
        Some(Self { dirs, order })
    }

    pub fn key(&self) -> Digest {
        let mut hash = blake3::Hasher::new_derive_key("jato dev inherited PATH layout v1");
        for dir in &self.dirs {
            crate::command::field(&mut hash, dir);
        }
        *hash.finalize().as_bytes()
    }

    pub fn restore(&self, prior: &[u8]) -> Option<OsString> {
        if prior.len() > LIMIT || prior == self.order {
            return None;
        }
        let mut result = Vec::new();
        let mut ranks = vec![usize::MAX; self.dirs.len()];
        for (at, &i) in prior.iter().enumerate() {
            let dir = *self.dirs.get(i as usize)?;
            ranks[i as usize] = ranks[i as usize].min(at);
            if at != 0 {
                result.push(b':');
            }
            if result.len() + dir.len() > MAX_BYTES {
                return None;
            }
            result.extend_from_slice(dir);
        }
        if ranks.contains(&usize::MAX) {
            return None;
        }
        // Only the first occurrence of each directory affects lookup.
        // For every pair that crossed, require disjoint names, including
        // non-executables, subdirectories, and dangling links.
        let mut names = Names::default();
        let mut seen = Vec::new();
        for &i in &self.order {
            let i = i as usize;
            if seen.contains(&i) {
                continue;
            }
            for &j in &seen {
                if ranks[j] > ranks[i] {
                    names.disjoint(self.dirs[i], self.dirs[j])?;
                }
            }
            seen.push(i);
        }
        names.unchanged().then(|| OsString::from_vec(result))
    }
}

#[derive(Default)]
struct Names<'a> {
    read: BTreeMap<&'a Path, (Stamp, BTreeSet<OsString>)>,
    count: usize,
}

impl<'a> Names<'a> {
    fn disjoint(&mut self, a: &'a [u8], b: &'a [u8]) -> Option<()> {
        let [a, b] = [a, b].map(|d| Path::new(OsStr::from_bytes(d)));
        for path in [a, b] {
            if self.read.contains_key(path) {
                continue;
            }
            if self.read.len() == MAX_MOVED {
                return None;
            }
            let meta = fs::symlink_metadata(path).ok()?;
            if !meta.is_dir() {
                return None;
            }
            rustix::fs::access(path, rustix::fs::Access::EXEC_OK).ok()?;
            let mut entries = BTreeSet::new();
            for entry in fs::read_dir(path).ok()? {
                self.count += 1;
                if self.count > MAX_NAMES {
                    return None;
                }
                entries.insert(entry.ok()?.file_name());
            }
            self.read.insert(path, (Stamp::of(&meta), entries));
        }
        self.read[a].1.is_disjoint(&self.read[b].1).then_some(())
    }

    fn unchanged(&self) -> bool {
        self.read.iter().all(|(dir, (stamp, _))| {
            fs::symlink_metadata(dir).is_ok_and(|m| Stamp::of(&m) == *stamp)
        })
    }
}

pub(super) fn for_child(raw: &OsStr, chosen: &OsStr, env: &Env, script: bool) -> Option<OsString> {
    if crate::command::declares_env_name(env, b"PATH") {
        return None;
    }
    let path = env.get(OsStr::new("PATH"))?.as_bytes();
    let mut prefix = path.strip_suffix(raw.as_bytes())?;
    let prefix_len = prefix.len();
    if script && let Some(dir) = env.get(OsStr::new(crate::tools::DIRECTORY)) {
        prefix = prefix.strip_prefix(dir.as_bytes())?.strip_prefix(b":")?;
    }
    if !prefix.is_empty() {
        let home = env.get(OsStr::new("CARGO_HOME"))?;
        if prefix.strip_suffix(b":")? != Path::new(home).join("bin").as_os_str().as_bytes() {
            return None;
        }
    }
    let mut effective = OsString::from_vec(path[..prefix_len].to_vec());
    effective.push(chosen);
    Some(effective)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicates_keep_the_first_lookup_and_never_add_a_directory() {
        let raw = OsStr::from_bytes(b"/one:/two:/one:/three\xff");
        let layout = Layout::parse(raw).unwrap();
        let simpler = Layout::parse(OsStr::from_bytes(b"/one:/two:/three\xff")).unwrap();
        assert_eq!(simpler.key(), layout.key());
        assert_eq!(simpler.restore(&layout.order).unwrap(), raw);
        assert!(simpler.restore(&[]).is_none());
        assert!(simpler.restore(&[0, 0, 1]).is_none());
        assert!(simpler.restore(&[0, 1, 2, 3]).is_none());
        assert!(simpler.restore(&[0; LIMIT + 1]).is_none());
        for path in ["/one::/two", "./bin:/one", ":/two", "/one:", ""] {
            assert!(Layout::parse(OsStr::new(path)).is_none());
        }
    }

    #[test]
    fn only_crossed_directories_with_disjoint_names_may_move() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        let c = tmp.path().join("c");
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        fs::write(a.join("choice"), "").unwrap();
        let raw = std::env::join_paths([&a, &b, &c]).unwrap();
        let layout = Layout::parse(&raw).unwrap();
        assert!(layout.restore(&[1, 0, 2]).is_some());
        assert!(layout.restore(&[2, 1, 0]).is_none());
        std::os::unix::fs::symlink("missing", b.join("choice")).unwrap();
        assert!(layout.restore(&[1, 0, 2]).is_none());
        assert!(layout.restore(&[0, 1, 0, 2]).is_some());
    }
}
