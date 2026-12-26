//! Check where outputs go and remove only names below the locked target. A path in the observer
//! report is how a process spelled it, including any symlinks and "..".
//! Keep the directory open between checking its name and unlinking a child.
use std::ffi::{CString, OsStr};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path};
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
const DIRECTORY: i32 = libc::O_DIRECTORY | libc::O_PATH;
#[cfg(not(target_os = "linux"))]
const DIRECTORY: i32 = libc::O_DIRECTORY | libc::O_RDONLY;

/// Check every component without asking realpath to readlink each
/// prefix of a long target name. No bytes are read and a special file
/// (in particular a pipe) is never opened for I/O.
pub(crate) fn link_free_metadata(path: &Path) -> Option<std::fs::Metadata> {
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};
        if path.is_absolute()
            && !path.components().any(|c| c == Component::ParentDir)
            && let Ok(fd) = openat2(
                CWD,
                path,
                OFlags::PATH | OFlags::CLOEXEC,
                Mode::empty(),
                ResolveFlags::NO_SYMLINKS,
            )
        {
            return File::from(fd).metadata().ok();
        }
    }
    let meta = path.symlink_metadata().ok()?;
    (path.canonicalize().ok()? == path).then_some(meta)
}

/// A directory below the target can be replaced with a link after the
/// build. Check each existing parent once, from the root down. A missing
/// suffix can be created at restore. The target itself can be a symlink.
pub(crate) fn check_parents<'p>(
    target: Option<&Path>,
    files: impl Iterator<Item = &'p Path>,
) -> Result<(), &'p Path> {
    let mut checked = std::collections::HashSet::new();
    let mut pending = Vec::new();
    for file in files {
        if file.file_name().is_none() {
            return Err(file);
        }
        let Some(target) = target else {
            if file
                .components()
                .any(|part| !matches!(part, Component::Normal(_)))
            {
                return Err(file);
            }
            continue;
        };
        for dir in file.ancestors().skip(1) {
            if dir.as_os_str().is_empty() || !checked.insert(dir) {
                break;
            }
            if !matches!(dir.components().next_back(), Some(Component::Normal(_))) {
                return Err(file);
            }
            pending.push(dir);
        }
        while let Some(dir) = pending.pop() {
            match std::fs::symlink_metadata(target.join(dir)) {
                Ok(meta) if meta.is_dir() => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                _ => return Err(file),
            }
        }
    }
    Ok(())
}

pub(crate) struct Target<'a> {
    root: &'a Path,
    fd: File,
}

/// Measure removals of stale products, including old files unlinked
/// before rename. A replacement may have a different size from the
/// record. Inspect the name without following it, outside the timer.
#[derive(Default)]
pub(crate) struct Unlinks {
    files: usize,
    bytes: u64,
    elapsed: Duration,
    longest: Duration,
}

impl Unlinks {
    pub(crate) const SLOW: Duration = Duration::from_millis(500);

    fn measure(&mut self, path: &Path, remove: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        let bytes = path.symlink_metadata().map_or(0, |m| m.len());
        let start = Instant::now();
        let result = remove();
        let elapsed = start.elapsed();
        self.elapsed += elapsed;
        self.longest = self.longest.max(elapsed);
        if result.is_ok() {
            self.files += 1;
            self.bytes = self.bytes.saturating_add(bytes);
        }
        result
    }

    pub(crate) fn remove_file(&mut self, path: &Path) -> io::Result<()> {
        self.measure(path, || std::fs::remove_file(path))
    }

    pub(crate) fn remove_from(&mut self, target: &Target<'_>, path: &Path) -> io::Result<()> {
        let dir = target.directory(path.parent().ok_or_else(invalid)?)?;
        let name = dir.anchored().join(path.file_name().ok_or_else(invalid)?);
        self.measure(&name, || dir.remove_file(path))
    }

    pub(crate) fn merge(&mut self, other: Self) {
        self.files += other.files;
        self.bytes = self.bytes.saturating_add(other.bytes);
        self.elapsed += other.elapsed;
        self.longest = self.longest.max(other.longest);
    }

    pub(crate) fn report(&self, phase: Duration, line: &mut String) {
        use std::fmt::Write;
        if phase >= Self::SLOW {
            let _ = write!(
                line,
                " unlink_files={} unlink_bytes={} unlink_ms={} max_unlink_ms={}",
                self.files,
                self.bytes,
                self.elapsed.as_millis(),
                self.longest.as_millis()
            );
        }
    }
}

#[test]
fn slow_removals_count_only_files_taken_away_and_sum_the_workers() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let target = Target::open(&root)?;
    let mut removed = Unlinks::default();
    let path = root.join("old");
    std::fs::write(&path, b"first")?;
    removed.remove_from(&target, &path)?;
    assert_eq!(
        removed.remove_from(&target, &path).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    let mut worker = Unlinks::default();
    std::fs::write(&path, b"second")?;
    worker.remove_file(&path)?;
    // Synthetic durations exercise the threshold and the maximum
    // independently of how long any actual operation took.
    removed.elapsed = Duration::from_millis(9);
    removed.longest = Duration::from_millis(7);
    worker.elapsed = Duration::from_millis(8);
    worker.longest = worker.elapsed;
    removed.merge(worker);
    let mut line = String::new();
    removed.report(Duration::from_millis(499), &mut line);
    assert!(line.is_empty());
    removed.report(Duration::from_millis(500), &mut line);
    assert_eq!(
        line,
        " unlink_files=2 unlink_bytes=11 unlink_ms=17 max_unlink_ms=8"
    );
    Ok(())
}

/// A target or cache directory held open for one scan or batch of removals.
pub(crate) struct Directory(File);

#[cfg(target_os = "linux")]
impl std::os::fd::AsFd for Directory {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.0.as_fd()
    }
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "invalid child path for directory cleanup",
    )
}

impl<'a> Target<'a> {
    pub(crate) fn open(root: &'a Path) -> io::Result<Self> {
        // The configured root itself can be a symlink or contain "..".
        let fd = OpenOptions::new()
            .read(true)
            .custom_flags(DIRECTORY)
            .open(root)?;
        Ok(Self { root, fd })
    }

    pub(crate) fn directory(&self, dir: &Path) -> io::Result<Directory> {
        let rel = dir.strip_prefix(self.root).map_err(|_| invalid())?;
        // A generated header can be several directories deep. Keep the same
        // anchored, link-free lookup without opening each component separately.
        // Even an internal ".." was never a valid child in the component walk.
        #[cfg(target_os = "linux")]
        if rel.components().nth(1).is_some() {
            use rustix::fs::{Mode, OFlags, ResolveFlags, openat2};
            if !rel.components().all(|c| matches!(c, Component::Normal(_))) {
                return Err(invalid());
            }
            match openat2(
                &self.fd,
                rel,
                OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
                ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
            ) {
                Ok(fd) => return Ok(Directory(File::from(fd))),
                Err(rustix::io::Errno::NOSYS | rustix::io::Errno::NAMETOOLONG) => (),
                Err(e) => return Err(e.into()),
            }
        }
        let mut child = None;
        for part in rel.components() {
            let Component::Normal(name) = part else {
                return Err(invalid());
            };
            let parent = child.as_ref().unwrap_or(&self.fd);
            child = Some(open_at(parent, name, DIRECTORY)?);
        }
        Ok(Directory(match child {
            Some(fd) => fd,
            None => self.fd.try_clone()?,
        }))
    }

    /// Each new ancestor is entered with all its parents. A sibling
    /// therefore needs only one lookup, with no path allocation.
    pub(crate) fn note_parents(
        &self,
        path: &Path,
        dirs: &mut std::collections::BTreeSet<std::path::PathBuf>,
    ) {
        for dir in path.ancestors().skip(1) {
            if dir == self.root || dirs.contains(dir) {
                break;
            }
            dirs.insert(dir.to_owned());
        }
    }

    pub(crate) fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.directory(path.parent().ok_or_else(invalid)?)?
            .remove_file(path)
    }

    /// Inspect a generated file without following a link below TARGET,
    /// changing its access time or waiting on a pipe in its place.
    #[cfg(target_os = "linux")]
    pub(crate) fn open_predecessor(&self, path: &Path) -> io::Result<File> {
        let dir = self.directory(path.parent().ok_or_else(invalid)?)?;
        open_at(
            &dir.0,
            path.file_name().ok_or_else(invalid)?,
            libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOATIME,
        )
    }

    pub(crate) fn remove_dir(&self, path: &Path) -> io::Result<()> {
        self.directory(path.parent().ok_or_else(invalid)?)?
            .unlink(path, libc::AT_REMOVEDIR)
    }
}

fn open_at(parent: &File, name: &OsStr, flags: i32) -> io::Result<File> {
    if Path::new(name).file_name() != Some(name) {
        return Err(invalid());
    }
    let name = CString::new(name.as_bytes())?;
    // SAFETY: parent stays open and name is a single NUL-terminated component.
    // O_DIRECTORY rejects symlinks even with O_PATH. Neither call creates files.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a fresh, owned file descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

impl Directory {
    /// The configured cache itself can be a symlink. No child can.
    pub(crate) fn in_cache(root: &Path, name: &str) -> io::Result<Self> {
        let name = OsStr::new(name);
        if Path::new(name).file_name() != Some(name) {
            return Err(invalid());
        }
        Self::open(&root.join(name))
    }

    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        OpenOptions::new()
            .read(true)
            .custom_flags(DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
            .map(Self)
    }

    pub(crate) fn still_named(&self, path: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        let Ok(open) = self.0.metadata() else {
            return false;
        };
        std::fs::symlink_metadata(path)
            .is_ok_and(|m| m.is_dir() && open.dev() == m.dev() && open.ino() == m.ino())
    }

    pub(crate) fn child(&self, name: &str) -> io::Result<Self> {
        open_at(&self.0, OsStr::new(name), DIRECTORY).map(Self)
    }

    /// Read an object below one digest shard, using the same rule as
    /// removal. Keep a FIFO or a replaced directory from stalling a build.
    pub(crate) fn read_object(&self, path: &Path) -> io::Result<File> {
        let parent = path.parent().ok_or_else(invalid)?;
        let shard = parent.file_name().ok_or_else(invalid)?;
        let leaf = path.file_name().ok_or_else(invalid)?;
        let flags = libc::O_RDONLY | libc::O_NONBLOCK;
        #[cfg(target_os = "linux")]
        {
            // Resolve both components in one lookup. Only the cache's
            // generated two hex digits and the file name are relative.
            let rel = path
                .strip_prefix(parent.parent().ok_or_else(invalid)?)
                .map_err(|_| invalid())?;
            let name = CString::new(rel.as_os_str().as_bytes())?;
            const RESOLVE_NO_SYMLINKS: u64 = 0x04;
            const RESOLVE_BENEATH: u64 = 0x08;
            let how = [
                (flags | libc::O_CLOEXEC | libc::O_NOFOLLOW) as u64,
                0,
                RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS,
            ];
            // SAFETY: name is NUL terminated, the directory is open and
            // the three u64 fields are open_how's flags, mode and resolve.
            let fd = unsafe {
                libc::syscall(
                    libc::SYS_openat2,
                    self.0.as_raw_fd(),
                    name.as_ptr(),
                    how.as_ptr(),
                    std::mem::size_of_val(&how),
                )
            };
            if fd >= 0 {
                // SAFETY: openat2 returned a fresh owned descriptor.
                return Ok(unsafe { File::from_raw_fd(fd as i32) });
            }
            let error = io::Error::last_os_error();
            if !matches!(
                error.raw_os_error(),
                Some(libc::ENOSYS | libc::EPERM | libc::EINVAL)
            ) {
                return Err(error);
            }
        }
        // Older kernels and filtered processes use two protected opens.
        let dir = open_at(&self.0, shard, DIRECTORY)?;
        open_at(&dir, leaf, flags)
    }

    pub(crate) fn child_or_create(&self, name: &str) -> io::Result<Self> {
        self.child_or(name, |_| ())
    }

    /// As [`Self::child_or_create`], with a tree of its own for a directory
    /// that a build is going to fill.
    pub(crate) fn child_or_create_tree(&self, name: &str) -> io::Result<Self> {
        self.child_or(name, |dir| {
            crate::own_tree::settle(dir);
        })
    }

    fn child_or(&self, name: &str, made: impl FnOnce(&Path)) -> io::Result<Self> {
        match self.child(name) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            other => return other,
        }
        // child validated a single path component. A concurrent create
        // still has to pass the second no-follow open.
        let dir = self.anchored().join(name);
        match std::fs::create_dir(&dir) {
            Ok(()) => made(&dir),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e),
        }
        self.child(name)
    }

    /// Hold this directory until the last use of the returned path.
    pub(crate) fn anchored(&self) -> std::path::PathBuf {
        #[cfg(target_os = "linux")]
        let base = "/proc/self/fd";
        #[cfg(not(target_os = "linux"))]
        let base = "/dev/fd";
        std::path::PathBuf::from(format!("{base}/{}", self.0.as_raw_fd()))
    }

    pub(crate) fn entries(&self) -> io::Result<std::fs::ReadDir> {
        std::fs::read_dir(self.anchored())
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn pin_file(&self, path: &Path) -> io::Result<File> {
        open_at(&self.0, path.file_name().ok_or_else(invalid)?, libc::O_PATH)
    }

    pub(crate) fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.unlink(path, 0)
    }

    fn unlink(&self, path: &Path, flags: i32) -> io::Result<()> {
        if crate::target_lock::cargo_lock(path) {
            return Err(invalid());
        }
        let name = CString::new(path.file_name().ok_or_else(invalid)?.as_bytes())?;
        // SAFETY: file_name supplies one component, so unlinkat cannot
        // follow any intermediate symlinks or step into a parent.
        if unsafe { libc::unlinkat(self.0.as_raw_fd(), name.as_ptr(), flags) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

#[test]
fn generated_metadata_checks_both_the_leaf_and_its_parents() -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, symlink};
    let temp = tempfile::tempdir()?;
    let dir = temp.path().canonicalize()?;
    let parent = dir.join("headers");
    std::fs::create_dir(&parent)?;
    let header = parent.join("header.h");
    std::fs::write(&header, b"one")?;
    let seen = link_free_metadata(&header).unwrap();
    assert_eq!(seen.ino(), header.metadata()?.ino());
    assert_eq!(seen.len(), 3);
    assert!(link_free_metadata(&parent).is_some_and(|m| m.is_dir()));
    assert!(link_free_metadata(&parent.join("missing")).is_none());
    assert!(link_free_metadata(&parent.join("../headers/header.h")).is_none());
    symlink("header.h", parent.join("alias.h"))?;
    assert!(link_free_metadata(&parent.join("alias.h")).is_none());
    symlink("headers", dir.join("alias"))?;
    assert!(link_free_metadata(&dir.join("alias/header.h")).is_none());
    Ok(())
}

#[test]
fn check_output_paths_below_a_configured_target_link() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("target");
    let real = temp.path().join("real");
    std::fs::create_dir_all(real.join("debug")).unwrap();
    std::os::unix::fs::symlink(&real, &root).unwrap();
    std::os::unix::fs::symlink("missing", real.join("debug/link")).unwrap();
    for target in [Some(root.as_path()), None] {
        for file in ["debug/a", "debug/new/output", "file"] {
            assert!(check_parents(target, std::iter::once(Path::new(file))).is_ok());
        }
        for file in ["/outside", "../file", "debug/../file", "debug/..", ""] {
            assert!(check_parents(target, std::iter::once(Path::new(file))).is_err());
        }
    }
    let bad = Path::new("debug/link/sub/file");
    assert_eq!(
        check_parents(Some(&root), [Path::new("debug/a"), bad].into_iter()),
        Err(bad)
    );
}

#[test]
fn cleanup_walks_deep_parents_from_the_open_target() -> io::Result<()> {
    let tmp = tempfile::tempdir()?;
    let real = tmp.path().join("real");
    let root = tmp.path().join("target");
    let dir = real.join("debug/build/with space/out");
    std::fs::create_dir_all(&dir)?;
    std::os::unix::fs::symlink(&real, &root)?;
    let target = Target::open(&root)?;
    let first = root.join("debug/build/with space/out/a");
    let second = first.with_file_name("b");
    let mut dirs = std::collections::BTreeSet::new();
    for file in [&first, &second] {
        std::fs::write(file, b"data")?;
        target.remove_file(file)?;
        target.note_parents(file, &mut dirs);
        assert_eq!(dirs.len(), 4);
        assert_eq!(dirs.last().unwrap(), file.parent().unwrap());
        assert!(!dirs.contains(&root));
        assert!(!file.exists());
    }
    std::fs::write(&first, b"preserve")?;
    std::os::unix::fs::symlink(&dir, real.join("debug/alias"))?;
    for rel in ["debug/alias/a", "debug/build/../build/with space/out/a"] {
        assert!(target.remove_file(&root.join(rel)).is_err());
    }
    std::os::unix::fs::symlink(&real, real.join("alias"))?;
    assert!(
        target
            .remove_file(&root.join("alias/debug/build/with space/out/a"))
            .is_err()
    );
    assert_eq!(std::fs::read(first)?, b"preserve");
    Ok(())
}
