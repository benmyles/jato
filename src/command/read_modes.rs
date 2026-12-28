//! A dev compiler that ran alone can consume the same source bytes
//! across checkout masks. Only reconsider a verified record after an
//! actual permission mismatch. Scripts and whole builds stay exact.
use super::{Encoding, Job, Manifest, Scope, State, Store, roots};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

fn compiler_alone(job: &Job, record: &Manifest) -> bool {
    let program = Path::new(&job.request.program);
    if job.scope != Scope::Unit
        || job.tool
        || !job.selected_by_caller
        || !job.facts.compiles()
        || (job.facts.links && !job.facts.metadata_only())
        || !job.facts.dep_info
        || !program.ends_with("rustc")
        || !job.starts_the_compiler()
        || job.request.args.iter().any(|a| {
            a.as_bytes().starts_with(b"@")
                || memchr::memmem::find(a.as_bytes(), b"codegen-backend").is_some()
        })
        || ["LD_PRELOAD", "LD_AUDIT", "RUSTC_CODEGEN_BACKEND"]
            .iter()
            .any(|s| job.request.env.contains_key(OsStr::new(s)))
        || !program.is_absolute()
    {
        return false;
    }
    let Some(toolchain) = program.parent().and_then(Path::parent) else {
        return false;
    };
    let runtime = toolchain.join("lib");
    let mut rustc = false;
    // The dynamic loader is also recorded as a program. Anything else
    // that ran, or a library loaded from the build (including a macro
    // reached through a re-export), could have read st_mode itself.
    for input in &record.inputs {
        let path = &input.path;
        let name = path.file_name().unwrap_or_default().as_bytes();
        let executed = matches!(input.state, State::Program(..));
        if executed && input.root == roots::ABSOLUTE && path == program {
            rustc = true;
            continue;
        }
        let library = matches!(input.state, State::File(..) | State::Update(..))
            && (super::shared_library(path) || memchr::memmem::find(name, b".so.").is_some())
            && path != Path::new("/etc/ld.so.cache");
        if !executed && !library {
            continue;
        }
        if input.root != roots::ABSOLUTE || job.facts.externs.contains(path) {
            return false;
        }
        let Ok(real) = fs::canonicalize(path) else {
            return false;
        };
        let system = ["/usr/lib", "/usr/lib64", "/lib", "/lib64"]
            .iter()
            .any(|d| real.starts_with(d));
        if executed {
            if !system || !(name.starts_with(b"ld-linux") || name == b"ld.so") {
                return false;
            }
        } else if !(system && !super::shared_library(path)
            || real.parent() == Some(&runtime)
                && (name.starts_with(b"librustc_driver-") || name.starts_with(b"libLLVM")))
        {
            return false;
        }
    }
    rustc
}

// Only a veto on files the observer actually saw rustc open. Never use
// dep-info to discover inputs or to skip checking any observation.
fn listed(job: &Job, record: &Manifest, store: &Store) -> Option<HashSet<PathBuf>> {
    let output = crate::marker::dep_info(record)?;
    if output.encoding == Encoding::CargoDep {
        return None;
    }
    store
        .recorded_file(output, 4 << 20, |data| {
            let mut names = HashSet::new();
            let mut remaining = 4usize << 20;
            // Rustc repeats each source as an empty Make rule. Bound
            // expansion of marked paths and of the working directory.
            for line in data.split(|b| *b == b'\n') {
                let Some(name) = line.strip_suffix(b":") else {
                    continue;
                };
                if name.len() > 8192 || memchr::memchr_iter(0, name).take(3).count() > 2 {
                    continue;
                }
                let expanded;
                let name = if output.encoding == Encoding::Text {
                    expanded = job.roots.unmark(name)?;
                    expanded.as_ref()
                } else {
                    name
                };
                if name.is_empty()
                    || name.contains(&0)
                    || name.contains(&b':')
                    || name.starts_with(b"#")
                {
                    continue;
                }
                if names.len() >= 16384 {
                    return None;
                }
                let raw = std::str::from_utf8(name).ok()?.replace(r"\ ", " ");
                if raw.contains('\\') {
                    continue;
                }
                let path = job.request.cwd.join(raw);
                remaining = remaining.checked_sub(path.as_os_str().len())?;
                names.insert(path);
            }
            Some(names)
        })
        .ok()
        .flatten()
        .flatten()
}

fn changed_mode(path: &Path, work: &Path, before: u16) -> Option<u16> {
    let meta = fs::symlink_metadata(path).ok()?;
    let now = crate::observe::file_mode(&meta);
    if now == before
        || (before ^ now) & !0o044 != 0
        || !matches!(before & !0o044, 0o600 | 0o400)
        || !meta.is_file()
        || meta.nlink() != 1
        || meta.uid() != unsafe { libc::geteuid() }
    {
        return None;
    }
    let resolved = fs::canonicalize(path).ok()?;
    if !resolved.starts_with(work) || resolved != roots::lexical(path) {
        return None;
    }
    // Require actual read access now, even if the content digest can
    // be answered by a stamp. Never open a replacement link or block on a pipe.
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let opened = file.metadata().ok()?;
    (super::Stamp::of(&opened) == super::Stamp::of(&meta)).then_some(now)
}

pub(super) fn restate(job: &Job, record: &mut Manifest, store: &Store) -> bool {
    if record.verified_key.is_none() || !compiler_alone(job, record) {
        return false;
    }
    let Some(work) = job.roots.path(roots::WORK) else {
        return false;
    };
    let Some(listed) = listed(job, record, store) else {
        return false;
    };
    let mut changed = false;
    for input in &mut record.inputs {
        if let State::File(_, mode, 1) = &mut input.state
            && input.link.is_none()
            && matches!(input.root, roots::WORK | roots::ORIGINAL)
            && let Some(path) = job.roots.join(input.root, &input.path)
            && path.starts_with(work)
            && Some(&path) != job.facts.source.as_ref()
            && listed.contains(&path)
            && let Some(now) = changed_mode(&path, work, *mode)
        {
            *mode = now;
            changed = true;
        }
    }
    if changed {
        record.verified_key = None;
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn only_read_bits_for_other_users_can_move_on_a_private_regular_file() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        fs::create_dir(&root).unwrap();
        let data = root.join("data");
        fs::write(&data, "hello").unwrap();
        fs::set_permissions(&data, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(changed_mode(&data, &root, 0o600), Some(0o644));
        for before in [0o444, 0o664, 0o755, 0o4644, 0o044] {
            assert!(changed_mode(&data, &root, before).is_none());
        }
        let alias = root.join("alias");
        symlink(&data, &alias).unwrap();
        assert!(changed_mode(&alias, &root, 0o600).is_none());
        fs::hard_link(&data, root.join("another")).unwrap();
        assert!(changed_mode(&data, &root, 0o600).is_none());
        let outside = temp.path().join("outside");
        fs::write(&outside, "hello").unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(changed_mode(&root.join("../outside"), &root, 0o600).is_none());
    }
}
