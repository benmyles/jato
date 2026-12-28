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

/// Which directory this is, for as long as a process keeps what it opened
/// there. A device number and an inode don't say it: a subvolume that is
/// removed gives its number to the next one at once, also while files of it
/// are open, and the top of every subvolume is the same inode.
pub(crate) type DirectoryId = (u64, u64, u128);

pub(crate) fn directory_id(meta: &fs::Metadata) -> DirectoryId {
    use std::os::unix::fs::MetadataExt;
    let made = (meta.created().ok())
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |time| time.as_nanos());
    (meta.dev(), meta.ino(), made)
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

/// Create a snapshot under a new name. Leave retirement available even
/// after the caller has disabled new subvolumes.
pub(crate) fn snapshot(source: &Path, destination: &Path, readonly: bool) -> io::Result<()> {
    if !wanted() {
        return Err(io::ErrorKind::Unsupported.into());
    }
    sys::snapshot(source, destination, readonly)?;
    crate::stamps::note_clock_at(destination);
    Ok(())
}

pub(crate) use sys::{destroy_subvolume, is_subvolume, set_readonly};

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

/// The way in which programs below `dir` are to be compressed, if they are:
/// as their filesystem compresses everything else, and where less than a
/// third of it is free. Anything on it can be read faster than it unpacks.
#[cfg(target_os = "linux")]
pub(crate) fn way_to_pack(dir: &Path) -> Option<u32> {
    const ZSTD: u32 = 3;
    match std::env::var_os("JATO_PACK_PROGRAMS") {
        Some(v) if v == "0" => None,
        Some(v) if v == "1" => sys::on_btrfs(dir).then_some(ZSTD),
        _ => compression(dir).filter(|_| sys::is_short_of_room(dir)),
    }
}

/// How the filesystem at `path` compresses what is written to it, as Btrfs
/// numbers the ways, if it does.
#[cfg(target_os = "linux")]
fn compression(path: &Path) -> Option<u32> {
    use std::os::unix::ffi::OsStrExt;
    let path = path.canonicalize().ok()?;
    let mounts = fs::read("/proc/self/mountinfo").ok()?;
    let mut found: Option<(usize, Option<u32>)> = None;
    for line in mounts.split(|b| *b == b'\n') {
        let mut fields = line.split(|b| *b == b' ');
        let Some(at) = fields.nth(4).map(unescape) else {
            continue;
        };
        let at = Path::new(std::ffi::OsStr::from_bytes(&at));
        let mut rest = fields.skip_while(|field| *field != b"-").skip(1);
        let (Some(kind), Some(options)) = (rest.next(), rest.nth(1)) else {
            continue;
        };
        let long = at.as_os_str().len();
        // What is mounted last hides what was there.
        if path.starts_with(at) && found.is_none_or(|(before, _)| long >= before) {
            let way = (kind == b"btrfs").then(|| way_of(options)).flatten();
            found = Some((long, way));
        }
    }
    found?.1
}

#[cfg(target_os = "linux")]
fn way_of(options: &[u8]) -> Option<u32> {
    options.split(|b| *b == b',').find_map(|option| {
        let way = option
            .strip_prefix(b"compress-force=")
            .or_else(|| option.strip_prefix(b"compress="))?;
        match way.split(|b| *b == b':').next()? {
            b"zlib" => Some(1),
            b"lzo" => Some(2),
            b"zstd" => Some(3),
            _ => None,
        }
    })
}

/// A blank and a few other bytes are written in octal there.
#[cfg(target_os = "linux")]
fn unescape(field: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(field.len());
    let mut at = 0;
    while at < field.len() {
        let octal = field
            .get(at + 1..at + 4)
            .filter(|_| field[at] == b'\\')
            .and_then(|digits| std::str::from_utf8(digits).ok())
            .and_then(|digits| u8::from_str_radix(digits, 8).ok());
        out.push(octal.unwrap_or(field[at]));
        at += if octal.is_some() { 4 } else { 1 };
    }
    out
}

/// Have Btrfs write a file again, compressed in one of its ways. mold
/// reserves the room of a whole program before it writes any of it, and what
/// is written into such room never is compressed: a test program of 2.8 GB
/// took 2.8 GB where 0.3 would do. What the file holds, its times and its
/// number stay as they are, and it can be used meanwhile.
///
/// `go_on` hears how much is done after every piece, and says whether to
/// go on. Returns how much was written again: nothing where the file is
/// compressed already or would hardly shrink, and where another file shares
/// its room.
#[cfg(target_os = "linux")]
pub(crate) fn pack(
    file: &std::fs::File,
    way: u32,
    go_on: &mut dyn FnMut(u64) -> bool,
) -> std::io::Result<u64> {
    sys::pack(file, way, go_on)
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
    const SNAP_DESTROY: u64 = 0x5000_940f;
    const SNAP_CREATE_V2: u64 = 0x5000_9417;
    const SUBVOL_GETFLAGS: u64 = 0x8008_9419;
    const SUBVOL_SETFLAGS: u64 = 0x4008_941a;
    const SUBVOL_RDONLY: u64 = 1 << 1;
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

    #[repr(C)]
    struct VolArgsV2 {
        fd: i64,
        transid: u64,
        flags: u64,
        unused: [u64; 4],
        name: [u8; 4040],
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

    // The field types differ between platforms.
    #[allow(clippy::unnecessary_cast)]
    pub(super) fn is_short_of_room(dir: &Path) -> bool {
        let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
        File::open(dir)
            .and_then(|dir| check(unsafe { libc::fstatfs(dir.as_raw_fd(), &raw mut stat) }))
            .is_ok_and(|()| (stat.f_bavail as u64) < stat.f_blocks as u64 / 3)
    }

    // From linux/fiemap.h.
    const FIEMAP: u64 = 0xc020_660b;
    const LAST: u32 = 0x1;
    const WAITING: u32 = 0x4;
    const ENCODED: u32 = 0x8;
    const SHARED: u32 = 0x2000;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Extent {
        logical: u64,
        physical: u64,
        length: u64,
        unused: [u64; 2],
        flags: u32,
        unused_too: [u32; 3],
    }

    #[repr(C)]
    struct Extents {
        start: u64,
        length: u64,
        flags: u32,
        mapped: u32,
        count: u32,
        unused: u32,
        extents: [Extent; 256],
    }

    /// How much of a file lies on the disk as it is, or nothing where any of
    /// it is another file's as well or is not on the disk yet: Btrfs passes
    /// that over and writes it as it was going to.
    pub(super) fn lies_plainly(file: &File) -> io::Result<Option<u64>> {
        let length = file.metadata()?.len();
        let (mut at, mut plain) = (0, 0);
        while at < length {
            let mut asked = Extents {
                start: at,
                length: length - at,
                flags: 0,
                mapped: 0,
                count: 256,
                unused: 0,
                extents: [Extent::default(); 256],
            };
            check(unsafe { libc::ioctl(file.as_raw_fd(), FIEMAP as _, &raw mut asked) })?;
            let got = &asked.extents[..(asked.mapped as usize).min(256)];
            let Some(last) = got.last() else {
                break;
            };
            if got.iter().any(|it| it.flags & (SHARED | WAITING) != 0) {
                return Ok(None);
            }
            plain += got
                .iter()
                .filter(|extent| extent.flags & ENCODED == 0)
                .map(|extent| extent.length)
                .sum::<u64>();
            at = last.logical + last.length;
            if last.flags & LAST != 0 {
                break;
            }
        }
        Ok(Some(plain))
    }

    // From linux/btrfs.h.
    const DEFRAG_RANGE: u64 = 0x4030_9410;
    const COMPRESS: u64 = 1;
    const START_IO: u64 = 2;

    #[repr(C)]
    struct DefragRange {
        start: u64,
        length: u64,
        flags: u64,
        smaller_than: u32,
        way: u32,
        unused: [u32; 4],
    }

    /// Whether more than half of a stretch of a file is in memory.
    fn in_memory(file: &File, start: u64, length: u64) -> bool {
        // From linux/mman.h, since Linux 6.5.
        const CACHESTAT: libc::c_long = 451;
        let (range, mut stat) = ([start, length], [0u64; 5]);
        let asked = unsafe {
            libc::syscall(
                CACHESTAT,
                file.as_raw_fd(),
                range.as_ptr(),
                stat.as_mut_ptr(),
                0,
            )
        };
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
        asked != 0 || stat[0] * page > length / 2
    }

    pub(super) fn pack(
        file: &File,
        way: u32,
        go_on: &mut dyn FnMut(u64) -> bool,
    ) -> io::Result<u64> {
        const STEP: u64 = 8 << 20;
        let length = file.metadata()?.len();
        if !is_btrfs(file)
            || lies_plainly(file)?.is_none_or(|plain| plain < length / 2)
            || !crate::cas::worth_packing(file, length)
        {
            return Ok(0);
        }
        let mut at = 0;
        while at < length {
            let step = STEP.min(length - at);
            // Whoever uses the file finds as much of it in memory as before,
            // and nobody else loses room there to a file nobody uses.
            let was_there = in_memory(file, at, step);
            let range = DefragRange {
                start: at,
                length: STEP,
                flags: COMPRESS | START_IO,
                smaller_than: u32::MAX,
                way,
                unused: [0; 4],
            };
            let fd = file.as_raw_fd();
            check(unsafe { libc::ioctl(fd, DEFRAG_RANGE as _, &raw const range) })?;
            // A second time, because the first can be over before the
            // compressed pieces are on their way.
            for _ in 0..2 {
                let all = libc::SYNC_FILE_RANGE_WAIT_BEFORE
                    | libc::SYNC_FILE_RANGE_WRITE
                    | libc::SYNC_FILE_RANGE_WAIT_AFTER;
                check(unsafe { libc::sync_file_range(fd, at as i64, step as i64, all) })?;
            }
            if !was_there {
                unsafe {
                    libc::posix_fadvise(fd, at as i64, step as i64, libc::POSIX_FADV_DONTNEED)
                };
            }
            at += step;
            if !go_on(at) {
                break;
            }
        }
        Ok(at)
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

    fn put_name(path: &Path, room: &mut [u8]) -> io::Result<()> {
        let name = path.file_name().ok_or_else(refused)?.as_bytes();
        // Leave the final zero in place. An embedded zero would instead
        // address a different entry in the same directory.
        if name.len() >= room.len() || name.contains(&0) {
            return Err(refused());
        }
        room[..name.len()].copy_from_slice(name);
        Ok(())
    }

    fn volume_args(path: &Path) -> io::Result<Box<VolArgs>> {
        let mut args = Box::new(VolArgs {
            fd: 0,
            name: [0; 4088],
        });
        put_name(path, &mut args.name)?;
        Ok(args)
    }

    fn subvolume(parent: &File, path: &Path) -> io::Result<()> {
        let args = volume_args(path)?;
        check(unsafe { libc::ioctl(parent.as_raw_fd(), SUBVOL_CREATE as _, &raw const *args) })
    }

    fn owned_directory(path: &Path) -> io::Result<File> {
        let dir = directory(path)?;
        let meta = dir.metadata()?;
        if meta.uid() != unsafe { libc::geteuid() }
            || !is_btrfs(&dir)
            || crate::target_cleanup::link_free_metadata(path)
                .is_none_or(|named| super::directory_id(&named) != super::directory_id(&meta))
        {
            return Err(refused());
        }
        Ok(dir)
    }

    fn root(path: &Path) -> io::Result<File> {
        let file = owned_directory(path)?;
        if file.metadata()?.ino() != TOP {
            return Err(refused());
        }
        Ok(file)
    }

    pub(crate) fn is_subvolume(dir: &Path) -> bool {
        root(dir).is_ok()
    }

    pub(super) fn snapshot(source: &Path, destination: &Path, readonly: bool) -> io::Result<()> {
        let from = root(source)?;
        let to = owned_directory(destination.parent().ok_or_else(refused)?)?;
        // The kernel also requires the same filesystem on both sides.
        if has_quotas(&to)? {
            return Err(refused());
        }
        let mut args = Box::new(VolArgsV2 {
            fd: i64::from(from.as_raw_fd()),
            transid: 0,
            flags: if readonly { SUBVOL_RDONLY } else { 0 },
            unused: [0; 4],
            name: [0; 4040],
        });
        put_name(destination, &mut args.name)?;
        // Both descriptors stay open through the synchronous snapshot.
        check(unsafe { libc::ioctl(to.as_raw_fd(), SNAP_CREATE_V2 as _, &raw const *args) })
    }

    pub(crate) fn set_readonly(dir: &Path, value: bool) -> io::Result<()> {
        let root = root(dir)?;
        let fd = root.as_raw_fd();
        let mut flags = 0u64;
        check(unsafe { libc::ioctl(fd, SUBVOL_GETFLAGS as _, &raw mut flags) })?;
        if (flags & SUBVOL_RDONLY != 0) != value {
            flags ^= SUBVOL_RDONLY;
            check(unsafe { libc::ioctl(fd, SUBVOL_SETFLAGS as _, &raw const flags) })?;
        }
        Ok(())
    }

    /// The caller holds the checkout lock across this name-based operation.
    /// An unprivileged caller may need to empty the tree and use rmdir.
    pub(crate) fn destroy_subvolume(dir: &Path) -> io::Result<()> {
        use rustix::fs::{Mode, OFlags, ResolveFlags, openat2};
        let parent = owned_directory(dir.parent().ok_or_else(refused)?)?;
        let args = volume_args(dir)?;
        // Inspect the direct child of this parent. A bind mount could
        // otherwise hide the entry the delete ioctl would actually remove.
        let child = File::from(openat2(
            &parent,
            dir.file_name().ok_or_else(refused)?,
            OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
        )?);
        let meta = child.metadata()?;
        if meta.ino() != TOP || meta.uid() != unsafe { libc::geteuid() } {
            return Err(refused());
        }
        check(unsafe { libc::ioctl(parent.as_raw_fd(), SNAP_DESTROY as _, &raw const *args) })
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

    #[cfg(target_os = "linux")]
    pub(super) fn is_short_of_room(_: &Path) -> bool {
        false
    }

    #[cfg(target_os = "linux")]
    pub(super) fn pack(
        _: &std::fs::File,
        _: u32,
        _: &mut dyn FnMut(u64) -> bool,
    ) -> io::Result<u64> {
        Ok(0)
    }

    #[cfg(test)]
    pub(super) fn is_written_plainly(_: &std::fs::File) -> bool {
        false
    }

    pub(super) fn create(_: &Path) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }

    pub(super) fn snapshot(_: &Path, _: &Path, _: bool) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(crate) fn is_subvolume(_: &Path) -> bool {
        false
    }

    pub(crate) fn set_readonly(_: &Path, _: bool) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(crate) fn destroy_subvolume(_: &Path) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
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

    #[test]
    fn snapshots_isolate_writes_and_can_be_retired_without_delete_permission() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let source = dir.join("build");
        let interrupted = dir.join("current");
        fs::create_dir(&interrupted).unwrap();
        let saved = interrupted.join(".jato-snapshot");
        let restored = dir.join("restored");
        let link = dir.join("link");
        assert!(!is_subvolume(&dir));
        assert!(snapshot(&dir, &saved, true).is_err());
        assert!(set_readonly(&dir, true).is_err());
        assert!(destroy_subvolume(&dir).is_err());
        if !create_dir(&source).unwrap() {
            return;
        }
        assert!(is_subvolume(&source));
        fs::write(source.join("file"), "built").unwrap();
        std::os::unix::fs::symlink(&source, &link).unwrap();
        assert!(!is_subvolume(&link));
        assert!(snapshot(&link, &saved, true).is_err());
        assert!(snapshot(&source, &link.join("child"), true).is_err());
        assert!(set_readonly(&link, true).is_err());
        assert!(destroy_subvolume(&link).is_err());

        snapshot(&source, &saved, true).unwrap();
        assert!(is_subvolume(&saved));
        fs::write(source.join("file"), "edited").unwrap();
        assert!(fs::write(saved.join("file"), "changed").is_err());
        snapshot(&saved, &restored, false).unwrap();
        assert_eq!(fs::read(restored.join("file")).unwrap(), b"built");
        fs::write(restored.join("file"), "replaced").unwrap();
        assert_eq!(fs::read(saved.join("file")).unwrap(), b"built");
        assert_eq!(fs::read(source.join("file")).unwrap(), b"edited");
        assert_eq!(
            snapshot(&saved, &restored, false).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(restored.join("file")).unwrap(), b"replaced");
        if let Err(error) = destroy_subvolume(&restored) {
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            fs::remove_dir_all(&restored).unwrap();
        }
        assert!(!restored.exists());
        // Simulate a killed supervisor after freezing, before verification.
        crate::managed::snapshot::remove_generation(&interrupted).unwrap();
        assert!(!interrupted.exists());
        assert_eq!(fs::read(source.join("file")).unwrap(), b"edited");
    }

    /// The index and the stamps of a cache are opened once in a process. One
    /// whose directory is gone must not be taken for the next, which can
    /// have both its numbers.
    #[test]
    fn a_new_directory_is_not_the_removed_one_whose_numbers_it_has() {
        use crate::mdbx::{Env, Geometry};
        use crate::stamps::StampCache;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("cache");
        let numbers = |dir: &Path| {
            let meta = fs::metadata(dir).unwrap();
            (meta.dev(), meta.ino())
        };
        // Another test can have the number by then.
        for _ in 0..40 {
            if !create_dir(&dir).unwrap() {
                return;
            }
            let path = dir.join("index.mdbx");
            let index = Env::open(&path, Geometry::default()).unwrap();
            let stamps = StampCache::open(&dir).unwrap();
            let was = numbers(&dir);
            fs::remove_dir_all(&dir).unwrap();
            assert!(create_dir(&dir).unwrap());
            let new_index = Env::open(&path, Geometry::default()).unwrap();
            let new_stamps = StampCache::open(&dir).unwrap();
            assert!(!index.same_index(&new_index));
            assert!(!stamps.same_file(&new_stamps));
            // What is there is still opened once, whoever leaves first.
            drop((index, stamps));
            let again = Env::open(&path, Geometry::default()).unwrap();
            assert!(new_index.same_index(&again));
            assert!(new_stamps.same_file(&StampCache::open(&dir).unwrap()));
            let same = numbers(&dir) == was;
            drop((new_index, again, new_stamps));
            fs::remove_dir_all(&dir).unwrap();
            if same {
                return;
            }
        }
        panic!("no subvolume had the number of the one before");
    }

    /// mold asks for the room of a whole program at once, and Btrfs writes
    /// what comes into it as it is.
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    #[test]
    fn a_program_whose_room_was_reserved_is_compressed_in_its_place() {
        use std::io::Write;
        use std::os::fd::AsRawFd;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("program");
        let mut line = 0u64;
        let mut bytes = Vec::new();
        while bytes.len() < 20 << 20 {
            line += 1;
            bytes.extend_from_slice(format!("{line} is a line like any other\n").as_bytes());
        }
        let mut file = fs::File::create(&path).unwrap();
        let room = unsafe { libc::fallocate(file.as_raw_fd(), 0, 0, bytes.len() as i64) };
        file.write_all(&bytes).unwrap();
        file.sync_all().unwrap();
        let file = fs::File::open(&path).unwrap();
        let before = file.metadata().unwrap();
        let mut heard = Vec::new();
        let done = pack(&file, 3, &mut |done| {
            heard.push(done);
            true
        });
        let after = file.metadata().unwrap();
        assert_eq!(fs::read(&path).unwrap(), bytes);
        for m in [&before, &after] {
            assert_eq!(m.len(), bytes.len() as u64);
        }
        assert_eq!(
            (before.ino(), before.mtime(), before.mtime_nsec()),
            (after.ino(), after.mtime(), after.mtime_nsec())
        );
        assert_eq!(
            (before.mode(), before.ctime(), before.ctime_nsec()),
            (after.mode(), after.ctime(), after.ctime_nsec())
        );
        if room != 0 || !is_on_btrfs(tmp.path()) {
            assert_eq!(done.unwrap(), 0);
            assert!(heard.is_empty());
            return;
        }
        assert_eq!(done.unwrap(), bytes.len() as u64);
        assert_eq!(heard, [8 << 20, 16 << 20, bytes.len() as u64]);
        let other = tmp.path().join("other");
        let reserve = |bytes: &[u8]| {
            let mut file = fs::File::create(&other).unwrap();
            let length = bytes.len() as i64;
            let room = unsafe { libc::fallocate(file.as_raw_fd(), 0, 0, length) };
            assert_eq!(room, 0);
            file.write_all(bytes).unwrap();
            file.sync_all().unwrap();
            fs::File::open(&other).unwrap()
        };
        // Where there is no memory to compress a piece in, Btrfs writes it
        // as it was. That is seldom so five times running.
        let mut file = file;
        for round in 1.. {
            file.sync_all().unwrap();
            if sys::lies_plainly(&file).unwrap().unwrap() < bytes.len() as u64 / 10 {
                break;
            }
            assert!(round < 5, "it lies there as it was written");
            file = reserve(&bytes);
            pack(&file, 3, &mut |_| true).unwrap();
        }
        // Once is enough.
        let again = pack(&file, 3, &mut |_| panic!("it is compressed already"));
        assert_eq!(again.unwrap(), 0);
        // And a stop is a stop.
        let file = reserve(&bytes);
        assert_eq!(pack(&file, 3, &mut |_| false).unwrap(), 8 << 20);
        assert_eq!(fs::read(&other).unwrap(), bytes);
        // What is packed already would not get any smaller.
        let mut packed = vec![0; bytes.len()];
        blake3::Hasher::new().finalize_xof().fill(&mut packed);
        let file = reserve(&packed);
        let done = pack(&file, 3, &mut |_| panic!("it does not shrink"));
        assert_eq!(done.unwrap(), 0);
    }

    /// Written again, it would take room of its own beside the other's.
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    #[test]
    fn a_program_that_shares_its_room_is_left_as_it_is() {
        use std::os::fd::AsRawFd;
        // From linux/fs.h.
        const CLONE: u64 = 0x4004_9409;
        let tmp = tempfile::tempdir().unwrap();
        if !is_on_btrfs(tmp.path()) {
            return;
        }
        let (one, two) = (tmp.path().join("one"), tmp.path().join("two"));
        fs::write(&one, "all the same\n".repeat(1 << 20)).unwrap();
        // What is compressed at once here has nothing to say.
        let from = fs::File::open(&one).unwrap();
        from.sync_all().unwrap();
        let to = fs::File::create(&two).unwrap();
        let cloned = unsafe { libc::ioctl(to.as_raw_fd(), CLONE as _, from.as_raw_fd()) };
        assert_eq!(cloned, 0);
        to.sync_all().unwrap();
        assert_eq!(sys::lies_plainly(&from).unwrap(), None);
        let done = pack(&from, 3, &mut |_| panic!("it is somebody else's too"));
        assert_eq!(done.unwrap(), 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_way_a_filesystem_compresses_is_in_its_options() {
        for (options, way) in [
            (&b"rw,compress=zstd:1,ssd"[..], Some(3)),
            (b"rw,compress-force=lzo", Some(2)),
            (b"compress=zlib:3,rw", Some(1)),
            (b"rw,ssd,space_cache=v2", None),
            (b"rw,compress=no", None),
        ] {
            assert_eq!(way_of(options), way, "{options:?}");
        }
        assert_eq!(unescape(br"/a\040b\134c\"), br"/a b\c\");
        assert_eq!(compression(Path::new("/proc")), None);
        assert_eq!(compression(Path::new("/no/such/directory")), None);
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
