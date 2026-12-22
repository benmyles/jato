//! A Btrfs subvolume for a directory that a build fills with files.
//!
//! Btrfs keeps the names and the inodes of a whole subvolume in one tree, and
//! whoever makes, renames or removes a file locks the top of that tree. All
//! that goes on in one subvolume, usually everything below `/home`, takes
//! turns there. On a shared host with 30 builds, 44 threads waited for that
//! at any moment, and a copy of 2,236 files took 77 s. In a subvolume of its
//! own it took 0.4 s.
//!
//! So a directory that Jato or Cargo is about to make for a build is made as
//! a subvolume. To programs it is an ordinary directory on a device of its
//! own: `rm -r` and `cargo clean` remove it, and files are cloned into it as
//! before. Only a hard link or a rename across its border fails, as it does
//! for a target directory on another disk.
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const TAG: &str = "CACHEDIR.TAG";

/// What Cargo writes into a target directory it makes. It writes nothing
/// into one it finds.
const TAG_TEXT: &str = "Signature: 8a477f597d28d172789f06886806bc55
# This file is a cache directory tag created by cargo.
# For information about cache directory tags see https://bford.info/cachedir/
";

fn wanted() -> bool {
    std::env::var_os("JATO_SUBVOLUME").is_none_or(|v| v != "0")
}

/// As `fs::create_dir`, with a tree of its own where that is possible.
/// Returns whether the directory has one.
pub(crate) fn create_dir(dir: &Path) -> io::Result<bool> {
    if wanted() {
        match sys::create(dir) {
            Ok(()) => {
                crate::stamps::note_clock_at(dir);
                return Ok(true);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(e),
            Err(_) => (),
        }
    }
    fs::create_dir(dir)?;
    Ok(settle(dir))
}

/// Put a subvolume in the place of `dir`, which the caller has just made and
/// left empty. The subvolume takes over what `mkdir` gave the directory: its
/// mode, group, attributes and flags. Where anything stands in the way, the
/// directory stays as it is. Returns whether it is a subvolume now.
pub(crate) fn settle(dir: &Path) -> bool {
    let done = wanted() && sys::replace(dir).is_ok();
    if done {
        crate::stamps::note_clock_at(dir);
    }
    done
}

/// A name beside `path` that no other process uses.
fn beside(path: &Path) -> Option<PathBuf> {
    static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let serial = SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut name = path.file_name()?.to_owned();
    name.push(format!(".jato-tree-{}-{serial}", std::process::id()));
    Some(path.with_file_name(name))
}

/// A target directory made for the Cargo that is about to start, with the
/// mark Cargo gives one it makes itself. If Cargo stops before it has
/// written anything there, dropping this takes the directory away again.
pub(crate) struct NewTarget {
    target: PathBuf,
    /// Directories above it that were missing too, the innermost first.
    above: Vec<PathBuf>,
}

impl NewTarget {
    /// Nothing, and nothing changed, unless the directory is missing and can
    /// have a subvolume. Then Cargo makes it as always.
    pub(crate) fn make(target: &Path) -> Option<Self> {
        let missing = |path: &Path| matches!(fs::symlink_metadata(path), Err(e) if e.kind() == io::ErrorKind::NotFound);
        if !missing(target) {
            return None;
        }
        let parent = target.parent()?;
        let there = parent.ancestors().find(|dir| !missing(dir))?;
        if !sys::on_btrfs(there) {
            return None;
        }
        let above: Vec<_> = parent
            .ancestors()
            .take_while(|dir| *dir != there)
            .map(Path::to_owned)
            .collect();
        fs::create_dir_all(parent).ok()?;
        match create_dir(target) {
            Ok(true) => {
                // Another Cargo that comes here before the mark does not
                // miss it.
                let _ = fs::write(target.join(TAG), TAG_TEXT);
                return Some(Self {
                    target: target.to_owned(),
                    above,
                });
            }
            Ok(false) => {
                let _ = fs::remove_dir(target);
            }
            // Somebody else has made it.
            Err(_) => (),
        }
        remove_empty(&above);
        None
    }
}

/// Take directories away from the innermost on, up to one that is in use.
fn remove_empty(dirs: &[PathBuf]) {
    for dir in dirs {
        if fs::remove_dir(dir).is_err() {
            break;
        }
    }
}

impl Drop for NewTarget {
    fn drop(&mut self) {
        // What Cargo found out about the compiler it only leaves where the
        // directory is there. By itself it is no reason to have one.
        const UNUSED: [&str; 2] = [TAG, ".rustc_info.json"];
        match fs::read_dir(&self.target) {
            Ok(mut entries) => {
                if !entries.all(|entry| {
                    entry.is_ok_and(|entry| UNUSED.iter().any(|name| entry.file_name() == *name))
                }) {
                    return;
                }
                for name in UNUSED {
                    let _ = fs::remove_file(self.target.join(name));
                }
                if fs::remove_dir(&self.target).is_err() {
                    // Somebody has started to use it.
                    let _ = fs::write(self.target.join(TAG), TAG_TEXT);
                    return;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(_) => return,
        }
        remove_empty(&self.above);
    }
}

/// Have this file, which is still empty, written where it is and not
/// copied on every write. The filesystem then keeps no checksums of it: only
/// for a file whose records say themselves whether they are whole.
pub fn write_in_place(file: &std::fs::File) {
    let _ = sys::write_in_place(file);
}

/// From this size on, a file of a build is kept in few pieces.
pub(crate) const LARGE: u64 = 64 << 20;

/// Have Btrfs write a large file as it is where it would compress it. What
/// it compresses lies in pieces of 128 KiB, each wherever a gap was free: an
/// archive of 1.5 GB in 11,000 pieces and 7,000 places. Every one of them has
/// to be entered in the filesystem's books when the file is written, cloned
/// or removed, and on a shared host all other programs wait for that. Written
/// as it is, the same archive is 12 pieces. It takes more room, so nothing is
/// changed where less than a fifth of the filesystem is free.
///
/// The file's change time moves. What has reached the disk already stays as
/// it is, so the time to ask is before the first write or just after the
/// last, and before anybody else has looked at the file.
pub(crate) fn in_few_pieces(file: &std::fs::File) -> bool {
    std::env::var_os("JATO_FEW_PIECES").is_none_or(|v| v != "0")
        && sys::write_plainly(file).unwrap_or(false)
}

/// The same for a file somebody else has just written.
pub(crate) fn keep_in_few_pieces(path: &Path) -> bool {
    use std::os::unix::fs::OpenOptionsExt;
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() >= LARGE)
        && fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .is_ok_and(|file| {
                file.metadata()
                    .is_ok_and(|meta| meta.is_file() && in_few_pieces(&file))
            })
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod sys {
    use super::beside;
    use std::ffi::{CStr, CString};
    use std::fs::{self, File, OpenOptions};
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::path::Path;

    // From linux/btrfs.h and linux/fs.h.
    const SUBVOL_CREATE: u64 = 0x5000_940e;
    const FS_INFO: u64 = 0x8400_941f;
    const GETFLAGS: u64 = 0x8008_6601;
    const SETFLAGS: u64 = 0x4008_6602;
    /// The inode number of the top directory of every subvolume.
    const TOP: u64 = 256;

    #[repr(C)]
    struct VolArgs {
        fd: i64,
        name: [u8; 4088],
    }

    fn check(result: i32) -> io::Result<()> {
        if result < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn directory(path: &Path) -> io::Result<File> {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
    }

    fn is_btrfs(dir: &File) -> bool {
        let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
        let read = unsafe { libc::fstatfs(dir.as_raw_fd(), &raw mut stat) };
        read == 0 && stat.f_type == libc::BTRFS_SUPER_MAGIC
    }

    pub(super) fn on_btrfs(dir: &Path) -> bool {
        File::open(dir).is_ok_and(|dir| is_btrfs(&dir))
    }

    /// From linux/fs.h.
    const NOCOW: libc::c_long = 0x0080_0000;

    pub(super) fn write_in_place(file: &File) -> io::Result<()> {
        if !is_btrfs(file) {
            return Ok(());
        }
        let want = flags(file)? | NOCOW;
        check(unsafe { libc::ioctl(file.as_raw_fd(), SETFLAGS as _, &raw const want) })
    }

    #[cfg(test)]
    pub(super) fn is_written_in_place(file: &File) -> bool {
        flags(file).is_ok_and(|flags| flags & NOCOW != 0)
    }

    /// From linux/fs.h: compressed, and never to be compressed.
    const COMPRESSED: libc::c_long = 0x0000_0004;
    const PLAIN: libc::c_long = 0x0000_0400;

    /// Returns whether the file is one Btrfs writes as it is from now on.
    // The field types differ between platforms.
    #[allow(clippy::unnecessary_cast)]
    pub(super) fn write_plainly(file: &File) -> io::Result<bool> {
        let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
        check(unsafe { libc::fstatfs(file.as_raw_fd(), &raw mut stat) })?;
        if stat.f_type != libc::BTRFS_SUPER_MAGIC {
            return Ok(false);
        }
        let is = flags(file)?;
        if is & (PLAIN | NOCOW) != 0 {
            return Ok(true);
        }
        if (stat.f_bavail as u64) < stat.f_blocks as u64 / 5 {
            return Ok(false);
        }
        let want = is & !COMPRESSED | PLAIN;
        check(unsafe { libc::ioctl(file.as_raw_fd(), SETFLAGS as _, &raw const want) })?;
        Ok(true)
    }

    #[cfg(test)]
    pub(super) fn is_written_plainly(file: &File) -> bool {
        flags(file).is_ok_and(|flags| flags & PLAIN != 0)
    }

    /// With quotas, every subvolume leaves a group behind that somebody has
    /// to remove.
    fn has_quotas(dir: &File) -> io::Result<bool> {
        let mut info = [0u8; 1024];
        check(unsafe { libc::ioctl(dir.as_raw_fd(), FS_INFO as _, info.as_mut_ptr()) })?;
        let mut id = String::with_capacity(36);
        for (i, byte) in info[16..32].iter().enumerate() {
            use std::fmt::Write;
            if matches!(i, 4 | 6 | 8 | 10) {
                id.push('-');
            }
            let _ = write!(id, "{byte:02x}");
        }
        Ok(Path::new("/sys/fs/btrfs").join(id).join("qgroups").exists())
    }

    fn refused() -> io::Error {
        io::Error::from(io::ErrorKind::Unsupported)
    }

    fn parent(dir: &Path) -> io::Result<File> {
        directory(dir.parent().ok_or_else(refused)?)
    }

    fn subvolume(parent: &File, path: &Path) -> io::Result<()> {
        let name = path.file_name().ok_or_else(refused)?.as_bytes();
        let mut args = Box::new(VolArgs {
            fd: 0,
            name: [0; 4088],
        });
        // The kernel wants a zero after the name.
        args.name
            .get_mut(..name.len())
            .filter(|room| room.len() < 4088)
            .ok_or_else(refused)?
            .copy_from_slice(name);
        check(unsafe { libc::ioctl(parent.as_raw_fd(), SUBVOL_CREATE as _, &raw const *args) })
    }

    /// Make a subvolume at once. The kernel gives it what the umask leaves
    /// and nothing else. That is all `mkdir` does too, unless the directory
    /// around it has a group, an access list, a label or flags to pass on.
    pub(super) fn create(dir: &Path) -> io::Result<()> {
        let parent = parent(dir)?;
        if !is_btrfs(&parent)
            || has_quotas(&parent)?
            || parent.metadata()?.mode() & libc::S_ISGID != 0
            || flags(&parent)? != 0
            || !attributes(&parent)?.is_empty()
        {
            return Err(refused());
        }
        subvolume(&parent, dir)
    }

    pub(super) fn replace(dir: &Path) -> io::Result<()> {
        let model = directory(dir)?;
        if !is_btrfs(&model) || has_quotas(&model)? || model.metadata()?.ino() == TOP {
            return Err(refused());
        }
        let tree = beside(dir).ok_or_else(refused)?;
        subvolume(&parent(dir)?, &tree)?;
        // An empty directory is replaced in one step. One that somebody has
        // put a file in is not.
        let placed = directory(&tree)
            .and_then(|new| take_after(&model, &new))
            .and_then(|()| fs::rename(&tree, dir));
        if placed.is_err() {
            let _ = fs::remove_dir(&tree);
        }
        placed
    }

    /// Give `new` everything `mkdir` gave `model`.
    fn take_after(model: &File, new: &File) -> io::Result<()> {
        let want = model.metadata()?;
        let is = new.metadata()?;
        if want.gid() != is.gid() {
            std::os::unix::fs::fchown(new, None, Some(want.gid()))?;
        }
        let want_flags = flags(model)?;
        if flags(new)? != want_flags {
            check(unsafe { libc::ioctl(new.as_raw_fd(), SETFLAGS as _, &raw const want_flags) })?;
        }
        // An access list set by a directory above and a security label come
        // as attributes.
        for name in attributes(model)? {
            let value = attribute(model, &name)?;
            check(unsafe {
                libc::fsetxattr(
                    new.as_raw_fd(),
                    name.as_ptr(),
                    value.as_ptr().cast(),
                    value.len(),
                    0,
                )
            })?;
        }
        if want.mode() != new.metadata()?.mode() {
            new.set_permissions(fs::Permissions::from_mode(want.mode() & 0o7777))?;
        }
        let is = new.metadata()?;
        if (want.uid(), want.gid(), want.mode()) != (is.uid(), is.gid(), is.mode()) {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        Ok(())
    }

    fn flags(dir: &File) -> io::Result<libc::c_long> {
        let mut flags = 0;
        check(unsafe { libc::ioctl(dir.as_raw_fd(), GETFLAGS as _, &raw mut flags) })?;
        Ok(flags)
    }

    fn attributes(dir: &File) -> io::Result<Vec<CString>> {
        let mut names = vec![0u8; 64 << 10];
        let n =
            unsafe { libc::flistxattr(dir.as_raw_fd(), names.as_mut_ptr().cast(), names.len()) };
        if n < 0 {
            let e = io::Error::last_os_error();
            return if e.raw_os_error() == Some(libc::EOPNOTSUPP) {
                Ok(Vec::new())
            } else {
                Err(e)
            };
        }
        Ok(names[..n as usize]
            .split_inclusive(|b| *b == 0)
            .filter_map(|name| CStr::from_bytes_with_nul(name).ok())
            .map(CStr::to_owned)
            .collect())
    }

    fn attribute(dir: &File, name: &CStr) -> io::Result<Vec<u8>> {
        let mut value = vec![0u8; 64 << 10];
        let n = unsafe {
            libc::fgetxattr(
                dir.as_raw_fd(),
                name.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        value.truncate(n as usize);
        Ok(value)
    }
}

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
mod sys {
    use std::io;
    use std::path::Path;

    pub(super) fn on_btrfs(_: &Path) -> bool {
        false
    }

    pub(super) fn write_in_place(_: &std::fs::File) -> io::Result<()> {
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn is_written_in_place(_: &std::fs::File) -> bool {
        false
    }

    pub(super) fn write_plainly(_: &std::fs::File) -> io::Result<bool> {
        Ok(false)
    }

    #[cfg(test)]
    pub(super) fn is_written_plainly(_: &std::fs::File) -> bool {
        false
    }

    pub(super) fn create(_: &Path) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }

    pub(super) fn replace(_: &Path) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

#[cfg(test)]
pub(crate) fn is_written_in_place(file: &std::fs::File) -> bool {
    sys::is_written_in_place(file)
}

#[cfg(test)]
pub(crate) fn is_written_plainly(file: &std::fs::File) -> bool {
    sys::is_written_plainly(file)
}

#[cfg(test)]
pub(crate) fn is_on_btrfs(dir: &Path) -> bool {
    sys::on_btrfs(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    fn top(dir: &Path) -> bool {
        fs::symlink_metadata(dir).unwrap().ino() == 256
    }

    /// Whether directories made here can have a tree. Everything below is
    /// also run where they cannot, and then nothing may change.
    fn can(tmp: &Path) -> bool {
        let dir = tmp.join("can");
        fs::create_dir(&dir).unwrap();
        let can = settle(&dir);
        assert_eq!(can, top(&dir));
        assert!(can || !sys::on_btrfs(tmp) || cfg!(not(target_arch = "x86_64")));
        fs::remove_dir(dir).unwrap();
        can
    }

    #[test]
    fn only_a_large_file_is_kept_in_few_pieces_and_never_by_a_link() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("lib.rlib");
        let file = fs::File::create(&path).unwrap();
        file.set_len(LARGE - 1).unwrap();
        assert!(!keep_in_few_pieces(&path));
        assert!(!is_written_plainly(&file));
        file.set_len(LARGE).unwrap();
        let link = tmp.path().join("link.rlib");
        symlink(&path, &link).unwrap();
        for not in [&link, &tmp.path().join("missing"), tmp.path()] {
            assert!(!keep_in_few_pieces(not));
        }
        assert!(!is_written_plainly(&file));
        let before = file.metadata().unwrap();
        let kept = keep_in_few_pieces(&path);
        // It takes room, and there has to be some.
        let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
        let name = std::ffi::CString::new(tmp.path().as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::statfs(name.as_ptr(), &raw mut stat) }, 0);
        #[allow(clippy::unnecessary_cast)]
        let room = stat.f_bavail as u64 > stat.f_blocks as u64 / 4;
        assert_eq!(kept, is_written_plainly(&file));
        assert!(kept || !room || !sys::on_btrfs(tmp.path()));
        // Asked again, nothing changes any more.
        let once = file.metadata().unwrap();
        assert_eq!(keep_in_few_pieces(&path), kept);
        let twice = file.metadata().unwrap();
        assert_eq!(
            (once.ctime(), once.ctime_nsec()),
            (twice.ctime(), twice.ctime_nsec())
        );
        assert_eq!((once.len(), once.mtime()), (before.len(), before.mtime()));
        assert_eq!(fs::read(&path).unwrap().len() as u64, LARGE);
    }

    #[test]
    fn a_directory_with_a_tree_has_all_that_mkdir_gave_it() {
        let tmp = tempfile::tempdir().unwrap();
        let can = can(tmp.path());
        // Directories below this one get its group, the bit that says so
        // and an access list.
        let parent = tmp.path().join("parent");
        fs::create_dir(&parent).unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o2750)).unwrap();
        let list: Vec<u8> = [2u32.to_le_bytes().to_vec()]
            .into_iter()
            .chain([(1u16, 7u16), (4, 5), (0x20, 1)].map(|(who, may)| {
                [
                    who.to_le_bytes().to_vec(),
                    may.to_le_bytes().to_vec(),
                    u32::MAX.to_le_bytes().to_vec(),
                ]
                .concat()
            }))
            .flatten()
            .collect();
        const DEFAULT: &str = "system.posix_acl_default";
        let _ = rustix::fs::setxattr(&parent, DEFAULT, &list, rustix::fs::XattrFlags::empty());
        let made = |name: &str| {
            let dir = parent.join(name);
            fs::create_dir(&dir).unwrap();
            dir
        };
        let (plain, new) = (made("plain"), made("new"));
        assert_eq!(settle(&new), can);
        let of = |dir: &Path| {
            let meta = fs::symlink_metadata(dir).unwrap();
            let mut names = vec![0u8; 4096];
            let n = rustix::fs::listxattr(dir, &mut names).unwrap();
            let mut attributes: Vec<_> = names[..n]
                .split(|b| *b == 0)
                .filter(|name| !name.is_empty())
                .map(|name| {
                    let mut value = vec![0u8; 4096];
                    let n = rustix::fs::getxattr(dir, name, &mut value).unwrap();
                    (name.to_vec(), value[..n].to_vec())
                })
                .collect();
            attributes.sort();
            (meta.mode(), meta.uid(), meta.gid(), attributes)
        };
        assert_eq!(of(&new), of(&plain));
        assert_eq!(of(&new).0 & 0o2000, 0o2000);
        assert_eq!(top(&new), can);
        // Made at once, here and where nothing is passed on.
        let at_once = parent.join("at once");
        assert_eq!(create_dir(&at_once).unwrap(), can);
        assert_eq!(of(&at_once), of(&plain));
        assert_eq!(top(&at_once), can);
        let (simple, simple_plain) = (tmp.path().join("a"), tmp.path().join("b"));
        assert_eq!(create_dir(&simple).unwrap(), can);
        fs::create_dir(&simple_plain).unwrap();
        assert_eq!(of(&simple), of(&simple_plain));
        assert_eq!(top(&simple), can);
        for there in [&simple, &simple_plain, &plain] {
            let e = create_dir(there).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        }
        // One that has a tree or a file already is left alone.
        assert!(!settle(&new));
        let used = made("used");
        fs::write(used.join("file"), "").unwrap();
        assert!(!settle(&used));
        assert!(used.join("file").is_file());
        let mut left: Vec<_> = fs::read_dir(&parent)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        left.sort();
        assert_eq!(left, ["at once", "new", "plain", "used"]);
        fs::remove_dir_all(&parent).unwrap();
    }

    #[test]
    fn a_target_nobody_used_is_taken_away_again() {
        let tmp = tempfile::tempdir().unwrap();
        let can = can(tmp.path());
        let target = tmp.path().join("some/where/target");
        let made = NewTarget::make(&target);
        assert_eq!(made.is_some(), can);
        assert_eq!(target.exists(), can);
        if can {
            assert!(top(&target));
            fs::write(target.join(".rustc_info.json"), "{}").unwrap();
        }
        drop(made);
        assert!(!tmp.path().join("some").exists());

        let made = NewTarget::make(&target);
        fs::create_dir_all(target.join("debug")).unwrap();
        drop(made);
        assert_eq!(target.join(TAG).is_file(), can);
        assert!(target.join("debug").is_dir());
        // Nothing is made in the place of one that is there, nor of a name
        // that leads to one or nowhere.
        assert!(NewTarget::make(&target).is_none());
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink("nowhere", &link).unwrap();
        assert!(NewTarget::make(&link).is_none());
        assert_eq!(fs::read_link(&link).unwrap(), Path::new("nowhere"));
    }

    /// Without this a restored target would be read again in full.
    #[test]
    fn a_new_file_in_a_tree_of_its_own_is_known_by_its_times_at_once() {
        let tmp = tempfile::tempdir().unwrap();
        let at_rest = |dir: &Path| {
            let file = dir.join("file");
            fs::write(&file, "new").unwrap();
            let meta = fs::symlink_metadata(file).unwrap();
            crate::stamps::stamp_at_rest(crate::observe::Stamp::of(&meta))
        };
        crate::stamps::note_clock_at(tmp.path());
        let here = at_rest(tmp.path());
        let dir = tmp.path().join("tree");
        fs::create_dir(&dir).unwrap();
        if settle(&dir) {
            assert_eq!(at_rest(&dir), here);
        }
    }
}
