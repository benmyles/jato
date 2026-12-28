//! A build script can create a temporary Cargo target under OUT_DIR,
//! publish the files it needs elsewhere in OUT_DIR and remove the entire
//! target. Capture the inner scripts' environment declarations before the
//! removal. Never infer a read from compiler flags or a name alone.
use crate::{command, observe};
use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

#[derive(Debug, Default)]
pub(crate) struct Runs {
    programs: Vec<PathBuf>,
    printed: Vec<(PathBuf, Vec<Vec<u8>>)>,
    bytes: u64,
    failed: bool,
}

fn package(path: &Path) -> Option<&str> {
    let parent = path.parent()?;
    let dir = if path.ends_with("run/stdout") || parent.ends_with("out") {
        parent.parent()?
    } else {
        parent
    };
    let name = dir.file_name()?.to_str()?;
    let (name, hash) = if dir.parent()?.ends_with("build") {
        name.rsplit_once('-')?
    } else {
        if !dir.parent()?.parent()?.ends_with("build") {
            return None;
        }
        (dir.parent()?.file_name()?.to_str()?, name)
    };
    (hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit())).then_some(name)
}

impl Runs {
    pub(crate) fn execute(&mut self, path: &Path) {
        if self.programs.len() >= 4096 {
            self.failed = true;
            return;
        }
        self.programs.push(path.to_owned());
    }

    pub(crate) fn removing(&mut self, path: &Path, access: &observe::Access) {
        if !access.written
            || !access.nested_cargo
            || !(path.ends_with("run/stdout") || path.ends_with("output"))
            || package(path).is_none()
        {
            return;
        }
        if self.printed.len() >= 4096 || self.failed {
            self.failed = true;
            return;
        }
        let Some(names) = self.read(path) else {
            self.failed = true;
            return;
        };
        self.printed.push((path.to_owned(), names));
    }

    fn read(&mut self, path: &Path) -> Option<Vec<Vec<u8>>> {
        use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};
        let file = File::from(
            openat2(
                CWD,
                path,
                OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOATIME | OFlags::CLOEXEC,
                Mode::empty(),
                ResolveFlags::NO_SYMLINKS,
            )
            .ok()?,
        );
        let m = file.metadata().ok()?;
        self.bytes = self.bytes.saturating_add(m.len());
        if !m.is_file() || m.len() > 1 << 20 || self.bytes > 8 << 20 {
            return None;
        }
        let mut text = Vec::new();
        (&file).take(m.len() + 1).read_to_end(&mut text).ok()?;
        if text.len() as u64 != m.len()
            || observe::Stamp::of(&file.metadata().ok()?) != observe::Stamp::of(&m)
        {
            return None;
        }
        Some(command::script_env_deps(&text))
    }

    pub(super) fn verified(
        &self,
        dir: &Path,
        report: &observe::Report,
    ) -> Option<BTreeSet<Vec<u8>>> {
        if self.failed {
            return None;
        }
        let mut expected = HashMap::<_, usize>::new();
        let mut programs = BTreeSet::new();
        for exe in self.programs.iter().filter(|p| p.starts_with(dir)) {
            let name = exe.file_name()?.as_bytes();
            if !name.starts_with(b"build_script_") && !name.starts_with(b"build-script-") {
                return None;
            }
            *expected.entry(package(exe)?).or_default() += 1;
            programs.insert(exe.as_path());
        }
        let mut names = BTreeSet::new();
        for (path, vars) in self.printed.iter().filter(|(p, _)| p.starts_with(dir)) {
            let count = expected.get_mut(package(path)?)?;
            *count = count.checked_sub(1)?;
            names.extend(vars.iter().cloned());
        }
        if expected.values().any(|&n| n != 0) {
            return None;
        }
        for (path, a) in &report.paths {
            if path.starts_with(dir)
                && (crate::mount::has_parent(path)
                    || a.link.is_some()
                    || a.executed && !programs.contains(path.as_path()))
            {
                return None;
            }
        }
        Some(names)
    }
}
