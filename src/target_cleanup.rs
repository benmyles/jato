//! Check where outputs go and remove only names below the locked target. A path in the observer
//! report is how a process spelled it, including any symlinks and "..".
//! Keep the directory open between checking its name and unlinking a child.
use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path};

#[cfg(target_os = "linux")]
const DIRECTORY: i32 = libc::O_DIRECTORY | libc::O_PATH;
#[cfg(not(target_os = "linux"))]
const DIRECTORY: i32 = libc::O_DIRECTORY | libc::O_RDONLY;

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

pub(crate) struct Directory(File);

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "not a child of the Cargo target",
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
        let mut child = None;
        for part in rel.components() {
            let Component::Normal(name) = part else {
                return Err(invalid());
            };
            let name = CString::new(name.as_bytes())?;
            let parent = child.as_ref().unwrap_or(&self.fd);
            // SAFETY: parent stays open and name is a single NUL-terminated
            // component. O_DIRECTORY rejects symlinks even with O_PATH.
            let fd = unsafe {
                libc::openat(
                    parent.as_raw_fd(),
                    name.as_ptr(),
                    DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: openat returned a fresh, owned file descriptor.
            child = Some(unsafe { File::from_raw_fd(fd) });
        }
        Ok(Directory(match child {
            Some(fd) => fd,
            None => self.fd.try_clone()?,
        }))
    }

    pub(crate) fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.directory(path.parent().ok_or_else(invalid)?)?
            .remove_file(path)
    }

    pub(crate) fn remove_dir(&self, path: &Path) -> io::Result<()> {
        self.directory(path.parent().ok_or_else(invalid)?)?
            .unlink(path, libc::AT_REMOVEDIR)
    }
}

impl Directory {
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
