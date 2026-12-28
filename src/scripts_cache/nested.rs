//! A build script can create a temporary Cargo target under OUT_DIR,
//! publish the files it needs elsewhere in OUT_DIR and remove the entire
//! target. Capture the inner scripts' environment declarations before the
//! removal. Never infer a read from compiler flags or a name alone.
use crate::{
    command,
    observe::{self, Access, Kind, Stamp},
};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

const LIMIT: usize = 4096;

#[derive(Debug, Default)]
pub(crate) struct Runs {
    programs: Vec<PathBuf>,
    launchers: HashSet<Stamp>,
    helpers: BTreeMap<PathBuf, Result<(), &'static str>>,
    printed: Vec<(PathBuf, Vec<Vec<u8>>)>,
    bytes: u64,
    failed: Option<(&'static str, PathBuf)>,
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

fn label(dir: &Path, path: &Path) -> String {
    let Some(rel) = dir.parent().and_then(|out| path.strip_prefix(out).ok()) else {
        return "another target directory".into();
    };
    let mut short = String::from("OUT_DIR/");
    let text = rel.to_string_lossy();
    for ch in text.chars() {
        if short.len() >= 200 {
            short.push('…');
            break;
        }
        short.push(if ch.is_control() { '?' } else { ch });
    }
    short
}

impl Runs {
    /// The caller is stopped before exec. A tool made by a script and
    /// executed by a verified inner build script is fully observed here.
    /// It has no Cargo directive file of its own. Record every attempt,
    /// including a later call of the same name from an unknown program.
    pub(crate) fn execute(&mut self, path: &Path, cargo: bool, caller: u32, seen: Option<&Access>) {
        if self.failed.is_some() {
            return;
        }
        if self.programs.len() + self.helpers.len() >= LIMIT {
            self.failed = Some(("nested execution limit reached", path.to_owned()));
            return;
        }
        if cargo {
            if let Some(m) = crate::target_cleanup::link_free_metadata(path)
                && m.is_file()
            {
                self.launchers.insert(Stamp::of(&m));
            }
            self.programs.push(path.to_owned());
            return;
        }
        let check = || {
            let Some(a) = seen else {
                return Err("unobserved origin of nested executable");
            };
            if a.kind != Kind::Absent
                || !a.created
                || !a.written
                || a.removed
                || a.appeared
                || a.origin.is_some()
                || a.link.is_some()
            {
                return Err("nested executable was not freshly created");
            }
            let Some(meta) = crate::target_cleanup::link_free_metadata(path) else {
                return Err("nested executable is missing or reached through a link");
            };
            if !meta.is_file()
                || meta.nlink() != 1
                || meta.mode() & 0o111 == 0
                || meta.mode() & 0o6000 != 0
                || meta.uid() != unsafe { libc::geteuid() }
            {
                return Err("unsafe nested executable type, links or permissions");
            }
            if !fs::metadata(format!("/proc/{caller}/exe"))
                .is_ok_and(|m| self.launchers.contains(&Stamp::of(&m)))
            {
                return Err("nested executable was not launched by a verified build script");
            }
            Ok(())
        };
        let result = check();
        self.helpers
            .entry(path.to_owned())
            .and_modify(|old| {
                if old.is_ok() && result.is_err() {
                    *old = result;
                }
            })
            .or_insert(result);
    }

    pub(crate) fn removing(&mut self, path: &Path, access: &Access) {
        if self.failed.is_some()
            || !access.written
            || !access.nested_cargo
            || !(path.ends_with("run/stdout") || path.ends_with("output"))
            || package(path).is_none()
        {
            return;
        }
        if self.printed.len() >= LIMIT {
            self.failed = Some(("nested directive file limit reached", path.to_owned()));
            return;
        }
        match self.read(path) {
            Ok(names) => self.printed.push((path.to_owned(), names)),
            Err(why) => self.failed = Some((why, path.to_owned())),
        }
    }

    fn read(&mut self, path: &Path) -> Result<Vec<Vec<u8>>, &'static str> {
        use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};
        let unreadable = "could not read nested Cargo directives";
        let file = File::from(
            openat2(
                CWD,
                path,
                OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOATIME | OFlags::CLOEXEC,
                Mode::empty(),
                ResolveFlags::NO_SYMLINKS,
            )
            .map_err(|_| unreadable)?,
        );
        let m = file.metadata().map_err(|_| unreadable)?;
        self.bytes = self.bytes.saturating_add(m.len());
        if !m.is_file() {
            return Err("nested Cargo directives are not a regular file");
        }
        if m.len() > 1 << 20 {
            return Err("nested Cargo directives exceed 1 MiB");
        }
        if self.bytes > 8 << 20 {
            return Err("nested Cargo directives exceed 8 MiB in total");
        }
        let mut text = Vec::new();
        (&file)
            .take(m.len() + 1)
            .read_to_end(&mut text)
            .map_err(|_| unreadable)?;
        if text.len() as u64 != m.len()
            || Stamp::of(&file.metadata().map_err(|_| unreadable)?) != Stamp::of(&m)
        {
            return Err("nested Cargo directives changed while reading");
        }
        Ok(command::script_env_deps(&text))
    }

    pub(super) fn verified(
        &self,
        dir: &Path,
        report: &observe::Report,
    ) -> Result<BTreeSet<Vec<u8>>, String> {
        let error = |why: &str, path: &Path| format!("{why} at {}", label(dir, path));
        if let Some((why, path)) = &self.failed {
            return Err(error(why, path));
        }
        let mut expected = BTreeMap::<_, Vec<&Path>>::new();
        let mut programs = BTreeSet::new();
        // Different build scripts may invoke the same generated driver.
        // Every possible launcher must be in the verified target and
        // have its own matching Cargo directives.
        for exe in &self.programs {
            if !exe.starts_with(dir) {
                return Err(error(
                    "nested Cargo launched a program outside its temporary target",
                    exe,
                ));
            }
            let name = exe.file_name().unwrap_or_default().as_bytes();
            if !name.starts_with(b"build_script_") && !name.starts_with(b"build-script-") {
                return Err(error("nested Cargo launched an unrecognized program", exe));
            }
            let key = package(exe)
                .ok_or_else(|| error("unrecognized nested build script layout", exe))?;
            expected.entry(key).or_default().push(exe);
            programs.insert(exe.as_path());
        }
        let mut names = BTreeSet::new();
        for (path, vars) in self.printed.iter().filter(|(p, _)| p.starts_with(dir)) {
            package(path)
                .and_then(|k| expected.get_mut(k))
                .and_then(Vec::pop)
                .ok_or_else(|| error("no matching script run for nested Cargo directives", path))?;
            names.extend(vars.iter().cloned());
        }
        if let Some(exe) = expected.values().flatten().next() {
            return Err(error("missing nested Cargo directives for script", exe));
        }
        for (path, helper) in self
            .helpers
            .iter()
            .filter(|(path, _)| path.starts_with(dir))
        {
            helper.map_err(|why| error(why, path))?;
        }
        let problem = report
            .paths
            .iter()
            .filter_map(|(path, a)| {
                if !path.starts_with(dir) {
                    return None;
                }
                let why = if crate::mount::has_parent(path) {
                    "parent traversal in nested target"
                } else if a.link.is_some() {
                    "symbolic link in nested target"
                } else if a.executed
                    && !programs.contains(path.as_path())
                    && !self.helpers.contains_key(path)
                {
                    "unaccounted nested executable"
                } else {
                    return None;
                };
                Some((path, why))
            })
            .min();
        if let Some((path, why)) = problem {
            return Err(error(why, path));
        }
        Ok(names)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusals_distinguish_unmatched_runs_and_directives_in_both_cargo_layouts() {
        let root = Path::new("/private/checkout/build/unit/out/work");
        for (program, output) in [
            (
                "release/build/pkg-name-0123456789abcdef/build-script-build",
                "release/build/pkg-name-123456789abcdef0/output",
            ),
            (
                "release/build/pkg-name/0123456789abcdef/out/build_script_build",
                "release/build/pkg-name/123456789abcdef0/run/stdout",
            ),
        ] {
            let mut runs = Runs::default();
            let report = observe::Report::default();
            runs.programs.push(root.join(program));
            let missing = runs.verified(root, &report).unwrap_err();
            assert_eq!(
                missing,
                format!("missing nested Cargo directives for script at OUT_DIR/work/{program}")
            );
            runs.printed
                .push((root.join(output), vec![b"PROJECT_SETTING".to_vec()]));
            assert!(
                runs.verified(root, &report)
                    .unwrap()
                    .contains(b"PROJECT_SETTING".as_slice())
            );
            runs.printed.push((root.join(output), vec![]));
            let extra = runs.verified(root, &report).unwrap_err();
            assert_eq!(
                extra,
                format!(
                    "no matching script run for nested Cargo directives at OUT_DIR/work/{output}"
                )
            );
        }
    }

    #[test]
    fn every_launch_of_a_generated_tool_needs_evidence() {
        let dir = Path::new("/private/root/out/work");
        let tool = dir.join("driver\nnext");
        let mut runs = Runs::default();
        runs.helpers.insert(tool.clone(), Ok(()));
        runs.execute(&tool, false, 0, None);
        let reason = runs.verified(dir, &observe::Report::default()).unwrap_err();
        assert_eq!(
            reason,
            "unobserved origin of nested executable at OUT_DIR/work/driver?next"
        );
    }
}
