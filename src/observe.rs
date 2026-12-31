//! Record which files a command reads, lists, runs and writes.
//!
//! The command runs under a seccomp filter that reports system calls that
//! open, examine, list, run, create or remove a path to a thread in this
//! process. A program canonicalizing a path can ask about each of its
//! prefixes. Keep these link probes separate from content reads. Calls continue
//! normally except when Cargo needs to recheck a freshness record, for
//! example in a nested build or after changing a selection. Only
//! Cargo's read-only open sees ENOENT. The observer records that read as
//! well. It includes what proc macros, linkers, assemblers and build scripts
//! open, which rustc's dep-info never mentions.
use crate::scan::Digest;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

/// The executable actually mapped by this process, even after an installation
/// replaces its name on disk.
#[cfg(target_os = "linux")]
pub fn parent(pid: u32) -> Option<u32> {
    // The command name in /proc/<pid>/stat can contain spaces,
    // parentheses and non-UTF-8 bytes. Only parse the fields after it.
    let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    let mut fields = stat.rsplit(|b| *b == b')').next()?.split(|b| *b == b' ');
    std::str::from_utf8(fields.nth(2)?).ok()?.parse().ok()
}

#[cfg(target_os = "linux")]
pub fn running(pid: u32) -> Option<(u64, u64)> {
    let meta = fs::metadata(format!("/proc/{pid}/exe")).ok()?;
    Some((meta.dev(), meta.ino()))
}

#[cfg(target_os = "linux")]
fn own_jato() -> Option<(u64, u64)> {
    static OWN: std::sync::OnceLock<Option<(u64, u64)>> = std::sync::OnceLock::new();
    *OWN.get_or_init(|| running(std::process::id()))
}

#[cfg(target_os = "linux")]
pub fn runs_this_jato(pid: u32) -> bool {
    own_jato().is_some_and(|own| running(pid) == Some(own))
}

/// Identity of a file's contents as far as the kernel can tell without
/// reading it. Two equal stamps taken at different times mean the bytes did
/// not change in between.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash, Default)]
pub struct Stamp {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime: i64,
    pub ctime: i64,
}

pub(crate) fn file_mode(meta: &fs::Metadata) -> u16 {
    (meta.mode() & 0o7777) as u16
}

impl Stamp {
    pub fn of(meta: &fs::Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.size(),
            mtime: meta.mtime() * 1_000_000_000 + meta.mtime_nsec(),
            ctime: meta.ctime() * 1_000_000_000 + meta.ctime_nsec(),
        }
    }

    /// Whether two looks at a file a moment apart saw the same contents.
    /// The change time alone moves when the file is given another name,
    /// as rustc does with a metadata file while other compilers read it.
    pub fn same_contents(&self, later: &Self) -> bool {
        (self.dev, self.ino, self.size, self.mtime)
            == (later.dev, later.ino, later.size, later.mtime)
    }
}

/// Git tells its own clean-up that a pack is wanted by giving it the time
/// of now, whenever it was about to write an object the pack holds: a
/// commit anywhere in a repository does it to files that a build started
/// in another worktree reads. A pack is written once, under another name,
/// and gets the checksum it ends with for its name. A file that still ends
/// with its name holds what it held.
fn touched_by_git(path: &Path, first: Stamp, now: Stamp) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let name = || {
        let name = path.file_name()?.to_str()?;
        name.strip_prefix("pack-")?.strip_suffix(".pack")
    };
    let Some(name) = name().filter(|name| {
        matches!(name.len(), 40 | 64)
            && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            && path
                .parent()
                .is_some_and(|dir| dir.ends_with("objects/pack"))
    }) else {
        return false;
    };
    let end = || -> io::Result<Vec<u8>> {
        let mut file = fs::File::open(path)?;
        file.seek(SeekFrom::End(-(name.len() as i64 / 2)))?;
        let mut end = Vec::with_capacity(name.len() / 2);
        file.read_to_end(&mut end)?;
        Ok(end)
    };
    (first.dev, first.ino, first.size) == (now.dev, now.ino, now.size)
        && end().is_ok_and(|end| {
            end.len() * 2 == name.len()
                && end
                    .iter()
                    .zip(name.as_bytes().chunks(2))
                    .all(|(byte, two)| format!("{byte:02x}").as_bytes() == two)
        })
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    File,
    Dir,
    Other,
    Absent,
    Failed(LookupError),
}

/// Failure to resolve a name can be an input in its own right. Keep
/// these separate from ENOENT, including when following a symlink.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum LookupError {
    Denied = 1,
    NotDirectory = 2,
    Loop = 3,
    Prohibited = 4,
    TooLong = 5,
}

impl LookupError {
    pub fn decode(tag: u8) -> anyhow::Result<Self> {
        Ok(match tag {
            1 => Self::Denied,
            2 => Self::NotDirectory,
            3 => Self::Loop,
            4 => Self::Prohibited,
            5 => Self::TooLong,
            _ => anyhow::bail!("invalid lookup failure"),
        })
    }
}

impl Kind {
    pub fn lookup_error(e: &io::Error) -> Option<Self> {
        Some(match e.raw_os_error()? {
            libc::ENOENT => Self::Absent,
            libc::EACCES => Self::Failed(LookupError::Denied),
            libc::ENOTDIR => Self::Failed(LookupError::NotDirectory),
            libc::ELOOP => Self::Failed(LookupError::Loop),
            libc::EPERM => Self::Failed(LookupError::Prohibited),
            libc::ENAMETOOLONG => Self::Failed(LookupError::TooLong),
            _ => return None,
        })
    }

    pub fn missing(self) -> bool {
        matches!(self, Self::Absent | Self::Failed(_))
    }
}

pub fn kind_of(meta: &fs::Metadata) -> Kind {
    if meta.is_file() {
        Kind::File
    } else if meta.is_dir() {
        Kind::Dir
    } else {
        Kind::Other
    }
}

/// What a name leads to. The kernel follows forty links on the way, and it
/// keeps its count when it starts a walk over, as it does where a name on
/// the way is replaced or forgotten meanwhile: a chain of more than twenty
/// links can be refused for too many, and refused again the next time it
/// is asked about. Such a refusal is not believed. The name is followed
/// one link at a time instead, which no walk has to start over for.
pub fn led_to(path: &Path) -> io::Result<fs::Metadata> {
    match fs::metadata(path) {
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => walked(path),
        answer => answer,
    }
}

/// As many links as the kernel follows on the way to one name.
const MOST_LINKS: usize = 40;

/// Follow a name as the kernel does, asking about one name at a time and
/// never through a link.
fn walked(path: &Path) -> io::Result<fs::Metadata> {
    use std::path::Component;
    let names = |path: &Path| -> Vec<OsString> {
        let mut names: Vec<_> = path
            .components()
            .filter_map(|c| match c {
                Component::Normal(name) => Some(name.to_owned()),
                Component::ParentDir => Some(OsString::from("..")),
                _ => None,
            })
            .collect();
        names.reverse();
        names
    };
    // Where the walk is: a directory reached through no link.
    let mut at = if path.is_absolute() {
        PathBuf::from("/")
    } else {
        PathBuf::from(".")
    };
    let mut rest = names(path);
    let mut followed = 0;
    let mut found = fs::symlink_metadata(&at)?;
    while let Some(name) = rest.pop() {
        if !found.is_dir() {
            return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
        }
        if name == ".." {
            // The directory above the one the walk is in, whatever links
            // led there.
            at = fs::canonicalize(&at)?;
            at.pop();
            found = fs::symlink_metadata(&at)?;
            continue;
        }
        let next = at.join(&name);
        let meta = fs::symlink_metadata(&next)?;
        if !meta.is_symlink() {
            at = next;
            found = meta;
            continue;
        }
        followed += 1;
        if followed > MOST_LINKS {
            return Err(io::Error::from_raw_os_error(libc::ELOOP));
        }
        let to = fs::read_link(&next)?;
        if to.as_os_str().is_empty() {
            return Err(io::Error::from_raw_os_error(libc::ENOENT));
        }
        if to.is_absolute() {
            at = PathBuf::from("/");
            found = fs::symlink_metadata(&at)?;
        }
        rest.extend(names(&to));
    }
    // A name that ends in a separator is a directory's.
    if path.as_os_str().as_bytes().ends_with(b"/") && !found.is_dir() {
        return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
    }
    Ok(found)
}

/// Evidence available only to the live supervisor. Keep this off
/// the common path for the many probes that never replace anything.
#[derive(Clone, Debug, Default)]
struct Replacement {
    /// First attempt to preserve this predecessor, for diagnostics only.
    /// A settled capture must never substitute for the probe below.
    capture: Option<&'static str>,
    /// Coarse stamps can describe more than one object. Remember even
    /// an unsuccessful attempt to capture the old digest.
    probe: Option<Option<Digest>>,
    /// Last unlink before the script recreated the parent directory.
    removed_at: u64,
    /// The first subsequent look at a replacement, while every later
    /// look agrees on one regular file.
    seen: Option<(u64, Stamp)>,
}

#[derive(Clone, Debug)]
pub struct Access {
    /// What the path led to the first time the command used it.
    pub kind: Kind,
    pub stamp: Option<Stamp>,
    replacement: Option<Box<Replacement>>,
    // Live attribution before the first replacement, never a reuse condition.
    mixed_owner: bool,
    /// The only other uses were readlink calls after the command itself
    /// removed or replaced this name. Local evidence for a live run only.
    pub(crate) links_after_cleanup: bool,
    /// How many names the file had then.
    pub links: u64,
    /// Permission bits of the referent on first observation.
    pub mode: u16,
    /// The target, if the path itself was a symbolic link.
    pub link: Option<PathBuf>,
    /// Opened for reading while it held what was there before the command.
    pub read: bool,
    /// Examined with stat, access or readlink before the command wrote it.
    pub probed: bool,
    /// Every observation was a readlink, including failed calls along
    /// the components of an absolute name during canonicalization.
    pub link_only: bool,
    /// A second lookup at any time, including when the path was first
    /// examined by the dynamic loader before the compiler started.
    pub repeated: bool,
    /// The process opened or probed this name from the filesystem root,
    /// independently of its working directory and directory descriptors.
    pub absolute_lookup: bool,
    /// Keep readlink separate. The compiler canonicalizes relative
    /// sources with absolute link probes on each path component.
    pub absolute_link: bool,
    /// An absolute lookup by a child, even if Cargo also used the same
    /// path. Cargo's own manifest and target discovery uses real paths.
    pub absolute_child: bool,
    /// Names and entry types at the first enumeration, excluding own writes.
    pub listing: Option<Vec<ListedEntry>>,
    pub executed: bool,
    /// What was there before the command was run, and not only what the
    /// command put there itself.
    ran_old: bool,
    /// Created, truncated, renamed into place or opened for writing.
    pub written: bool,
    /// The command made this file, or emptied it before writing. What it
    /// holds from then on did not come from outside.
    pub created: bool,
    /// Opened for writing while it still held earlier contents.
    pub updated: bool,
    pub removed: bool,
    /// The program attempted to remove this name before writing it.
    /// The result of unlink can matter even when it failed, or when
    /// the program subsequently created a file at the same path.
    pub tried_removal: bool,
    /// A create, link or move depended on the destination being absent.
    /// Removing the file again does not undo that observation.
    pub exclusive_create: bool,
    /// Only the command itself saw the old file, removed it and fully
    /// replaced it before handing it on to anything it started.
    pub replaced_alone: bool,
    /// Only Cargo running below a script saw this name before replacing
    /// it. A script can read the result after its child has finished.
    pub nested_cargo: bool,
    /// Every reader was the building Cargo or a script's Cargo acting
    /// on its own. Only a live observer can vouch for that.
    pub(crate) cargo_only: bool,
    /// Each of those Cargos was seen to be building. What one that lists
    /// a package or makes an archive reads of Git can be in its answer.
    pub(crate) build_only: bool,
    /// Only Cargo preparing a state directory or an unwrapped compiler
    /// working in its own. A script can use the very same names.
    pub(crate) state_only: bool,
    /// An open for reading apart from any open for update. Cargo can
    /// read settings from a file on which it also takes a lock.
    pub(crate) opened_for_read: bool,
    /// This output was linked into the compiler's private state.
    pub linked_to_state: bool,
    /// Nothing was there at first, and later something was that the
    /// command read without having written it.
    pub appeared: bool,
    /// Where those earlier contents were when the command started, if the
    /// command moved them here.
    pub origin: Option<PathBuf>,
    /// The command line of the program that wrote over what was there.
    pub writer: Option<Box<str>>,
    /// Used by a program other than the one the command itself is: one it
    /// started, or a part of it that was recorded apart.
    pub others: bool,
    /// Listed by such a program. What the command's own program lists and
    /// another only asks about was listed by the first alone.
    pub listed_by_others: bool,
    /// The programs the command started from the directory it was told to
    /// tell them apart in, a build's scripts, in whose doing the path was
    /// used: each by its number in `Report::programs`, from one.
    pub by: Vec<u16>,
    /// Used by a program that is neither the command's own nor part of
    /// what one of those did.
    pub stray: bool,
    /// The last of those programs to write here, if any did.
    pub wrote: u16,
    /// Read or listed by the command's own program, whoever else used it.
    pub own_read: bool,
    /// Written by the command's own program.
    pub own_wrote: bool,
    /// When the command first used the path and when it made the file its
    /// own, counted in the system calls reported until then. Zero for a
    /// file it never made.
    pub first: u64,
    pub made: u64,
    /// Last use so far, while observing a script and its tools together.
    /// Reports sent over the wire have no separate tool windows.
    last: u64,
}

/// The observer's event counter on either side of a nested compiler,
/// including one answered from the cache. The enclosing script waits
/// for its reply. Events inside the interval have no known order
/// relative to the compiler's own observations.
#[derive(Clone, Copy, Default)]
pub struct ToolWindow {
    pub before: u64,
    pub after: u64,
}

impl ToolWindow {
    /// Only an earlier, completed tool can supply another one's input.
    pub fn after_tool(self, writer: Self) -> bool {
        writer.after != 0 && writer.after < self.before
    }

    pub fn after_creation(self, access: &Access) -> bool {
        access.created && access.made != 0 && access.made <= self.before
    }

    /// A script can stat a compiler output and truncate or unlink it
    /// before writing a replacement. If the compiler had already finished
    /// when the script first looked, both the stat and the unlink concern
    /// the intermediate file. Keep the compiler's own conditions, including
    /// any earlier probe of the same name.
    pub fn supplied_probe(self, access: &Access) -> bool {
        self.after != 0
            && self.after < access.first
            && access.probed
            && access.first < access.made
            && access.created
            && access.kind == Kind::File
            && access.links == 1
            && access.link.is_none()
            && access.origin.is_none()
            && !access.read
            && !access.updated
            && !access.executed
            && !access.removed
            && !access.exclusive_create
            && !access.appeared
    }

    /// A compiler can write into a directory its parent script has
    /// emptied and made again. We still check the old file, the listing
    /// and every sibling. A plain unlink by itself proves no ordering.
    pub fn repopulates(self, a: &Access, parent: &Access) -> bool {
        let (Some(file), Some(dir)) = (&a.replacement, &parent.replacement) else {
            return false;
        };
        a.removed
            && a.tried_removal
            && a.kind == Kind::File
            && a.links == 1
            && a.link.is_none()
            && a.origin.is_none()
            && !a.written
            && !a.read
            && !a.executed
            && !a.updated
            && (!a.appeared || file.seen.is_some_and(|(when, _)| when > self.after))
            && !a.exclusive_create
            && !a.nested_cargo
            && !a.own_read
            && !a.own_wrote
            && a.by == parent.by
            && file.removed_at != 0
            && file.removed_at < dir.removed_at
            && parent.tried_removal
            && dir.removed_at < parent.made
            && parent.kind == Kind::Dir
            && parent.listing.is_some()
            && self.after_creation(parent)
            && self.before <= self.after
    }

    /// A failed flag probe can ask readlink about a regular file.
    /// One such call before the first compiler has the same answer
    /// whenever that compiler's original file condition holds. The
    /// caller must retain that condition on the enclosing record.
    pub fn earlier_link_probe(self, a: &Access) -> bool {
        a.first != 0
            && a.first < self.before
            && self.before <= self.after
            && a.kind == Kind::File
            && a.links == 1
            && a.link.is_none()
            && a.origin.is_none()
            && a.probed
            && a.link_only
            && !a.repeated
            && !a.read
            && !a.written
            && !a.executed
            && !a.removed
            && !a.tried_removal
            && !a.exclusive_create
            && !a.appeared
            && !a.updated
            && !a.nested_cargo
    }

    /// A nested tool can overwrite a name that its parent had already
    /// examined. Only a use strictly after the reply can be attributed
    /// to this output. A prior creation by the parent has its own guard.
    pub fn prior_absence(
        self,
        access: &Access,
        path: &Path,
        script: &Path,
    ) -> Result<bool, String> {
        if (self.after != 0 && access.first > self.after) || self.after_creation(access) {
            return Ok(false);
        }
        if access.kind == Kind::Absent && access.link.is_none() && !access.appeared {
            return Ok(true);
        }
        Err(format!(
            "`{}` examined {} before a nested compiler replaced it",
            script.display(),
            path.display()
        ))
    }

    /// A search such as __has_include can find nothing and still
    /// succeed. Generating that header later cannot hide the search.
    pub fn input_before_write(
        self,
        access: &Access,
        missing: bool,
        path: &Path,
        script: &Path,
    ) -> Result<bool, String> {
        if self.after_creation(access) {
            return Ok(false);
        }
        if missing && self.after != 0 && self.after < access.made && access.link.is_none() {
            return Ok(true);
        }
        Err(format!(
            "`{}` replaced a nested compiler input at {}",
            script.display(),
            path.display()
        ))
    }

    pub fn in_scratch_dir(self, dir: &Access) -> bool {
        dir.kind == Kind::Absent
            && dir.link.is_none()
            && dir.written
            && self.after_creation(dir)
            && dir.exclusive_create
            && dir.removed
            && !dir.appeared
    }
}

impl Access {
    pub(crate) fn replacement_owner(
        &self,
        build: bool,
        tool: bool,
        programs: &[PathBuf],
    ) -> &'static str {
        if self.mixed_owner || self.by.len() > 1 || (self.own_wrote && self.others) {
            "mixed"
        } else if tool {
            "tool"
        } else if !build {
            "unknown"
        } else if self.nested_cargo {
            "nested_cargo"
        } else if self.own_wrote {
            "cargo"
        } else if !self.stray
            && self.by.as_slice() == [self.wrote]
            && programs
                .get(usize::from(self.wrote).wrapping_sub(1))
                .is_some()
        {
            "script"
        } else {
            "unknown"
        }
    }

    /// Whether the regular file found here holds what it held then, which
    /// is asked once the command has ended. rustc and Cargo give a finished
    /// file a second name, which moves its change time and nothing else.
    /// In the target directory of a pipelined build Cargo can take that
    /// name away again, and the number of names is what it was.
    pub(crate) fn still_holds(&self, path: &Path, now: &fs::Metadata, in_target: bool) -> bool {
        use std::os::unix::fs::MetadataExt;
        let Some(first) = self.stamp else {
            return false;
        };
        let stamp = Stamp::of(now);
        if stamp == first {
            return true;
        }
        let library = || {
            matches!(
                path.extension().and_then(OsStr::to_str),
                Some("rmeta" | "rlib" | "so")
            )
        };
        let renamed = first.same_contents(&stamp)
            && (now.nlink() != self.links
                || (in_target && stamp.ctime >= first.ctime && library()));
        (renamed || touched_by_git(path, first, stamp)) && file_mode(now) == self.mode
    }

    /// Retry a checked read only when Git may have touched the same pack.
    /// Each attempt still checks its own starting stamp against the read.
    pub(crate) fn retry_git_pack<T>(
        &self,
        path: &Path,
        stamp: Stamp,
        in_target: bool,
        mut read: impl FnMut(Stamp) -> io::Result<T>,
    ) -> io::Result<T> {
        let mut last = stamp;
        let mut result = read(last);
        for _ in 0..3 {
            if result.is_ok() {
                break;
            }
            let Ok(meta) = fs::metadata(path) else {
                break;
            };
            let now = Stamp::of(&meta);
            if now == last
                || file_mode(&meta) != self.mode
                || !touched_by_git(path, stamp, now)
                || !self.still_holds(path, &meta, in_target)
            {
                break;
            }
            last = now;
            result = read(last);
        }
        result
    }

    /// A name that the Cargo of one build script took from the file that
    /// had it and gave to another file as its second, after it alone had
    /// asked about the old file or opened it: Cargo opens a name it is
    /// about to give away to see whether it is the same file already.
    /// Nobody ran the old file, and nothing else of the build saw it. The
    /// script may run the new one: it would have found the same file under
    /// a name that nothing had before.
    pub(crate) fn linked_anew_by_nested_cargo(&self, now: &fs::Metadata) -> bool {
        use std::os::unix::fs::MetadataExt;
        self.nested_cargo
            && self.kind == Kind::File
            && self.link.is_none()
            && self.origin.is_none()
            && matches!(self.links, 1 | 2)
            && self.created
            && self.tried_removal
            && !self.removed
            && !self.appeared
            && !self.updated
            && !self.exclusive_create
            && !self.ran_old
            && !self.stray
            && !self.own_read
            && !self.own_wrote
            && self.first < self.made
            && self.by.as_slice() == [self.wrote]
            && now.is_file()
            && now.nlink() == 2
    }

    pub(crate) fn linked_anew_by_nested_cargo_at(&self, now: &io::Result<fs::Metadata>) -> bool {
        now.as_ref()
            .is_ok_and(|meta| self.linked_anew_by_nested_cargo(meta))
    }

    /// A file that the Cargo of one build script asked about and removed,
    /// which nobody read, ran, wrote or changed under that name before it
    /// went, and where a file is now. Only Cargo's link to a program or
    /// rustc's link to its own metadata can account for a second name.
    pub(crate) fn taken_away_unread(&self, now: &fs::Metadata, second_name: bool) -> bool {
        use std::os::unix::fs::MetadataExt;
        self.nested_cargo
            && self.kind == Kind::File
            && self.link.is_none()
            && self.origin.is_none()
            && matches!(self.links, 1 | 2)
            && self.removed
            && self.tried_removal
            && !self.read
            && !self.executed
            && !self.written
            && !self.updated
            && !self.exclusive_create
            && !self.stray
            && !self.own_read
            && !self.own_wrote
            && self.by.len() == 1
            && now.is_file()
            && (now.nlink() == 1 || (now.nlink() == 2 && second_name))
    }

    /// A Cargo that one build script started wrote this file anew, whole
    /// and under its one name. Either it alone read or asked about the
    /// old file, or its first act there was to unlink the file, as with
    /// saved compiler warnings. A read and a removal together still
    /// leave the build out.
    pub(crate) fn rewritten_whole_by_nested_cargo(&self) -> bool {
        self.nested_cargo && self.rewritten_whole_by_one_script()
    }

    /// A script or one of its tools read a file before overwriting it
    /// directly or renaming a new file over it. Keep unlink separate.
    pub(crate) fn read_then_replaced_by_one_script(&self) -> bool {
        !self.nested_cargo
            && self.read
            && self.written
            && self.wrote != 0
            && !self.mixed_owner
            && self.rewritten_whole_by_one_script()
    }

    fn rewritten_whole_by_one_script(&self) -> bool {
        self.kind == Kind::File
            && self.link.is_none()
            && self.origin.is_none()
            && self.created
            && !self.updated
            && !self.exclusive_create
            && !self.removed
            && !self.appeared
            && (!self.tried_removal
                || (self.nested_cargo && !self.read && !self.probed && !self.mixed_owner))
            && !self.executed
            && !self.stray
            && !self.own_read
            && !self.own_wrote
            && self.first < self.made
            && self.by.as_slice() == [self.wrote]
            && self.links == 1
    }

    /// One build script, with what it started, read this file and then
    /// wrote to it under its one name. Nothing else of the build examined
    /// it, and it was neither moved there nor run.
    pub(crate) fn changed_outside_by_one_script(&self) -> bool {
        self.read && self.changed_by_one_script()
    }

    /// An in-place write can be an append without a read. It still
    /// depends on the old file, even if we cannot compare its bytes.
    pub(crate) fn updated_by_one_script(&self) -> bool {
        self.written
            && self.updated
            && !self.created
            && !self.exclusive_create
            && !self.tried_removal
            && !self.nested_cargo
            && !self.mixed_owner
            && self.changed_by_one_script()
    }

    fn changed_by_one_script(&self) -> bool {
        self.kind == Kind::File
            && self.link.is_none()
            && self.origin.is_none()
            && !self.removed
            && !self.appeared
            && !self.executed
            && !self.stray
            && !self.own_read
            && !self.own_wrote
            && self.wrote != 0
            && self.by.as_slice() == [self.wrote]
            && self.links == 1
    }

    pub(crate) fn capture_outcome(&self) -> &'static str {
        self.replacement
            .as_ref()
            .and_then(|r| r.capture)
            .unwrap_or("no_attempt")
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn note_capture(&mut self, result: Result<Digest, &'static str>) -> Option<Digest> {
        if matches!(result, Err("no_attempt")) {
            return None;
        }
        self.replacement
            .get_or_insert_with(Default::default)
            .capture
            .get_or_insert(result.err().unwrap_or("captured"));
        result.ok()
    }

    pub(crate) fn probe_snapshot(&self) -> Option<Option<Digest>> {
        self.replacement.as_ref()?.probe
    }

    pub(crate) fn reappearance(&self) -> Option<(u64, Stamp)> {
        self.replacement.as_ref()?.seen
    }

    fn remember_probe(&mut self, digest: Option<Digest>) {
        self.replacement.get_or_insert_with(Default::default).probe = Some(digest);
    }

    /// Recheck the exact failure before publishing, or at compiler
    /// exit for a unit recorded asynchronously. An intermediate link
    /// cannot make a changed error equivalent to the old lookup.
    pub fn same_miss(&self, path: &Path, now: &io::Result<fs::Metadata>) -> bool {
        let error = match (now, &self.link) {
            (Err(e), None) => Kind::lookup_error(e),
            (Ok(meta), Some(link))
                if meta.is_symlink() && fs::read_link(path).is_ok_and(|to| to == *link) =>
            {
                led_to(path).err().as_ref().and_then(Kind::lookup_error)
            }
            _ => None,
        };
        error == Some(self.kind)
    }

    /// Cargo walks manifests and targets by their actual location. The
    /// caller outside Cargo may instead have used a fixed path.
    pub fn absolute_input(&self, root: u8, cargo: bool, compiler: bool) -> bool {
        matches!(root, crate::roots::WORK | crate::roots::TARGET)
            && !self.created
            && if cargo {
                self.absolute_child
            } else {
                self.absolute_lookup
                    || self.absolute_link
                        && (!compiler
                            || self.link.is_some()
                            || self.kind.missing()
                            || self.kind == Kind::File && self.link_only)
            }
    }

    /// The placed digest of an incremental archive ignores the compiler's
    /// session in its member names. A script can read those bytes too.
    /// Check the original bytes even for a relative name and keep that
    /// check in the target directory where it applies.
    pub(crate) fn reads_archive(&self, root: u8, path: &Path) -> bool {
        root == crate::roots::TARGET
            && self.read
            && self.kind == Kind::File
            && !self.created
            && !self.written
            && !self.removed
            && path.extension() == Some(OsStr::new("rlib"))
    }

    /// Cargo looks for these files by name and asks no more than
    /// whether each is there. The package description says which ones
    /// it found, even when nobody reads them.
    pub(crate) fn cargo_target_probe(&self, root: u8, path: &Path) -> bool {
        self.cargo_only
            && !self.build_only
            && root == crate::roots::WORK
            && self.probed
            && !self.read
            && !self.executed
            && !self.written
            && !self.removed
            && match path.file_name().and_then(OsStr::to_str) {
                // A directory below src/bin, examples, tests or benches
                // is a target where it has a main.rs.
                Some("build.rs" | "main.rs") => true,
                Some("lib.rs") => path.ends_with("src/lib.rs"),
                // Named in the description where the manifest doesn't.
                Some("README.md" | "README.txt" | "README") => true,
                _ => false,
            }
    }

    /// A listing away from the target and its ancestors can be
    /// checked under both names. Otherwise each check would have
    /// to exclude a different set of the command's own outputs.
    pub fn can_check_both(&self, root: u8, path: &Path, roots: &crate::roots::Roots) -> bool {
        self.link.is_none()
            && (self.listing.is_none()
                || (root == crate::roots::WORK
                    && roots
                        .path(crate::roots::TARGET)
                        .is_none_or(|t| !t.starts_with(path))))
            && !self.written
            && !self.removed
    }

    /// Never recheck a path or spend more of the shared budget to explain it.
    pub(crate) fn update_detail(&self, scope: &'static str, proof: &'static str) -> String {
        if !self.updated {
            return String::new();
        }
        let bytes = self
            .stamp
            .map_or_else(|| "?".to_owned(), |s| s.size.to_string());
        format!(" (old_bytes={bytes} scope={scope} proof={proof})")
    }

    /// Opening a file read-write need not change it. If the metadata
    /// still matches, explain which evidence was missing.
    pub(crate) fn read_write_decline(
        &self,
        writer: &str,
        path: &Path,
        now: &std::io::Result<std::fs::Metadata>,
        report: &Report,
        detail: String,
    ) -> String {
        if self.updated
            && !self.created
            && !self.removed
            && let Some(stamp) = self.stamp
            && now
                .as_ref()
                .is_ok_and(|m| m.is_file() && Stamp::of(m) == stamp)
        {
            let reason = if report.predecessors.contains_key(&stamp) {
                "could not confirm the file stayed unchanged"
            } else {
                "no initial digest for comparison"
            };
            return format!(
                "{writer} read {} and opened it for update ({reason}){detail}",
                path.display()
            );
        }
        format!(
            "{writer} changed {}, which had been read{detail}",
            path.display()
        )
    }

    /// A script can create a file without probing it, then remove it.
    /// A hit must not leave an earlier file at that name.
    pub fn temporary_output(&self, now: &std::io::Result<std::fs::Metadata>) -> bool {
        self.created
            && self.removed
            && now
                .as_ref()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    }

    /// A caller can test a name, create a temporary file there and
    /// remove it. The answer still depends on the initial absence.
    pub fn probed_before_creation(&self) -> bool {
        self.kind == Kind::Absent && self.probed && self.first < self.made
    }

    /// Take in what a part of the command did with the same path under a
    /// record of its own, as if the command had done it all itself.
    ///
    /// Where the order of two things cannot be told from the two records,
    /// the one that keeps more of what was there from outside is assumed.
    pub fn absorb(&mut self, part: Access) {
        // Whichever looked first saw what was there before the command.
        let (mut whole, later) = if part.first < self.first {
            (part, self.clone())
        } else {
            (self.clone(), part)
        };
        // What the later one found was the command's own work only if the
        // file had been made by then. Similarly, if the earlier part removed
        // the path and the later part observed it absent, the later probe only
        // saw the command's own removal, not what was on disk before.
        let own = whole.created && whole.made <= later.first;
        // A later reader of our own output does not own the old file.
        if !own || later.removed || later.written {
            whole.mixed_owner = true;
        }
        let saw_own_removal =
            whole.removed && !whole.created && later.kind == Kind::Absent && !later.appeared;
        if later.removed || later.written {
            whole.nested_cargo = false;
            if let Some(r) = whole.replacement.as_mut() {
                r.removed_at = 0;
            }
        }
        if !own {
            // A script can stat the file first and its child can take
            // the snapshot just before replacement. Keep that attempt,
            // including failure, with the earliest probe. A different
            // predecessor or overlapping writes give no such proof.
            if let Some(r) = &later.replacement {
                let same = !whole.written
                    && !whole.removed
                    && whole.kind == later.kind
                    && whole.stamp == later.stamp
                    && whole.mode == later.mode
                    && whole.links == later.links
                    && whole.link == later.link;
                if let Some(outcome) = r.capture {
                    let capture = &mut whole
                        .replacement
                        .get_or_insert_with(Default::default)
                        .capture;
                    *capture = Some(if same && whole.stamp.is_some() && capture.is_none() {
                        outcome
                    } else {
                        "conflict"
                    });
                }
                if let Some(mut snapshot) = r.probe {
                    if !same || whole.probe_snapshot().is_some() {
                        snapshot = None;
                    }
                    whole.remember_probe(snapshot);
                }
            }
            whole.replaced_alone = false;
            whole.nested_cargo = false;
            whole.read |= later.read;
            whole.ran_old |= later.ran_old;
            whole.tried_removal |= later.tried_removal;
            whole.exclusive_create |= later.exclusive_create;
            if !saw_own_removal {
                whole.probed |= later.probed;
            }
            if later.appeared
                && let Some(r) = whole.replacement.as_mut()
            {
                r.seen = None;
            }
            whole.appeared |= later.appeared;
            whole.updated |= later.updated;
            if whole.listing.is_none() {
                whole.listing = later.listing;
            }
            if later.created && !whole.created {
                whole.created = true;
                whole.made = later.made;
            }
        }
        whole.absolute_lookup |= later.absolute_lookup;
        whole.absolute_link |= later.absolute_link;
        whole.absolute_child |= later.absolute_child;
        whole.link_only &= later.link_only;
        whole.repeated = true;
        whole.executed |= later.executed;
        whole.written |= later.written;
        // Whether it is there now says which of the two acted last.
        whole.removed |= later.removed;
        if whole.origin.is_none() {
            whole.origin = later.origin;
        }
        if whole.writer.is_none() {
            whole.writer = later.writer;
        }
        whole.cargo_only &= later.cargo_only;
        whole.build_only &= later.build_only;
        whole.state_only &= later.state_only;
        whole.opened_for_read |= later.opened_for_read;
        whole.others |= later.others;
        whole.listed_by_others |= later.listed_by_others;
        for program in later.by {
            if !whole.by.contains(&program) {
                whole.by.push(program);
            }
        }
        whole.stray |= later.stray;
        whole.links_after_cleanup = false;
        whole.own_read |= later.own_read;
        whole.own_wrote |= later.own_wrote;
        whole.last = whole.last.max(later.last);
        if later.wrote != 0 {
            whole.wrote = later.wrote;
        }
        *self = whole;
    }
}

impl Report {
    /// Take in the record of a part of the command that was kept apart,
    /// which ran in the doing of the program numbered `under`, or of none.
    pub fn absorb(&mut self, part: Report, under: u16) {
        self.predecessors.extend(part.predecessors);
        self.cargo_links.extend(part.cargo_links);
        for (path, mut access) in part.paths {
            // A replacement in a child is never the parent's own.
            access.replaced_alone = false;
            access.links_after_cleanup = false;
            if under == 0 {
                access.stray = true;
            } else {
                access.stray = false;
                access.by = vec![under];
                if access.written {
                    access.wrote = under;
                }
            }
            match self.paths.get_mut(&path) {
                Some(known) => {
                    known.absorb(access);
                    if known.removed && fs::symlink_metadata(&path).is_ok() {
                        known.removed = false;
                    }
                }
                None => drop(self.paths.insert(path, access)),
            }
        }
        self.network |= part.network;
        self.sockets.extend(part.sockets);
        self.sockets.truncate(64);
        if self.incomplete.is_none() {
            self.incomplete = part.incomplete;
        }
        self.survivors |= part.survivors;
        self.noted += part.noted;
        for (call, count) in part.reported {
            *self.reported.entry(call).or_default() += count;
        }
    }
}

/// Only live compiler reports share the event counter. Never import a
/// directory lifetime from a wrapper, a different build or a cache hit.
#[derive(Clone, Copy, Debug)]
pub(crate) enum DirectoryAttempt {
    Creating,
    Occupied {
        at: u64,
        id: (u64, u64),
    },
    Removing {
        start: u64,
        end: u64,
        id: (u64, u64),
    },
}

impl DirectoryAttempt {
    pub(crate) fn supplied(self, other: Self) -> bool {
        matches!(
            (self, other),
            (Self::Removing { start, end, id }, Self::Occupied { at, id: seen })
                if start != 0 && start < at && at < end && id == seen
        )
    }
}

#[derive(Default, Debug)]
pub struct Report {
    #[cfg(target_os = "linux")]
    pub(crate) nested_runs: Option<Box<crate::scripts_cache::nested::Runs>>,
    /// A live script examined a tool's output while that tool was
    /// running. Only the script recorder needs this name.
    pub(crate) during_tool: Option<PathBuf>,
    pub(crate) directories: HashMap<PathBuf, DirectoryAttempt>,
    /// Directories a program could not make because each was there, where
    /// nothing had looked before. Like `directories` never sent across the
    /// wire: see [`Report::forget_taken_names`].
    refused: HashSet<PathBuf>,
    pub paths: HashMap<PathBuf, Access>,
    /// A test can ask about a symlink itself, even one with no referent.
    /// Like the test observer, these stamps stay local to the runner.
    pub(crate) test_links: HashMap<PathBuf, (Stamp, u64, u16)>,
    /// Private library directories that only the dynamic loader has probed.
    pub(crate) test_loader_dirs: HashSet<PathBuf>,
    /// The stamp cache retains only the latest digest for an inode. Keep
    /// the earlier digest here until the whole build is recorded. Only
    /// the supervisor captures these, never a wrapper sending a report.
    pub(crate) predecessors: HashMap<Stamp, Digest>,
    /// Live reports use the supervisor's allowance. Like the original
    /// digests this is never supplied by a wrapper across the wire.
    pub(crate) update_budget: Option<Arc<crate::cas::UpdateBudget>>,
    /// Cargo can publish a compiler output under a second name, even
    /// when a script runs that Cargo. Only the live recorder uses these.
    pub(crate) cargo_links: HashSet<PathBuf>,
    /// The command used a network address or opened a datagram socket.
    pub network: bool,
    /// Unix sockets the command connected to, and the command line of the
    /// program that did.
    pub sockets: Vec<(PathBuf, String)>,
    /// Why the record cannot be trusted to be complete, if it cannot.
    pub incomplete: Option<String>,
    /// A program the command started was still running when it exited.
    pub survivors: bool,
    pub events: u64,
    /// How many of the command's file calls it told of itself, without
    /// waiting to be asked. See `fast/shim.rs`.
    pub noted: u64,
    /// How many calls of each kind the kernel reported, by call number.
    pub reported: std::collections::BTreeMap<u32, u64>,
    /// How many waits for a file to be safe on the disk were spared.
    pub syncs_skipped: u64,
    /// Names used directly inside the directory `Config::state` names.
    pub state: std::collections::BTreeSet<OsString>,
    /// The programs the command started from the directory
    /// `Config::programs_in` names, in the order it started them.
    pub programs: Vec<PathBuf>,
    /// Whether `Kind::Absent` paths were already verified still-absent right
    /// when the observed command exited (before waking Cargo asynchronously).
    pub absent_verified: bool,
}

impl Report {
    /// rustc gives a directory for its temporary files a name of its own:
    /// six letters at random after `rustc` or `rmeta`. Two compilers that
    /// begin to draw in the same instant draw the same letters. The second
    /// is refused the name, takes another and never looks at the first
    /// again, which is gone as soon as the other compiler is done. Which
    /// names were free says nothing about what it made, and a record that
    /// asked for that directory would never hold again.
    pub(crate) fn forget_taken_names(&mut self) {
        fn drawn(path: &Path) -> Option<(&Path, &[u8])> {
            let (kind, letters) = path.file_name()?.as_bytes().split_at_checked(5)?;
            (matches!(kind, b"rustc" | b"rmeta")
                && letters.len() == 6
                && letters.iter().all(u8::is_ascii_alphanumeric))
            .then_some((path.parent()?, kind))
        }
        for path in std::mem::take(&mut self.refused) {
            let Some(name) = drawn(&path) else { continue };
            let left_alone = self.paths.get(&path).is_some_and(|a| {
                a.kind == Kind::Dir
                    && a.link.is_none()
                    && a.listing.is_none()
                    && !(a.repeated || a.read || a.executed || a.written || a.removed)
            });
            let took_another = left_alone
                && self.paths.iter().any(|(other, a)| {
                    a.kind == Kind::Absent
                        && a.exclusive_create
                        && a.created
                        && a.removed
                        && drawn(other) == Some(name)
                });
            if took_another {
                self.paths.remove(&path);
                self.directories.remove(&path);
            }
        }
    }

    /// Serialize this report to `w` for forwarding from a compiler wrapper to
    /// an unwatched build supervisor.
    pub fn encode(&self, w: &mut crate::wire::Writer) {
        w.0.push(self.network.into());
        w.0.push(self.survivors.into());
        w.0.push(self.absent_verified.into());
        w.number(self.events);
        w.number(self.noted);
        w.optional(self.incomplete.as_deref().map(str::as_bytes));
        w.number(self.sockets.len() as u64);
        for (path, caller) in &self.sockets {
            w.bytes(path.as_os_str().as_bytes());
            w.bytes(caller.as_bytes());
        }
        // An earlier wrapper expects an empty list here in compiler
        // and script reports. Keep the following fields at the same offsets.
        w.number(0);
        w.number(self.reported.len() as u64);
        for (&call, &count) in &self.reported {
            w.number(u64::from(call));
            w.number(count);
        }
        w.number(self.state.len() as u64);
        for name in &self.state {
            w.bytes(name.as_bytes());
        }
        w.number(self.programs.len() as u64);
        for prog in &self.programs {
            w.bytes(prog.as_os_str().as_bytes());
        }
        w.number(self.paths.len() as u64);
        for (path, a) in &self.paths {
            w.bytes(path.as_os_str().as_bytes());
            let kind_byte: u8 = match a.kind {
                Kind::File => 0,
                Kind::Dir => 1,
                Kind::Other => 2,
                Kind::Absent => 3,
                Kind::Failed(_) => 4,
            };
            w.0.push(kind_byte);
            if let Kind::Failed(code) = a.kind {
                w.0.push(code as u8);
            }
            let mut flags: u32 = 0;
            if a.read {
                flags |= 1 << 0;
            }
            if a.probed {
                flags |= 1 << 1;
            }
            if a.executed {
                flags |= 1 << 2;
            }
            if a.written {
                flags |= 1 << 3;
            }
            if a.created {
                flags |= 1 << 4;
            }
            if a.updated {
                flags |= 1 << 5;
            }
            if a.removed {
                flags |= 1 << 6;
            }
            if a.appeared {
                flags |= 1 << 7;
            }
            if a.others {
                flags |= 1 << 8;
            }
            if a.listed_by_others {
                flags |= 1 << 9;
            }
            if a.stray {
                flags |= 1 << 10;
            }
            if a.own_read {
                flags |= 1 << 11;
            }
            if a.own_wrote {
                flags |= 1 << 12;
            }
            if a.stamp.is_some() {
                flags |= 1 << 13;
            }
            if a.listing.is_some() {
                flags |= 1 << 14;
            }
            if a.tried_removal {
                flags |= 1 << 15;
            }
            if a.replaced_alone {
                flags |= 1 << 16;
            }
            if a.exclusive_create {
                flags |= 1 << 17;
            }
            if a.linked_to_state {
                flags |= 1 << 18;
            }
            if a.link_only {
                flags |= 1 << 19;
            }
            if a.repeated {
                flags |= 1 << 20;
            }
            if a.absolute_lookup {
                flags |= 1 << 21;
            }
            if a.absolute_link {
                flags |= 1 << 23;
            }
            if a.nested_cargo {
                flags |= 1 << 24;
            }
            // A report without this bit, as an earlier Jato writes one, says
            // of whatever was run that the old file may have been.
            if a.executed && !a.ran_old {
                flags |= 1 << 25;
            }
            if a.absolute_child {
                flags |= 1 << 22;
            }
            w.number(u64::from(flags));
            if let Some(s) = a.stamp {
                w.number(s.dev);
                w.number(s.ino);
                w.number(s.size);
                w.number(s.mtime as u64);
                w.number(s.ctime as u64);
            }
            w.number(a.links);
            w.number(u64::from(a.mode));
            w.optional(a.link.as_deref().map(|p| p.as_os_str().as_bytes()));
            if let Some(names) = &a.listing {
                w.number(names.len() as u64);
                for entry in names {
                    w.bytes(entry.name.as_bytes());
                    w.number(u64::from(entry.kind));
                }
            }
            w.optional(a.origin.as_deref().map(|p| p.as_os_str().as_bytes()));
            w.optional(a.writer.as_deref().map(str::as_bytes));
            w.number(a.by.len() as u64);
            for &b in &a.by {
                w.number(u64::from(b));
            }
            w.number(u64::from(a.wrote));
            w.number(a.first);
            w.number(a.made);
        }
    }

    pub fn decode(r: &mut crate::wire::Reader<'_>) -> anyhow::Result<Self> {
        let mut rep = Self {
            network: r.byte()? != 0,
            survivors: r.byte()? != 0,
            absent_verified: r.byte()? != 0,
            events: r.number()?,
            noted: r.number()?,
            incomplete: r
                .optional()?
                .map(|b| String::from_utf8_lossy(b).into_owned()),
            ..Self::default()
        };
        let n_sockets = r.count()?;
        rep.sockets.reserve(n_sockets.min(64));
        for _ in 0..n_sockets {
            let p = PathBuf::from(OsString::from_vec(r.bytes()?.to_vec()));
            let c = String::from_utf8_lossy(r.bytes()?).into_owned();
            rep.sockets.push((p, c));
        }
        anyhow::ensure!(
            r.count()? == 0,
            "unexpected socket data in a compiler or script report"
        );
        for _ in 0..r.count()? {
            let call = r.number()? as u32;
            let count = r.number()?;
            rep.reported.insert(call, count);
        }
        for _ in 0..r.count()? {
            rep.state.insert(OsString::from_vec(r.bytes()?.to_vec()));
        }
        for _ in 0..r.count()? {
            rep.programs
                .push(PathBuf::from(OsString::from_vec(r.bytes()?.to_vec())));
        }
        let n_paths = r.count()?;
        rep.paths.reserve(n_paths.min(400_000));
        for _ in 0..n_paths {
            let path = PathBuf::from(OsString::from_vec(r.bytes()?.to_vec()));
            let kind = match r.byte()? {
                0 => Kind::File,
                1 => Kind::Dir,
                2 => Kind::Other,
                3 => Kind::Absent,
                4 => Kind::Failed(LookupError::decode(r.byte()?)?),
                _ => anyhow::bail!("invalid access kind"),
            };
            let flags = r.number()? as u32;
            let stamp = if flags & (1 << 13) != 0 {
                Some(Stamp {
                    dev: r.number()?,
                    ino: r.number()?,
                    size: r.number()?,
                    mtime: r.number()? as i64,
                    ctime: r.number()? as i64,
                })
            } else {
                None
            };
            let links = r.number()?;
            let mode = u16::try_from(r.number()?)?;
            let link = r
                .optional()?
                .map(|b| PathBuf::from(OsString::from_vec(b.to_vec())));
            let listing = if flags & (1 << 14) != 0 {
                let n = r.count()?;
                let mut names = Vec::with_capacity(n.min(100_000));
                for _ in 0..n {
                    names.push(ListedEntry {
                        name: OsString::from_vec(r.bytes()?.to_vec()),
                        kind: u8::try_from(r.number()?)?,
                    });
                }
                Some(names)
            } else {
                None
            };
            let origin = r
                .optional()?
                .map(|b| PathBuf::from(OsString::from_vec(b.to_vec())));
            let writer = r
                .optional()?
                .map(|b| String::from_utf8_lossy(b).into_owned().into_boxed_str());
            let n_by = r.count()?;
            let mut by = Vec::with_capacity(n_by.min(64));
            for _ in 0..n_by {
                by.push(r.number()? as u16);
            }
            let wrote = r.number()? as u16;
            let first = r.number()?;
            let made = r.number()?;
            rep.paths.insert(
                path,
                Access {
                    kind,
                    replacement: None,
                    mixed_owner: false,
                    links_after_cleanup: false,
                    stamp,
                    links,
                    mode,
                    link,
                    read: flags & (1 << 0) != 0,
                    probed: flags & (1 << 1) != 0,
                    link_only: flags & (1 << 19) != 0,
                    repeated: flags & (1 << 20) != 0,
                    absolute_lookup: flags & (1 << 21) != 0,
                    absolute_link: flags & (1 << 23) != 0,
                    absolute_child: flags & (1 << 22) != 0,
                    listing,
                    executed: flags & (1 << 2) != 0,
                    ran_old: flags & (1 << 2) != 0 && flags & (1 << 25) == 0,
                    written: flags & (1 << 3) != 0,
                    created: flags & (1 << 4) != 0,
                    updated: flags & (1 << 5) != 0,
                    removed: flags & (1 << 6) != 0,
                    appeared: flags & (1 << 7) != 0,
                    origin,
                    writer,
                    others: flags & (1 << 8) != 0,
                    listed_by_others: flags & (1 << 9) != 0,
                    by,
                    stray: flags & (1 << 10) != 0,
                    wrote,
                    own_read: flags & (1 << 11) != 0,
                    own_wrote: flags & (1 << 12) != 0,
                    tried_removal: flags & (1 << 15) != 0,
                    exclusive_create: flags & (1 << 17) != 0,
                    replaced_alone: flags & (1 << 16) != 0,
                    nested_cargo: flags & (1 << 24) != 0,
                    cargo_only: false,
                    build_only: false,
                    state_only: false,
                    opened_for_read: false,
                    linked_to_state: flags & (1 << 18) != 0,
                    first,
                    made,
                    last: first,
                },
            );
        }
        Ok(rep)
    }
}

#[derive(Clone)]
pub struct VerifiedUnits {
    pub paths: HashSet<PathBuf>,
    pub recheck_clippy: bool,
}

#[derive(Clone)]
pub enum Recheck {
    Units(HashSet<PathBuf>),
    ClippyUnits(VerifiedUnits),
    Clippy(HashSet<PathBuf>),
}

#[derive(Default, Clone)]
pub struct Config {
    pub(crate) predecessors: Option<crate::cas::Predecessors>,
    /// The set holds protected target-relative paths. None disables requests.
    pub recheck: Option<Recheck>,
    pub roots: crate::roots::Roots,
    /// Nothing at or beneath these paths is recorded.
    pub ignore: Vec<PathBuf>,
    /// Directories whose enumeration is not an input, in order.
    pub unlisted: Vec<PathBuf>,
    /// One of the ignored directories, for which the names used directly
    /// inside it are noted all the same.
    pub state: Option<PathBuf>,
    /// The library to load into the command, through which it tells of
    /// the files it reads without waiting to be asked. See `fast/shim.rs`.
    pub fast: Option<PathBuf>,
    /// A directory whose programs, when the command itself starts one,
    /// are told apart: what each did, and everything it started did, is
    /// noted with the paths it used. For a build this is the target
    /// directory, and the programs are its build scripts.
    pub programs_in: Option<PathBuf>,
    /// Freshness records below `programs_in` and outside Cargo's own
    /// profiles, by their paths from there, that a recorded build vouches
    /// for: every file of it is in its place and every input as it was.
    /// A Cargo that a build script starts finds them as that build left
    /// them and is not asked for their compilations again.
    pub vouched: HashSet<PathBuf>,
    /// Optional canonical target bind-mount `(mountpoint, real_target)`.
    /// Paths under `mountpoint` reported by the child are translated back to
    /// `real_target` in the host namespace before recording.
    pub mount: Option<(PathBuf, PathBuf)>,
    /// The workspace of a compiler that is not to learn where it is, as
    /// `(mountpoint, workspace)`: the compiler is started inside the
    /// mountpoint, and what it names there is recorded by the name it has
    /// in the workspace.
    pub shown: Option<(PathBuf, PathBuf)>,
}

/// The library that watched programs load, as it was built with this
/// program. Empty where there is none.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
const SHIM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/libjato_fast.so"));
#[cfg(all(
    target_os = "linux",
    not(any(target_arch = "x86_64", target_arch = "aarch64"))
))]
const SHIM: &[u8] = &[];

/// How a record begins to say that a program went up out of the directory
/// its target directory was mounted on.
pub const LEFT_MOUNT: &str = "a program left the directory its target directory is mounted on";

/// How a record begins to say that a program which was shown its
/// workspace at a place of Jato's own went above that place, by a name or
/// by a link, or named the workspace by where it is: it saw other files
/// than it would have, or knows what it was not told.
pub const LEFT_WORK: &str = "a program left the directory its workspace is mounted on";

/// How a record begins to say that a program which was shown its
/// workspace at a place of Jato's own looked for a name there and then
/// above it, where the directories above the workspace or above that
/// place hold the name: it did not find what it would have.
pub const LEFT_ABOVE: &str = "a program looked above its workspace for a name that is found there";

/// Whether a record says that its program left a mountpoint.
pub fn left(why: &str) -> bool {
    left_how(why).is_some()
}

/// Which mountpoint a record says its program left, without where: that
/// names the mountpoint, which nothing a build keeps is to name.
pub fn left_how(why: &str) -> Option<&'static str> {
    [LEFT_MOUNT, LEFT_WORK, LEFT_ABOVE]
        .into_iter()
        .find(|how| why.starts_with(how))
}

/// Whether a path names a copy of that library, wherever it is kept.
pub fn is_fast_library(path: &Path) -> bool {
    path.file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.starts_with("jato-fast-") && name.ends_with(".so"))
}

/// Whether a path names a copy of the build-script interception library.
pub fn is_script_library(path: &Path) -> bool {
    path.file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.starts_with("jato-script-") && name.ends_with(".so"))
}

/// A file holding that library inside the cache directory, written if it
/// is not there yet. None where there is no such library, or when
/// `JATO_NOTES=0` asks for every call to be reported by the kernel.
#[cfg(target_os = "linux")]
pub fn fast_library(cache: &Path) -> Option<PathBuf> {
    if SHIM.is_empty() || std::env::var_os("JATO_NOTES").is_some_and(|v| v == "0") {
        return None;
    }
    static SHIM_NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let name = SHIM_NAME.get_or_init(|| {
        format!(
            "jato-fast-{}.so",
            &blake3::hash(SHIM).to_hex().as_str()[..16]
        )
    });
    cached_preload_library(cache, name, SHIM)
}

#[cfg(not(target_os = "linux"))]
pub fn fast_library(_: &Path) -> Option<PathBuf> {
    None
}

/// The loader treats spaces and colons as preload entry separators.
#[cfg(target_os = "linux")]
pub(crate) fn cached_preload_library(cache: &Path, name: &str, bytes: &[u8]) -> Option<PathBuf> {
    if cache
        .as_os_str()
        .as_bytes()
        .iter()
        .any(|b| *b == b' ' || *b == b':')
    {
        return None;
    }
    cached_library(cache, name, bytes)
}

/// A damaged file can still have the expected length. Compare
/// the embedded bytes before handing a library to the next command. Both
/// libraries are small. Limit the read even if a cache file grew.
#[cfg(target_os = "linux")]
pub(crate) fn cached_library(cache: &Path, name: &str, bytes: &[u8]) -> Option<PathBuf> {
    fn matches(path: &Path, bytes: &[u8]) -> io::Result<bool> {
        use std::io::Read;
        use std::os::unix::fs::OpenOptionsExt;

        let mut file = fs::File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() != bytes.len() as u64 {
            return Ok(false);
        }
        let mut actual = vec![0; bytes.len()];
        file.read_exact(&mut actual)?;
        Ok(actual == bytes)
    }

    let path = cache.join("lib").join(name);
    if !matches(&path, bytes).unwrap_or(false) {
        // Processes in separate PID namespaces can have the same pid.
        // Always stage on an independently created inode before renaming.
        let dir = path.parent()?;
        fs::create_dir_all(dir).ok()?;
        let mut temp = tempfile::NamedTempFile::new_in(dir).ok()?;
        io::Write::write_all(&mut temp, bytes).ok()?;
        temp.persist(&path).ok()?;
    }
    Some(path)
}

/// A directory read exposes d_type even when the process never asks for
/// metadata. In particular Cargo finds new targets via DirEntry::file_type.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct ListedEntry {
    pub name: OsString,
    pub kind: u8,
}

impl ListedEntry {
    pub fn read(entry: &fs::DirEntry, name: OsString) -> io::Result<Self> {
        use std::os::unix::fs::FileTypeExt;
        let ty = entry.file_type()?;
        let kind = if ty.is_file() {
            libc::DT_REG
        } else if ty.is_dir() {
            libc::DT_DIR
        } else if ty.is_symlink() {
            libc::DT_LNK
        } else if ty.is_socket() {
            libc::DT_SOCK
        } else if ty.is_fifo() {
            libc::DT_FIFO
        } else if ty.is_char_device() {
            libc::DT_CHR
        } else if ty.is_block_device() {
            libc::DT_BLK
        } else {
            return Err(io::Error::other("unknown directory entry type"));
        };
        Ok(Self { name, kind })
    }
}

/// Digest of the observed names and types without following symlinks.
pub fn listing_digest(mut names: Vec<ListedEntry>) -> Digest {
    names.sort_unstable();
    let mut hash = blake3::Hasher::new_derive_key("jato directory listing v3");
    for entry in &names {
        hash.update(&[entry.kind]);
        hash.update(&(entry.name.len() as u64).to_le_bytes());
        hash.update(entry.name.as_bytes());
    }
    *hash.finalize().as_bytes()
}

fn ephemeral(path: &Path) -> bool {
    let bytes = path.as_os_str().as_bytes();
    [&b"/proc"[..], b"/sys", b"/dev"]
        .iter()
        .any(|p| bytes.starts_with(p) && matches!(bytes.get(p.len()), None | Some(b'/')))
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod imp {
    use super::*;

    #[cfg(target_arch = "x86_64")]
    mod nr {
        pub const OPEN: u32 = 2;
        pub const STAT: u32 = 4;
        pub const LSTAT: u32 = 6;
        pub const ACCESS: u32 = 21;
        pub const CONNECT: u32 = 42;
        pub const BIND: u32 = 49;
        pub const EXECVE: u32 = 59;
        pub const TRUNCATE: u32 = 76;
        pub const GETDENTS: u32 = 78;
        pub const RENAME: u32 = 82;
        pub const MKDIR: u32 = 83;
        pub const RMDIR: u32 = 84;
        pub const CREAT: u32 = 85;
        pub const LINK: u32 = 86;
        pub const UNLINK: u32 = 87;
        pub const SYMLINK: u32 = 88;
        pub const READLINK: u32 = 89;
        pub const CHMOD: u32 = 90;
        pub const MKNOD: u32 = 133;
        pub const PIVOT_ROOT: u32 = 155;
        pub const CHROOT: u32 = 161;
        pub const MOUNT: u32 = 165;
        pub const GETDENTS64: u32 = 217;
        pub const OPENAT: u32 = 257;
        pub const MKDIRAT: u32 = 258;
        pub const MKNODAT: u32 = 259;
        pub const NEWFSTATAT: u32 = 262;
        pub const UNLINKAT: u32 = 263;
        pub const RENAMEAT: u32 = 264;
        pub const LINKAT: u32 = 265;
        pub const SYMLINKAT: u32 = 266;
        pub const READLINKAT: u32 = 267;
        pub const FACCESSAT: u32 = 269;
        pub const UNSHARE: u32 = 272;
        pub const NAME_TO_HANDLE_AT: u32 = 303;
        pub const OPEN_BY_HANDLE_AT: u32 = 304;
        pub const SETNS: u32 = 308;
        pub const RENAMEAT2: u32 = 316;
        pub const SECCOMP: u32 = 317;
        pub const EXECVEAT: u32 = 322;
        pub const STATX: u32 = 332;
        pub const IO_URING_SETUP: u32 = 425;
        pub const OPENAT2: u32 = 437;
        pub const FACCESSAT2: u32 = 439;
        pub const ARCH: u32 = 0xc000_003e;
        /// Calls that only this architecture's table has.
        pub const LEGACY: &[u32] = &[
            OPEN, STAT, LSTAT, ACCESS, GETDENTS, RENAME, MKDIR, RMDIR, CREAT, LINK, UNLINK,
            SYMLINK, READLINK, CHMOD, MKNOD,
        ];
    }
    #[cfg(target_arch = "aarch64")]
    mod nr {
        // The generic table has none of the calls that take a bare path.
        pub const OPEN: u32 = u32::MAX;
        pub const STAT: u32 = u32::MAX - 1;
        pub const LSTAT: u32 = u32::MAX - 2;
        pub const ACCESS: u32 = u32::MAX - 3;
        pub const GETDENTS: u32 = u32::MAX - 4;
        pub const RENAME: u32 = u32::MAX - 5;
        pub const MKDIR: u32 = u32::MAX - 6;
        pub const RMDIR: u32 = u32::MAX - 7;
        pub const CREAT: u32 = u32::MAX - 8;
        pub const LINK: u32 = u32::MAX - 9;
        pub const UNLINK: u32 = u32::MAX - 10;
        pub const SYMLINK: u32 = u32::MAX - 11;
        pub const MKNOD: u32 = u32::MAX - 12;
        pub const READLINK: u32 = u32::MAX - 13;
        pub const CHMOD: u32 = u32::MAX - 14;
        pub const MKNODAT: u32 = 33;
        pub const MKDIRAT: u32 = 34;
        pub const UNLINKAT: u32 = 35;
        pub const SYMLINKAT: u32 = 36;
        pub const LINKAT: u32 = 37;
        pub const RENAMEAT: u32 = 38;
        pub const MOUNT: u32 = 40;
        pub const PIVOT_ROOT: u32 = 41;
        pub const TRUNCATE: u32 = 45;
        pub const FACCESSAT: u32 = 48;
        pub const CHROOT: u32 = 51;
        pub const OPENAT: u32 = 56;
        pub const GETDENTS64: u32 = 61;
        pub const READLINKAT: u32 = 78;
        pub const NEWFSTATAT: u32 = 79;
        pub const UNSHARE: u32 = 97;
        pub const BIND: u32 = 200;
        pub const CONNECT: u32 = 203;
        pub const EXECVE: u32 = 221;
        pub const NAME_TO_HANDLE_AT: u32 = 264;
        pub const OPEN_BY_HANDLE_AT: u32 = 265;
        pub const SETNS: u32 = 268;
        pub const RENAMEAT2: u32 = 276;
        pub const SECCOMP: u32 = 277;
        pub const EXECVEAT: u32 = 281;
        pub const STATX: u32 = 291;
        pub const IO_URING_SETUP: u32 = 425;
        pub const OPENAT2: u32 = 437;
        pub const FACCESSAT2: u32 = 439;
        pub const ARCH: u32 = 0xc000_00b7;
        pub const LEGACY: &[u32] = &[];
    }

    const SECCOMP_SET_MODE_FILTER: libc::c_ulong = 1;
    const FLAG_NEW_LISTENER: libc::c_ulong = 1 << 3;
    const FLAG_WAIT_KILLABLE_RECV: libc::c_ulong = 1 << 5;
    /// What this program and the library in watched programs agree on.
    mod abi {
        #![allow(dead_code)]
        include!("fast/abi.rs");
    }
    #[allow(clippy::unnecessary_cast)]
    const _: () = {
        assert!(abi::O_DIRECTORY == libc::O_DIRECTORY);
        assert!(abi::O_TMPFILE == libc::O_TMPFILE);
        assert!(nr::BIND as i64 == libc::SYS_bind as i64);
        assert!(nr::READLINKAT as i64 == libc::SYS_readlinkat as i64);
        #[cfg(target_arch = "x86_64")]
        assert!(nr::READLINK as i64 == libc::SYS_readlink as i64);
        #[cfg(target_arch = "x86_64")]
        assert!(nr::CHMOD as i64 == libc::SYS_chmod as i64);
        assert!(nr::MKNODAT as i64 == libc::SYS_mknodat as i64);
        #[cfg(target_arch = "x86_64")]
        assert!(nr::MKNOD as i64 == libc::SYS_mknod as i64);
    };
    /// Preferred descriptor for the watched program's notes socket.
    pub(super) const NOTES_FD: RawFd = 217;

    const RET_USER_NOTIF: u32 = 0x7fc0_0000;
    const RET_ALLOW: u32 = 0x7fff_0000;
    const NOTIF_FLAG_CONTINUE: u32 = 1;
    // _IOWR('!', 0, struct seccomp_notif), _IOWR('!', 1, struct seccomp_notif_resp)
    // and _IOW('!', 4, __u64) from linux/seccomp.h.
    const IOCTL_RECV: libc::c_ulong = 0xc050_2100;
    const IOCTL_SEND: libc::c_ulong = 0xc018_2101;
    const IOCTL_SET_FLAGS: libc::c_ulong = 0x4008_2104;
    const FD_SYNC_WAKE_UP: libc::c_ulong = 1;

    /// This request consumes the flag word itself, even though its
    /// ioctl number is encoded with _IOW. A pointer gets EINVAL.
    fn request_sync_wake(listener: RawFd) -> bool {
        unsafe { libc::ioctl(listener, IOCTL_SET_FLAGS as _, FD_SYNC_WAKE_UP) == 0 }
    }

    #[test]
    fn the_listener_accepts_the_synchronous_wakeup_request() {
        if !available() {
            return;
        }
        // Ask for a listener in a short-lived child. No call needs
        // servicing, so this test does not depend on thread timing.
        let (ours, theirs) = pair(libc::SOCK_SEQPACKET).unwrap();
        let fd = theirs.as_raw_fd();
        let mut cmd = Command::new("/bin/true");
        unsafe {
            cmd.pre_exec(move || {
                let allow = Insn {
                    code: RET,
                    jt: 0,
                    jf: 0,
                    k: RET_ALLOW,
                };
                install(
                    fd,
                    &Program {
                        len: 1,
                        filter: &allow,
                    },
                )
            });
        }
        assert!(cmd.status().unwrap().success());
        drop(theirs);
        let listener = receive_listener(&ours).unwrap();
        // Older kernels do not support changing the listener flags.
        let fd = listener.as_raw_fd();
        if unsafe { libc::ioctl(fd, IOCTL_SET_FLAGS as _, 0 as libc::c_ulong) } == 0 {
            assert!(request_sync_wake(fd), "{}", io::Error::last_os_error());
        }
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Insn {
        code: u16,
        jt: u8,
        jf: u8,
        k: u32,
    }
    #[repr(C)]
    struct Program {
        len: u16,
        filter: *const Insn,
    }
    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct Data {
        nr: i32,
        arch: u32,
        ip: u64,
        args: [u64; 6],
    }
    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct Notif {
        id: u64,
        pid: u32,
        flags: u32,
        data: Data,
    }
    #[repr(C)]
    #[derive(Default)]
    struct Resp {
        id: u64,
        val: i64,
        error: i32,
        flags: u32,
    }

    const LD_ABS: u16 = 0x20; // BPF_LD | BPF_W | BPF_ABS
    const JEQ: u16 = 0x15; // BPF_JMP | BPF_JEQ | BPF_K
    const JGE: u16 = 0x35; // BPF_JMP | BPF_JGE | BPF_K
    const JSET: u16 = 0x45; // BPF_JMP | BPF_JSET | BPF_K
    const RET: u16 = 0x06; // BPF_RET | BPF_K
    const AT_EMPTY_PATH: u32 = 0x1000;

    const CHDIR: u32 = libc::SYS_chdir as u32;
    const FCHDIR: u32 = libc::SYS_fchdir as u32;
    const SOCKET: u32 = libc::SYS_socket as u32;
    const SOCKETPAIR: u32 = libc::SYS_socketpair as u32;
    const FSYNC: u32 = libc::SYS_fsync as u32;
    const FDATASYNC: u32 = libc::SYS_fdatasync as u32;
    const FCHMOD: u32 = libc::SYS_fchmod as u32;
    const FCHMODAT: u32 = libc::SYS_fchmodat as u32;
    // The same number on both architectures. libc 0.2.191 only
    // supplies SYS_fchmodat2 on x86_64.
    const FCHMODAT2: u32 = 452;
    const FCNTL: u32 = libc::SYS_fcntl as u32;
    const FLOCK: u32 = libc::SYS_flock as u32;
    const SENDMSG: u32 = libc::SYS_sendmsg as u32;
    const SENDTO: u32 = libc::SYS_sendto as u32;
    const READS: &[u32] = &[
        libc::SYS_read as u32,
        libc::SYS_readv as u32,
        libc::SYS_pread64 as u32,
        libc::SYS_preadv as u32,
        libc::SYS_preadv2 as u32,
    ];
    const SOCKET_IO: &[u32] = &[
        libc::SYS_listen as u32,
        libc::SYS_accept as u32,
        libc::SYS_accept4 as u32,
        libc::SYS_recvfrom as u32,
        libc::SYS_recvmsg as u32,
        libc::SYS_recvmmsg as u32,
        libc::SYS_sendmmsg as u32,
        libc::SYS_shutdown as u32,
    ];
    /// Calls reported whatever their arguments.
    const ALWAYS: &[u32] = &[
        CHDIR,
        FCHDIR,
        nr::OPENAT,
        nr::OPENAT2,
        nr::EXECVE,
        nr::EXECVEAT,
        nr::NEWFSTATAT,
        nr::STATX,
        nr::FACCESSAT,
        nr::FACCESSAT2,
        nr::GETDENTS64,
        nr::RENAMEAT,
        nr::RENAMEAT2,
        nr::LINKAT,
        nr::SYMLINKAT,
        nr::READLINKAT,
        nr::MKDIRAT,
        nr::MKNODAT,
        nr::UNLINKAT,
        nr::TRUNCATE,
        FCHMOD,
        FCHMODAT,
        FCHMODAT2,
        nr::BIND,
        nr::CONNECT,
        SOCKET,
        SOCKETPAIR,
        FSYNC,
        FDATASYNC,
        nr::IO_URING_SETUP,
        nr::NAME_TO_HANDLE_AT,
        nr::OPEN_BY_HANDLE_AT,
        nr::CHROOT,
        nr::MOUNT,
        nr::PIVOT_ROOT,
        nr::UNSHARE,
        nr::SETNS,
        nr::SECCOMP,
    ];

    /// Trap directory enumeration even when the descriptor was inherited.
    fn filter(test_channels: Option<(RawFd, Option<RawFd>)>) -> Vec<Insn> {
        let insn = |code, jt, jf, k| Insn { code, jt, jf, k };
        let mut prog = vec![
            insn(LD_ABS, 0, 0, 4), // architecture
            insn(JEQ, 0, 0, nr::ARCH),
        ];
        // A call made from the one address the library in a watched
        // program calls from, of a kind that only reads, has been noted by
        // that library and goes ahead. An open is looked at again here:
        // it must not create, empty or write.
        if cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
            #[cfg(target_arch = "x86_64")]
            let quiet: &[u32] = &[
                nr::STAT,
                nr::LSTAT,
                nr::READLINK,
                nr::READLINKAT,
                nr::ACCESS,
                nr::NEWFSTATAT,
                nr::STATX,
                nr::FACCESSAT,
                nr::FACCESSAT2,
            ];
            #[cfg(target_arch = "aarch64")]
            let quiet: &[u32] = &[
                nr::NEWFSTATAT,
                nr::STATX,
                nr::FACCESSAT,
                nr::FACCESSAT2,
                nr::READLINKAT,
            ];
            let writes = (libc::O_ACCMODE | libc::O_CREAT | libc::O_TRUNC | libc::O_TMPFILE) as u32
                & !(libc::O_DIRECTORY as u32);
            // The block's instructions: five to compare the address, one
            // for each call, three for the open, and the one that lets a
            // call through, which is the last.
            let block = quiet.len() + 9;
            let start = prog.len();
            let past = |from: usize| (start + block - from - 1) as u8;
            prog.push(insn(LD_ABS, 0, 0, 8)); // where the call was made, low half
            prog.push(insn(JEQ, 0, past(start + 1), abi::STUB_RETURN as u32));
            prog.push(insn(LD_ABS, 0, 0, 12)); // and high half
            prog.push(insn(
                JEQ,
                0,
                past(start + 3),
                (abi::STUB_RETURN >> 32) as u32,
            ));
            prog.push(insn(LD_ABS, 0, 0, 0)); // call number
            for &call in quiet {
                let here = prog.len();
                prog.push(insn(JEQ, past(here) - 1, 0, call));
            }
            let here = prog.len();
            prog.push(insn(JEQ, 0, past(here), nr::OPENAT));
            prog.push(insn(LD_ABS, 0, 0, 16 + 8 * 2)); // its flags
            prog.push(insn(JSET, 1, 0, writes));
            prog.push(insn(RET, 0, 0, RET_ALLOW));
            debug_assert_eq!(prog.len(), start + block);

            // Second fixed address inside the same stub page: used strictly
            // for file calls already verified by `libjato_fast.so` to stay
            // inside `<JATO_STATE_DIR>/<crate>/...` (ignored rustc incremental
            // state subdirectories). Never permits exec, link, symlink, or net.
            #[cfg(target_arch = "x86_64")]
            let state_quiet: &[u32] = &[
                nr::STAT,
                nr::LSTAT,
                nr::ACCESS,
                nr::NEWFSTATAT,
                nr::STATX,
                nr::FACCESSAT,
                nr::FACCESSAT2,
                nr::OPENAT,
                nr::MKDIRAT,
                nr::UNLINKAT,
                nr::RENAMEAT,
                nr::RENAMEAT2,
            ];
            #[cfg(target_arch = "aarch64")]
            let state_quiet: &[u32] = &[
                nr::NEWFSTATAT,
                nr::STATX,
                nr::FACCESSAT,
                nr::FACCESSAT2,
                nr::OPENAT,
                nr::MKDIRAT,
                nr::UNLINKAT,
                nr::RENAMEAT,
                nr::RENAMEAT2,
            ];
            let sblock = state_quiet.len() + 6;
            let sstart = prog.len();
            let sallow = sstart + sblock - 1;
            let spast = |from: usize| (sstart + sblock - from - 1) as u8;
            prog.push(insn(LD_ABS, 0, 0, 8)); // ip low
            prog.push(insn(
                JEQ,
                0,
                spast(sstart + 1),
                abi::STATE_STUB_RETURN as u32,
            ));
            prog.push(insn(LD_ABS, 0, 0, 12)); // ip high
            prog.push(insn(
                JEQ,
                0,
                spast(sstart + 3),
                (abi::STATE_STUB_RETURN >> 32) as u32,
            ));
            prog.push(insn(LD_ABS, 0, 0, 0)); // call number
            for (idx, &call) in state_quiet.iter().enumerate() {
                let here = prog.len();
                if idx + 1 == state_quiet.len() {
                    prog.push(insn(JEQ, 0, 1, call));
                } else {
                    prog.push(insn(JEQ, (sallow - here - 1) as u8, 0, call));
                }
            }
            prog.push(insn(RET, 0, 0, RET_ALLOW));
            debug_assert_eq!(prog.len(), sstart + sblock);
        }
        let number = prog.len();
        prog.push(insn(LD_ABS, 0, 0, 0)); // call number
        // The x32 ABI shares the architecture value and sets a high bit.
        let x32 = cfg!(target_arch = "x86_64");
        if x32 {
            prog.push(insn(JGE, 0, 0, 0x4000_0000));
        }
        let mut simple = ALWAYS.to_vec();
        simple.extend(nr::LEGACY);
        if let Some((listener, notes)) = test_channels {
            // Select locks and reads of stdin in the kernel. Ordinary
            // descriptor operations and reads of files cost no wakeup.
            let mut select = |call, argument: u32, values: &[i32], when_equal| {
                let (yes, no) = if when_equal {
                    (RET_USER_NOTIF, RET_ALLOW)
                } else {
                    (RET_ALLOW, RET_USER_NOTIF)
                };
                prog.push(insn(JEQ, 0, (values.len() + 3) as u8, call));
                prog.push(insn(LD_ABS, 0, 0, 16 + 8 * argument));
                for (i, value) in values.iter().enumerate() {
                    prog.push(insn(JEQ, (values.len() - i) as u8, 0, *value as u32));
                }
                prog.push(insn(RET, 0, 0, no));
                prog.push(insn(RET, 0, 0, yes));
            };
            select(
                FCNTL,
                1,
                &[
                    libc::F_GETLK,
                    libc::F_SETLK,
                    libc::F_SETLKW,
                    libc::F_OFD_GETLK,
                    libc::F_OFD_SETLK,
                    libc::F_OFD_SETLKW,
                    libc::F_GETLEASE,
                    libc::F_SETLEASE,
                ],
                true,
            );
            for &call in READS {
                select(call, 0, &[libc::STDIN_FILENO], true);
            }
            // install() sends the listener before anyone can answer it.
            // The library uses sendto for each note of an ordinary read.
            select(SENDMSG, 0, &[listener], false);
            select(SENDTO, 0, notes.as_slice(), false);
            simple.push(FLOCK);
            simple.extend(SOCKET_IO);
        }
        let tests = prog.len();
        // AT_EMPTY_PATH permits an empty name. The same flag on a
        // nonempty name still looks up that file. The observer reads
        // the string before deciding which of the two happened.
        let notify = tests + simple.len() + 1;
        for (i, call) in simple.iter().enumerate() {
            let here = tests + i;
            prog.push(insn(JEQ, (notify - here - 1) as u8, 0, *call));
        }
        prog.push(insn(RET, 0, 0, RET_ALLOW));
        debug_assert_eq!(prog.len(), notify);
        prog.push(insn(RET, 0, 0, RET_USER_NOTIF));
        // Another call table is reported, which marks the record incomplete.
        prog[1].jf = (notify - 1 - 1) as u8;
        if x32 {
            prog[number + 1].jt = (notify - (number + 1) - 1) as u8;
        }
        assert!(prog.len() < 250, "jump offsets must fit a byte");
        prog
    }

    /// Room for one descriptor in a control message, aligned for its header.
    #[repr(C, align(8))]
    struct Control([u8; 64]);

    /// Install the filter in the child between fork and exec, and hand the
    /// listener to the parent. Only async-signal-safe calls are made.
    unsafe fn install(sock: RawFd, prog: &Program) -> io::Result<()> {
        unsafe {
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            let mut fd = libc::syscall(
                libc::SYS_seccomp,
                SECCOMP_SET_MODE_FILTER,
                FLAG_NEW_LISTENER | FLAG_WAIT_KILLABLE_RECV,
                prog as *const Program,
            );
            if fd < 0 && *libc::__errno_location() == libc::EINVAL {
                fd = libc::syscall(
                    libc::SYS_seccomp,
                    SECCOMP_SET_MODE_FILTER,
                    FLAG_NEW_LISTENER,
                    prog as *const Program,
                );
            }
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let fd = fd as RawFd;
            let mut space = Control([0; 64]);
            let mut byte = 0u8;
            let mut iov = libc::iovec {
                iov_base: (&raw mut byte).cast(),
                iov_len: 1,
            };
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &raw mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = space.0.as_mut_ptr().cast();
            msg.msg_controllen = libc::CMSG_SPACE(size_of::<RawFd>() as u32) as _;
            let header = libc::CMSG_FIRSTHDR(&raw const msg);
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = libc::SCM_RIGHTS;
            (*header).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as u32) as _;
            std::ptr::copy_nonoverlapping(
                (&raw const fd).cast::<u8>(),
                libc::CMSG_DATA(header),
                size_of::<RawFd>(),
            );
            let sent = libc::sendmsg(sock, &raw const msg, libc::MSG_NOSIGNAL);
            let error = io::Error::last_os_error();
            libc::close(fd);
            libc::close(sock);
            if sent != 1 {
                return Err(error);
            }
            Ok(())
        }
    }

    fn receive_listener(sock: &OwnedFd) -> io::Result<OwnedFd> {
        let mut space = Control([0; 64]);
        let mut byte = 0u8;
        let mut iov = libc::iovec {
            iov_base: (&raw mut byte).cast(),
            iov_len: 1,
        };
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &raw mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = space.0.as_mut_ptr().cast();
        msg.msg_controllen = space.0.len() as _;
        loop {
            let n =
                unsafe { libc::recvmsg(sock.as_raw_fd(), &raw mut msg, libc::MSG_CMSG_CLOEXEC) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if n == 0 {
                return Err(io::Error::other("the command started without a filter"));
            }
            break;
        }
        unsafe {
            let header = libc::CMSG_FIRSTHDR(&raw const msg);
            if header.is_null()
                || (*header).cmsg_level != libc::SOL_SOCKET
                || (*header).cmsg_type != libc::SCM_RIGHTS
            {
                return Err(io::Error::other("no listener was passed"));
            }
            let mut fd: RawFd = -1;
            std::ptr::copy_nonoverlapping(
                libc::CMSG_DATA(header),
                (&raw mut fd).cast::<u8>(),
                size_of::<RawFd>(),
            );
            Ok(OwnedFd::from_raw_fd(fd))
        }
    }

    const MAX_PATHS: usize = 400_000;
    const MAX_TEST_PATHS: usize = 32_768;
    const MAX_TEST_EVENTS: u64 = 1_048_576;
    const TEST_PATH_LIMIT: &str = "test observation reached its distinct path limit (32,768). Split the test filter into smaller runs";
    const TEST_EVENT_LIMIT: &str = "test observation reached its event limit (1,048,576). Split the test filter into smaller runs";

    // After the original allowance, repeated calls can still update the
    // same few Access records. Bound both the inputs and the work per test.
    fn test_limit(events: u64, paths: usize) -> Option<&'static str> {
        if events >= MAX_TEST_EVENTS {
            Some(TEST_EVENT_LIMIT)
        } else if events >= MAX_TEST_PATHS as u64 && paths >= MAX_TEST_PATHS {
            Some(TEST_PATH_LIMIT)
        } else {
            None
        }
    }

    /// `name` as a path from the directory `base`, which is empty for a
    /// name that starts at the root. `.` and empty components are dropped.
    fn joined_into(base: &[u8], name: &[u8], cleaned: &mut Vec<u8>) {
        cleaned.clear();
        cleaned.reserve(base.len() + name.len() + 1);
        cleaned.extend_from_slice(base);
        for part in name.split(|b| *b == b'/') {
            if part.is_empty() || part == b"." {
                continue;
            }
            if cleaned.last() != Some(&b'/') {
                cleaned.push(b'/');
            }
            cleaned.extend_from_slice(part);
        }
        if cleaned.is_empty() {
            cleaned.push(b'/');
        }
    }

    fn joined(base: &[u8], name: &[u8]) -> PathBuf {
        let mut cleaned = Vec::with_capacity(base.len() + name.len() + 1);
        joined_into(base, name, &mut cleaned);
        PathBuf::from(OsString::from_vec(cleaned))
    }

    #[derive(Clone, Copy)]
    enum WriteMode {
        /// O_CREAT without O_TRUNC.
        Open,
        /// May create or replace, discarding any old contents.
        Replace,
        /// Cannot create. A missing file leaves a failed lookup.
        Existing,
        /// Cannot replace. Even a dangling symlink obstructs creation.
        New { by_cargo: bool },
    }

    enum Use {
        Read,
        Probe,
        ReadLink,
        List,
        Execute,
        Write { mode: WriteMode, read: bool },
        Remove { by_cargo: bool },
    }

    /// A linker changed the permissions of its previous output under a
    /// temporary name. It must return that file to its original name.
    struct LinkMode {
        output: PathBuf,
        previous: Stamp,
        mode: u16,
    }

    struct Tracker {
        report: Report,
        testing: bool,
        test_loader_call: Option<(u32, u64)>,
        config: Config,
        link_modes: Option<HashMap<PathBuf, LinkMode>>,
        buffer: Vec<u8>,
        /// The thread whose system call is being looked at, and how many
        /// calls the whole command has reported so far.
        caller: u32,
        now: u64,
        /// Whether that thread runs another program than the command's
        /// own.
        others: bool,
        /// A Cargo executable reached inside a build script's scope.
        script_cargo: Option<Arc<ScriptCargo>>,
        /// Private state of a compiler running without a unit scope.
        unwrapped: Option<Arc<Path>>,
        /// The program, of those told apart, in whose doing that thread
        /// runs: its number, or none.
        under: u16,
        /// The program the call being looked at is about to start.
        starting: Option<PathBuf>,
        /// Read of a pre-existing marker by the current system call.
        marker_read: Option<PathBuf>,
        /// A descendant can inherit an absolute working directory.
        /// Keep this sticky since relative chdir and thread sharing
        /// can change the base again without a new absolute spelling.
        fixed_cwd: bool,
        /// The names below the mountpoint of a workspace that were
        /// followed on the workspace itself, to see where they lead.
        walked: HashSet<PathBuf>,
        /// The short names a program that is shown its workspace
        /// elsewhere looked for at the top of the workspace (1) and at
        /// the top of its target directory (2): one it goes on looking
        /// for in the directory above is searched for upward. And what
        /// was found out about such a search.
        sought: HashMap<PathBuf, u8>,
        searched: HashMap<PathBuf, bool>,
    }

    // Read only a bounded maps file and accept executable mappings of a
    // system dynamic linker. Anything uncertain remains an ordinary input.
    fn system_loader(tid: u32, ip: u64) -> bool {
        use std::io::Read;
        let Ok(file) = fs::File::open(format!("/proc/{tid}/maps")) else {
            return false;
        };
        let mut bytes = Vec::new();
        if file.take((1 << 20) + 1).read_to_end(&mut bytes).is_err() || bytes.len() > 1 << 20 {
            return false;
        }
        let Ok(maps) = std::str::from_utf8(&bytes) else {
            return false;
        };
        maps.lines().any(|line| {
            let mut fields = line.split_whitespace();
            let Some((start, end)) = fields.next().and_then(|range| range.split_once('-')) else {
                return false;
            };
            let (Ok(start), Ok(end)) =
                (u64::from_str_radix(start, 16), u64::from_str_radix(end, 16))
            else {
                return false;
            };
            let Some(perms) = fields.next() else {
                return false;
            };
            let path = fields.nth(3).unwrap_or("");
            let name = path.rsplit('/').next().unwrap_or("");
            start <= ip
                && ip < end
                && perms.as_bytes().get(2) == Some(&b'x')
                && ["/lib/", "/lib64/", "/usr/lib/", "/usr/lib64/"]
                    .iter()
                    .any(|prefix| path.starts_with(prefix))
                && (name.starts_with("ld-linux")
                    || name == "ld.so"
                    || (name.starts_with("ld-2.") && name.ends_with(".so")))
        })
    }

    /// The command line of the program a thread belongs to, for telling
    /// someone which program it was.
    fn command_line(tid: u32) -> String {
        let Ok(line) = fs::read(format!("/proc/{tid}/cmdline")) else {
            return String::new();
        };
        let line = &line[..line.len().min(160)];
        String::from_utf8_lossy(line)
            .trim_end_matches('\0')
            .replace('\0', " ")
    }

    /// Of the Cargos a script can start, only a build may have its
    /// observed Git reads considered for package discovery. Refuse a
    /// command we cannot place, including options that take another word.
    fn build_command(line: &[u8], env: &[u8]) -> bool {
        let git = memchr::memmem::Finder::new(b".git");
        if git.find(line).is_some()
            || env
                .split(|&b| b == 0)
                .any(|v| v.starts_with(b"CARGO_") && git.find(v).is_some())
        {
            return false;
        }
        for word in line.split(|&b| b == 0).skip(1) {
            match word {
                b"-q" | b"--quiet" | b"-v" | b"-vv" | b"--verbose" | b"--offline" | b"--frozen"
                | b"--locked" => continue,
                b"build" | b"b" | b"check" | b"c" | b"rustc" | b"test" | b"t" | b"run" | b"r"
                | b"bench" | b"doc" | b"d" => return true,
                _ => return false,
            }
        }
        false
    }

    #[test]
    fn only_plain_build_commands_can_disregard_git_inputs() {
        for command in [
            "build", "b", "check", "c", "rustc", "test", "t", "run", "r", "bench", "doc", "d",
        ] {
            let line = format!("cargo\0--offline\0{command}\0-p\0inner\0");
            assert!(build_command(line.as_bytes(), b"OTHER=.git\0"));
            assert!(!build_command(line.as_bytes(), b"CARGO_HOME=.git/cache\0"));
        }
        for command in [
            "package", "publish", "vendor", "metadata", "alias", "clippy", "plugin", "--config",
        ] {
            let line = format!("cargo\0{command}\0build\0package\0");
            assert!(!build_command(line.as_bytes(), b""));
        }
        assert!(!build_command(
            b"cargo\0build\0--config\0.git/config\0",
            b""
        ));
    }

    struct ScriptCargo {
        plain_build: bool,
        names: HashSet<OsString>,
        home: Option<PathBuf>,
    }

    impl ScriptCargo {
        /// A name given to this Cargo may be a setting, even where
        /// Cargo also keeps a lock or the repository keeps its files.
        /// Only keep more of what we saw. Matching just the last name
        /// also covers relative paths and the same path seen elsewhere.
        fn new(line: &[u8], env: &[u8]) -> Self {
            let mut names = HashSet::new();
            let mut home = None;
            Self::configs(&mut names, line.split(|&c| c == 0).skip(1));
            for entry in env.split(|&c| c == 0) {
                if let Some(value) = entry.strip_prefix(b"CARGO_HOME=") {
                    home = Some(PathBuf::from(OsStr::from_bytes(value)));
                } else if entry.starts_with(b"CARGO_ALIAS_")
                    && let Some(value) = entry.splitn(2, |&c| c == b'=').nth(1)
                    && let Ok(alias) = std::str::from_utf8(value)
                {
                    Self::configs(&mut names, alias.split_whitespace().map(str::as_bytes));
                }
            }
            Self {
                plain_build: build_command(line, env),
                names,
                home,
            }
        }

        // A Cargo alias can supply --config. Look for it there just
        // as on the command line.
        fn configs<'a>(names: &mut HashSet<OsString>, mut words: impl Iterator<Item = &'a [u8]>) {
            while let Some(word) = words.next() {
                let file = if word == b"--config" {
                    words.next()
                } else {
                    word.strip_prefix(b"--config=")
                };
                if let Some(name) = file.and_then(|f| Path::new(OsStr::from_bytes(f)).file_name()) {
                    names.insert(name.to_owned());
                }
            }
        }

        fn named(&self, path: &Path) -> bool {
            let Some(name) = path.file_name() else {
                return false;
            };
            self.names.contains(name)
                || (matches!(name.as_bytes(), b"config" | b"config.toml")
                    && path.parent().is_some_and(|dir| {
                        dir.ends_with(".cargo")
                            || self.home.as_ref().is_some_and(|h| dir.ends_with(h))
                    }))
        }
    }

    #[test]
    fn only_settings_names_from_the_environment_belong_to_a_scripts_caller() {
        let cargo = ScriptCargo::new(
            b"cargo\0build\0--config\0one\0--config=two\0",
            b"CARGO_MANIFEST_PATH=/src/Cargo.toml\0CARGO_TARGET_DIR=/target/inner\0\
              CARGO_PKG_NAME=app\0CARGO_CFG_FEATURE=extra\0CARGO_HOME=/home/c\0\
              CARGO_ALIAS_QUERY=metadata --config   .cargo-my-lock --config=cfg/three -q\0\
              CARGO_OTHER=.git\0",
        );
        assert!(!cargo.plain_build);
        for name in [
            "one",
            "two",
            ".cargo-my-lock",
            "three",
            "/home/c/config.toml",
        ] {
            assert!(cargo.named(Path::new(name)), "{name}");
        }
        for name in ["Cargo.toml", "inner", "app", "extra", ".git/config"] {
            assert!(!cargo.named(Path::new(name)), "{name}");
        }
    }

    fn proc_words(tid: u32, name: &str) -> Option<Vec<u8>> {
        use std::io::Read;
        let mut bytes = Vec::new();
        fs::File::open(format!("/proc/{tid}/{name}"))
            .ok()?
            .take(1 << 20)
            .read_to_end(&mut bytes)
            .ok()?;
        (bytes.len() < 1 << 20 && (bytes.is_empty() || bytes.ends_with(&[0]))).then_some(bytes)
    }

    /// An unwrapped compiler has no Job to say where its private files
    /// go. It can also read sources under a directory named incremental.
    fn compiler_state(tid: u32) -> Option<Arc<Path>> {
        let line = proc_words(tid, "cmdline")?;
        let args: Vec<_> = line
            .strip_suffix(&[0])?
            .split(|&b| b == 0)
            .skip(1)
            .map(|s| OsStr::from_bytes(s).to_owned())
            .collect();
        let dir = crate::facts::Facts::parse(&args, Path::new("")).incremental?;
        (dir.is_absolute() && dir.ends_with("incremental")).then(|| dir.into())
    }

    fn script_cargo(tid: u32) -> Option<Arc<ScriptCargo>> {
        let proc = PathBuf::from(format!("/proc/{tid}"));
        if fs::read_link(proc.join("exe")).ok()?.file_name() != Some(OsStr::new("cargo")) {
            return None;
        }
        Some(Arc::new(ScriptCargo::new(
            &proc_words(tid, "cmdline")?,
            &proc_words(tid, "environ")?,
        )))
    }

    /// Whether a thread has ended or is ending. A program that exits takes
    /// its other threads with it, and one of them may have been waiting
    /// here for its call to be looked at. That call is never made, so
    /// nothing is missing from the record when it cannot be made out.
    fn gone(tid: u32) -> bool {
        let ended = || match fs::read(format!("/proc/{tid}/stat")) {
            Err(_) => true,
            // After the name, which may hold anything, comes the state.
            Ok(stat) => {
                let state = stat.rsplitn(2, |b| *b == b')').next();
                state.is_some_and(|rest| matches!(rest.get(1), Some(b'Z' | b'X')))
            }
        };
        // A thread that is ending takes a moment to be seen as ended.
        (0..20).any(|attempt| {
            if attempt > 0 {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            ended()
        })
    }

    impl Tracker {
        fn incomplete(&mut self, why: &str) {
            self.report.incomplete.get_or_insert_with(|| why.to_owned());
        }

        /// A program that left a mountpoint did something else than it
        /// would have done where its directories are. Whoever started it
        /// has to hear of that whatever else is wrong with the record.
        fn left_mount(&mut self, why: String) {
            if !self.report.incomplete.as_deref().is_some_and(left) {
                self.report.incomplete = Some(why);
            }
        }

        /// A program that looks for a name in its workspace, then in the
        /// directory above, and so on up, looks above the mountpoint when
        /// it is shown its workspace there. It finds what it would have
        /// found above the workspace where neither the directories above
        /// the workspace nor those above the mountpoint hold the name:
        /// nothing. Then every place it would have looked in is recorded
        /// as it is, and the search is none that leaves the mountpoint.
        /// `path` is the first place above it, `name` what is looked for.
        fn searched_above(&mut self, path: &Path, name: &Path, how: &Use) -> bool {
            if !matches!(how, Use::Read | Use::Probe | Use::ReadLink) {
                return false;
            }
            // It came up through the workspace, and through nothing else.
            if self.sought.get(name) != Some(&1) {
                return false;
            }
            let Some((_, real)) = self.config.shown.clone() else {
                return false;
            };
            match self.searched.get(name) {
                Some(nothing) => *nothing,
                None => {
                    let absent = |dir: &Path| {
                        fs::symlink_metadata(dir.join(name))
                            .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
                    };
                    let nothing = path.parent().is_some_and(|around| {
                        around.ancestors().all(absent) && real.ancestors().skip(1).all(absent)
                    });
                    self.searched.insert(name.to_owned(), nothing);
                    if nothing {
                        for dir in real.ancestors().skip(1) {
                            let again = match how {
                                Use::Read => Use::Read,
                                Use::ReadLink => Use::ReadLink,
                                _ => Use::Probe,
                            };
                            self.touch_named(&dir.join(name), again, true);
                        }
                    }
                    nothing
                }
            }
        }

        /// A name below the mountpoint of a workspace leads where it would
        /// from the workspace as long as it does not go above it on the
        /// way. Followed once on the workspace itself, when it is first
        /// used.
        fn left_work(&mut self, path: &Path) {
            let Some((at, real)) = &self.config.shown else {
                return;
            };
            let Ok(rest) = path.strip_prefix(at) else {
                return;
            };
            if self.walked.contains(path) {
                return;
            }
            let leaves = crate::mount::leaves(real, rest);
            self.walked.insert(path.to_owned());
            if leaves {
                self.left_mount(format!("{LEFT_WORK} at {}", path.display()));
            }
        }

        fn filesystem_view(&mut self, tid: u32, syscall: &str) {
            let exe = fs::read_link(format!("/proc/{tid}/exe"))
                .unwrap_or_else(|_| PathBuf::from(format!("thread {tid}")));
            self.incomplete(&format!(
                "{} called {syscall}, so its filesystem view could not be verified",
                exe.display()
            ));
        }

        fn remote(&mut self, pid: u32, address: u64, len: usize) -> Option<usize> {
            self.remote_at(pid, address, len, 0)
        }

        fn remote_at(
            &mut self,
            pid: u32,
            address: u64,
            len: usize,
            offset: usize,
        ) -> Option<usize> {
            self.buffer.resize(offset + len, 0);
            let local = libc::iovec {
                iov_base: self.buffer[offset..].as_mut_ptr().cast(),
                iov_len: len,
            };
            let remote = libc::iovec {
                iov_base: address as *mut libc::c_void,
                iov_len: len,
            };
            let n = unsafe { libc::process_vm_readv(pid as i32, &local, 1, &remote, 1, 0) };
            if n > 0 {
                return Some(n as usize);
            }
            if n < 0 {
                let error = io::Error::last_os_error();
                match error.raw_os_error() {
                    // A bad address fails in the caller as well and
                    // touches no file.
                    Some(libc::EFAULT) => (),
                    // The caller has ended: see `gone`.
                    Some(libc::ESRCH) => (),
                    _ if gone(pid) => (),
                    // Anything else means this process cannot see what
                    // the call names.
                    _ => self.incomplete(&format!(
                        "the memory of `{}` could not be read: {error}",
                        command_line(pid)
                    )),
                }
            }
            None
        }

        /// A call of a thread that is still there could not be made out.
        fn lost(&mut self, tid: u32, what: &str) {
            if !gone(tid) {
                self.incomplete(&format!("{what}, in `{}`", command_line(tid)));
            }
        }

        fn string(&mut self, pid: u32, address: u64) -> Option<Vec<u8>> {
            self.with_string(pid, address, |_, name| name.to_vec())
        }

        /// Read a NUL-terminated name into the reusable buffer. Leave the
        /// bytes in place until the caller finishes recording the path.
        /// Each read stays on one page, including for a name that ends
        /// immediately before unmapped memory.
        fn with_string<T>(
            &mut self,
            pid: u32,
            address: u64,
            use_name: impl FnOnce(&mut Self, &[u8]) -> T,
        ) -> Option<T> {
            if address == 0 {
                return None;
            }
            let mut used = 0;
            while used <= libc::PATH_MAX as usize {
                let at = address.checked_add(used as u64)?;
                let room = 4096 - (at & 4095) as usize;
                // Avoid fetching the rest of the page for each prefix
                // during canonicalization.
                let n =
                    self.remote_at(pid, at, if used == 0 { room.min(384) } else { room }, used)?;
                if let Some(end) = memchr::memchr(0, &self.buffer[used..used + n]) {
                    let bytes = std::mem::take(&mut self.buffer);
                    let result = use_name(self, &bytes[..used + end]);
                    self.buffer = bytes;
                    return Some(result);
                }
                used += n;
            }
            None
        }

        /// The absolute path a call names. `.` and empty components are
        /// dropped; `..` stays, since only the kernel knows where it leads
        /// once symbolic links are involved.
        fn resolve(&mut self, tid: u32, dirfd: i32, name: &[u8]) -> Option<PathBuf> {
            // A path through the caller's own working directory is a path
            // relative to that directory, whatever else is under /proc.
            const OWN: &[u8] = b"/proc/self/cwd";
            const OPEN: &[u8] = b"/proc/self/fd/";
            let whole = |rest: &&[u8]| rest.is_empty() || rest[0] == b'/';
            let mut own = name
                .strip_prefix(OWN)
                .filter(whole)
                .map(|rest| (rest, libc::AT_FDCWD));
            // And one through a directory the caller holds open is a path
            // relative to that directory.
            if own.is_none()
                && let Some(rest) = name.strip_prefix(OPEN)
            {
                let digits = rest.iter().take_while(|b| b.is_ascii_digit()).count();
                let number = std::str::from_utf8(&rest[..digits])
                    .ok()
                    .and_then(|n| n.parse::<i32>().ok());
                own = number
                    .map(|fd| (&rest[digits..], fd))
                    .filter(|(rest, _)| whole(rest));
            }
            let own = own.map(|(rest, fd)| (rest.strip_prefix(b"/").unwrap_or(rest), fd));
            let (name, dirfd) = match own {
                Some((rest, fd)) => (rest, fd),
                None => (name, dirfd),
            };
            let base = if own.is_none() && name.first() == Some(&b'/') {
                PathBuf::new()
            } else {
                let link = if dirfd == libc::AT_FDCWD {
                    format!("/proc/{tid}/cwd")
                } else {
                    format!("/proc/{tid}/fd/{dirfd}")
                };
                match fs::read_link(link) {
                    Ok(dir) if dir.is_absolute() => dir,
                    _ => return None,
                }
            };
            let resolved = joined(base.as_os_str().as_bytes(), name);
            if let Some((at, real)) = &self.config.shown {
                if resolved.starts_with(at) {
                    self.left_work(&resolved);
                } else if resolved.starts_with(real)
                    && !self
                        .config
                        .mount
                        .as_ref()
                        .is_some_and(|(_, target)| resolved.starts_with(target))
                    // What starts the compiler is where the workspace is.
                    && !runs_this_jato(tid)
                {
                    // Nothing it was given names the workspace by where
                    // it is. Something it read did.
                    self.left_mount(format!(
                        "{LEFT_WORK}: it named {} by where that is",
                        resolved.display()
                    ));
                }
            }
            Some(self.recorded_path(&resolved).unwrap_or(resolved))
        }

        fn recorded_path(&self, path: &Path) -> Option<PathBuf> {
            if let Some((mp, real)) = &self.config.mount
                && let Some(original) = crate::mount::unmount_path(path, mp, real).or_else(|| {
                    path.strip_prefix(mp)
                        .ok()
                        .filter(|rest| !crate::mount::leaves_target(real, rest))
                        .and_then(|_| crate::mount::unmount_keeping(path, mp, real))
                })
            {
                return Some(original);
            }
            if let Some((at, real)) = &self.config.shown
                && let Some(original) = crate::mount::unmount_keeping(path, at, real)
            {
                // The target directory can be inside the workspace, and
                // has names of its own.
                return Some(
                    self.config
                        .roots
                        .target_spelling(&original)
                        .unwrap_or(original),
                );
            }
            self.config.roots.target_spelling(path)
        }

        /// The kernel opens an interpreter before the new program makes its
        /// first syscall. Capture its stamp while exec is still stopped, so
        /// an update during the run invalidates the observation.
        fn interpreters(&mut self, tid: u32, program: &Path) {
            use crate::scan::Interpreter;
            let mut program = program.to_owned();
            for _ in 0..8 {
                let (name, script) = match crate::scan::interpreter(&program) {
                    Ok(Some(Interpreter::Script(path))) => (path, true),
                    Ok(Some(Interpreter::Loader(path))) => (path, false),
                    Ok(None) => return,
                    // exec also reports unsuccessful PATH searches. The
                    // missing executable has already been observed.
                    Err(e)
                        if e.downcast_ref::<io::Error>().is_some_and(|e| {
                            matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR))
                        }) =>
                    {
                        return;
                    }
                    Err(e) => {
                        self.incomplete(&format!("interpreter of {}: {e}", program.display()));
                        return;
                    }
                };
                let Some(path) = self.resolve(tid, libc::AT_FDCWD, name.as_os_str().as_bytes())
                else {
                    self.lost(tid, "an interpreter path could not be resolved");
                    return;
                };
                if self.ignored(&path) {
                    self.incomplete(&format!(
                        "{} uses an unobserved interpreter {}",
                        program.display(),
                        path.display()
                    ));
                    return;
                }
                self.touch_ref(&path, Use::Execute);
                if !script {
                    return;
                }
                program = path;
            }
            self.incomplete(&format!(
                "interpreter chain too long at {}",
                program.display()
            ));
        }

        fn ignored(&self, path: &Path) -> bool {
            (ephemeral(path) || self.config.ignore.iter().any(|p| path.starts_with(p)))
                && !path
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
        }

        fn touch(&mut self, path: PathBuf, how: Use) {
            self.touch_ref(&path, how);
        }

        fn remember_predecessor(
            config: &Config,
            saved: &mut HashMap<Stamp, Digest>,
            path: &Path,
            access: &mut Access,
            how: &Use,
            others: bool,
        ) {
            if access.nested_cargo
                && (matches!(how, Use::Remove { by_cargo: true })
                    || ((access.read || access.probed)
                        && matches!(
                            how,
                            Use::Write {
                                mode: WriteMode::Replace,
                                ..
                            }
                        )))
                && access.kind == Kind::File
                && !access.written
                && !access.removed
                && (1..=2).contains(&access.links)
                && access.link.is_none()
                && !access.executed
                && let Some(files) = &config.predecessors
                && let Some(stamp) = access.stamp
                // A recent change time is expected when Cargo has just
                // unlinked one name. A read followed by removal also needs
                // both original names and both snapshots at recording.
                && (!access.read || matches!(how, Use::Remove { by_cargo:true })
                    || crate::stamps::stamp_at_rest_by(stamp, files.started))
                && let Some(before) = access.note_capture(
                    if (access.read
                        && matches!(
                            how,
                            Use::Write {
                                mode: WriteMode::Replace,
                                ..
                            }
                        ))
                        || crate::command::is_nested_cargo_metadata(path)
                    {
                        files.capture_rewrite_read(&config.roots, path, stamp)
                    } else {
                        files.capture_rewrite(&config.roots, path, stamp)
                    },
                )
            {
                saved.insert(stamp, before);
                return;
            }
            // Only script activity can qualify. Cargo opens its own
            // coordination files too and must not spend the read budget.
            let update = others
                && matches!(
                    how,
                    Use::Write {
                        mode: WriteMode::Open | WriteMode::Existing,
                        read: true
                    }
                );
            let replace = matches!(
                how,
                Use::Write {
                    mode: WriteMode::Replace,
                    ..
                }
            );
            // In a separate script or tool scope the owner will be
            // known only when the report is absorbed. Capture now and
            // require a single script in the combined report.
            let after_read = others
                && replace
                && access.read
                && !access.nested_cargo
                && !access.own_read
                && access.by.len() <= 1;
            if (update
                || matches!(how, Use::Remove { by_cargo: false })
                || (access.probed && replace)
                || after_read)
                && access.kind == Kind::File
                && !access.written
                && !access.removed
                && access.links == 1
                && access.link.is_none()
                && let Some(files) = &config.predecessors
                && let Some(stamp) = access.stamp
                // A tool can read its index before opening it for update.
                // Snapshot the same inode before the first possible write.
                // A coarse timestamp that only settled after the first
                // read cannot verify the contents of that read.
                // Linkers may unlink an old object and archivers may
                // replace it directly. Capture the settled inode before
                // either operation. Recording checks the replacement.
                && (!access.read
                    || (!access.executed
                        && (update || after_read || (others && matches!(how, Use::Remove { by_cargo: false })))
                        && crate::stamps::stamp_at_rest_by(stamp, files.started)))
            {
                if !update
                    && !access.read
                    && !access.executed
                    && !access.updated
                    && !crate::stamps::stamp_at_rest(stamp)
                {
                    let probe = access.note_capture(files.capture_probe(
                        &config.roots,
                        path,
                        stamp,
                        access.mode,
                    ));
                    access.remember_probe(probe);
                    return;
                }
                let digest = if update {
                    files.capture_update(&config.roots, path, stamp)
                } else {
                    access.note_capture(files.capture(&config.roots, path, stamp))
                };
                if let Some(digest) = digest {
                    saved.insert(stamp, digest);
                }
            }
        }

        fn touch_ref(&mut self, path: &Path, how: Use) {
            self.touch_named(path, how, false);
        }

        fn outside_mount(&self, name: &[u8]) -> bool {
            let name = Path::new(OsStr::from_bytes(name));
            [&self.config.mount, &self.config.shown]
                .into_iter()
                .flatten()
                .all(|(mp, _)| !name.starts_with(mp))
        }

        /// Openat may be relative to a directory opened by absolute
        /// name. Treat the resolved name as a second condition too.
        fn absolute_name(&self, name: &[u8], directory_fd: bool, path: &Path) -> bool {
            if name.first() != Some(&b'/') {
                return directory_fd || self.fixed_cwd;
            }
            if name.starts_with(b"/proc/self/cwd/") {
                return self.fixed_cwd;
            }
            // A script can reuse the same descriptor number for its
            // own directory. Check where the observed name resolved.
            if let Some(rest) = name.strip_prefix(b"/proc/self/fd/219/")
                && let Some(target) = self.config.roots.path(crate::roots::TARGET)
                && path
                    .strip_prefix(target)
                    .is_ok_and(|p| p == Path::new(OsStr::from_bytes(rest)))
            {
                return false;
            }
            self.outside_mount(name)
        }

        fn touch_named(&mut self, path: &Path, how: Use, absolute: bool) {
            // The directory above the mountpoint is not the one above the
            // target directory. A program that goes up from where it was
            // told its target directory is finds nothing of what it would
            // have found, and nothing it did is to be kept.
            let shown = self
                .config
                .shown
                .as_ref()
                .is_some_and(|(at, _)| path.starts_with(at));
            let left = self.config.mount.as_ref().and_then(|(mp, real)| {
                let around = mp.parent()?;
                let left = path != around
                    && match path.strip_prefix(mp) {
                        // The cache may itself be named by a way that goes up.
                        Ok(rest) => {
                            crate::mount::has_parent(rest)
                                && crate::mount::leaves_target(real, rest)
                        }
                        Err(_) => !shown && path.starts_with(around),
                    };
                left.then(|| path.strip_prefix(around).ok().map(Path::to_owned))
            });
            if let Some(name) = left {
                if let Some(name) = &name
                    && self.searched_above(path, name, &how)
                {
                    return;
                }
                let how = match &name {
                    Some(name) if self.sought.get(name) == Some(&1) => LEFT_ABOVE,
                    _ => LEFT_MOUNT,
                };
                self.left_mount(format!("{how} at {}", path.display()));
            }
            if shown {
                self.left_work(path);
            }
            let mapped = self.recorded_path(path);
            let path = mapped.as_deref().unwrap_or(path);
            if let (Some((_, work)), Some((_, target))) = (&self.config.shown, &self.config.mount) {
                for (top, from) in [(work, 1), (target, 2)] {
                    if let Ok(rest) = path.strip_prefix(top)
                        && (1..=3).contains(&rest.components().count())
                        && rest
                            .components()
                            .all(|c| matches!(c, std::path::Component::Normal(_)))
                    {
                        *self.sought.entry(rest.to_owned()).or_default() |= from;
                    }
                }
            }
            // A test and every tool it starts can each load libraries from
            // the same fresh profile directory. One probe by the test
            // itself makes the directory metadata part of its pass.
            if self.testing && self.report.test_loader_dirs.contains(path) {
                let loader = matches!(how, Use::Probe)
                    && self
                        .test_loader_call
                        .is_some_and(|(tid, ip)| system_loader(tid, ip));
                if !loader {
                    self.report.test_loader_dirs.remove(path);
                }
            }
            if self.ignored(path) {
                if let Some(dir) = &self.config.state
                    && let Ok(rest) = path.strip_prefix(dir)
                    && let Some(first) = rest.components().next()
                    && self.report.state.len() < 64
                {
                    self.report.state.insert(first.as_os_str().to_owned());
                }
                return;
            }
            // rustc scans the directories Cargo has it search before
            // opening the source: the shared deps directory, or one for
            // each library further down the graph. Other jobs write
            // there during that scan. It opens each crate it uses, and a
            // macro can list the directory itself once it is compiling
            // the source.
            if !self.config.unlisted.is_empty()
                && matches!(how, Use::Read)
                && path.extension() == Some(OsStr::new("rs"))
            {
                self.config.unlisted.clear();
            }

            // Cargo also discovers the outer package's targets when it
            // runs under a build script, and asks about every file a
            // compiler of its own told it of: whether it is there, when
            // it changed and where its name leads. Record that as
            // Cargo's asking, just as without a separate script scope.
            // The script record keeps the input. A read or any probe by
            // another program still makes its contents a condition of
            // the enclosing script.
            // A script can also ask Cargo which targets it found.
            // Leave probes to Cargo alone only when we saw it building,
            // and keep any lookup of a setting the script gave it.
            let cargo = self.script_cargo.as_ref().filter(|c| {
                !matches!(how, Use::Probe | Use::ReadLink | Use::Read) || !c.named(path)
            });
            let script_cargo = cargo.is_some();
            if matches!(how, Use::Execute | Use::Remove { .. })
                && let Some(runs) = self.report.nested_runs.as_mut()
                && self.config.roots.split(path).0 == crate::roots::TARGET
            {
                if matches!(how, Use::Execute) {
                    runs.execute(path, script_cargo, self.caller, self.report.paths.get(path));
                } else if matches!(how, Use::Remove { .. })
                    && let Some(a) = self.report.paths.get(path)
                {
                    runs.removing(path, a);
                }
            }
            let building = !self.others && self.config.programs_in.is_some();
            let cargo_only = script_cargo || building;
            let build_only = cargo.is_some_and(|c| c.plain_build) || building;
            let others = self.others
                && !(build_only
                    && matches!(how, Use::Probe | Use::ReadLink)
                    && self.config.roots.split(path).0 == crate::roots::WORK);
            let state_only = (cargo_only
                && !matches!(
                    how,
                    Use::Read | Use::Execute | Use::Write { read: true, .. }
                ))
                || self
                    .unwrapped
                    .as_deref()
                    .is_some_and(|dir| path.starts_with(dir));
            // Look at the name only after mapping the target and skipping
            // ignored paths. A failed conditional write is a probe. Reuse
            // this lstat for the first observation instead of looking twice.
            let mut checked = None;
            let how = if let Use::Write {
                mode: mode @ (WriteMode::New { .. } | WriteMode::Existing),
                ..
            } = how
            {
                let stat = fs::symlink_metadata(path);
                let exists = match &stat {
                    Ok(m) if matches!(mode, WriteMode::Existing) && m.is_symlink() => {
                        match led_to(path) {
                            Ok(_) => true,
                            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
                            Err(_) => {
                                return self.incomplete("could not check a write through a link");
                            }
                        }
                    }
                    Ok(_) => true,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => false,
                    Err(_) => return self.incomplete("could not check a conditional write"),
                };
                checked = Some(stat);
                if exists == matches!(mode, WriteMode::Existing) {
                    how
                } else {
                    Use::Probe
                }
            } else {
                how
            };
            // Fast path: path already seen (>95% of calls and notes). Single
            // HashMap lookup, zero PathBuf allocations. Ordinary reads
            // and probes need no further metadata calls.
            let mut need_listing = false;
            if let Some(access) = self.report.paths.get_mut(path) {
                access.repeated = true;
                access.cargo_only &= cargo_only;
                access.build_only &= build_only;
                access.state_only &= state_only;
                if !self.report.directories.is_empty()
                    && (access.removed || matches!(how, Use::Write { .. }))
                {
                    self.report.directories.remove(path);
                }
                if !access.created || matches!(how, Use::Write { .. } | Use::Remove { .. }) {
                    access.mixed_owner |=
                        access.nested_cargo != script_cargo || access.others != others;
                    access.nested_cargo &= script_cargo;
                }
                access.absolute_link |= absolute && matches!(how, Use::ReadLink);
                access.absolute_lookup |= absolute && !matches!(how, Use::ReadLink);
                access.absolute_child |= absolute && others;
                if matches!(how, Use::List)
                    && access.listing.is_none()
                    && !access.created
                    && access.kind == Kind::Dir
                    && !Self::unlisted(&self.config, path)
                {
                    need_listing = true;
                } else {
                    if matches!(how, Use::Execute) {
                        self.starting = Some(path.to_path_buf());
                    }
                    Self::remember_predecessor(
                        &self.config,
                        &mut self.report.predecessors,
                        path,
                        access,
                        &how,
                        others,
                    );
                    Self::apply_use(
                        access,
                        path,
                        how,
                        None,
                        self.caller,
                        self.now,
                        others,
                        self.under,
                    );
                    return;
                }
            }
            if need_listing {
                let listing = self.snapshot(path);
                let access = self.report.paths.get_mut(path).unwrap();
                Self::apply_use(
                    access,
                    path,
                    how,
                    listing,
                    self.caller,
                    self.now,
                    others,
                    self.under,
                );
                return;
            }
            if self.report.paths.len() >= MAX_PATHS {
                self.incomplete("more paths than can be recorded");
                return;
            }
            // One event can add several paths, for instance both names
            // of a rename. Check again before admitting another name.
            if self.testing
                && self.now > MAX_TEST_PATHS as u64
                && self.report.paths.len() >= MAX_TEST_PATHS
            {
                return self.incomplete(TEST_PATH_LIMIT);
            }
            // lstat tells a link from what it leads to. Only links cost a
            // second call. Opening a directory does not examine its entries.
            let (kind, stamp, links, mode, link) = match checked
                .unwrap_or_else(|| fs::symlink_metadata(path))
            {
                Ok(m) if m.file_type().is_symlink() => {
                    if self.testing {
                        self.report
                            .test_links
                            .insert(path.to_owned(), (Stamp::of(&m), m.nlink(), file_mode(&m)));
                    }
                    let link = fs::read_link(path).ok();
                    match led_to(path) {
                        Ok(m) => (
                            kind_of(&m),
                            Some(Stamp::of(&m)),
                            m.nlink(),
                            file_mode(&m),
                            link,
                        ),
                        Err(e) => {
                            let Some(kind) = Kind::lookup_error(&e) else {
                                return self.incomplete("could not verify a failed path lookup");
                            };
                            (kind, None, 0, 0, link)
                        }
                    }
                }
                Ok(m) => (
                    kind_of(&m),
                    Some(Stamp::of(&m)),
                    m.nlink(),
                    file_mode(&m),
                    None,
                ),
                Err(e) => {
                    let Some(kind) = Kind::lookup_error(&e) else {
                        return self.incomplete("could not verify a failed path lookup");
                    };
                    (kind, None, 0, 0, None)
                }
            };
            let listing = if matches!(how, Use::List)
                && kind == Kind::Dir
                && !Self::unlisted(&self.config, path)
            {
                self.snapshot(path)
            } else {
                None
            };
            if matches!(how, Use::Execute) {
                self.starting = Some(path.to_path_buf());
            }
            let mut access = Access {
                kind,
                replacement: None,
                mixed_owner: false,
                links_after_cleanup: false,
                stamp,
                links,
                mode,
                link,
                read: false,
                probed: false,
                link_only: matches!(how, Use::ReadLink),
                absolute_lookup: absolute && !matches!(how, Use::ReadLink),
                absolute_link: absolute && matches!(how, Use::ReadLink),
                absolute_child: absolute && others,
                repeated: false,
                listing: None,
                executed: false,
                ran_old: false,
                written: false,
                created: false,
                updated: false,
                removed: false,
                appeared: false,
                origin: None,
                writer: None,
                others: false,
                listed_by_others: false,
                by: Vec::new(),
                stray: false,
                wrote: 0,
                own_read: false,
                own_wrote: false,
                tried_removal: false,
                exclusive_create: false,
                replaced_alone: false,
                nested_cargo: script_cargo,
                cargo_only,
                build_only,
                state_only,
                opened_for_read: false,
                linked_to_state: false,
                first: self.now,
                made: 0,
                last: self.now,
            };
            Self::remember_predecessor(
                &self.config,
                &mut self.report.predecessors,
                path,
                &mut access,
                &how,
                others,
            );
            Self::apply_use(
                &mut access,
                path,
                how,
                listing,
                self.caller,
                self.now,
                others,
                self.under,
            );
            self.report.paths.insert(path.to_path_buf(), access);
        }

        #[allow(clippy::too_many_arguments)]
        fn apply_use(
            access: &mut Access,
            path: &Path,
            how: Use,
            listing: Option<Vec<ListedEntry>>,
            caller: u32,
            now: u64,
            others: bool,
            under: u16,
        ) {
            access.last = now;
            access.opened_for_read |= matches!(how, Use::Read);
            access.link_only &= matches!(how, Use::ReadLink);
            if others {
                access.links_after_cleanup = matches!(how, Use::ReadLink)
                    && under == 0
                    && (access.links_after_cleanup || (!access.others && !access.stray))
                    && access.by.is_empty()
                    && access.tried_removal
                    && (access.removed || access.replaced_alone);
            } else if matches!(how, Use::Write { .. } | Use::Remove { .. }) {
                access.links_after_cleanup = false;
            }
            access.others |= others;
            access.listed_by_others |= others && matches!(how, Use::List);
            // A script's Cargo can ask about a workspace file without
            // reading it. If it was missing, no compiler will read it
            // and tell us to run the script when it appears. Keep the
            // script among its readers as Report::absorb does.
            if others || (under != 0 && access.kind.missing() && !access.created) {
                match under {
                    0 => access.stray = true,
                    under if !access.by.contains(&under) => access.by.push(under),
                    _ => (),
                }
                if matches!(how, Use::Write { .. }) {
                    access.wrote = under;
                }
            } else if matches!(how, Use::Read | Use::List | Use::Execute) {
                access.own_read = true;
            } else if matches!(how, Use::Write { .. }) {
                access.own_wrote = true;
            }
            // A program that was run was run, whoever made it and whenever.
            access.executed |= matches!(how, Use::Execute);
            match how {
                // What the command already removed is gone by its own hand: a
                // subsequent stat/read (such as `ar` calling `stat` after `cc`
                // called `remove_file`) only sees ENOENT from that removal, not
                // what was on disk before the command started — unless an
                // external writer recreated the path in between.
                Use::Probe | Use::ReadLink | Use::Read | Use::Execute if access.removed => {
                    let meta = fs::symlink_metadata(path).ok();
                    if let Some(r) = access.replacement.as_mut() {
                        r.seen = meta.as_ref().and_then(|m| {
                            if !m.is_file() || m.nlink() != 1 {
                                return None;
                            }
                            let stamp = Stamp::of(m);
                            if access.appeared {
                                r.seen.filter(|(_, old)| *old == stamp)
                            } else {
                                Some((now, stamp))
                            }
                        });
                    }
                    if meta.is_some() {
                        access.probed = true;
                        access.appeared = true;
                    }
                }
                Use::Read | Use::Execute if access.kind.missing() && !access.written => {
                    access.probed = true;
                    access.appeared |= !access.same_miss(path, &fs::symlink_metadata(path));
                }
                Use::Read if !access.created => access.read = true,
                Use::Probe | Use::ReadLink if !access.created => access.probed = true,
                Use::List if !access.created => {
                    access.probed = true;
                    if listing.is_some() {
                        access.listing = listing;
                    }
                }
                Use::Execute if !access.created => {
                    access.read = true;
                    access.ran_old = true;
                }
                Use::Read | Use::Probe | Use::ReadLink | Use::List | Use::Execute => (),
                Use::Write { mode, read } => {
                    let replace = matches!(mode, WriteMode::Replace | WriteMode::New { .. });
                    let exclusive = matches!(mode, WriteMode::New { by_cargo: false });
                    // A command cannot depend on finding its own creations
                    // missing. The first unlink, if any, already accounts
                    // for what occupied this name before it ran.
                    access.exclusive_create |= exclusive && !access.written && !access.removed;
                    access.replaced_alone = replace
                        && access.removed
                        && access.tried_removal
                        && !access.written
                        && !access.others
                        && !access.stray
                        && access.by.is_empty()
                        && !access.executed
                        && !access.appeared;
                    access.written = true;
                    if !access.created {
                        if replace
                            || (matches!(mode, WriteMode::Open)
                                && fs::symlink_metadata(path).is_err())
                        {
                            access.created = true;
                            access.made = now;
                        } else {
                            access.updated = true;
                            access.read |= read;
                        }
                    }
                    access.removed = false;
                    // A result may be turned down for this, and which
                    // program it was is the first thing anyone asks.
                    if (access.read || access.updated) && access.writer.is_none() {
                        access.writer = Some(command_line(caller).into());
                    }
                }
                Use::Remove { by_cargo } => {
                    if !access.written && !access.created {
                        // A nested Cargo clears diagnostics and replaces
                        // uplifted binaries. Like a Cargo probe, its miss
                        // can match the exact TARGET file it then creates.
                        // A script can branch on the same unlink failing.
                        if by_cargo && access.kind == Kind::Absent {
                            access.probed = true;
                        } else {
                            access.tried_removal = true;
                        }
                        if access.writer.is_none()
                            && (access.kind != Kind::Absent || access.link.is_some())
                        {
                            access.writer = Some(command_line(caller).into());
                        }
                    }
                    access.removed = true;
                    if !by_cargo
                        && others
                        && !access.written
                        && matches!(access.kind, Kind::File | Kind::Dir)
                    {
                        access
                            .replacement
                            .get_or_insert_with(Default::default)
                            .removed_at = now;
                    } else if let Some(r) = access.replacement.as_mut() {
                        r.removed_at = 0;
                    }
                }
            }
        }

        /// Cargo can have one compiler search hundreds of directories.
        /// They are given in order.
        fn unlisted(config: &Config, path: &Path) -> bool {
            config
                .unlisted
                .binary_search_by(|dir| dir.as_path().cmp(path))
                .is_ok()
        }

        fn snapshot(&mut self, dir: &Path) -> Option<Vec<ListedEntry>> {
            let read = || -> io::Result<Vec<ListedEntry>> {
                let mut names = Vec::new();
                for entry in fs::read_dir(dir)? {
                    let entry = entry?;
                    let name = entry.file_name();
                    if !self
                        .report
                        .paths
                        .get(&dir.join(&name))
                        .is_some_and(|a| a.written)
                    {
                        names.push(ListedEntry::read(&entry, name)?);
                    }
                }
                Ok(names)
            };
            match read() {
                Ok(names) => Some(names),
                Err(e) => {
                    self.incomplete(&format!(
                        "could not observe entries of {}: {e}",
                        dir.display()
                    ));
                    None
                }
            }
        }

        fn readlink(&mut self, tid: u32, dirfd: i32, address: u64) {
            self.with_string(tid, address, |tracker, name| {
                tracker.readlink_named(tid, dirfd, name)
            });
        }

        fn readlink_named(&mut self, tid: u32, dirfd: i32, name: &[u8]) {
            // readlink on the descriptor name itself does not follow
            // it. In particular a pipe has no filesystem path. A name
            // below the descriptor still resolves through it as usual.
            if name == b"/proc/self/cwd"
                || name
                    .strip_prefix(b"/proc/self/fd/")
                    .is_some_and(|fd| !fd.is_empty() && fd.iter().all(u8::is_ascii_digit))
            {
                return;
            }
            // Canonicalization issues a readlink for each successive
            // prefix. A clean absolute prefix needs neither a base
            // directory nor a new allocation to drop empty components.
            // Hidden directories and `..` survive joined_into unchanged.
            if name.starts_with(b"/")
                && !name.starts_with(b"/proc/")
                && !name.ends_with(b"/")
                && !name.ends_with(b"/.")
                && memchr::memmem::find(name, b"//").is_none()
                && memchr::memmem::find(name, b"/./").is_none()
            {
                let path = Path::new(OsStr::from_bytes(name));
                let mapped = self.recorded_path(path);
                self.touch_named(
                    mapped.as_deref().unwrap_or(path),
                    Use::ReadLink,
                    self.outside_mount(name),
                );
            } else if let Some(path) = self.resolve(tid, dirfd, name) {
                let absolute = self.absolute_name(name, dirfd != libc::AT_FDCWD, &path);
                self.touch_named(&path, Use::ReadLink, absolute);
            } else {
                self.lost(tid, "a symbolic link path could not be resolved");
            }
        }

        fn at(&mut self, tid: u32, dirfd: i32, name: u64, how: Use) {
            self.at_path(tid, dirfd, name, how, false);
        }

        fn at_path(
            &mut self,
            tid: u32,
            dirfd: i32,
            name: u64,
            how: Use,
            cargo_link: bool,
        ) -> Option<PathBuf> {
            self.with_string(tid, name, |tracker, name| {
                tracker.named_at(tid, dirfd, name, how, cargo_link)
            })?
        }

        fn named_at(
            &mut self,
            tid: u32,
            dirfd: i32,
            name: &[u8],
            how: Use,
            cargo_link: bool,
        ) -> Option<PathBuf> {
            match self.resolve(tid, dirfd, name) {
                Some(path) => {
                    let reading = matches!(how, Use::Read);
                    let absolute = (reading
                        || matches!(how, Use::Probe | Use::Write { read: true, .. }))
                        && self.absolute_name(name, dirfd != libc::AT_FDCWD, &path);
                    self.touch_named(&path, how, absolute);
                    if cargo_link && self.others {
                        let placed = self.recorded_path(&path).unwrap_or_else(|| path.clone());
                        self.report.cargo_links.insert(placed);
                    }
                    if reading
                        && path
                            .file_name()
                            .is_some_and(|name| name.as_bytes().starts_with(b"dep-"))
                        && self.report.paths.get(&path).is_some_and(|a| {
                            a.kind == Kind::File && !a.written && !a.removed && a.link.is_none()
                        })
                    {
                        self.marker_read = Some(path.clone());
                    }
                    Some(path)
                }
                None => {
                    self.lost(tid, "a path could not be resolved");
                    None
                }
            }
        }

        // Two compilers can try to create the same temporary directory.
        // Only consider the first mkdir on a name outside both roots.
        // At removal, identify the directory while it still exists.
        fn mkdir(&mut self, tid: u32, fd: i32, name: u64, how: Use) {
            let Some(path) = self.at_path(tid, fd, name, how, false) else {
                return;
            };
            if self.report.refused.len() < 64
                && self.report.paths.get(&path).is_some_and(|a| {
                    a.kind == Kind::Dir && a.probed && a.first == self.now && !a.repeated
                })
            {
                self.report.refused.insert(path.clone());
            }
            if self.report.directories.len() < 64
                && self.config.programs_in.is_none()
                && let Some(a) = self.report.paths.get(&path)
                && a.first == self.now
                && !a.repeated
                && a.link.is_none()
                && match self.config.roots.split(&path) {
                    (crate::roots::ABSOLUTE, _) => true,
                    (crate::roots::WORK, rest) => rest.starts_with(".."),
                    _ => false,
                }
            {
                let event = match a.kind {
                    Kind::Absent if a.exclusive_create => DirectoryAttempt::Creating,
                    Kind::Dir if a.probed => {
                        let Some(stamp) = a.stamp else { return };
                        DirectoryAttempt::Occupied {
                            at: a.first,
                            id: (stamp.dev, stamp.ino),
                        }
                    }
                    _ => return,
                };
                self.report.directories.insert(path, event);
            }
        }

        fn rmdir(&mut self, tid: u32, fd: i32, name: u64, how: Use) {
            let Some(path) = self.at_path(tid, fd, name, how, false) else {
                return;
            };
            if let Some(DirectoryAttempt::Creating) = self.report.directories.remove(&path)
                && let Some(a) = self.report.paths.get(&path)
                && a.first == a.made
                && a.removed
                && let Ok(meta) = fs::symlink_metadata(&path)
                && meta.is_dir()
            {
                self.report.directories.insert(
                    path,
                    DirectoryAttempt::Removing {
                        start: a.made,
                        end: self.now,
                        id: (meta.dev(), meta.ino()),
                    },
                );
            }
        }

        fn linked(&mut self, tid: u32, src: (i32, u64), dst: (i32, u64), cargo: bool) {
            let source = self.at_path(tid, src.0, src.1, Use::Read, cargo);
            let destination = self.at_path(
                tid,
                dst.0,
                dst.1,
                Use::Write {
                    mode: WriteMode::New { by_cargo: cargo },
                    read: false,
                },
                cargo,
            );
            if let (Some(dir), Some(src), Some(dst)) = (&self.config.state, source, destination)
                && src.extension().is_some_and(|ext| ext == "rmeta")
                && self
                    .recorded_path(&dst)
                    .as_deref()
                    .unwrap_or(&dst)
                    .starts_with(dir)
            {
                let path = self.recorded_path(&src).unwrap_or(src);
                if let Some(a) = self.report.paths.get_mut(&path) {
                    a.linked_to_state = true;
                }
            }
        }

        fn open(&mut self, tid: u32, dirfd: i32, name: u64, flags: u64, cargo: bool) {
            let flags = flags as i32;
            let mode = flags & libc::O_ACCMODE;
            let writes = mode != libc::O_RDONLY
                || flags & (libc::O_CREAT | libc::O_TRUNC) != 0
                || flags & libc::O_TMPFILE == libc::O_TMPFILE;
            if !writes {
                // Opened only to name the place, it cannot be read or
                // listed.
                let how = if flags & libc::O_PATH != 0 {
                    Use::Probe
                } else {
                    Use::Read
                };
                return self.at(tid, dirfd, name, how);
            }
            // An unnamed temporary file never appears in the directory.
            if flags & libc::O_TMPFILE == libc::O_TMPFILE {
                return;
            }
            let op = if flags & libc::O_CREAT == 0 {
                WriteMode::Existing
            } else if flags & libc::O_EXCL != 0 {
                WriteMode::New { by_cargo: cargo }
            } else if flags & libc::O_TRUNC != 0 {
                WriteMode::Replace
            } else {
                WriteMode::Open
            };
            self.at(
                tid,
                dirfd,
                name,
                Use::Write {
                    mode: op,
                    read: mode == libc::O_RDWR && flags & libc::O_TRUNC == 0,
                },
            );
        }

        /// A linker or a script can set permissions on a file it just
        /// wrote. The output already carries its final permission bits.
        /// A chmod alone supplies no bytes to put back, and directories,
        /// extra links and special bits cannot be restored as file modes.
        /// We see the attempt before the kernel says whether it succeeded.
        fn chmod(&mut self, tid: u32, fd: i32, name: Option<u64>, mode: u64, flags: u32) {
            let name = match name {
                None => Vec::new(), // fchmod
                Some(address) => match self.string(tid, address) {
                    Some(name) if !name.is_empty() || flags & AT_EMPTY_PATH != 0 => name,
                    _ => return self.lost(tid, "a mode change had no usable name"),
                },
            };
            let Some(path) = self.resolve(tid, fd, &name) else {
                return self.lost(tid, "the file of a mode change could not be named");
            };
            // A descriptor can still name a file that has been unlinked,
            // even if a new file has exactly the name /proc reports.
            let descriptor = if name.is_empty() {
                Some(fd)
            } else {
                name.strip_prefix(b"/proc/self/fd/")
                    .and_then(|s| std::str::from_utf8(s).ok()?.parse::<i32>().ok())
            };
            let same_file = |fd: i32, meta: &fs::Metadata| {
                fs::metadata(format!("/proc/{tid}/fd/{fd}"))
                    .is_ok_and(|m| (m.dev(), m.ino()) == (meta.dev(), meta.ino()))
            };
            // Where a hard link would cross a mount, rustc copies an
            // object into its private state, including the permissions.
            // Writes there are deliberately ignored. The mode is private
            // too only where no link leads outside or gives it another name.
            if let Some(dir) = &self.config.state
                && path != *dir
                && path.starts_with(dir)
                && self.ignored(&path)
                && let Some(meta) = crate::target_cleanup::link_free_metadata(&path)
                && meta.is_file()
                && meta.nlink() == 1
                && descriptor.is_none_or(|fd| same_file(fd, &meta))
            {
                return;
            }
            if flags & !(AT_EMPTY_PATH | libc::AT_SYMLINK_NOFOLLOW as u32) == 0
                && mode & 0o7000 == 0
                && let Some(a) = self.report.paths.get(&path)
                && a.created
                && !a.removed
                && a.wrote == self.under
                && let Ok(meta) = fs::symlink_metadata(&path)
                && meta.is_file()
                && meta.nlink() == 1
                // An unsuccessful O_TRUNC or rename may have left the
                // original file exactly where it was.
                && !a.stamp.is_some_and(|old| old.same_contents(&Stamp::of(&meta)))
                && descriptor.is_none_or(|fd| same_file(fd, &meta))
            {
                return self.touch_ref(
                    &path,
                    Use::Write {
                        mode: WriteMode::Existing,
                        read: false,
                    },
                );
            }
            // Some linkers move the old program aside, set its permissions
            // through a descriptor and rewrite it before moving it back.
            // Keep both names marked as updates. The recorder still needs
            // to verify that the compiler wrote this output.
            if let Some(modes) = &mut self.link_modes
                && flags == 0
                && mode <= 0o777
                && let Some(fd) = descriptor
                && let Some(temp) = self.report.paths.get(&path)
                && temp.kind == Kind::Absent
                && temp.link.is_none()
                && temp.written
                && temp.updated
                && !temp.removed
                && let Some(output) = &temp.origin
                && output.parent() == path.parent()
                && self.config.roots.split(output).0 == crate::roots::TARGET
                && let Some(old) = self.report.paths.get(output)
                && old.kind == Kind::File
                && old.removed
                && !old.written
                && old.link.is_none()
                && old.links == 1
                && old.mode & 0o111 != 0
                && let Some(previous) = old.stamp
                && let Ok(meta) = fs::symlink_metadata(&path)
                && meta.is_file()
                && meta.nlink() == 1
                && (meta.dev(), meta.ino()) == (previous.dev, previous.ino)
                && same_file(fd, &meta)
            {
                modes.insert(
                    path,
                    LinkMode {
                        output: output.clone(),
                        previous,
                        mode: mode as u16,
                    },
                );
                return;
            }
            self.incomplete(&format!(
                "`{}` tried to change the mode of {}, which cannot be reproduced",
                command_line(tid),
                path.display(),
            ));
        }

        fn check_link_modes(&mut self) {
            for (temporary, change) in self.link_modes.take().into_iter().flatten() {
                let output = &change.output;
                if self.report.paths.get(&temporary).is_some_and(|a| a.removed)
                    && fs::symlink_metadata(&temporary)
                        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
                    && self.report.paths.get(output).is_some_and(|a| {
                        a.written && a.updated && !a.removed && a.origin.as_ref() == Some(output)
                    })
                    && let Ok(meta) = fs::symlink_metadata(output)
                    && meta.is_file()
                    && meta.nlink() == 1
                    && (meta.dev(), meta.ino()) == (change.previous.dev, change.previous.ino)
                    && !change.previous.same_contents(&Stamp::of(&meta))
                    && file_mode(&meta) == change.mode
                {
                    continue;
                }
                self.incomplete(&format!(
                    "could not verify the mode change on {} after moving {}",
                    temporary.display(),
                    output.display()
                ));
            }
        }

        fn handle(&mut self, data: &Data, tid: u32, cargo: bool, supervisor: Option<&[u8]>) {
            self.caller = tid;
            let a = &data.args;
            let call = data.nr as u32;
            let remove = Use::Remove { by_cargo: cargo };
            *self.report.reported.entry(call).or_default() += 1;
            if data.arch != nr::ARCH || (cfg!(target_arch = "x86_64") && call >= 0x4000_0000) {
                return self.incomplete("a program used another system call table");
            }
            const CWD: i32 = libc::AT_FDCWD;
            let replace = Use::Write {
                mode: WriteMode::Replace,
                read: false,
            };
            let new = Use::Write {
                mode: WriteMode::New { by_cargo: cargo },
                read: false,
            };
            match call {
                CHDIR | FCHDIR if !cargo => {
                    let (fd, name) = if call == FCHDIR {
                        (a[0] as i32, Vec::new())
                    } else {
                        let Some(name) = self.string(tid, a[0]) else {
                            return;
                        };
                        (CWD, name)
                    };
                    // Jato starts a compiler that is shown its workspace
                    // elsewhere in the directory there. That is where the
                    // compiler runs, and nothing it did.
                    if call == CHDIR
                        && self.config.shown.as_ref().is_some_and(|(at, _)| {
                            Path::new(OsStr::from_bytes(&name)).starts_with(at)
                        })
                        && runs_this_jato(tid)
                    {
                        return;
                    }
                    if let Some(path) = self.resolve(tid, fd, &name) {
                        let absolute = self.absolute_name(&name, fd != CWD, &path);
                        self.fixed_cwd |= absolute;
                        self.touch_named(&path, Use::Probe, absolute);
                    } else {
                        self.lost(tid, "a working directory could not be resolved");
                    }
                }
                CHDIR | FCHDIR => (),
                nr::OPENAT => self.open(tid, a[0] as i32, a[1], a[2], cargo),
                nr::OPEN => self.open(tid, CWD, a[0], a[1], cargo),
                nr::CREAT => self.at(tid, CWD, a[0], replace),
                nr::OPENAT2 => {
                    // struct open_how starts with the 64-bit flags.
                    let flags = match self.remote(tid, a[2], 8) {
                        Some(8) => u64::from_ne_bytes(self.buffer[..8].try_into().unwrap()),
                        _ => 0,
                    };
                    self.open(tid, a[0] as i32, a[1], flags, cargo)
                }
                nr::READLINK => self.readlink(tid, CWD, a[0]),
                nr::READLINKAT => self.readlink(tid, a[0] as i32, a[1]),
                nr::STAT | nr::LSTAT | nr::ACCESS => self.at(tid, CWD, a[0], Use::Probe),
                nr::NEWFSTATAT | nr::STATX => {
                    let flags = if call == nr::STATX { a[2] } else { a[3] };
                    self.with_string(tid, a[1], |tracker, name| {
                        if !name.is_empty() || flags as u32 & AT_EMPTY_PATH == 0 {
                            tracker.named_at(tid, a[0] as i32, name, Use::Probe, false);
                        }
                    });
                }
                nr::FACCESSAT | nr::FACCESSAT2 => self.at(tid, a[0] as i32, a[1], Use::Probe),
                nr::EXECVE => self.at(tid, CWD, a[0], Use::Execute),
                nr::EXECVEAT => {
                    let name = self.string(tid, a[1]).unwrap_or_default();
                    if name.is_empty() {
                        match fs::read_link(format!("/proc/{tid}/fd/{}", a[0] as i32)) {
                            Ok(path) if path.is_absolute() => self.touch(path, Use::Execute),
                            _ => self.lost(tid, "a program was run from a descriptor"),
                        }
                    } else if let Some(path) = self.resolve(tid, a[0] as i32, &name) {
                        self.touch(path, Use::Execute)
                    }
                }
                nr::GETDENTS64 | nr::GETDENTS => {
                    match fs::read_link(format!("/proc/{tid}/fd/{}", a[0] as i32)) {
                        Ok(path) if path.is_absolute() => self.touch(path, Use::List),
                        _ => self.lost(tid, "a listed directory could not be named"),
                    }
                }
                nr::RENAME => self.moved(tid, CWD, a[0], CWD, a[1], false),
                nr::RENAMEAT | nr::RENAMEAT2 => {
                    let flags = if call == nr::RENAMEAT2 {
                        a[4] as u32
                    } else {
                        0
                    };
                    if flags & !libc::RENAME_NOREPLACE != 0 {
                        return self.lost(tid, "a rename used unsupported flags");
                    }
                    self.moved(tid, a[0] as i32, a[1], a[2] as i32, a[3], flags != 0)
                }
                nr::LINK => self.linked(tid, (CWD, a[0]), (CWD, a[1]), cargo),
                nr::LINKAT => self.linked(tid, (a[0] as i32, a[1]), (a[2] as i32, a[3]), cargo),
                nr::SYMLINK => self.at(tid, CWD, a[1], new),
                nr::SYMLINKAT => self.at(tid, a[1] as i32, a[2], new),
                nr::MKDIR => self.mkdir(tid, CWD, a[0], new),
                nr::MKDIRAT => self.mkdir(tid, a[0] as i32, a[1], new),
                nr::MKNOD => self.at(tid, CWD, a[0], new),
                nr::MKNODAT => self.at(tid, a[0] as i32, a[1], new),
                nr::CHMOD => self.chmod(tid, CWD, Some(a[0]), a[1], 0),
                FCHMOD => self.chmod(tid, a[0] as i32, None, a[1], 0),
                FCHMODAT => self.chmod(tid, a[0] as i32, Some(a[1]), a[2], 0),
                FCHMODAT2 => self.chmod(tid, a[0] as i32, Some(a[1]), a[2], a[3] as u32),
                nr::TRUNCATE => self.at(
                    tid,
                    CWD,
                    a[0],
                    Use::Write {
                        mode: WriteMode::Existing,
                        read: false,
                    },
                ),
                nr::UNLINK => self.at(tid, CWD, a[0], remove),
                nr::RMDIR => self.rmdir(tid, CWD, a[0], remove),
                nr::UNLINKAT if a[2] as i32 & libc::AT_REMOVEDIR != 0 => {
                    self.rmdir(tid, a[0] as i32, a[1], remove)
                }
                nr::UNLINKAT => self.at(tid, a[0] as i32, a[1], remove),
                // Datagram senders can address a peer with sendto,
                // sendmsg or sendmmsg without bind or connect, even from
                // a socketpair. Do not infer isolation from the absence of
                // connect. Jato's own note channel is a private pair.
                SOCKET | SOCKETPAIR => {
                    let ty = a[1] as i32 & !(libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK);
                    match (a[0] as i32, ty) {
                        (libc::AF_UNIX, libc::SOCK_DGRAM | libc::SOCK_RAW)
                            if call != SOCKETPAIR || !runs_this_jato(tid) =>
                        {
                            self.lost(tid, "a Unix datagram socket could address an external peer");
                        }
                        (libc::AF_INET | libc::AF_INET6, libc::SOCK_DGRAM | libc::SOCK_RAW)
                        | (libc::AF_PACKET, _) => self.report.network = true,
                        _ => (),
                    }
                }
                nr::BIND => match self.unix_socket_addr(tid, a[1], a[2]) {
                    // Abstract names have no directory entry to recheck.
                    Some((true, _)) => self.lost(tid, "could not verify a free abstract socket"),
                    Some((false, path)) => {
                        // bind does not replace a file or an existing socket.
                        // Its result matters even if nobody ever connects.
                        match fs::symlink_metadata(&path) {
                            Ok(_) => self.touch(path, Use::Probe),
                            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                                self.touch(path, new);
                            }
                            Err(_) => self.lost(tid, "could not check a socket path"),
                        }
                    }
                    // Even a listener that never accepts a connection can
                    // depend on a port being available. UDP needs no connect.
                    None => self.report.network = true,
                },
                nr::CONNECT => {
                    let len = (a[2] as usize).clamp(2, 110);
                    let Some(n) = self.remote(tid, a[1], len) else {
                        return;
                    };
                    if n < 2 {
                        return;
                    }
                    let addr = self.buffer[..n].to_vec();
                    match u16::from_ne_bytes([addr[0], addr[1]]) as i32 {
                        libc::AF_UNIX => {
                            let name = &addr[2..];
                            let is_abstract = name.first() == Some(&0);
                            let end = if is_abstract {
                                name.len()
                            } else {
                                memchr::memchr(0, name).unwrap_or(name.len())
                            };
                            let path = if is_abstract || end == 0 {
                                PathBuf::from(OsStr::from_bytes(&name[..end]))
                            } else {
                                self.resolve(tid, CWD, &name[..end]).unwrap_or_else(|| {
                                    PathBuf::from(OsStr::from_bytes(&name[..end]))
                                })
                            };
                            // A user service can have a jato- prefix too. A
                            // wrapper started after an atomic upgrade has a
                            // different inode. Accept its original executable
                            // path only for this build's own listener.
                            let supervisor = is_abstract
                                && name.starts_with(b"\0jato-")
                                && (runs_this_jato(tid)
                                    || (supervisor == Some(&name[1..])
                                        && fs::read_link(format!("/proc/{tid}/exe"))
                                            .is_ok_and(|p| crate::roots::is_own_jato_path(&p))));
                            if !supervisor
                                && !crate::command::harmless_socket(&path)
                                && self.report.sockets.len() < 64
                            {
                                self.report.sockets.push((path, command_line(tid)));
                            }
                        }
                        libc::AF_UNSPEC => (),
                        _ => self.report.network = true,
                    }
                }
                nr::SECCOMP => {
                    // Another listener cannot be added beneath this one, so
                    // that program will fail where it otherwise would not.
                    if a[0] == SECCOMP_SET_MODE_FILTER && a[1] & FLAG_NEW_LISTENER != 0 {
                        self.incomplete("a program needs a system call listener of its own");
                    }
                }
                nr::IO_URING_SETUP | nr::NAME_TO_HANDLE_AT | nr::OPEN_BY_HANDLE_AT => {
                    self.incomplete("a program can open files without naming them")
                }
                nr::UNSHARE => {
                    let expected = (libc::CLONE_NEWUSER | libc::CLONE_NEWNS) as u64;
                    let allowed =
                        self.config.mount.is_some() && a[0] == expected && runs_this_jato(tid);
                    if !allowed {
                        self.filesystem_view(tid, "unshare");
                    }
                }
                nr::MOUNT => {
                    let allowed = if let Some((mp, real)) = self.config.mount.clone()
                        && runs_this_jato(tid)
                    {
                        let dst = self
                            .string(tid, a[1])
                            .map(|b| PathBuf::from(OsString::from_vec(b)));
                        let flags = a[3] as libc::c_ulong;
                        if dst.as_deref() == Some(Path::new("/")) && flags & libc::MS_PRIVATE != 0 {
                            true
                        } else if dst.as_deref() == Some(mp.as_path()) && flags & libc::MS_BIND != 0
                        {
                            let src = self
                                .string(tid, a[0])
                                .map(|b| PathBuf::from(OsString::from_vec(b)));
                            src.as_deref() == Some(real.as_path())
                        } else if let Some((at, work)) = self.config.shown.clone()
                            && dst.as_deref() == Some(at.as_path())
                            && flags & libc::MS_BIND != 0
                        {
                            let src = self
                                .string(tid, a[0])
                                .map(|b| PathBuf::from(OsString::from_vec(b)));
                            src.as_deref() == Some(work.as_path())
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if !allowed {
                        self.filesystem_view(tid, "mount");
                    }
                }
                nr::CHROOT => self.filesystem_view(tid, "chroot"),
                nr::PIVOT_ROOT => self.filesystem_view(tid, "pivot_root"),
                nr::SETNS => self.filesystem_view(tid, "setns"),
                _ => (),
            }
        }

        /// Parse an `AF_UNIX` `sockaddr_un` from `tid` memory, returning
        /// `(is_abstract, normalized_path)` or `None` for non-Unix / unnamed
        /// (autobind) addresses.
        fn unix_socket_addr(
            &mut self,
            tid: u32,
            addr_ptr: u64,
            addr_len: u64,
        ) -> Option<(bool, PathBuf)> {
            let len = (addr_len as usize).clamp(2, 110);
            let n = self.remote(tid, addr_ptr, len)?;
            if n <= 2 {
                return None;
            }
            let addr = self.buffer[..n].to_vec();
            if u16::from_ne_bytes([addr[0], addr[1]]) as i32 != libc::AF_UNIX {
                return None;
            }
            let name = &addr[2..];
            if name.first() == Some(&0) {
                (name.len() > 1).then(|| (true, PathBuf::from(OsStr::from_bytes(name))))
            } else {
                let end = memchr::memchr(0, name).unwrap_or(name.len());
                if end == 0 {
                    return None;
                }
                let resolved = self.resolve(tid, libc::AT_FDCWD, &name[..end])?;
                Some((false, resolved))
            }
        }

        fn moved(
            &mut self,
            tid: u32,
            from_dir: i32,
            from: u64,
            to_dir: i32,
            to: u64,
            exclusive: bool,
        ) {
            let source = self
                .string(tid, from)
                .and_then(|name| self.resolve(tid, from_dir, &name));
            let Some(source) = source else {
                return self.lost(tid, "a moved file could not be named");
            };
            let Some(dest) = self
                .string(tid, to)
                .and_then(|name| self.resolve(tid, to_dir, &name))
            else {
                return self.lost(tid, "a moved file could not be named");
            };
            if exclusive {
                match fs::symlink_metadata(&dest) {
                    Ok(_) => {
                        self.touch(source, Use::Probe);
                        return self.touch(dest, Use::Probe);
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                    Err(_) => return self.lost(tid, "a move destination could not be checked"),
                }
            }
            // Linkers try to move an earlier output aside. With nothing
            // there the call fails and only shows that nothing was there.
            if fs::symlink_metadata(&source).is_err() {
                return self.touch(source, Use::Probe);
            }
            self.touch(source.clone(), Use::Remove { by_cargo: false });
            let (ours, origin) = match self.report.paths.get(&source) {
                Some(a) if !a.created => (false, a.origin.clone().or(Some(source))),
                _ => (true, None),
            };
            // The destination now holds what the source held: the command's
            // own data, or contents from before it started.
            self.touch(
                dest.clone(),
                Use::Write {
                    mode: if exclusive {
                        WriteMode::New { by_cargo: false }
                    } else {
                        WriteMode::Replace
                    },
                    read: false,
                },
            );
            if !ours && let Some(access) = self.report.paths.get_mut(&dest) {
                access.created = false;
                access.made = 0;
                access.updated = true;
                access.origin = origin;
            }
        }
    }

    /// Wait for a report, for the command to end, or for a note. `notes`
    /// is -1 where there is no socket for notes, and is then left out.
    fn readable(fd: RawFd, wake: RawFd, notes: RawFd, block: bool) -> (bool, bool, bool, bool) {
        let entry = |fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let mut fds = [entry(fd), entry(wake), entry(notes)];
        loop {
            let n = unsafe { libc::poll(fds.as_mut_ptr(), 3, if block { -1 } else { 0 }) };
            if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        (
            fds[0].revents & libc::POLLIN != 0,
            fds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0,
            fds[1].revents != 0,
            fds[2].revents & libc::POLLIN != 0,
        )
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ScopeKind {
        Compiler,
        Script(u16),
    }

    struct ObservedProgram {
        caller: Option<(u64, u64)>,
        script_cargo: std::sync::OnceLock<Option<Arc<ScriptCargo>>>,
        unwrapped: Option<Arc<Path>>,
        at: u64,
    }

    #[derive(Default)]
    struct Rechecks {
        reads: u64,
        build_script_reads: u64,
    }

    impl Rechecks {
        fn record(&mut self, path: &Path) {
            self.reads += 1;
            if path
                .file_name()
                .is_some_and(|name| name.as_encoded_bytes().starts_with(b"dep-build-script-"))
            {
                self.build_script_reads += 1;
            }
        }

        fn explain(&self, policy: Option<&Recheck>) {
            if self.reads == 0 {
                return;
            }
            // Only report counts. In particular a nested Cargo has no
            // access to the outer invocation's verified marker set.
            let (scope, policy, verified) = match policy {
                Some(Recheck::Units(paths)) => ("", "unverified", paths.len()),
                Some(Recheck::ClippyUnits(units)) => ("", "unverified", units.paths.len()),
                Some(Recheck::Clippy(paths)) => ("", "clippy", paths.len()),
                None => ("nested ", "nested", 0),
            };
            let message = format!(
                "rechecking {scope}Cargo fingerprints during selection (reads={}) policy={policy} verified_markers={verified} build_script_reads={} (Jato reports these fingerprints as missing only to Cargo for this check and leaves them in place)",
                self.reads, self.build_script_reads
            );
            crate::why::build_event("cargo", &message);
            crate::command::log("cargo", message);
        }
    }

    /// Everything recorded for one observed command: what the command and
    /// its children did, and separately what happened beneath each process
    /// that asked for a record of its own.
    struct State {
        whole: Tracker,
        supervisor: Option<Vec<u8>>,
        early_rechecks: Rechecks,
        nested_rechecks: Rechecks,
        scopes: HashMap<u32, (ScopeKind, Tracker)>,
        /// The scope each thread's reports belong to, and when that was
        /// last worked out.
        owner: HashMap<u32, (Option<u32>, u64)>,
        events: u64,
        /// Where watched programs send notes of what they are about to
        /// read. See `fast/shim.rs`.
        notes: Option<OwnedFd>,
        /// Reusable batch receive buffers for `recvmmsg` and path normalization.
        note_bufs: Option<Box<[[u8; abi::LONGEST]; 64]>>,
        path_scratch: Vec<u8>,
        /// The command's first process, which is the first to report.
        leader: Option<u32>,
        // In a live script supervisor the leader is the build script.
        // Only its real Cargo parent can identify a nested Cargo.
        script_caller: Option<(u64, u64)>,
        /// The programs the leader has been, after the one that started
        /// it: a toolchain manager's stand-in for Cargo, then Cargo, then
        /// perhaps a subcommand of Cargo's that starts Cargo again for the
        /// build. Each by its file's device and number.
        been: Vec<(u64, u64)>,
        /// How many programs the leader has tried to become.
        became: u32,
        /// The target directory, and where it is shown to the command:
        /// nobody has to have its files back after a power failure.
        made_again: Vec<PathBuf>,
        /// Which of the leader's programs a thread runs, if any.
        program: HashMap<u32, ObservedProgram>,
        /// Those seen starting a build script. A launcher, for example a
        /// shell on the way to Cargo, may also run under the script.
        starters: HashSet<(u64, u64)>,
        /// Executables beside the Cargo actually seen starting a script.
        compilers: HashSet<(u64, u64)>,
        /// The processes in which the command itself started a program
        /// from the directory it tells programs apart in, each with the
        /// program's number and the program's file, by which the process
        /// is known for the same one however long it runs.
        started: HashMap<u32, (u16, (u64, u64))>,
        /// The program in whose doing each thread runs, and when that was
        /// last worked out.
        under: HashMap<u32, (u16, u64)>,
    }

    /// The process a thread belongs to and that process's parent. Both
    /// stand near the top of the thread's status, after a name the kernel
    /// keeps to one line, so one read of its beginning has them: the
    /// kernel makes the whole of it anew for every read, and this is asked
    /// for every thread a build starts.
    fn ids(tid: u32) -> Option<(u32, u32)> {
        use std::io::Read;
        let mut status = [0u8; 384];
        let mut file = fs::File::open(format!("/proc/{tid}/status")).ok()?;
        let n = file.read(&mut status).ok()?;
        ids_in(&status[..n])
    }

    /// The same, from the beginning of a status.
    fn ids_in(status: &[u8]) -> Option<(u32, u32)> {
        let field = |name: &[u8]| {
            status
                .split(|byte| *byte == b'\n')
                .find_map(|line| line.strip_prefix(name))
                .and_then(|value| std::str::from_utf8(value).ok())
                .and_then(|value| value.trim().parse::<u32>().ok())
        };
        Some((field(b"Tgid:")?, field(b"PPid:")?))
    }

    #[cfg(test)]
    #[test]
    fn only_link_lookups_after_cleanup_leave_the_old_name_to_cargo() {
        let path = Path::new("target/debug/build/leaf/abcd/out/libleaf.rlib");
        let call = |a: &mut Access, how, others| {
            Tracker::apply_use(
                a,
                path,
                how,
                None,
                std::process::id(),
                a.last + 1,
                others,
                0,
            );
        };
        let remove = Use::Remove { by_cargo: true };
        let mut a = super::tests::seen(1, true);
        call(&mut a, Use::ReadLink, true);
        call(&mut a, remove, false);
        call(&mut a, Use::ReadLink, true);
        assert!(!a.links_after_cleanup);

        let mut a = super::tests::seen(1, true);
        call(&mut a, Use::Remove { by_cargo: true }, false);
        let mut stray = a.clone();
        stray.stray = true;
        call(&mut stray, Use::ReadLink, true);
        assert!(!stray.links_after_cleanup);
        call(&mut a, Use::ReadLink, true);
        call(&mut a, Use::ReadLink, true);
        assert!(a.links_after_cleanup && a.others && a.stray);
        for how in [Use::Probe, Use::Read, Use::Execute, Use::List] {
            let mut b = a.clone();
            call(&mut b, how, true);
            call(&mut b, Use::ReadLink, true);
            assert!(!b.links_after_cleanup);
        }
        let mut b = a.clone();
        call(&mut b, Use::Remove { by_cargo: true }, false);
        assert!(!b.links_after_cleanup);
        a.absorb(super::tests::seen(1, true));
        assert!(!a.links_after_cleanup);
    }

    #[cfg(test)]
    #[test]
    fn cargo_replacing_a_script_before_launch_keeps_earlier_readers_apart() {
        let path = Path::new("target/debug/build/leaf-hash/build-script-build");
        let pid = std::process::id();
        let mut initial = super::tests::seen(1, true);
        Tracker::apply_use(&mut initial, path, Use::Read, None, pid, 1, false, 0);
        for (reader, writer) in [(false, false), (true, false), (false, true)] {
            let mut a = initial.clone();
            Tracker::apply_use(
                &mut a,
                path,
                Use::Probe,
                None,
                pid,
                2,
                reader,
                u16::from(reader),
            );
            Tracker::apply_use(
                &mut a,
                path,
                Use::Remove { by_cargo: true },
                None,
                pid,
                3,
                false,
                0,
            );
            Tracker::apply_use(
                &mut a,
                path,
                Use::Write {
                    mode: WriteMode::Replace,
                    read: false,
                },
                None,
                pid,
                4,
                writer,
                u16::from(writer),
            );
            Tracker::apply_use(&mut a, path, Use::Execute, None, pid, 5, true, 1);
            assert_eq!(a.replaced_alone, !reader && !writer);
            assert!(a.others && a.read && a.executed && a.tried_removal);
            // A child report may only arrive after Cargo's writes.
            a.absorb(super::tests::seen(5, true));
            assert_eq!(a.replaced_alone, !reader && !writer);
            a.absorb(super::tests::seen(2, true));
            assert!(!a.replaced_alone);
        }
    }

    #[cfg(test)]
    #[test]
    fn a_thread_s_process_and_its_parent_stand_at_the_top_of_its_status() {
        let status = b"Name:\tPPid:\\n7 Tgid:\nUmask:\t0022\nState:\tS (sleeping)\n\
            Tgid:\t4100\nNgid:\t0\nPid:\t4107\nPPid:\t38\nTracerPid:\t0\nUid:\t1000";
        assert_eq!(ids_in(status), Some((4100, 38)));
        assert_eq!(ids_in(&status[..60]), None);
        let me = std::process::id();
        assert_eq!(
            ids(me),
            Some((me, std::os::unix::process::parent_id())),
            "this process's own status"
        );
    }

    impl Recheck {
        fn needed(&self, path: &Path, target: &Path) -> bool {
            let Ok(rel) = path.strip_prefix(target) else {
                return false;
            };
            let (verified, clippy_switch) = match self {
                Self::Units(paths) | Self::Clippy(paths) => (paths, false),
                Self::ClippyUnits(units) => (&units.paths, units.recheck_clippy),
            };
            let trusted = verified.contains(rel);
            if (trusted && !clippy_switch) || !crate::command::profile_marker(path, target) {
                return false;
            }
            // The extra lint check applies to verified units when changing
            // Clippy selection. Unknown units still need a full recheck.
            if !trusted && !matches!(self, Self::Clippy(_)) {
                return true;
            }
            // Only ask Cargo to redo its Clippy decisions. The Cargo
            // freshness file records CLIPPY_ARGS, but can omit the
            // primary-package switch that controls --no-deps. This is
            // an extra invalidation, never proof for a cache hit.
            use std::io::Read;
            use std::os::unix::fs::OpenOptionsExt;
            let mut bytes = Vec::new();
            const LIMIT: usize = 1024 * 1024;
            let read = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)
                .and_then(|f| f.take((LIMIT + 1) as u64).read_to_end(&mut bytes));
            read.is_err() || bytes.len() > LIMIT || crate::command::clippy_marker(&bytes)
        }
    }

    impl Report {
        pub(crate) fn changed_modes(&self) -> bool {
            [nr::CHMOD, FCHMOD, FCHMODAT, FCHMODAT2]
                .iter()
                .any(|nr| self.reported.contains_key(nr))
        }

        fn for_config(config: &Config) -> Self {
            Self {
                update_budget: config.predecessors.as_ref().map(|p| p.updates.clone()),
                ..Self::default()
            }
        }
    }

    impl State {
        fn new(config: Config, supervisor: Option<&str>, notes: Option<OwnedFd>) -> Self {
            let target = config.roots.target.as_ref().map(|dir| dir.resolved());
            let shown_at = config.mount.as_ref().map(|(at, _)| at.as_path());
            let skip = std::env::var_os("JATO_SKIP_SYNC").is_none_or(|v| v != "0");
            let made_again = target.into_iter().chain(shown_at).filter(|_| skip);
            Self {
                made_again: made_again.map(Path::to_owned).collect(),
                early_rechecks: Rechecks::default(),
                nested_rechecks: Rechecks::default(),
                supervisor: supervisor.map(|s| s.as_bytes().to_vec()),
                whole: Tracker {
                    report: Report::for_config(&config),
                    testing: false,
                    test_loader_call: None,
                    link_modes: None,
                    config,
                    buffer: Vec::new(),
                    caller: 0,
                    now: 0,
                    others: false,
                    script_cargo: None,
                    unwrapped: None,
                    under: 0,
                    starting: None,
                    marker_read: None,
                    fixed_cwd: false,
                    walked: HashSet::new(),
                    sought: HashMap::new(),
                    searched: HashMap::new(),
                },
                scopes: HashMap::new(),
                owner: HashMap::new(),
                events: 0,
                notes,
                note_bufs: None,
                path_scratch: Vec::with_capacity(256),
                leader: None,
                script_caller: None,
                been: Vec::new(),
                became: 0,
                program: HashMap::new(),
                starters: HashSet::new(),
                compilers: HashSet::new(),
                started: HashMap::new(),
                under: HashMap::new(),
            }
        }

        /// Whether a program that waits for this file to be safe on the disk
        /// waits for nothing. Cargo never does so for what it builds, and
        /// where the power fails builds it again. On Btrfs one such wait can
        /// hold up every program that writes there: a build script that
        /// asks for it, as each that looks for a C compiler does, slows the
        /// other builds down more than its own.
        fn need_not_last(&mut self, tid: u32, fd: i32) -> bool {
            let made_again = !self.made_again.is_empty()
                && fs::read_link(format!("/proc/{tid}/fd/{fd}"))
                    .is_ok_and(|file| self.made_again.iter().any(|dir| file.starts_with(dir)));
            self.whole.report.syncs_skipped += u64::from(made_again);
            made_again
        }

        /// Once a test must run again, keep answering its calls without
        /// collecting more input. Include the preload notes in the bound.
        fn test_done(&mut self) -> bool {
            if !self.whole.testing {
                return false;
            }
            if let Some(limit) = test_limit(self.events, self.whole.report.paths.len()) {
                self.whole.incomplete(limit);
            }
            self.whole.report.incomplete.is_some()
        }

        fn record_call(&mut self, data: &Data, tid: u32) -> bool {
            if self.whole.testing {
                let call = data.nr as u32;
                if matches!(call, FLOCK | FCNTL) {
                    self.whole.incomplete("a test used an advisory file lock");
                } else if READS.contains(&call) {
                    self.whole.incomplete("a test read standard input");
                } else if matches!(
                    call,
                    SOCKET | SOCKETPAIR | nr::BIND | nr::CONNECT | SENDMSG | SENDTO
                ) || SOCKET_IO.contains(&call)
                {
                    self.whole.incomplete("a test used a socket");
                }
                if self.test_done() {
                    return false;
                }
            }
            self.events += 1;
            let now = self.events;
            self.leader.get_or_insert(tid);
            let scope = self.scope_of(tid);
            // Keep attributing the call to the enclosing script, but
            // distinguish Cargo itself by the executable it is running.
            let check_cargo = self.whole.config.programs_in.is_some()
                && match data.nr as u32 {
                    nr::OPEN => data.args[1] as i32 & libc::O_EXCL != 0,
                    nr::OPENAT => data.args[2] as i32 & libc::O_EXCL != 0,
                    nr::UNLINK
                    | nr::UNLINKAT
                    | nr::LINK
                    | nr::LINKAT
                    | nr::SYMLINK
                    | nr::SYMLINKAT
                    | nr::MKDIR
                    | nr::MKDIRAT
                    | nr::MKNOD
                    | nr::MKNODAT
                    | CHDIR
                    | FCHDIR
                    | nr::OPENAT2 => true,
                    _ => false,
                };
            let script = (scope.is_none() && self.script_caller.is_some())
                || scope.is_some_and(|root| {
                    matches!(self.scopes.get(&root), Some((ScopeKind::Script(_), _)))
                });
            // Cargo can run again beneath a build script even without
            // a separate script cache. Keep that ancestry when classifying
            // reads and writes. A generated path may also be an input to
            // this invocation, for example a Cargo configuration file.
            let under = match scope {
                None if self.leader != Some(tid) => self.under_program(tid),
                _ => 0,
            };
            let own = (scope.is_none() || check_cargo || script)
                && self.own_program(tid, script || under != 0);
            let cargo = check_cargo && own;
            let script_cargo = if (script || under != 0) && own {
                self.script_cargo(tid)
            } else {
                None
            };
            let unwrapped = self.unwrapped(tid, script || under != 0);
            let others = scope.is_some() || !own || under != 0;
            let tracker = match scope {
                Some(scope) => &mut self.scopes.get_mut(&scope).unwrap().1,
                None => &mut self.whole,
            };
            tracker.now = now;
            tracker.test_loader_call = (tracker.testing
                && matches!(
                    data.nr as u32,
                    nr::STAT | nr::LSTAT | nr::NEWFSTATAT | nr::STATX
                ))
            .then_some((tid, data.ip));
            tracker.others = others;
            tracker.script_cargo = script_cargo;
            tracker.unwrapped = unwrapped;
            tracker.under = under;
            tracker.starting = None;
            // Recording must never keep the command from continuing.
            let recorded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                tracker.handle(data, tid, cargo, self.supervisor.as_deref());
                if let Some(program) = tracker.starting.take() {
                    tracker.interpreters(tid, &program);
                    tracker.starting = Some(program);
                }
            }));
            if recorded.is_err() {
                tracker.incomplete("the observer failed");
            }
            let marker = tracker.marker_read.take();
            let starting = tracker.starting.take();
            if matches!(data.nr as u32, nr::EXECVE | nr::EXECVEAT) {
                // The command's own program starting another.
                if scope.is_none()
                    && !others
                    && let Some(program) = starting
                {
                    self.starts(tid, program);
                } else if let Some(program) = starting
                    && let Some(jato) = own_jato()
                    && fs::metadata(&program).is_ok_and(|m| (m.dev(), m.ino()) == jato)
                {
                    // `libjato_script.so` handing a Cargo-started build script
                    // off to `jato __script` in the same process: preserve
                    // build-script attribution across the exec into `jato`.
                    let process = ids(tid).map_or(tid, |(p, _)| p);
                    if let Some((_, exe)) = self.started.get_mut(&process) {
                        *exe = jato;
                        self.under.remove(&tid);
                        self.under.remove(&process);
                    }
                }
                self.becomes_another(tid);
            }
            matches!(data.nr as u32, nr::OPEN | nr::OPENAT)
                && marker.is_some_and(|path| self.recheck_marker(tid, scope, &path))
        }

        /// Only a real Cargo opening a unit's freshness record can be
        /// asked to reconsider it. A build script and its other tools
        /// may read that very same file as ordinary data.
        fn recheck_marker(&mut self, tid: u32, scope: Option<u32>, path: &Path) -> bool {
            let Some(leader) = self.leader else {
                return false;
            };
            let config = &self.whole.config;
            let Some(target) = &config.programs_in else {
                return false;
            };
            let clippy_child = matches!(
                config.recheck,
                Some(Recheck::Clippy(_) | Recheck::ClippyUnits(_))
            ) && ids(tid)
                .is_some_and(|(pid, parent)| pid == tid && parent == leader);
            let primary = scope.is_none() && (tid == leader || clippy_child);
            if primary {
                if !self
                    .whole
                    .report
                    .paths
                    .get(path)
                    .is_some_and(|a| a.own_read)
                    || !config
                        .recheck
                        .as_ref()
                        .is_some_and(|recheck| recheck.needed(path, target))
                {
                    return false;
                }
            } else {
                // An inner Cargo has a separate target and may inherit a
                // fresh marker even on the outer build's first invocation.
                // Verify the executable identity again on the blocked call.
                // A marker of the build this one rests on is no such thing:
                // what its compilation examined is that build's to answer for.
                if path
                    .strip_prefix(target)
                    .is_ok_and(|rel| config.vouched.contains(rel))
                {
                    return false;
                }
                if !crate::command::nested_marker(path, target)
                    || !running(tid)
                        .is_some_and(|exe| running(leader) == Some(exe) || self.been.contains(&exe))
                {
                    return false;
                }
                let scripted = match scope {
                    Some(root) => matches!(self.scopes.get(&root), Some((ScopeKind::Script(_), _))),
                    None => self.under_program(tid) != 0,
                };
                if !scripted {
                    return false;
                }
            }
            if !std::fs::read_link(format!("/proc/{tid}/exe"))
                .is_ok_and(|p| p.file_name().is_some_and(|name| name == "cargo"))
            {
                return false;
            }
            if primary {
                self.early_rechecks.record(path);
            } else {
                self.nested_rechecks.record(path);
            }
            true
        }

        /// A missing or unreadable note cannot be assigned to one caller.
        /// Like an orphaned read it belongs to all the active records.
        fn missed_note(&mut self, reason: &str) {
            self.whole.incomplete(reason);
            for (_, tracker) in self.scopes.values_mut() {
                tracker.incomplete(reason);
            }
        }

        /// Take in every note that has arrived. A program writes its note
        /// before it makes the call, and a call that changes anything is
        /// held until this process has looked, so taking the notes in
        /// before each report is looked at keeps things in the order they
        /// happened.
        fn take_notes(&mut self) {
            const BATCH: usize = 64;
            let Some(socket) = self.notes.as_ref().map(AsRawFd::as_raw_fd) else {
                return;
            };
            let mut bufs = self.note_bufs.take().unwrap_or_else(|| {
                vec![[0u8; abi::LONGEST]; BATCH]
                    .into_boxed_slice()
                    .try_into()
                    .unwrap()
            });
            // Every kernel notification must follow all earlier notes.
            // Most have none. Take one datagram first so an empty queue
            // needs neither the 64 headers nor their buffer pointers.
            let first = loop {
                let n = unsafe {
                    libc::recv(
                        socket,
                        bufs[0].as_mut_ptr().cast(),
                        abi::LONGEST,
                        libc::MSG_DONTWAIT | libc::MSG_TRUNC,
                    )
                };
                if n >= 0 {
                    break n as usize;
                }
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() != io::ErrorKind::WouldBlock {
                    self.missed_note("could not receive a file note");
                }
                self.note_bufs = Some(bufs);
                return;
            };
            let mut scratch = std::mem::take(&mut self.path_scratch);
            // MSG_TRUNC reports the actual length. An oversized datagram
            // must fail validation even if its prefix looks like a note.
            self.noted(bufs[0].get(..first).unwrap_or_default(), &mut scratch);
            let mut iovs = [libc::iovec {
                iov_base: std::ptr::null_mut(),
                iov_len: abi::LONGEST,
            }; BATCH];
            let mut hdrs: [libc::mmsghdr; BATCH] = unsafe { std::mem::zeroed() };
            for i in 0..BATCH {
                iovs[i].iov_base = bufs[i].as_mut_ptr().cast();
                iovs[i].iov_len = abi::LONGEST;
                hdrs[i].msg_hdr.msg_iov = &raw mut iovs[i];
                hdrs[i].msg_hdr.msg_iovlen = 1;
            }
            loop {
                let n = unsafe {
                    libc::recvmmsg(
                        socket,
                        hdrs.as_mut_ptr(),
                        BATCH as libc::c_uint,
                        libc::MSG_DONTWAIT | libc::MSG_TRUNC,
                        std::ptr::null_mut(),
                    )
                };
                if n < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    if err.kind() != io::ErrorKind::WouldBlock {
                        self.missed_note("could not receive file notes");
                    }
                    break;
                }
                let count = n as usize;
                for i in 0..count {
                    let len = hdrs[i].msg_len as usize;
                    self.noted(bufs[i].get(..len).unwrap_or_default(), &mut scratch);
                }
                if count < BATCH || self.test_done() {
                    break;
                }
            }
            self.path_scratch = scratch;
            self.note_bufs = Some(bufs);
        }

        /// One note: a program is about to open a file for reading, or to
        /// ask about a path.
        fn noted(&mut self, note: &[u8], scratch: &mut Vec<u8>) {
            if self.test_done() {
                return;
            }
            let field = |at: usize| u16::from_le_bytes([note[at], note[at + 1]]) as usize;
            if note.len() < abi::HEADER
                || field(0) != note.len()
                || abi::HEADER + field(8) >= note.len()
                || note[2] > abi::READ_LINK
                || note[3] > 1
            {
                return self.missed_note("a note from a watched program could not be read");
            }
            let process = u32::from_le_bytes([note[4], note[5], note[6], note[7]]);
            let (directory, name) = note[abi::HEADER..].split_at(field(8));
            if directory.is_empty() != name.starts_with(b"/")
                || !directory.is_empty() && !directory.starts_with(b"/")
                || memchr::memchr(0, &note[abi::HEADER..]).is_some()
            {
                return self.missed_note("a note from a watched program had an invalid path");
            }
            joined_into(directory, name, scratch);
            let path = Path::new(OsStr::from_bytes(scratch));
            let how = || match note[2] {
                abi::OPENED => Use::Read,
                abi::READ_LINK => Use::ReadLink,
                _ => Use::Probe,
            };
            self.events += 1;
            let now = self.events;
            // The program may be gone by now. What it belonged to is known
            // from its first report, which came before any note. Where
            // nothing has a record of its own there is nothing to ask.
            let scope = match self.owner.get(&process) {
                _ if self.scopes.is_empty() => Some(None),
                Some((scope, _)) => Some(*scope),
                None if ids(process).is_some() => Some(self.scope_of(process)),
                None => None,
            };
            let under = match scope {
                Some(None) if self.leader != Some(process) => self.under_program(process),
                _ => 0,
            };
            let others =
                !matches!(scope, Some(None)) || under != 0 || !self.own_program(process, false);
            let in_script = self.script_caller.is_some() && matches!(scope, Some(None))
                || under != 0
                || scope.flatten().is_some_and(|root| {
                    matches!(self.scopes.get(&root), Some((ScopeKind::Script(_), _)))
                });
            let script_cargo = if in_script && self.own_program(process, true) {
                self.script_cargo(process)
            } else {
                None
            };
            let unwrapped = self.unwrapped(process, in_script);
            let record = |tracker: &mut Tracker| {
                tracker.caller = process;
                tracker.script_cargo = script_cargo.clone();
                tracker.unwrapped.clone_from(&unwrapped);
                tracker.now = now;
                tracker.others = others;
                tracker.under = under;
                tracker.report.noted += 1;
                // The shim supplies a directory only for a relative name.
                tracker.touch_named(path, how(), tracker.absolute_name(name, note[3] != 0, path));
            };
            match scope {
                Some(Some(root)) => match self.scopes.get_mut(&root) {
                    Some((_, tracker)) => record(tracker),
                    None => record(&mut self.whole),
                },
                Some(None) => record(&mut self.whole),
                // Nothing says whose it was: then it was everyone's.
                None => {
                    record(&mut self.whole);
                    self.scopes.values_mut().for_each(|(_, t)| record(t));
                }
            }
        }

        /// Whether a thread runs the program the command itself is: one
        /// that its first process runs or has run. Cargo is that program
        /// in the process a toolchain manager started it in, and again
        /// where a subcommand such as clippy's, which Cargo turned into,
        /// starts Cargo for the build.
        fn own_program(&mut self, tid: u32, in_script: bool) -> bool {
            let Some(leader) = self.leader else {
                return false;
            };
            if tid == leader && self.script_caller.is_none() {
                return true;
            }
            // As long as an answer about whose scope a thread is in.
            let caller = if let Some(program) = self.program.get(&tid)
                && self.events - program.at < 200_000
            {
                program.caller
            } else {
                let program = running(tid);
                let caller = program.filter(|theirs| {
                    if let Some(caller) = self.script_caller {
                        return *theirs == caller;
                    }
                    running(leader).as_ref() == Some(theirs) || self.been.contains(theirs)
                });
                // A test may start many short-lived threads even though
                // they all use the same files. Recheck callers on demand.
                if self.whole.testing && self.program.len() >= MAX_TEST_PATHS {
                    self.program.clear();
                }
                self.program.insert(
                    tid,
                    ObservedProgram {
                        caller,
                        script_cargo: Default::default(),
                        unwrapped: program
                            .filter(|p| in_script && self.compilers.contains(p))
                            .and_then(|_| compiler_state(tid)),
                        at: self.events,
                    },
                );
                caller
            };
            caller.is_some_and(|p| !in_script || self.starters.contains(&p))
        }

        fn unwrapped(&self, tid: u32, in_script: bool) -> Option<Arc<Path>> {
            if !in_script || self.compilers.is_empty() {
                return None;
            }
            self.program.get(&tid)?.unwrapped.clone()
        }

        /// On the first call after exec, while the new program is stopped.
        /// becomes_another forgets the answer on every exec attempt.
        fn script_cargo(&self, tid: u32) -> Option<Arc<ScriptCargo>> {
            self.program
                .get(&tid)?
                .script_cargo
                .get_or_init(|| script_cargo(tid))
                .clone()
        }

        /// The command's own program is starting `program` in the process
        /// of thread `tid`. One from the directory programs are told
        /// apart in gets a number, and what that process and everything
        /// it starts does from now on is noted as its doing.
        fn starts(&mut self, tid: u32, program: PathBuf) {
            let Some(within) = &self.whole.config.programs_in else {
                return;
            };
            if !program.starts_with(within) || self.whole.report.programs.len() >= 60_000 {
                return;
            }
            let Ok(file) = fs::metadata(&program) else {
                return;
            };
            let process = ids(tid).map_or(tid, |(process, _)| process);
            if let Some(caller) = self.program.get(&tid).and_then(|p| p.caller)
                && self.starters.insert(caller)
                && let Ok(cargo) = fs::read_link(format!("/proc/{tid}/exe"))
                && cargo.file_name() == Some(OsStr::new("cargo"))
            {
                for name in ["rustc", "clippy-driver"] {
                    let path = cargo.with_file_name(name);
                    if crate::command::is_toolchains_own(&path)
                        && let Ok(m) = fs::metadata(&path)
                    {
                        self.compilers.insert((m.dev(), m.ino()));
                    }
                }
            }
            self.whole.report.programs.push(program);
            let number = self.whole.report.programs.len() as u16;
            self.started
                .insert(process, (number, (file.dev(), file.ino())));
            self.under.insert(tid, (number, self.events));
        }

        /// The program, of those told apart, in whose doing a thread
        /// runs: the nearest process above it, or its own, in which one
        /// was started. Zero for none.
        fn under_program(&mut self, tid: u32) -> u16 {
            if self.started.is_empty() {
                return 0;
            }
            // As long as an answer about whose scope a thread is in.
            if let Some((number, at)) = self.under.get(&tid)
                && self.events - at < 200_000
            {
                return *number;
            }
            // A process is the one a program was started in for as long
            // as it runs that program: its number may be given to another
            // once it has gone.
            let still = |started: &HashMap<u32, (u16, (u64, u64))>, process: u32| {
                started
                    .get(&process)
                    .filter(|(_, program)| running(process) == Some(*program))
                    .map(|(number, _)| *number)
            };
            let mut found = 0;
            if let Some((process, mut parent)) = ids(tid) {
                match still(&self.started, process) {
                    Some(number) => found = number,
                    None => {
                        for _ in 0..64 {
                            if let Some(number) = still(&self.started, parent) {
                                found = number;
                                break;
                            }
                            match ids(parent) {
                                Some((_, next)) if parent > 1 => parent = next,
                                _ => break,
                            }
                        }
                    }
                }
            }
            self.under.insert(tid, (found, self.events));
            found
        }

        /// A thread is about to become another program, if the call
        /// succeeds.
        fn becomes_another(&mut self, tid: u32) {
            match self.leader {
                Some(leader) if ids(tid).is_none_or(|(process, _)| process == leader) => {
                    // What the leader ran until now stays one of its
                    // programs, all but the one that started the command.
                    if self.became > 0
                        && let Some(program) = running(leader)
                        && !self.been.contains(&program)
                    {
                        self.been.push(program);
                    }
                    self.became += 1;
                    // Every answer was a comparison with these.
                    self.program.clear()
                }
                _ => drop(self.program.remove(&tid)),
            }
        }

        /// The scope whose root process is an ancestor of this thread.
        fn scope_of(&mut self, tid: u32) -> Option<u32> {
            if self.scopes.is_empty() {
                return None;
            }
            // A thread id is not given out again until the whole range has
            // been used, so an answer stays right for a while. It is looked
            // up again long before the range could wrap.
            if let Some((scope, at)) = self.owner.get(&tid)
                && self.events - at < 200_000
            {
                return *scope;
            }
            let mut found = None;
            if let Some((process, mut parent)) = ids(tid) {
                // A scope's root reports for itself, not for the scope.
                if !self.scopes.contains_key(&process) {
                    for _ in 0..64 {
                        if self.scopes.contains_key(&parent) {
                            found = Some(parent);
                            break;
                        }
                        match ids(parent) {
                            Some((_, next)) if parent > 1 => parent = next,
                            _ => break,
                        }
                    }
                }
            }
            self.owner.insert(tid, (found, self.events));
            found
        }
    }

    /// Ask the scheduler to run this thread as soon as it has something to
    /// do. Every reported call waits for it, and it needs the processor for
    /// a few microseconds at a time, so on a busy machine queueing it behind
    /// whole time slices of other work is what makes observation slow. A
    /// short slice of its own puts it at the front. Kernels before 6.12
    /// ignore the request.
    fn answer_promptly() {
        #[repr(C)]
        struct Attr {
            size: u32,
            policy: u32,
            flags: u64,
            nice: i32,
            priority: u32,
            runtime: u64,
            deadline: u64,
            period: u64,
        }
        let attr = Attr {
            size: std::mem::size_of::<Attr>() as u32,
            policy: libc::SCHED_OTHER as u32,
            flags: 0,
            // Unchanged: asking for a better one would be refused.
            nice: unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) },
            priority: 0,
            runtime: 100_000,
            deadline: 0,
            period: 0,
        };
        unsafe { libc::syscall(libc::SYS_sched_setattr, 0, &raw const attr, 0) };
    }

    /// Answer one pending report. Returns false when there was none.
    fn serve_one(listener: RawFd, state: Option<&Mutex<State>>) -> bool {
        let mut notif = Notif::default();
        if unsafe { libc::ioctl(listener, IOCTL_RECV as _, &raw mut notif) } != 0 {
            return false;
        }
        let mut resp = Resp {
            id: notif.id,
            val: 0,
            error: 0,
            flags: NOTIF_FLAG_CONTINUE,
        };
        if let Some(state) = state {
            let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
            state.take_notes();
            if notif.data.arch == nr::ARCH && matches!(notif.data.nr as u32, FSYNC | FDATASYNC) {
                // Answered in the kernel's place: it was done.
                if state.need_not_last(notif.pid, notif.data.args[0] as i32) {
                    resp.flags = 0;
                }
            }
            // Keep the read in the observation. Only the calling Cargo
            // sees a missing marker. No file is removed by the supervisor.
            else if state.record_call(&notif.data, notif.pid) {
                resp.flags = 0;
                resp.error = -libc::ENOENT;
            }
        }
        unsafe { libc::ioctl(listener, IOCTL_SEND as _, &raw const resp) };
        true
    }

    /// Hands out records for parts of an observed command.
    #[derive(Clone)]
    pub struct Scopes(Arc<Mutex<State>>);

    impl Scopes {
        pub fn events(&self) -> u64 {
            self.0.lock().unwrap_or_else(|e| e.into_inner()).events
        }

        /// Close a tool's window and check the script's last look at
        /// each output under the same lock. A later look, after the tool
        /// replied, would hide one during the write.
        pub fn end_tool(
            &self,
            script: u32,
            before: u64,
            mut outputs: impl Iterator<Item = PathBuf>,
        ) -> u64 {
            let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
            // Zero names the outermost script in a standalone observation.
            let tracker = if script == 0 {
                Some(&mut state.whole)
            } else if let Some((ScopeKind::Script(_), tracker)) = state.scopes.get_mut(&script) {
                Some(tracker)
            } else {
                None
            };
            if let Some(tracker) = tracker {
                let report = &mut tracker.report;
                if report.during_tool.is_none() {
                    report.during_tool = outputs
                        .find(|path| report.paths.get(path).is_some_and(|a| a.last >= before));
                }
            }
            state.events
        }

        /// From now on, record what the descendants of `root` do apart
        /// from the rest of the command.
        pub fn begin(&self, root: u32, mut config: Config, scope: crate::cas::OutputScope) {
            let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
            config.predecessors = state
                .whole
                .config
                .predecessors
                .as_ref()
                .map(|p| p.for_scope(scope));
            state.scopes.insert(
                root,
                (
                    ScopeKind::Compiler,
                    Tracker {
                        report: Report::for_config(&config),
                        testing: false,
                        test_loader_call: None,
                        link_modes: (scope == crate::cas::OutputScope::Compiler).then(HashMap::new),
                        config,
                        buffer: Vec::new(),
                        caller: 0,
                        now: 0,
                        others: true,
                        script_cargo: None,
                        unwrapped: None,
                        under: 0,
                        starting: None,
                        marker_read: None,
                        fixed_cwd: false,
                        walked: HashSet::new(),
                        sought: HashMap::new(),
                        searched: HashMap::new(),
                    },
                ),
            );
            state.owner.remove(&root);
        }

        /// From now on, record what the descendants of a build-script wrapper
        /// `root` do apart from the rest of the command while allowing nested
        /// compiler/tool scopes underneath it.
        pub fn begin_script(&self, root: u32, config: Config, under: u16) {
            let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
            let mut config = config;
            config
                .predecessors
                .clone_from(&state.whole.config.predecessors);
            state.scopes.insert(
                root,
                (
                    ScopeKind::Script(under),
                    Tracker {
                        report: Report::for_config(&config),
                        testing: false,
                        test_loader_call: None,
                        link_modes: None,
                        config,
                        buffer: Vec::new(),
                        caller: 0,
                        now: 0,
                        others: true,
                        script_cargo: None,
                        unwrapped: None,
                        under: 0,
                        starting: None,
                        marker_read: None,
                        fixed_cwd: false,
                        walked: HashSet::new(),
                        sought: HashMap::new(),
                        searched: HashMap::new(),
                    },
                ),
            );
            state.owner.remove(&root);
        }

        /// Whether `process` runs a program the command itself is or has
        /// been.
        pub fn own_program(&self, process: u32) -> bool {
            let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
            state.own_program(process, false)
        }

        /// Whether `process` is the root of a compiler scope or runs inside one.
        pub fn inside_compiler(&self, process: u32) -> bool {
            let state = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(state.scopes.get(&process), Some((ScopeKind::Compiler, _))) {
                return true;
            }
            if let Some((_, mut parent)) = ids(process) {
                for _ in 0..64 {
                    if let Some((ScopeKind::Compiler, _)) = state.scopes.get(&parent) {
                        return true;
                    }
                    match ids(parent) {
                        Some((_, next)) if parent > 1 => parent = next,
                        _ => break,
                    }
                }
            }
            false
        }

        /// Nearest enclosing build-script scope `(root_pid, script_number)`, if any.
        pub fn enclosing_script(&self, process: u32) -> Option<(u32, u16)> {
            let state = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((_, mut parent)) = ids(process) {
                for _ in 0..64 {
                    if let Some((ScopeKind::Script(under), _)) = state.scopes.get(&parent) {
                        return Some((parent, *under));
                    }
                    match ids(parent) {
                        Some((_, next)) if parent > 1 => parent = next,
                        _ => break,
                    }
                }
            }
            None
        }

        /// Count what a scope recorded as the doing of the command as a
        /// whole after all, as it would have been without the scope: of
        /// the program numbered `under`, if it ran in the doing of one.
        pub fn absorb(&self, report: Report, under: u16) {
            let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
            state.whole.report.absorb(report, under);
        }

        /// Count what a nested compiler/tool scope recorded as part of its
        /// enclosing build-script scope `root`.
        pub fn absorb_into(&self, root: u32, report: Report) {
            let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((_, tracker)) = state.scopes.get_mut(&root) {
                tracker.report.absorb(report, 0);
            }
        }

        /// Clear build-script attribution for a finished script process.
        pub fn finish_script_process(&self, process: u32) {
            let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
            state.started.remove(&process);
            state.under.remove(&process);
        }

        /// The program, of those the command tells apart, in whose doing
        /// `process` runs. Zero for none.
        pub fn under_program(&self, process: u32) -> u16 {
            let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
            state.under_program(process)
        }

        /// The wrapper has waited for its program. A grandchild can
        /// outlive it even after closing all of the compiler's pipes.
        pub fn end(&self, root: u32) -> Option<Report> {
            let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
            state.take_notes();
            let (kind, mut tracker) = state.scopes.remove(&root)?;
            tracker.check_link_modes();
            if matches!(kind, ScopeKind::Script(_)) {
                state.started.remove(&root);
                state.under.remove(&root);
            }
            let mut report = tracker.report;
            let managed = crate::managed::active();
            state.owner.retain(|&tid, (scope, _)| {
                if *scope != Some(root) {
                    return true;
                }
                if managed && !report.survivors {
                    report.survivors = may_still_run(tid);
                }
                false
            });
            report.events = state.events;
            report.forget_taken_names();
            Some(report)
        }
    }

    /// A zombie has finished but its parent has yet to reap it. Only a
    /// known exit is enough to rule out further effects from this task.
    fn may_still_run(tid: u32) -> bool {
        match fs::read(format!("/proc/{tid}/stat")) {
            Err(e) => !matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)),
            // A task name can contain spaces and closing parentheses.
            Ok(stat) => !matches!(
                stat.rsplit(|b| *b == b')').next(),
                Some([b' ', b'Z' | b'X' | b'x', ..])
            ),
        }
    }

    #[test]
    fn a_zombie_in_a_compiler_scope_has_finished() {
        assert!(may_still_run(std::process::id()));
        let mut child = Command::new("true").spawn().unwrap();
        let pid = child.id();
        let mut status = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
        loop {
            // SAFETY: wait for this child with writable status, leaving
            // it for Child::wait so the test can observe the zombie.
            if unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid,
                    status.as_mut_ptr(),
                    libc::WEXITED | libc::WNOWAIT,
                )
            } == 0
            {
                break;
            }
            assert_eq!(
                io::Error::last_os_error().kind(),
                io::ErrorKind::Interrupted
            );
        }
        let zombie = may_still_run(pid);
        assert!(child.wait().unwrap().success());
        assert!(!zombie);
        assert!(!may_still_run(pid));
    }

    #[cfg(test)]
    #[test]
    fn repeated_test_accesses_cost_events_but_no_more_paths() {
        assert_eq!(test_limit(32_767, 32_768), None);
        assert_eq!(test_limit(32_768, 32_767), None);
        assert_eq!(test_limit(32_768, 32_768), Some(TEST_PATH_LIMIT));
        assert_eq!(test_limit(1_048_575, 1), None);
        assert_eq!(test_limit(1_048_576, 1), Some(TEST_EVENT_LIMIT));
    }

    #[cfg(test)]
    #[test]
    fn only_test_results_depend_on_locks_stdin_and_sockets() {
        if !available() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("input");
        fs::write(&file, "x").unwrap();
        let fast = fast_library(&tmp.path().join("cache"));
        let run = |test: bool, action: &str| {
            let mut cmd = Command::new("python3");
            cmd.arg("-B")
                .arg("-c")
                .arg(format!(
                    r#"
import fcntl, os, sys
fd = os.open(sys.argv[1], os.O_RDONLY)
assert os.read(fd, 1) == b"x"
fcntl.fcntl(fd, fcntl.F_GETFD)
{action}
"#
                ))
                .arg(&file)
                .stdin(std::process::Stdio::null());
            let config = Config {
                fast: fast.clone(),
                ..Default::default()
            };
            let (mut child, session) = if test {
                spawn_test(&mut cmd, config)
            } else {
                super::spawn(&mut cmd, config)
            }
            .unwrap();
            assert!(child.wait().unwrap().success(), "{action}");
            session.finish()
        };
        let ordinary = run(true, "");
        assert!(ordinary.incomplete.is_none(), "{:?}", ordinary.incomplete);
        for call in [FCNTL, FLOCK, libc::SYS_read as u32] {
            assert!(!ordinary.reported.contains_key(&call));
        }
        let flock = "fcntl.flock(fd, fcntl.LOCK_SH)";
        let compile = run(false, flock);
        assert!(compile.incomplete.is_none(), "{:?}", compile.incomplete);
        assert!(!compile.reported.contains_key(&FLOCK));
        let declined = |action: &str, why: &str| {
            let reason = run(true, action).incomplete;
            assert!(
                reason.as_ref().is_some_and(|r| r.contains(why)),
                "{action}: {reason:?}"
            );
        };
        declined(flock, "lock");
        for op in [
            libc::F_GETLK,
            libc::F_SETLK,
            libc::F_SETLKW,
            libc::F_OFD_GETLK,
            libc::F_OFD_SETLK,
            libc::F_OFD_SETLKW,
        ] {
            // A zeroed flock asks for a read lock on the entire file.
            declined(&format!("fcntl.fcntl(fd, {op}, bytes(64))"), "lock");
        }
        declined("os.read(0, 1)", "standard input");
        declined("os.readv(0, [bytearray(1)])", "standard input");
        declined("import socket; socket.socketpair()", "socket");
    }

    #[cfg(test)]
    #[test]
    fn an_executable_moved_aside_must_return_rewritten_with_the_requested_mode() {
        use std::os::unix::fs::PermissionsExt;
        let run = |rewrite: bool, put_back: bool, mode: u32, extra_link: bool| {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let out = root.join("test");
            let aside = root.join(".test");
            fs::write(&out, "old").unwrap();
            fs::set_permissions(&out, fs::Permissions::from_mode(0o755)).unwrap();
            if extra_link {
                fs::hard_link(&out, root.join("also")).unwrap();
            }
            let mut config = Config::default();
            config.roots.target = crate::roots::Root::new(&root);
            let mut tracker = State::new(config, None, None).whole;
            tracker.link_modes = Some(HashMap::new());
            let pid = std::process::id();
            let rename = |tracker: &mut Tracker, from: &Path, to: &Path| {
                let a = std::ffi::CString::new(from.as_os_str().as_bytes()).unwrap();
                let b = std::ffi::CString::new(to.as_os_str().as_bytes()).unwrap();
                tracker.moved(
                    pid,
                    libc::AT_FDCWD,
                    a.as_ptr() as u64,
                    libc::AT_FDCWD,
                    b.as_ptr() as u64,
                    false,
                );
                fs::rename(from, to).unwrap();
            };
            rename(&mut tracker, &out, &aside);
            let file = fs::File::open(&aside).unwrap();
            tracker.chmod(pid, file.as_raw_fd(), None, 0o711, 0);
            file.set_permissions(fs::Permissions::from_mode(mode))
                .unwrap();
            if rewrite {
                fs::write(&aside, "new bytes").unwrap();
            }
            if put_back {
                rename(&mut tracker, &aside, &out);
            }
            tracker.check_link_modes();
            tracker.report.incomplete.is_none()
        };
        assert!(run(true, true, 0o711, false));
        assert!(!run(false, true, 0o711, false));
        assert!(!run(true, false, 0o711, false));
        assert!(!run(true, true, 0o755, false));
        assert!(!run(true, true, 0o711, true));
    }

    #[cfg(test)]
    #[test]
    fn a_mode_change_in_private_state_requires_a_file_confined_to_it() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let state = root.join("private");
        let cache = root.join("other-ignored");
        fs::create_dir(&state).unwrap();
        fs::create_dir(&cache).unwrap();
        let private = state.join("object");
        let external = cache.join("object");
        fs::write(&private, "private").unwrap();
        fs::write(&external, "another").unwrap();
        let accepted = |path: &Path| {
            let config = Config {
                state: Some(state.clone()),
                ignore: vec![state.clone(), cache.clone()],
                ..Default::default()
            };
            let mut named = State::new(config.clone(), None, None).whole;
            let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
            named.chmod(
                std::process::id(),
                libc::AT_FDCWD,
                Some(name.as_ptr() as u64),
                0o711,
                0,
            );
            let mut tracker = State::new(config, None, None).whole;
            let file = fs::File::open(path).unwrap();
            tracker.chmod(std::process::id(), file.as_raw_fd(), None, 0o711, 0);
            assert_eq!(
                named.report.incomplete.is_none(),
                tracker.report.incomplete.is_none()
            );
            tracker.report.incomplete.is_none()
        };
        assert!(accepted(&private));
        assert!(!accepted(&external));
        assert!(!accepted(&state));
        std::os::unix::fs::symlink(&cache, state.join("linked")).unwrap();
        assert!(!accepted(&state.join("linked/object")));
        fs::hard_link(&private, root.join("public")).unwrap();
        assert!(!accepted(&private));
    }

    #[cfg(test)]
    #[test]
    fn incomplete_notes_disqualify_every_open_record_only() {
        use std::os::unix::net::UnixDatagram;
        for after_first in [false, true] {
            for oversized in [false, true] {
                let (read, write) = UnixDatagram::pair().unwrap();
                let state = State::new(Config::default(), None, Some(read.into()));
                let scopes = Scopes(Arc::new(Mutex::new(state)));
                let root = std::process::id();
                let inner = u32::MAX; // A tracker only. No such Linux process.
                scopes.begin_script(root, Config::default(), 1);
                scopes.begin(inner, Config::default(), crate::cas::OutputScope::Tool);
                if after_first {
                    let path = b"/fixture";
                    let mut note = [0; abi::HEADER + 8];
                    let len = note.len() as u16;
                    note[..2].copy_from_slice(&len.to_le_bytes());
                    note[2] = abi::READ_LINK;
                    note[4..8].copy_from_slice(&root.to_le_bytes());
                    note[abi::HEADER..].copy_from_slice(path);
                    write.send(&note).unwrap();
                }
                if oversized {
                    let mut note = vec![b'x'; abi::LONGEST + 1];
                    note[..abi::HEADER].fill(0);
                    note[..2].copy_from_slice(&(abi::LONGEST as u16).to_le_bytes());
                    note[4..8].copy_from_slice(&root.to_le_bytes());
                    note[abi::HEADER] = b'/';
                    write.send(&note).unwrap();
                } else {
                    write.send(&[0]).unwrap();
                }
                let report = scopes.end(inner).unwrap();
                assert!(report.incomplete.is_some(), "compiler could be cached");
                assert!(
                    scopes.end(root).unwrap().incomplete.is_some(),
                    "script could be cached"
                );
                assert!(scopes.0.lock().unwrap().whole.report.incomplete.is_some());
                scopes.begin(root, Config::default(), crate::cas::OutputScope::Compiler);
                assert!(scopes.end(root).unwrap().incomplete.is_none());
            }
        }
    }

    pub struct Session {
        thread: JoinHandle<Option<OwnedFd>>,
        wake: OwnedFd,
        state: Arc<Mutex<State>>,
    }

    fn pair(kind: libc::c_int) -> io::Result<(OwnedFd, OwnedFd)> {
        let mut fds = [0 as RawFd; 2];
        let made = if kind == 0 {
            unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }
        } else {
            unsafe {
                libc::socketpair(
                    libc::AF_UNIX,
                    kind | libc::SOCK_CLOEXEC,
                    0,
                    fds.as_mut_ptr(),
                )
            }
        };
        if made != 0 {
            return Err(io::Error::last_os_error());
        }
        // A compiler can inherit its target on HELD_FD in an earlier
        // pre_exec hook. Neither the listener handoff nor the notes
        // socket may use that number in the child. Only the socket
        // pairs are symmetric. Keep the wake pipe in its original order.
        if kind != 0 && fds[1] == crate::command::HELD_FD {
            fds.swap(0, 1);
        }
        Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
    }

    pub fn spawn_supervised(
        cmd: &mut Command,
        config: Config,
        supervisor: Option<&str>,
    ) -> io::Result<(Child, Session)> {
        spawn_observed(cmd, config, supervisor, false, None)
    }

    pub fn spawn_script(
        cmd: &mut Command,
        config: Config,
        supervisor: Option<&str>,
        cargo: u32,
    ) -> io::Result<(Child, Session)> {
        spawn_observed(cmd, config, supervisor, false, running(cargo))
    }

    pub fn spawn_test(cmd: &mut Command, config: Config) -> io::Result<(Child, Session)> {
        spawn_observed(cmd, config, None, true, None)
    }

    fn spawn_observed(
        cmd: &mut Command,
        config: Config,
        supervisor: Option<&str>,
        testing: bool,
        script_caller: Option<(u64, u64)>,
    ) -> io::Result<(Child, Session)> {
        static FILTER: std::sync::OnceLock<Vec<Insn>> = std::sync::OnceLock::new();
        let (ours, theirs) = pair(libc::SOCK_SEQPACKET)?;
        let (wake_read, wake) = pair(0)?;
        let child_sock = theirs.as_raw_fd();
        // A socket for the command's notes of what it reads, and the
        // library that writes them, where there is one.
        let notes = config
            .fast
            .as_ref()
            .and_then(|library| Some((library, pair(libc::SOCK_DGRAM).ok()?)));
        let (reading, writing) = match notes {
            Some((library, (reading, writing))) => {
                // Never replace a descriptor that belongs to the caller.
                // A small open-file limit or another simultaneous build
                // may put the usual number out of reach. Keep the socket's
                // own number then.
                let fd = if crate::command::descriptor_fits(NOTES_FD)
                    && unsafe { libc::fcntl(NOTES_FD, libc::F_GETFD) } == -1
                {
                    NOTES_FD
                } else {
                    writing.as_raw_fd()
                };
                let inode = fs::File::from(writing.try_clone()?).metadata()?.ino();
                let recheck = if config.recheck.is_some() || config.programs_in.is_some() {
                    ":recheck"
                } else {
                    ""
                };
                cmd.env(abi::SOCKET, format!("{fd}:{inode}{recheck}"));
                // Ahead of whatever else the command loads that way.
                let given = cmd
                    .get_envs()
                    .find(|(name, _)| *name == "LD_PRELOAD")
                    .map(|(_, value)| value.map(OsStr::to_owned))
                    .unwrap_or_else(|| std::env::var_os("LD_PRELOAD"));
                let mut load = library.as_os_str().to_owned();
                let others = given.unwrap_or_default();
                for other in others
                    .as_bytes()
                    .split(|b| *b == b':' || *b == b' ')
                    .filter(|other| !other.is_empty())
                    .filter(|other| !is_fast_library(Path::new(OsStr::from_bytes(other))))
                {
                    load.push(":");
                    load.push(OsStr::from_bytes(other));
                }
                cmd.env("LD_PRELOAD", load);
                if let Some(state_dir) = &config.state {
                    let effective = if let Some((mp, real)) = &config.mount
                        && let Ok(rel) = state_dir.strip_prefix(real)
                    {
                        mp.join(rel)
                    } else {
                        state_dir.clone()
                    };
                    cmd.env(abi::STATE_DIR, effective);
                } else {
                    cmd.env_remove(abi::STATE_DIR);
                }
                (Some(reading), Some((writing, fd)))
            }
            None => {
                cmd.env_remove(abi::STATE_DIR);
                (None, None)
            }
        };
        let mount_plan = match (&config.mount, &config.shown) {
            (Some((mp, real)), Some((at, work))) => {
                let cwd = match cmd.get_current_dir() {
                    Some(dir) => dir.to_owned(),
                    None => std::env::current_dir()?,
                };
                let shown = crate::mount::Shown {
                    real: work,
                    mp: at,
                    cwd: &cwd,
                };
                Some(crate::mount::Plan::shown(real, mp, shown)?)
            }
            (Some((mp, real)), None) => Some(crate::mount::Plan::new(real, mp)?),
            (None, _) => None,
        };
        let notes_to = writing
            .as_ref()
            .map(|(socket, fd)| (socket.as_raw_fd(), *fd));
        let insns = if testing {
            std::borrow::Cow::Owned(filter(Some((child_sock, notes_to.map(|(_, fd)| fd)))))
        } else {
            std::borrow::Cow::Borrowed(FILTER.get_or_init(|| filter(None)).as_slice())
        };
        unsafe {
            cmd.pre_exec(move || {
                // Enter private target mount namespace before installing the
                // seccomp filter so Jato's own unshare/mount stay out of band.
                if let Some(plan) = &mount_plan {
                    plan.enter()?;
                }
                // The copy stays open in the command and all it starts.
                if let Some((socket, fd)) = notes_to {
                    crate::command::inherit_descriptor(socket, fd)?;
                }
                let prog = Program {
                    len: insns.len() as u16,
                    filter: insns.as_ptr(),
                };
                install(child_sock, &prog)
            });
        }
        // Programs the command starts can tell that their file accesses are
        // already being recorded.
        cmd.env("JATO_OBSERVED", "1");
        // The command's own exec is reported, and the spawn below waits for
        // that exec, so the listener has to be served from another thread
        // before the spawn returns.
        let mut state = State::new(config, supervisor, reading);
        state.whole.testing = testing;
        if testing
            && let (Some(target), Some(library_path)) = (
                std::env::var_os("CARGO_TARGET_DIR"),
                std::env::var_os("LD_LIBRARY_PATH"),
            )
        {
            let target = Path::new(&target);
            state
                .whole
                .report
                .test_loader_dirs
                .extend(std::env::split_paths(&library_path).filter(|dir| dir.starts_with(target)));
        }
        if let Some(cargo) = script_caller {
            state.whole.report.nested_runs = Some(Box::default());
            state.script_caller = Some(cargo);
            state.starters.insert(cargo);
        }
        if testing {
            state.made_again.clear();
        }
        let state = Arc::new(Mutex::new(state));
        let noted = {
            let state = state.lock().unwrap_or_else(|e| e.into_inner());
            state.notes.as_ref().map_or(-1, AsRawFd::as_raw_fd)
        };
        let shared = state.clone();
        let thread = std::thread::Builder::new()
            .name("jato-observer".into())
            .spawn(move || {
                let state = &*shared;
                let fail = |why: String| {
                    let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
                    state.whole.report.incomplete.get_or_insert(why);
                };
                let listener = match receive_listener(&ours) {
                    Ok(fd) => fd,
                    Err(e) => {
                        fail(format!("no observer: {e}"));
                        return None;
                    }
                };
                drop(ours);
                // An older kernel can still answer with its default wakeup policy.
                request_sync_wake(listener.as_raw_fd());
                answer_promptly();
                let fd = listener.as_raw_fd();
                loop {
                    let (ready, closed, woken, notes) =
                        readable(fd, wake_read.as_raw_fd(), noted, true);
                    if testing && woken {
                        // A busy descendant must not keep a finished
                        // test waiting for its calls to stop.
                        return (!closed).then_some(listener);
                    }
                    if ready {
                        serve_one(fd, Some(state));
                    } else if closed {
                        return None;
                    } else if woken {
                        // The command exited. Record what was already asked
                        // and leave any surviving program to a helper.
                        loop {
                            let (ready, closed, ..) =
                                readable(fd, wake_read.as_raw_fd(), -1, false);
                            if ready && serve_one(fd, Some(state)) {
                                continue;
                            }
                            return (!closed).then_some(listener);
                        }
                    } else if notes {
                        // Nothing to answer, and programs are reading:
                        // make room for more of what they say.
                        let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
                        state.take_notes();
                    }
                }
            })?;
        let spawned = cmd.spawn();
        drop(theirs);
        drop(writing);
        match spawned {
            Ok(child) => Ok((
                child,
                Session {
                    thread,
                    wake,
                    state,
                },
            )),
            Err(e) => {
                let _ = thread.join();
                Err(e)
            }
        }
    }

    impl Session {
        pub fn scopes(&self) -> Scopes {
            Scopes(self.state.clone())
        }

        /// Call after the command has exited. Returns what was recorded
        /// outside every scope.
        pub fn finish(self) -> Report {
            let _ = unsafe { libc::write(self.wake.as_raw_fd(), [1u8].as_ptr().cast(), 1) };
            let survivors = self.thread.join();
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.whole.testing && matches!(survivors, Ok(Some(_))) {
                state.notes = None;
            }
            state.take_notes();
            // Whatever is still running finds nobody listening, and has
            // its calls reported again.
            state.notes = None;
            state.nested_rechecks.explain(None);
            state
                .early_rechecks
                .explain(state.whole.config.recheck.as_ref());
            let mut report = std::mem::take(&mut state.whole.report);
            report.events = state.events;
            report.forget_taken_names();
            match survivors {
                Ok(Some(listener)) => {
                    report.survivors = true;
                    keep_answering(listener);
                }
                Ok(None) => (),
                Err(_) => {
                    report
                        .incomplete
                        .get_or_insert_with(|| "the observer failed".into());
                }
            }
            report
        }
    }

    /// A program the command left running still reports its calls, and each
    /// would fail once nobody answered. Hand the listener to a small process
    /// that allows them until the last such program exits.
    fn keep_answering(listener: OwnedFd) {
        let fd = listener.as_raw_fd();
        let mut cmd = Command::new("/proc/self/exe");
        cmd.arg("__answer")
            .arg(fd.to_string())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .env_clear();
        unsafe {
            cmd.pre_exec(move || {
                libc::setsid();
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        if let Ok(child) = cmd.spawn() {
            reap_helper(child);
        }
    }

    /// A suite can keep running after a detached listener has finished. Reap
    /// each helper independently, even if an earlier test left a long-lived service.
    fn reap_helper(child: Child) {
        use std::sync::OnceLock;
        use std::sync::mpsc::{self, RecvTimeoutError, Sender};
        static REAPER: OnceLock<Sender<Child>> = OnceLock::new();
        let tx = REAPER.get_or_init(|| {
            let (tx, rx) = mpsc::channel::<Child>();
            std::thread::spawn(move || {
                while let Ok(child) = rx.recv() {
                    let mut live = vec![child];
                    while !live.is_empty() {
                        match rx.recv_timeout(std::time::Duration::from_millis(50)) {
                            Ok(child) => live.push(child),
                            Err(RecvTimeoutError::Timeout) => (),
                            Err(RecvTimeoutError::Disconnected) => return,
                        }
                        live.retain_mut(|c| match c.try_wait() {
                            Ok(None) => true,
                            Err(e) => e.kind() == io::ErrorKind::Interrupted,
                            Ok(Some(_)) => false,
                        });
                    }
                }
            });
            tx
        });
        let _ = tx.send(child);
    }

    pub fn answer(fd: RawFd) -> i32 {
        loop {
            let (ready, closed, ..) = readable(fd, -1, -1, true);
            if ready {
                serve_one(fd, None);
            } else if closed {
                return 0;
            }
        }
    }

    pub fn available() -> bool {
        use std::sync::OnceLock;
        static AVAILABLE: OnceLock<bool> = OnceLock::new();
        *AVAILABLE.get_or_init(|| {
            // A filter with a listener cannot be added beneath another one,
            // and whoever holds that one already sees these calls.
            if std::env::var_os("JATO_OBSERVE").is_some_and(|v| v == "0")
                || std::env::var_os("JATO_OBSERVED").is_some()
            {
                return false;
            }
            let mut uts: libc::utsname = unsafe { std::mem::zeroed() };
            if unsafe { libc::uname(&raw mut uts) } != 0 {
                return false;
            }
            let release = unsafe { std::ffi::CStr::from_ptr(uts.release.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            let mut parts = release
                .split(['.', '-'])
                .map(|p| p.parse::<u32>().unwrap_or(0));
            // Letting a reported call continue needs Linux 5.5.
            (parts.next().unwrap_or(0), parts.next().unwrap_or(0)) >= (5, 5)
        })
    }
}

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
mod imp {
    use super::*;
    impl Report {
        pub(crate) fn changed_modes(&self) -> bool {
            false
        }
    }
    pub struct Session;
    #[derive(Clone)]
    pub struct Scopes;
    impl Scopes {
        pub fn events(&self) -> u64 {
            0
        }
        pub fn end_tool(&self, _: u32, _: u64, _: impl Iterator<Item = PathBuf>) -> u64 {
            0
        }
        pub fn begin(&self, _: u32, _: Config, _: crate::cas::OutputScope) {}
        pub fn begin_script(&self, _: u32, _: Config, _: u16) {}
        pub fn own_program(&self, _: u32) -> bool {
            false
        }
        pub fn inside_compiler(&self, _: u32) -> bool {
            false
        }
        pub fn enclosing_script(&self, _: u32) -> Option<(u32, u16)> {
            None
        }
        pub fn absorb(&self, _: Report, _: u16) {}
        pub fn absorb_into(&self, _: u32, _: Report) {}
        pub fn finish_script_process(&self, _: u32) {}
        pub fn end(&self, _: u32) -> Option<Report> {
            None
        }
    }
    impl Session {
        pub fn scopes(&self) -> Scopes {
            Scopes
        }
        pub fn finish(self) -> Report {
            Report::default()
        }
    }
    pub fn spawn_supervised(
        _: &mut Command,
        _: Config,
        _: Option<&str>,
    ) -> io::Result<(Child, Session)> {
        Err(io::Error::other("observation is not supported here"))
    }
    #[cfg(target_os = "linux")]
    pub fn spawn_script(
        cmd: &mut Command,
        config: Config,
        _: Option<&str>,
        _: u32,
    ) -> io::Result<(Child, Session)> {
        spawn_supervised(cmd, config, None)
    }
    pub fn spawn_test(cmd: &mut Command, config: Config) -> io::Result<(Child, Session)> {
        spawn_supervised(cmd, config, None)
    }
    pub fn available() -> bool {
        false
    }
    pub fn answer(_: RawFd) -> i32 {
        1
    }
}

#[cfg(target_os = "linux")]
pub use imp::spawn_script;
pub use imp::{Scopes, Session, answer, available, spawn_supervised, spawn_test};

pub fn spawn(cmd: &mut Command, config: Config) -> io::Result<(Child, Session)> {
    spawn_supervised(cmd, config, None)
}

#[cfg(test)]
pub(crate) use tests::seen as test_access;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(target_os = "linux")]
    fn concurrent_library_installations_keep_each_staging_file_private() {
        fn check(extract: fn(&Path) -> Option<PathBuf>, prefix: &str) {
            let cache = tempfile::tempdir().unwrap();
            let Some(path) = extract(cache.path()) else {
                return;
            };
            let expected = fs::read(&path).unwrap();
            fs::remove_file(&path).unwrap();
            // Another process can have this same PID in its own namespace.
            // Its staged copy is still open while these installations run.
            let staged = path.with_extension(format!("{prefix}{}", std::process::id()));
            let mut pending = fs::File::create(&staged).unwrap();
            use std::io::Write;
            pending.write_all(b"unfinished").unwrap();
            let barrier = std::sync::Barrier::new(6);
            std::thread::scope(|s| {
                for _ in 0..6 {
                    s.spawn(|| {
                        barrier.wait();
                        assert_eq!(extract(cache.path()).as_ref(), Some(&path));
                        assert!(fs::read(&path).unwrap() == expected);
                    });
                }
            });
            pending.write_all(b" input").unwrap();
            assert!(fs::read(&path).unwrap() == expected);
            assert_eq!(fs::read(&staged).unwrap(), b"unfinished input");
        }
        check(fast_library, "");
        check(crate::scripts_cache::library, "s");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn cached_libraries_repair_equal_length_damage_without_changing_a_live_copy() {
        for extract in [fast_library, crate::scripts_cache::library] {
            let cache = tempfile::tempdir().unwrap();
            let Some(path) = extract(cache.path()) else {
                continue;
            };
            let expected = fs::read(&path).unwrap();
            let mut changed = expected.clone();
            changed[expected.len() / 2] ^= 1;
            fs::write(&path, &changed).unwrap();
            let mut held = fs::File::open(&path).unwrap();
            assert_eq!(extract(cache.path()).as_ref(), Some(&path));
            assert!(fs::read(&path).unwrap() == expected);
            use std::io::Read;
            let mut previous = Vec::new();
            held.read_to_end(&mut previous).unwrap();
            assert!(previous == changed);
            let stamp = Stamp::of(&fs::metadata(&path).unwrap());
            assert_eq!(extract(cache.path()).as_ref(), Some(&path));
            assert_eq!(Stamp::of(&fs::metadata(&path).unwrap()), stamp);
        }
    }

    /// A path first used at `first`, found as a file or not there.
    pub(crate) fn seen(first: u64, there: bool) -> Access {
        Access {
            kind: if there { Kind::File } else { Kind::Absent },
            replacement: None,
            mixed_owner: false,
            links_after_cleanup: false,
            stamp: None,
            links: 1,
            mode: 0o644,
            link: None,
            read: false,
            probed: false,
            link_only: false,
            repeated: false,
            listing: None,
            executed: false,
            ran_old: false,
            written: false,
            created: false,
            updated: false,
            removed: false,
            appeared: false,
            origin: None,
            writer: None,
            others: false,
            listed_by_others: false,
            by: Vec::new(),
            stray: false,
            wrote: 0,
            own_read: false,
            own_wrote: false,
            tried_removal: false,
            exclusive_create: false,
            replaced_alone: false,
            nested_cargo: false,
            cargo_only: false,
            build_only: false,
            state_only: false,
            opened_for_read: false,
            linked_to_state: false,
            absolute_lookup: false,
            absolute_link: false,
            absolute_child: false,
            first,
            made: 0,
            last: first,
        }
    }

    fn made(first: u64, there: bool, at: u64) -> Access {
        Access {
            written: true,
            created: true,
            made: at,
            ..seen(first, there)
        }
    }

    #[test]
    fn an_update_or_append_needs_one_script_and_one_name() {
        let mut one = Access {
            others: true,
            by: vec![2],
            wrote: 2,
            written: true,
            updated: true,
            ..seen(4, true)
        };
        assert!(one.updated_by_one_script());
        one.read = true;
        assert!(one.updated_by_one_script());
        for change in [
            (|a: &mut Access| a.by.push(1)) as fn(&mut Access),
            |a| a.wrote = 1,
            |a| a.stray = true,
            |a| a.mixed_owner = true,
            |a| a.own_read = true,
            |a| a.own_wrote = true,
            |a| a.nested_cargo = true,
            |a| a.created = true,
            |a| a.links = 2,
            |a| a.link = Some("alias".into()),
            |a| a.origin = Some("alias".into()),
            |a| a.executed = true,
            |a| a.tried_removal = true,
        ] {
            let mut access = one.clone();
            change(&mut access);
            assert!(!access.updated_by_one_script(), "{access:?}");
        }
    }

    #[test]
    fn a_replacement_after_reading_needs_a_single_script_and_a_single_name() {
        let from_script = || Access {
            read: true,
            others: true,
            by: vec![2],
            wrote: 2,
            ..made(4, true, 5)
        };
        let one = from_script();
        assert!(one.read_then_replaced_by_one_script());
        assert!(!one.rewritten_whole_by_nested_cargo());
        for change in [
            (|a: &mut Access| a.by.push(1)) as fn(&mut Access),
            |a| a.wrote = 1,
            |a| a.stray = true,
            |a| a.mixed_owner = true,
            |a| a.own_read = true,
            |a| a.own_wrote = true,
            |a| a.nested_cargo = true,
            |a| a.read = false,
            |a| a.written = false,
            |a| a.created = false,
            |a| a.made = a.first,
            |a| a.links = 2,
            |a| a.origin = Some("alias".into()),
            |a| a.updated = true,
            |a| a.executed = true,
            |a| a.tried_removal = true,
        ] {
            let mut access = from_script();
            change(&mut access);
            assert!(!access.read_then_replaced_by_one_script(), "{access:?}");
        }
    }

    #[test]
    fn an_unlinked_replacement_needs_one_cargo_and_no_reader() {
        let warning = Access {
            nested_cargo: true,
            tried_removal: true,
            others: true,
            by: vec![2],
            wrote: 2,
            ..made(4, true, 5)
        };
        assert!(warning.rewritten_whole_by_nested_cargo());
        for change in [
            (|a: &mut Access| a.read = true) as fn(&mut Access),
            |a| a.probed = true,
            |a| a.executed = true,
            |a| a.nested_cargo = false,
            |a| a.by.push(1),
            |a| a.wrote = 1,
            |a| a.own_read = true,
            |a| a.own_wrote = true,
            |a| a.stray = true,
            |a| a.mixed_owner = true,
            |a| a.link = Some("elsewhere".into()),
            |a| a.links = 2,
            |a| a.updated = true,
            |a| a.removed = true,
            |a| a.appeared = true,
            |a| a.origin = Some("previous".into()),
            |a| a.made = a.first,
            |a| a.exclusive_create = true,
        ] {
            let mut other = warning.clone();
            change(&mut other);
            assert!(!other.rewritten_whole_by_nested_cargo(), "{other:?}");
        }
    }

    /// A Cargo takes a library's old archive away before its compiler
    /// writes the next, and gives a program's second name to the next
    /// program. Either says nothing about the old file only where nobody
    /// but the Cargo of one build script saw it.
    #[test]
    fn what_a_scripts_cargo_took_away_unread_is_told_from_what_anyone_used() {
        let tmp = tempfile::tempdir().unwrap();
        let one = tmp.path().join("one");
        let two = tmp.path().join("two");
        fs::write(&one, "a").unwrap();
        fs::write(&two, "b").unwrap();
        fs::hard_link(&two, tmp.path().join("second")).unwrap();
        let one = fs::symlink_metadata(&one).unwrap();
        let two = fs::symlink_metadata(&two).unwrap();
        let dir = fs::symlink_metadata(tmp.path()).unwrap();

        let taken = Access {
            nested_cargo: true,
            probed: true,
            removed: true,
            tried_removal: true,
            others: true,
            by: vec![1],
            ..seen(4, true)
        };
        assert!(taken.taken_away_unread(&one, false));
        // The second name Cargo gave the new file, and one the old had.
        assert!(taken.taken_away_unread(&two, true));
        assert!(!taken.taken_away_unread(&two, false));
        assert!(!taken.taken_away_unread(&dir, false));
        assert!(
            Access {
                links: 2,
                ..taken.clone()
            }
            .taken_away_unread(&one, false)
        );
        for used in [
            Access {
                nested_cargo: false,
                ..taken.clone()
            },
            Access {
                read: true,
                ..taken.clone()
            },
            Access {
                executed: true,
                ..taken.clone()
            },
            Access {
                written: true,
                ..taken.clone()
            },
            Access {
                updated: true,
                ..taken.clone()
            },
            Access {
                stray: true,
                ..taken.clone()
            },
            Access {
                own_read: true,
                ..taken.clone()
            },
            Access {
                by: vec![1, 2],
                ..taken.clone()
            },
            Access {
                links: 3,
                ..taken.clone()
            },
            Access {
                removed: false,
                ..taken.clone()
            },
            Access {
                kind: Kind::Dir,
                ..taken.clone()
            },
            Access {
                link: Some("elsewhere".into()),
                ..taken.clone()
            },
        ] {
            assert!(!used.taken_away_unread(&one, false), "{used:?}");
        }

        // The name given anew: Cargo opened the old file to see whether
        // it was the same already, took it away and made the link.
        let linked = Access {
            nested_cargo: true,
            probed: true,
            read: true,
            tried_removal: true,
            others: true,
            by: vec![1],
            wrote: 1,
            ..made(4, true, 9)
        };
        assert!(linked.linked_anew_by_nested_cargo(&two));
        assert!(linked.linked_anew_by_nested_cargo_at(&Ok(two.clone())));
        // The script runs what it had its Cargo make.
        let ran_after = Access {
            executed: true,
            ..linked.clone()
        };
        assert!(ran_after.linked_anew_by_nested_cargo(&two));
        assert!(!linked.linked_anew_by_nested_cargo(&one));
        assert!(
            !linked.linked_anew_by_nested_cargo_at(&Err(io::Error::from(io::ErrorKind::NotFound)))
        );
        for used in [
            Access {
                nested_cargo: false,
                ..linked.clone()
            },
            Access {
                executed: true,
                ran_old: true,
                ..linked.clone()
            },
            Access {
                tried_removal: false,
                ..linked.clone()
            },
            Access {
                updated: true,
                ..linked.clone()
            },
            Access {
                stray: true,
                ..linked.clone()
            },
            Access {
                own_wrote: true,
                ..linked.clone()
            },
            Access {
                by: vec![2],
                ..linked.clone()
            },
            Access {
                first: 9,
                ..linked.clone()
            },
            Access {
                appeared: true,
                ..linked.clone()
            },
        ] {
            assert!(!used.linked_anew_by_nested_cargo(&two), "{used:?}");
        }
    }

    #[test]
    fn checked_pack_digest_retries_a_touch_but_not_an_ordinary_change() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("objects/pack");
        fs::create_dir_all(&dir).unwrap();
        let sum = [0xabu8; 20];
        let name: String = sum.iter().map(|b| format!("{b:02x}")).collect();
        let pack = dir.join(format!("pack-{name}.pack"));
        let ordinary = temp.path().join("ordinary");
        for path in [&pack, &ordinary] {
            fs::write(path, [b"contents".as_slice(), &sum].concat()).unwrap();
            let meta = fs::metadata(path).unwrap();
            let initial = Stamp::of(&meta);
            let access = Access {
                links: 1,
                mode: file_mode(&meta),
                stamp: Some(initial),
                ..seen(1, true)
            };
            let mut attempts = 0;
            let result = access.retry_git_pack(path, initial, false, |stamp| {
                attempts += 1;
                if attempts == 1 {
                    fs::File::open(path)
                        .unwrap()
                        .set_modified(
                            std::time::SystemTime::now() + std::time::Duration::from_secs(10),
                        )
                        .unwrap();
                }
                let (digest, read, _) = crate::scan::digest_file(path, &[])?;
                if !stamp.same_contents(&read) {
                    return Err(io::Error::other("file changed while it was read"));
                }
                Ok(digest)
            });
            if path == &pack {
                assert!(result.is_ok());
                assert_eq!(attempts, 2);
                let now = Stamp::of(&fs::metadata(path).unwrap());
                let mut failed = 0;
                let result: io::Result<()> = access.retry_git_pack(path, now, false, |_| {
                    failed += 1;
                    Err(io::Error::other("read failed"))
                });
                assert_eq!(result.unwrap_err().to_string(), "read failed");
                assert_eq!(failed, 1);
            } else {
                assert_eq!(
                    result.unwrap_err().to_string(),
                    "file changed while it was read"
                );
                assert_eq!(attempts, 1);
            }
        }
    }

    #[test]
    fn a_pack_that_git_only_touched_holds_what_it_held() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("repository/objects/pack");
        fs::create_dir_all(&dir).unwrap();
        let sum: Vec<u8> = (0..20).map(|n| n * 11).collect();
        let name: String = sum.iter().map(|b| format!("{b:02x}")).collect();
        let bytes = [b"PACK and what it holds".as_slice(), &sum].concat();
        let was = |file: &Path| Access {
            links: 1,
            mode: file_mode(&fs::metadata(file).unwrap()),
            stamp: Some(Stamp::of(&fs::metadata(file).unwrap())),
            ..seen(1, true)
        };
        let later = |file: &Path| {
            let time = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
            let file = fs::File::options().write(true).open(file).unwrap();
            file.set_modified(time).unwrap();
        };
        let holds = |access: &Access, file: &Path| {
            access.still_holds(file, &fs::metadata(file).unwrap(), false)
        };
        let pack = dir.join(format!("pack-{name}.pack"));
        fs::write(&pack, &bytes).unwrap();
        let before = was(&pack);
        assert!(holds(&before, &pack));
        later(&pack);
        assert!(holds(&before, &pack));
        // Another file under that name, of another length or not, a file
        // that is no pack, one that lies elsewhere and one that does not
        // end with its name have changed where their times have.
        fs::write(&pack, [&bytes[..], b"more", &sum].concat()).unwrap();
        assert!(!holds(&before, &pack));
        fs::remove_file(&pack).unwrap();
        fs::write(dir.join("another"), b"").unwrap();
        fs::write(&pack, &bytes).unwrap();
        assert!(!holds(&before, &pack));
        for file in [
            dir.join(format!("pack-{name}.idx")),
            dir.join(format!("pack-{}.pack", &name[2..])),
            dir.join(format!("pack-{}.pack", name.replace("0b", "0c"))),
            temp.path().join(format!("pack-{name}.pack")),
        ] {
            fs::write(&file, &bytes).unwrap();
            let before = was(&file);
            later(&file);
            assert!(!holds(&before, &file), "{}", file.display());
        }
        // Who may read it is no matter of its contents.
        let before = was(&pack);
        later(&pack);
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o600);
        fs::set_permissions(&pack, mode).unwrap();
        assert!(!holds(&before, &pack));
    }

    #[test]
    fn an_earlier_link_probe_requires_one_ordered_check_of_a_regular_file() {
        let writer = ToolWindow {
            before: 5,
            after: 9,
        };
        let probe = Access {
            probed: true,
            link_only: true,
            ..seen(4, true)
        };
        assert!(writer.earlier_link_probe(&probe));
        for denied in [
            Access {
                first: 0,
                ..probe.clone()
            },
            Access {
                first: 5,
                ..probe.clone()
            },
            Access {
                repeated: true,
                ..probe.clone()
            },
            Access {
                link_only: false,
                ..probe.clone()
            },
            Access {
                kind: Kind::Absent,
                ..probe.clone()
            },
            Access {
                kind: Kind::Dir,
                ..probe.clone()
            },
            Access {
                links: 2,
                ..probe.clone()
            },
            Access {
                read: true,
                ..probe.clone()
            },
            Access {
                tried_removal: true,
                ..probe.clone()
            },
            Access {
                written: true,
                ..probe.clone()
            },
        ] {
            assert!(!writer.earlier_link_probe(&denied), "{denied:?}");
        }
        assert!(!ToolWindow { after: 0, ..writer }.earlier_link_probe(&probe));
    }

    #[test]
    fn a_compiler_read_after_removal_requires_ordered_observations() {
        let mut script = Access {
            kind: Kind::Dir,
            listing: Some(vec![]),
            tried_removal: true,
            replacement: Some(Box::new(Replacement {
                removed_at: 4,
                ..Default::default()
            })),
            ..made(1, true, 5)
        };
        let mut object = Access {
            removed: true,
            tried_removal: true,
            replacement: Some(Box::new(Replacement {
                removed_at: 3,
                ..Default::default()
            })),
            ..seen(2, true)
        };
        let writer = ToolWindow {
            before: 5,
            after: 9,
        };
        assert!(writer.repopulates(&object, &script));
        assert!(
            !ToolWindow {
                before: 4,
                ..writer
            }
            .repopulates(&object, &script)
        );
        object.appeared = true;
        assert!(!writer.repopulates(&object, &script));
        object.replacement.as_mut().unwrap().seen = Some((9, Stamp::default()));
        assert!(!writer.repopulates(&object, &script));
        object.replacement.as_mut().unwrap().seen = Some((10, Stamp::default()));
        assert!(writer.repopulates(&object, &script));
        for denied in [
            Access {
                read: true,
                ..object.clone()
            },
            Access {
                updated: true,
                ..object.clone()
            },
            Access {
                links: 2,
                ..object.clone()
            },
            Access {
                by: vec![2],
                ..object.clone()
            },
            Access {
                origin: Some("other".into()),
                ..object.clone()
            },
            Access {
                replacement: None,
                ..object.clone()
            },
        ] {
            assert!(!writer.repopulates(&denied, &script));
        }
        script.replacement.as_mut().unwrap().removed_at = 3;
        assert!(!writer.repopulates(&object, &script));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn replacement_diagnostics_keep_the_first_attempt_and_ambiguous_ownership() {
        let scripts = [PathBuf::from("build_script_main")];
        let owner = |a: &Access| a.replacement_owner(true, false, &scripts);
        let mut child = made(2, true, 3);
        child.stamp = Some(Stamp::default());
        assert_eq!(owner(&child), "unknown");
        assert_eq!(child.replacement_owner(false, true, &[]), "tool");
        child.own_wrote = true;
        assert_eq!(owner(&child), "cargo");
        child.own_wrote = false;
        child.others = true;
        child.wrote = 1;
        child.by.push(1);
        assert_eq!(owner(&child), "script");
        child.nested_cargo = true;
        assert_eq!(owner(&child), "nested_cargo");
        assert_eq!(child.capture_outcome(), "no_attempt");
        assert_eq!(child.note_capture(Err("budget")), None);
        assert_eq!(child.note_capture(Ok([1; 32])), Some([1; 32]));
        assert_eq!(child.capture_outcome(), "budget");
        assert_eq!(child.probe_snapshot(), None);
        let mut parent = seen(1, true);
        parent.stamp = child.stamp;
        let mut other = parent.clone();
        other.links = 2;
        parent.absorb(child.clone());
        assert_eq!(owner(&parent), "mixed");
        assert_eq!(parent.capture_outcome(), "budget");
        other.absorb(child);
        assert_eq!(other.capture_outcome(), "conflict");
        assert_eq!(other.probe_snapshot(), None);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn an_external_update_reports_only_the_failed_check() {
        use crate::cas::{Predecessors, Store, UpdateScope};
        use crate::manifest::State;
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::at(tmp.path().join("store")).unwrap();
        let path = tmp.path().join("index");
        fs::write(&path, b"abc").unwrap();
        let now = fs::symlink_metadata(&path);
        let meta = now.as_ref().unwrap();
        let stamp = Stamp::of(meta);
        let mut access = Access {
            stamp: Some(stamp),
            mode: file_mode(meta),
            written: true,
            updated: true,
            ..read(1)
        };
        let mut report = Report {
            update_budget: Some(Predecessors::new(store.stamps()).updates),
            ..Report::default()
        };
        let check = |r: &Report, a: &Access| {
            State::unchanged_update(
                UpdateScope::Whole,
                r,
                a,
                crate::roots::ABSOLUTE,
                &path,
                &now,
                &store,
            )
        };
        assert_eq!(check(&report, &access), Err("no_predecessor"));
        report.predecessors.insert(stamp, [0; 32]);
        access.own_wrote = true;
        assert_eq!(check(&report, &access), Err("ownership_or_order"));
        access.own_wrote = false;
        access.links = 2;
        assert_eq!(check(&report, &access), Err("links"));
        access.links = 1;
        access.mode ^= 0o100;
        assert_eq!(check(&report, &access), Err("mode"));
        access.mode = file_mode(meta);
        assert_eq!(check(&report, &access), Err("changed_bytes"));
        let digest = *blake3::hash(b"abc").as_bytes();
        report.predecessors.insert(stamp, digest);
        assert_eq!(
            check(&report, &access),
            Ok(State::Update(digest, access.mode, 1))
        );
        // The name goes away between the stat and the access check.
        fs::remove_file(&path).unwrap();
        assert_eq!(check(&report, &access), Err("access"));
    }

    #[test]
    fn a_later_digest_for_the_same_stamp_cannot_answer_an_earlier_probe() {
        use crate::manifest::State;
        use crate::roots::TARGET;

        let tmp = tempfile::tempdir().unwrap();
        let mut store = crate::cas::Store::at(tmp.path().join("cache")).unwrap();
        let path = Path::new("debug/build/pkg/hash/out/flag_check");
        let stamp = Stamp::default();
        let mut report = Report::default();
        report.predecessors.insert(stamp, [2; 32]);
        let mut check =
            |access: &Access| State::before_replacement(&mut store, &report, TARGET, path, access);
        let mut probe = Access {
            stamp: Some(stamp),
            probed: true,
            ..made(1, true, 2)
        };
        probe.remember_probe(Some([1; 32]));
        assert_eq!(check(&probe), Some(State::File([1; 32], 0o644, 1)));
        let parent = Access {
            stamp: Some(stamp),
            probed: true,
            ..seen(0, true)
        };
        for child_first in [true, false] {
            let mut merged = if child_first {
                probe.clone()
            } else {
                parent.clone()
            };
            merged.absorb(if child_first {
                parent.clone()
            } else {
                probe.clone()
            });
            assert_eq!(check(&merged), Some(State::File([1; 32], 0o644, 1)));
        }
        let mut other = parent.clone();
        other.mode = 0o600;
        other.absorb(probe.clone());
        assert_eq!(check(&other), None);
        probe.read = true;
        assert_eq!(check(&probe), None);
        probe.read = false;
        // Even a failed capture must keep us from consulting that table.
        probe.remember_probe(None);
        assert_eq!(check(&probe), None);
        let mut merged = parent;
        merged.absorb(probe.clone());
        assert_eq!(check(&merged), None);
        probe.replacement = None;
        assert_eq!(check(&probe), Some(State::File([2; 32], 0o644, 1)));
    }

    fn read(first: u64) -> Access {
        Access {
            read: true,
            ..seen(first, true)
        }
    }

    #[test]
    fn a_part_s_record_is_taken_in_as_the_command_s_own_doing() {
        // The command made a file and a part of it read that file: the
        // command read its own work.
        let mut whole = made(3, false, 3);
        whole.absorb(read(7));
        assert!(whole.created && whole.written && !whole.read);
        assert_eq!(whole.kind, Kind::Absent);

        // The part made it and the command read it afterwards: the same.
        let mut whole = read(9);
        whole.absorb(made(4, false, 4));
        assert!(whole.created && whole.written && !whole.read);
        assert_eq!(whole.kind, Kind::Absent);

        // The command read what was there and the part wrote over it.
        let mut whole = read(2);
        whole.absorb(made(6, true, 6));
        assert!(whole.read && whole.created && whole.written);

        // The command only looked, the part read what was there, and the
        // command wrote over it later still: what the part read came from
        // outside.
        let mut whole = Access {
            probed: true,
            ..made(1, true, 9)
        };
        whole.absorb(read(5));
        assert!(whole.read && whole.created);

        // Both read it. It is what it was when the first of them looked.
        let mut whole = read(8);
        let mut part = read(2);
        part.links = 2;
        whole.absorb(part);
        assert!(whole.read && !whole.written);
        assert_eq!((whole.first, whole.links), (2, 2));
    }

    #[test]
    fn a_second_reader_can_only_take_away_cargos_claim() {
        let lock = Access {
            written: true,
            cargo_only: true,
            build_only: true,
            ..read(1)
        };
        let paths = |database: &Access| HashMap::from([(".global-cache".into(), database.clone())]);
        let kept = |name: &str, access: &Access, database: &Access| {
            crate::command::cargo_lock_or_cache(Path::new(name), access, &paths(database))
        };
        assert!(kept(".package-cache", &lock, &lock));
        for name in [
            ".cargo-my-lock",
            ".package-cache-data",
            ".global-cache-list",
        ] {
            assert!(!kept(name, &lock, &lock));
        }
        // SQLite looks for a journal and mostly finds none.
        let looked = Access {
            kind: Kind::Absent,
            cargo_only: true,
            ..read(1)
        };
        let source = Access {
            cargo_only: true,
            opened_for_read: true,
            ..read(1)
        };
        for name in [
            ".global-cache-journal",
            ".global-cache-wal",
            ".global-cache-shm",
        ] {
            assert!(kept(name, &looked, &lock) && kept(name, &lock, &lock));
            assert!(!kept(name, &looked, &source));
            assert!(!kept(name, &read(1), &lock));
            assert!(!crate::command::cargo_lock_or_cache(
                Path::new(name),
                &looked,
                &HashMap::new()
            ));
        }
        for first in [0, 2] {
            let metadata = Access {
                cargo_only: true,
                opened_for_read: true,
                ..read(first)
            };
            let mut both = lock.clone();
            both.absorb(metadata);
            assert!(both.cargo_only && !both.build_only);
            assert!(!kept(".package-cache", &both, &lock));
            both.absorb(read(first));
            assert!(!both.cargo_only && !both.build_only);
        }
    }

    #[test]
    fn a_part_s_report_joins_the_command_s() {
        let mut whole = Report::default();
        whole.paths.insert("/nowhere/shared".into(), read(1));
        let mut part = Report {
            network: true,
            ..Report::default()
        };
        part.paths.insert("/nowhere/only-the-part".into(), read(4));
        part.paths.insert(
            "/nowhere/shared".into(),
            Access {
                removed: true,
                ..seen(5, true)
            },
        );
        whole.absorb(part, 3);
        assert!(whole.network);
        let alone = &whole.paths["/nowhere/only-the-part".as_ref() as &Path];
        assert!(alone.read && alone.by == [3] && !alone.stray);
        // Nothing is there now, so the removal was the last word.
        let shared = &whole.paths["/nowhere/shared".as_ref() as &Path];
        assert!(shared.removed && shared.read && shared.by == [3]);
        // A part that ran in no build script's doing is anybody's.
        let mut part = Report::default();
        part.paths.insert("/nowhere/shared".into(), read(6));
        whole.absorb(part, 0);
        let shared = &whole.paths["/nowhere/shared".as_ref() as &Path];
        assert!(shared.stray && shared.by == [3]);

        // Removing an existing file and having a later part see it absent
        // (such as `cc` calling `remove_file` before `ar` probes and creates
        // an archive) must not mark the path as probed before writing.
        let mut removed = Access {
            removed: true,
            ..seen(1, true)
        };
        let mut later_create = Access {
            probed: true,
            ..made(5, false, 7)
        };
        later_create.wrote = 2;
        removed.absorb(later_create);
        assert!(removed.written && removed.created && !removed.probed);
    }

    #[test]
    fn a_competing_mkdir_needs_the_same_live_directory() {
        use DirectoryAttempt::*;
        let owner = Removing {
            start: 2,
            end: 5,
            id: (3, 7),
        };
        let saw = |at| Occupied { at, id: (3, 7) };
        assert!(owner.supplied(saw(4)));
        for at in [1, 2, 5, 6] {
            assert!(!owner.supplied(saw(at)));
        }
        for id in [(3, 9), (1, 7)] {
            assert!(!owner.supplied(Occupied { at: 4, id }));
        }
        assert!(!Creating.supplied(saw(3)));
        assert!(!saw(3).supplied(owner));
        assert!(!owner.supplied(owner));
    }

    #[test]
    fn report_wire_round_trip() {
        let mut rep = Report {
            network: true,
            survivors: true,
            absent_verified: true,
            events: 42,
            noted: 17,
            incomplete: Some("test reason".into()),
            ..Report::default()
        };
        rep.sockets.push((PathBuf::from("/tmp/s"), "prog".into()));
        rep.reported.insert(257, 9);
        rep.state.insert(OsString::from("crate-123"));
        rep.programs.push(PathBuf::from("/w/target/build-script"));
        rep.paths.insert(
            PathBuf::from("/w/src/lib.rs"),
            Access {
                kind: Kind::File,
                replacement: None,
                mixed_owner: false,
                links_after_cleanup: false,
                stamp: Some(Stamp {
                    dev: 1,
                    ino: 2,
                    size: 3,
                    mtime: -4,
                    ctime: 5,
                }),
                links: 2,
                mode: 0o751,
                link: Some(PathBuf::from("real.rs")),
                read: true,
                probed: true,
                link_only: true,
                repeated: true,
                listing: Some(vec![
                    ListedEntry {
                        name: "a".into(),
                        kind: libc::DT_REG,
                    },
                    ListedEntry {
                        name: "b".into(),
                        kind: libc::DT_DIR,
                    },
                ]),
                executed: false,
                ran_old: false,
                written: true,
                created: false,
                updated: true,
                removed: false,
                appeared: true,
                origin: Some(PathBuf::from("/w/old")),
                writer: Some("rustc".into()),
                others: true,
                listed_by_others: true,
                by: vec![1, 3],
                stray: true,
                wrote: 2,
                own_read: true,
                own_wrote: false,
                tried_removal: false,
                exclusive_create: true,
                replaced_alone: true,
                nested_cargo: true,
                cargo_only: true,
                build_only: true,
                state_only: true,
                opened_for_read: false,
                linked_to_state: true,
                absolute_lookup: true,
                absolute_link: true,
                absolute_child: true,
                first: 10,
                made: 20,
                last: 20,
            },
        );
        let mut w = crate::wire::Writer(Vec::new());
        rep.encode(&mut w);
        let mut r = crate::wire::Reader(&w.0);
        let dec = Report::decode(&mut r).unwrap();
        assert!(r.0.is_empty());
        assert_eq!(dec.network, rep.network);
        assert_eq!(dec.survivors, rep.survivors);
        assert_eq!(dec.absent_verified, rep.absent_verified);
        assert_eq!(dec.events, rep.events);
        assert_eq!(dec.noted, rep.noted);
        assert_eq!(dec.incomplete, rep.incomplete);
        assert_eq!(dec.sockets, rep.sockets);
        assert_eq!(dec.reported, rep.reported);
        assert_eq!(dec.state, rep.state);
        assert_eq!(dec.programs, rep.programs);
        let a = &dec.paths[Path::new("/w/src/lib.rs")];
        let b = &rep.paths[Path::new("/w/src/lib.rs")];
        assert_eq!(a.kind, b.kind);
        assert_eq!(a.stamp, b.stamp);
        assert_eq!(a.links, b.links);
        assert_eq!(a.mode, b.mode);
        assert_eq!(a.link, b.link);
        assert_eq!(a.exclusive_create, b.exclusive_create);
        assert_eq!(a.replaced_alone, b.replaced_alone);
        assert_eq!(a.nested_cargo, b.nested_cargo);
        assert!(!a.cargo_only && !a.build_only && !a.state_only);
        assert_eq!(a.link_only, b.link_only);
        assert_eq!(a.listing, b.listing);
        assert_eq!(a.origin, b.origin);
        assert_eq!(a.writer, b.writer);
        assert_eq!(a.by, b.by);
        assert_eq!(a.wrote, b.wrote);
        assert_eq!((a.first, a.made), (b.first, b.made));
        assert_eq!(a.repeated, b.repeated);
        assert_eq!(a.absolute_lookup, b.absolute_lookup);
        assert_eq!(a.absolute_child, b.absolute_child);
        assert_eq!(a.absolute_link, b.absolute_link);
        assert_eq!(
            (
                a.read, a.probed, a.executed, a.written, a.created, a.updated, a.removed,
                a.appeared
            ),
            (
                b.read, b.probed, b.executed, b.written, b.created, b.updated, b.removed,
                b.appeared
            )
        );
        assert_eq!(
            (
                a.others,
                a.listed_by_others,
                a.stray,
                a.own_read,
                a.own_wrote
            ),
            (
                b.others,
                b.listed_by_others,
                b.stray,
                b.own_read,
                b.own_wrote
            )
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_listener_leaves_room_for_the_compilers_directory() {
        use crate::command::HELD_FD;
        use std::os::fd::AsRawFd;
        if !crate::command::descriptor_fits(HELD_FD + 32) || !available() {
            return;
        }
        const FLAG: &str = "JATO_TEST_COLLIDING_LISTENER";
        if std::env::var_os(FLAG).is_none() {
            // Only occupy descriptor numbers in a fresh test process.
            let output = Command::new(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg("observe::tests::the_listener_leaves_room_for_the_compilers_directory")
                .env(FLAG, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{output:?}"
            );
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::write(root.join("input.rs"), "pub fn test() {}").unwrap();
        let mut cmd = Command::new("rustc");
        cmd.args(["--crate-type=lib", "--emit=metadata", "--out-dir"])
            .arg(&root)
            .arg(format!("/proc/self/fd/{HELD_FD}/input.rs"));
        crate::command::hold(&mut cmd, &root).unwrap();
        let cfg = Config {
            roots: crate::roots::Roots::default(),
            fast: None,
            ignore: Vec::new(),
            unlisted: Vec::new(),
            state: None,
            programs_in: None,
            vouched: Default::default(),
            mount: None,
            shown: None,
            recheck: None,
            predecessors: None,
        };
        let mut held = Vec::new();
        loop {
            let file = fs::File::open("/dev/null").unwrap();
            let fd = file.as_raw_fd();
            held.push(file);
            if fd >= HELD_FD - 2 {
                assert_eq!(fd, HELD_FD - 2);
                break;
            }
        }
        // The second endpoint of the next socket pair will have the
        // directory's number. Its peer is equally good for the child.
        let (mut child, session) = spawn(&mut cmd, cfg).unwrap();
        drop(held);
        assert!(child.wait().unwrap().success());
        let report = session.finish();
        assert!(
            report
                .paths
                .get(&root.join("libinput.rmeta"))
                .is_some_and(|a| a.written)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_inherited_descriptor_keeps_the_state_fast_path() {
        if !crate::command::descriptor_fits(imp::NOTES_FD) {
            return;
        }
        // Occupy the preferred number in a child, never in the process
        // running other tests. Its Python command must still see stdin
        // there and benefit from the shim on a different number.
        let mut child = Command::new(std::env::current_exe().unwrap());
        child
            .arg("--exact")
            .arg("observe::tests::state_subdir_fast_path_skips_kernel_traps_and_matches_unnoted_records")
            .env("JATO_TEST_OCCUPIED_DESCRIPTOR", imp::NOTES_FD.to_string())
            .stdin(std::process::Stdio::null());
        // SAFETY: the only operation before exec is dup2.
        unsafe {
            child.pre_exec(|| crate::command::inherit_descriptor(0, imp::NOTES_FD));
        }
        let output = child.output().unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{output:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn state_subdir_fast_path_skips_kernel_traps_and_matches_unnoted_records() {
        if !available() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("cache");
        let work = temp.path().join("work");
        let state = temp.path().join("state");
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(&state).unwrap();
        let canon_work = fs::canonicalize(&work).unwrap();
        let canon_state = fs::canonicalize(&state).unwrap();
        let Some(lib) = fast_library(&cache) else {
            return;
        };

        let script = r#"
import os, sys
work, state = sys.argv[1], sys.argv[2]
if occupied := os.getenv("JATO_TEST_OCCUPIED_DESCRIPTOR"):
    assert os.path.samestat(os.fstat(int(occupied)), os.stat(os.devnull))
crate_dir = os.path.join(state, "crate-abc123")
os.makedirs(crate_dir, exist_ok=True)
sess = os.path.join(crate_dir, "s-working")
os.makedirs(sess, exist_ok=True)
# Heavy depth>=2 file churn inside state_dir/crate-abc123/s-working/...
for i in range(120):
    p1 = os.path.join(sess, f"cgu-{i}.o")
    p2 = os.path.join(sess, f"cgu-{i}.done")
    with open(p1, "wb") as f:
        f.write(b"x")
    os.stat(p1)
    os.rename(p1, p2)
    os.unlink(p2)
# Traversal out of state_dir MUST still be observed!
esc = os.path.join(crate_dir, "..", "..", "work", "escaped.txt")
with open(esc, "wb") as f:
    f.write(b"escaped")
# Cross-boundary rename out of state_dir MUST still be observed!
inside = os.path.join(sess, "cross.txt")
outside = os.path.join(work, "moved_out.txt")
with open(inside, "wb") as f:
    f.write(b"cross")
os.rename(inside, outside)
os.rmdir(sess)
"#;

        let run_once = |with_fast: bool| -> Report {
            let _ = fs::remove_dir_all(&canon_state);
            let _ = fs::remove_dir_all(&canon_work);
            fs::create_dir_all(&canon_state).unwrap();
            fs::create_dir_all(&canon_work).unwrap();
            let mut cmd = Command::new("python3");
            cmd.arg("-c").arg(script).arg(&canon_work).arg(&canon_state);
            let cfg = Config {
                roots: crate::roots::Roots::default(),
                fast: with_fast.then(|| lib.clone()),
                ignore: vec![cache.clone(), canon_state.clone()],
                unlisted: Vec::new(),
                state: Some(canon_state.clone()),
                programs_in: None,
                vouched: Default::default(),
                mount: None,
                shown: None,
                recheck: None,
                predecessors: None,
            };
            let (mut child, session) = spawn(&mut cmd, cfg).unwrap();
            assert!(child.wait().unwrap().success());
            session.finish()
        };

        let fast_rep = run_once(true);
        let slow_rep = run_once(false);

        assert_eq!(
            fast_rep.state, slow_rep.state,
            "depth-1 report.state must match identically between fast and JATO_NOTES=0"
        );
        assert!(
            fast_rep.state.contains(OsStr::new("crate-abc123")),
            "expected crate-abc123 in report.state: {:?}",
            fast_rep.state
        );
        let escaped = canon_state
            .join("crate-abc123")
            .join("..")
            .join("..")
            .join("work")
            .join("escaped.txt");
        let moved_out = canon_work.join("moved_out.txt");
        assert!(
            fast_rep.paths.get(&escaped).is_some_and(|a| a.written),
            "path traversal out of JATO_STATE_DIR must be recorded"
        );
        assert!(
            fast_rep.paths.get(&moved_out).is_some_and(|a| a.written),
            "cross-boundary rename out of JATO_STATE_DIR must be recorded"
        );
        assert!(
            slow_rep.paths.get(&escaped).is_some_and(|a| a.written)
                && slow_rep.paths.get(&moved_out).is_some_and(|a| a.written)
        );
        // 120 * 4 (open/stat/rename/unlink) = 480 state syscalls skipped!
        assert!(
            fast_rep.events + 300 < slow_rep.events,
            "expected state fast-path to cut kernel traps drastically: fast={} slow={}",
            fast_rep.events,
            slow_rep.events
        );
    }

    /// A program's record of everything below `under`, as far as two ways
    /// of watching have to agree on it.
    fn recorded_below(report: &Report, under: &Path) -> Vec<String> {
        let mut found: Vec<String> = report
            .paths
            .iter()
            .filter(|(path, _)| path.starts_with(under))
            .map(|(path, a)| {
                format!(
                    "{} kind={:?} read={} probed={} link_only={} link={:?} absolute={} absolute_link={} written={}",
                    path.display(),
                    a.kind,
                    a.read,
                    a.probed,
                    a.link_only,
                    a.link,
                    a.absolute_lookup,
                    a.absolute_link,
                    a.written,
                )
            })
            .collect();
        found.sort();
        found
    }

    fn reported_calls(report: &Report, calls: &[libc::c_long]) -> u64 {
        calls
            .iter()
            .map(|call| report.reported.get(&(*call as u32)).copied().unwrap_or(0))
            .sum()
    }

    fn watched_python(
        script: &str,
        args: &[&Path],
        cache: &Path,
        fast: Option<PathBuf>,
        programs_in: Option<PathBuf>,
    ) -> Report {
        let mut cmd = Command::new("python3");
        cmd.arg("-c").arg(script).args(args);
        let cfg = Config {
            roots: crate::roots::Roots::default(),
            fast,
            ignore: vec![cache.to_owned()],
            unlisted: Vec::new(),
            state: None,
            programs_in,
            vouched: Default::default(),
            mount: None,
            shown: None,
            recheck: None,
            predecessors: None,
        };
        let (mut child, session) = spawn(&mut cmd, cfg).unwrap();
        assert!(child.wait().unwrap().success());
        session.finish()
    }

    /// Whoever starts a compiler through Jato has Jato open the index. In a
    /// tree of its own the index is on a device no mount has, and libmdbx
    /// went through all of them for it: a build whose script looked for a C
    /// compiler had looked at every disk and every session of the machine,
    /// and was not put back once one of them had gone.
    #[test]
    fn who_opens_the_index_asks_about_nobodys_mounts() {
        const CHILD: &str = "JATO_TEST_OPENS_AN_INDEX";
        const NAME: &str = "observe::tests::who_opens_the_index_asks_about_nobodys_mounts";
        if let Some(dir) = std::env::var_os(CHILD) {
            if !dir.is_empty() {
                let path = Path::new(&dir).join("index");
                crate::mdbx::Env::open(&path, Default::default()).unwrap();
            }
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap().join("cache");
        crate::own_tree::create_dir(&dir).unwrap();
        let mounts: Vec<PathBuf> = fs::read_to_string("/proc/self/mounts")
            .unwrap()
            .lines()
            .filter_map(|line| line.split(' ').nth(1))
            .filter(|at| !at.contains('\\'))
            .map(PathBuf::from)
            .collect();
        let looked_at = |dir: &Path| {
            let mut cmd = Command::new(std::env::current_exe().unwrap());
            cmd.args(["--exact", NAME])
                .env(CHILD, dir)
                .stdout(std::process::Stdio::null());
            let cfg = Config {
                roots: crate::roots::Roots::default(),
                fast: None,
                ignore: Vec::new(),
                unlisted: Vec::new(),
                state: None,
                programs_in: None,
                vouched: Default::default(),
                mount: None,
                shown: None,
                recheck: None,
                predecessors: None,
            };
            let (mut child, session) = spawn(&mut cmd, cfg).unwrap();
            assert!(child.wait().unwrap().success());
            let report = session.finish();
            let opened = report.paths.contains_key(&dir.join("index"));
            let mut seen: Vec<PathBuf> = mounts
                .iter()
                .filter(|at| report.paths.contains_key(*at))
                .cloned()
                .collect();
            seen.sort();
            seen.dedup();
            (opened, seen)
        };
        let (opened, without) = looked_at(Path::new(""));
        assert!(!opened);
        assert_eq!(looked_at(&dir), (true, without));
    }

    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    #[test]
    fn mode_changes_name_the_file_even_through_a_descriptor() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let file = dir.join("mode");
        fs::write(&file, "original").unwrap();
        // Issue the calls directly. The libc wrappers can fall back to
        // one another, and fchmodat2 is absent on older kernels.
        for (nr, args) in [
            #[cfg(target_arch = "x86_64")]
            (libc::SYS_chmod, "name, 0o600"),
            (libc::SYS_fchmod, "fd, 0o600"),
            (libc::SYS_fchmodat, "directory, b'mode', 0o600"),
            (452, "directory, b'mode', 0o600, 0x1000"),
            (452, "fd, b'', 0o600, 0x1000"),
        ] {
            let script = format!(
                r#"
import ctypes, errno, os, sys
libc = ctypes.CDLL(None, use_errno=True)
name = os.fsencode(sys.argv[1])
directory = os.open(os.path.dirname(name), os.O_DIRECTORY)
fd = os.open(name, os.O_RDONLY)
if libc.syscall({nr}, {args}) != 0:
    assert {nr} == 452 and ctypes.get_errno() in (errno.ENOSYS, errno.EINVAL)
"#
            );
            let report = watched_python(&script, &[&file], &dir.join("cache"), None, None);
            assert_eq!(reported_calls(&report, &[nr]), 1, "{nr}: {args}");
            assert!(report.changed_modes());
            let why = report.incomplete.unwrap();
            assert!(why.contains(file.to_str().unwrap()), "{nr}: {args}: {why}");
        }
    }

    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    #[test]
    fn creating_a_name_does_not_always_cover_a_mode_change() {
        for action in [
            "os.mkdir(name)\nos.chmod(name, 0o700)",
            "open(name, 'w').close()\nos.chmod(name, 0o1644)",
            "os.link(old, name)\nos.chmod(name, 0o600)",
            "os.symlink(old, name)\nos.chmod(name, 0o600)",
            // An attempted creation can fail and leave the old bytes.
            r#"
try:
    os.open(old, os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_DIRECTORY)
except OSError:
    os.chmod(old, 0o600)
else:
    raise AssertionError("opened a regular file as a directory")
"#,
            // The descriptor still points at old's other link. The
            // synthetic name in /proc must never identify a new file.
            r#"
os.link(old, name)
fd = os.open(name, os.O_RDONLY)
os.unlink(name)
open(name + " (deleted)", 'w').close()
os.chmod(f"/proc/self/fd/{fd}", 0o600)
"#,
        ] {
            let temp = tempfile::tempdir().unwrap();
            let dir = temp.path().canonicalize().unwrap();
            let old = dir.join("old");
            fs::write(&old, "keep").unwrap();
            let script = format!("import os, sys\nold, name = sys.argv[1:]\n{action}");
            let report = watched_python(
                &script,
                &[&old, &dir.join("new")],
                &dir.join("cache"),
                None,
                None,
            );
            assert!(
                report
                    .incomplete
                    .as_deref()
                    .is_some_and(|why| why.contains("change the mode of")),
                "{action}: {:?}",
                report.incomplete
            );
        }
    }

    /// Whether a program waited is told by a pipe with a name: the kernel
    /// refuses to put one on the disk, and Jato does not ask it.
    #[test]
    fn nobody_waits_for_the_disk_to_have_a_file_of_the_target_directory() {
        let temp = tempfile::tempdir().unwrap();
        let temp = temp.path().canonicalize().unwrap();
        let script = r#"
import ctypes, os, sys
target, beside = sys.argv[1:]
libc = ctypes.CDLL(None, use_errno=True)
def ask(directory):
    said = []
    name = os.path.join(directory, "pipe")
    os.mkfifo(name)
    pipe = os.open(name, os.O_RDWR)
    with open(os.path.join(directory, "file"), "w") as file:
        file.write("kept")
        file.flush()
        for fd in (file.fileno(), pipe):
            for sync in (libc.fsync, libc.fdatasync):
                ctypes.set_errno(0)
                said.append((sync(fd), ctypes.get_errno()))
    return said
refused = [(0, 0)] * 2 + [(-1, 22)] * 2
assert ask(beside) == refused
assert ask(target) == [(0, 0)] * 4
ctypes.set_errno(0)
assert (libc.fsync(-1), ctypes.get_errno()) == (-1, 9)
"#;
        let [target, beside] = ["target", "beside"].map(|name| temp.join(name));
        for dir in [&target, &beside] {
            fs::create_dir(dir).unwrap();
        }
        let mut cmd = Command::new("python3");
        cmd.arg("-c").arg(script).args([&target, &beside]);
        let cfg = Config {
            roots: crate::roots::Roots {
                work: None,
                target: crate::roots::Root::target(&target),
            },
            fast: None,
            ignore: Vec::new(),
            unlisted: Vec::new(),
            state: None,
            programs_in: None,
            vouched: Default::default(),
            mount: None,
            shown: None,
            recheck: None,
            predecessors: None,
        };
        let (mut child, session) = spawn(&mut cmd, cfg).unwrap();
        assert!(child.wait().unwrap().success());
        let report = session.finish();
        assert_eq!(report.syncs_skipped, 4);
        assert!(report.incomplete.is_none(), "{:?}", report.incomplete);
        // What a program waited for says nothing of what it examined.
        assert_eq!(
            reported_calls(&report, &[libc::SYS_fsync, libc::SYS_fdatasync]),
            0
        );
    }

    /// Forty links are as many as the kernel follows. Where it starts the
    /// walk over, because a name on the way was replaced meanwhile, it
    /// goes on counting from where it was, and refuses a chain it would
    /// have followed: sometimes many times running. What is recorded of a
    /// name must not depend on that. Followed one link at a time the name
    /// leads to its file every time, and a refusal for too many links is
    /// never passed on. What else the kernel says of a name while a link
    /// on its way is replaced is the kernel's to say, and is told here
    /// only when something of Jato's is wrong.
    #[test]
    fn forty_links_are_not_too_many_where_the_kernel_starts_its_walk_over() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        fs::write(dir.join("file"), "x").unwrap();
        let link = |to: &str, at: PathBuf| std::os::unix::fs::symlink(to, at).unwrap();
        link("file", dir.join("hop1"));
        for hop in 2..=41 {
            link(&format!("hop{}", hop - 1), dir.join(format!("hop{hop}")));
        }
        let too_many = |e: &io::Error| e.raw_os_error() == Some(libc::ELOOP);
        let said = |answer: &io::Result<fs::Metadata>| match answer {
            Ok(meta) => format!("{:?}", meta.file_type()),
            Err(e) => format!("{e}"),
        };
        let done = AtomicBool::new(false);
        // Nothing in here may panic: the other thread would never be told
        // to stop.
        let (refused, wrong, mut odd) = std::thread::scope(|scope| {
            // The chain is as long at every moment: its first link is
            // replaced by one that says the same.
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    let replaced = std::os::unix::fs::symlink("file", dir.join("hop1.new"))
                        .and_then(|()| fs::rename(dir.join("hop1.new"), dir.join("hop1")));
                    if replaced.is_err() {
                        break;
                    }
                }
            });
            let mut refused = 0;
            let mut wrong: Vec<String> = Vec::new();
            let mut odd: Vec<String> = Vec::new();
            for round in 0..20_000 {
                // The kernel's own answer, to say how often it refused
                // and what else it said.
                let kernel = fs::metadata(dir.join("hop40"));
                match &kernel {
                    Ok(meta) if meta.is_file() => {}
                    Err(e) if too_many(e) => refused += 1,
                    other => odd.push(format!("forty links: {}", said(other))),
                }
                let stepped = walked(&dir.join("hop40"));
                if !stepped.as_ref().is_ok_and(|meta| meta.is_file()) {
                    wrong.push(format!("forty links, one at a time: {}", said(&stepped)));
                }
                let led = led_to(&dir.join("hop40"));
                if led.as_ref().is_err_and(too_many) {
                    wrong.push("forty links: the kernel's refusal was passed on".into());
                }
                // Twenty links leave room for as many again.
                let half = fs::metadata(dir.join("hop20"));
                if half.as_ref().is_err_and(too_many) {
                    wrong.push("twenty links were too many for the kernel".into());
                }
                // One link more is too many every time, and is walked
                // every time to say so.
                if round % 16 == 0 {
                    let more = walked(&dir.join("hop41"));
                    if !more.as_ref().is_err_and(too_many) {
                        wrong.push(format!("forty-one links, one at a time: {}", said(&more)));
                    }
                    let more = led_to(&dir.join("hop41"));
                    if !more.as_ref().is_err_and(too_many) {
                        odd.push(format!("forty-one links: {}", said(&more)));
                    }
                }
            }
            done.store(true, Ordering::Relaxed);
            (refused, wrong, odd)
        });
        odd.dedup();
        assert!(
            wrong.is_empty(),
            "{} wrong, the first {:?}; the kernel refused {refused} of 20000 walks of forty links, and said otherwise {:?}",
            wrong.len(),
            &wrong[..wrong.len().min(4)],
            &odd[..odd.len().min(8)],
        );
    }

    /// The walk Jato makes where the kernel refused one finds what the
    /// kernel finds wherever the kernel does not refuse.
    #[test]
    fn a_name_followed_one_link_at_a_time_leads_where_the_kernel_goes() {
        let temp = tempfile::tempdir().unwrap();
        let work = fs::canonicalize(temp.path()).unwrap();
        let deep = work.join("deep/a/b/c");
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("file"), "x").unwrap();
        let link = |to: &str, at: PathBuf| std::os::unix::fs::symlink(to, at).unwrap();
        link("deep/a/b", work.join("by-name"));
        link(work.join("deep/a").to_str().unwrap(), work.join("by-root"));
        link("round", work.join("round"));
        link("../../a/b/c/file", deep.join("up"));
        link("nowhere", work.join("dangling"));
        link("file", deep.join("hop1"));
        for hop in 2..=41 {
            link(&format!("hop{}", hop - 1), deep.join(format!("hop{hop}")));
        }
        let answer = |found: io::Result<fs::Metadata>| {
            found
                .map(|m| (m.ino(), m.is_dir()))
                .map_err(|e| e.raw_os_error())
        };
        for name in [
            "deep/a/b/c/file",
            "deep/a/b/c/file/",
            "deep/a/b/c/file/..",
            "deep/a/b/c/file/more",
            "deep/a/b/c/",
            "deep/a/b/c/.",
            "deep/a/b/c/..",
            "deep/a/b/c/up",
            "by-name/c/file",
            "by-name/c/../c/./up",
            "by-name/../by-name",
            "by-root/b/c/hop1",
            "by-root/b/c/hop20",
            "by-root/b/c/hop20/",
            "deep/a/b/c/hop41",
            "by-name/c/hop41",
            "round",
            "round/more",
            "dangling",
            "nothing/there",
            "nothing",
            "..",
            ".",
        ] {
            let path = work.join(name);
            assert_eq!(answer(walked(&path)), answer(fs::metadata(&path)), "{name}");
        }
        // Forty links, with nothing going on, are followed either way.
        let forty = answer(walked(&deep.join("hop40")));
        assert_eq!(forty, answer(fs::symlink_metadata(deep.join("file"))));
    }

    /// rustc asks for the real name of every library it is given, and the
    /// C library answers by asking about each name on the way from inside
    /// itself. The stand-in asks the same of the same names.
    #[test]
    fn the_way_to_a_file_is_asked_about_name_by_name_either_way() {
        if !available() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("cache");
        let Some(lib) = fast_library(&cache) else {
            return;
        };
        let work = fs::canonicalize(temp.path()).unwrap().join("work");
        let deep = work.join("deep/a/b/c");
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("file"), "x").unwrap();
        let link = |to: &str, at: PathBuf| std::os::unix::fs::symlink(to, at).unwrap();
        link("deep/a/b", work.join("by-name"));
        link(work.join("deep/a").to_str().unwrap(), work.join("by-root"));
        link("round", work.join("round"));
        link("file", deep.join("hop1"));
        for hop in 2..=41 {
            link(&format!("hop{}", hop - 1), deep.join(format!("hop{hop}")));
        }
        let script = r#"
import ctypes, os, sys
work = sys.argv[1]
libc = ctypes.CDLL(None, use_errno=True)
libc.realpath.restype = ctypes.c_void_p
libc.realpath.argtypes = [ctypes.c_char_p, ctypes.c_void_p]
libc.free.argtypes = [ctypes.c_void_p]
def real(name, own):
    room = None if own else ctypes.create_string_buffer(4096)
    ctypes.set_errno(0)
    got = libc.realpath(name.encode(), room)
    if not got:
        return ctypes.get_errno()
    text = ctypes.string_at(got).decode()
    if own:
        libc.free(got)
    return text
os.chdir(work)
ENOENT, ENOTDIR, ELOOP = 2, 20, 40
file = work + "/deep/a/b/c/file"
for own in (True, False):
    for again in range(30):
        assert real("deep/a/b/c/file", own) == file
    assert real("by-name/c/file", own) == file
    assert real("by-root/b/c/../c/./file", own) == file
    assert real(work + "/deep/../deep//a/", own) == work + "/deep/a"
    assert real("deep/a/b/c/hop40", own) == file
    assert real("deep/a/b/c/hop41", own) == ELOOP
    assert real("round", own) == ELOOP
    assert real("nothing/there", own) == ENOENT
    assert real("deep/a/b/c/file/", own) == ENOTDIR
    assert real("deep/a/b/c/file/..", own) == ENOTDIR
    assert real("deep/a/b/c/.", own) == work + "/deep/a/b/c"
    assert real("", own) == ENOENT
    assert real("/", own) == "/"
    assert real("..", own) == os.path.dirname(work)
# A name longer than any file can be opened by.
assert real("deep/" + "a/../" * 1200 + "a", True) == work + "/deep/a"
"#;
        let run = |fast: Option<PathBuf>| watched_python(script, &[&work], &cache, fast, None);
        let told = run(Some(lib));
        let reported = run(None);
        assert_eq!(
            recorded_below(&told, &work),
            recorded_below(&reported, &work)
        );
        assert!(
            told.paths
                .get(&work.join("deep/a/b"))
                .is_some_and(|a| a.link_only),
            "{:?}",
            told.paths.get(&work.join("deep/a/b"))
        );
        #[cfg(target_arch = "x86_64")]
        let asks = [libc::SYS_readlink, libc::SYS_readlinkat];
        #[cfg(not(target_arch = "x86_64"))]
        let asks = [libc::SYS_readlinkat];
        let (few, many) = (
            reported_calls(&told, &asks),
            reported_calls(&reported, &asks),
        );
        assert!(many > 1000 && few * 20 < many, "told={few} reported={many}");
    }

    /// Cargo reads a file by opening it and asking how long it is, and so
    /// does a compiler. The question names no file.
    #[test]
    fn a_question_about_an_open_file_is_not_reported() {
        if !available() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("cache");
        let Some(lib) = fast_library(&cache) else {
            return;
        };
        let work = fs::canonicalize(temp.path()).unwrap().join("work");
        fs::create_dir_all(&work).unwrap();
        fs::write(work.join("data"), "x").unwrap();
        fs::write(work.join("named"), "y").unwrap();
        let script = r#"
import ctypes, os, sys
work = sys.argv[1]
libc = ctypes.CDLL(None, use_errno=True)
room = ctypes.create_string_buffer(1024)
AT_EMPTY_PATH = 0x1000
data = os.open(work + "/data", os.O_RDONLY)
for again in range(300):
    assert libc.statx(data, b"", AT_EMPTY_PATH, 0x7ff, room) == 0
# With a name the same call asks about that file, whatever the flag.
there = os.open(work, os.O_RDONLY | os.O_DIRECTORY)
assert libc.statx(there, b"named", AT_EMPTY_PATH, 0x7ff, room) == 0
assert libc.statx(there, b"missing", AT_EMPTY_PATH, 0x7ff, room) == -1
"#;
        let run = |fast: Option<PathBuf>| watched_python(script, &[&work], &cache, fast, None);
        let told = run(Some(lib));
        let reported = run(None);
        assert_eq!(
            recorded_below(&told, &work),
            recorded_below(&reported, &work)
        );
        for report in [&told, &reported] {
            assert!(
                report
                    .paths
                    .get(&work.join("named"))
                    .is_some_and(|a| a.probed)
            );
            assert!(
                report
                    .paths
                    .get(&work.join("missing"))
                    .is_some_and(|a| a.kind == Kind::Absent)
            );
        }
        let asks = [libc::SYS_statx];
        let (few, many) = (
            reported_calls(&told, &asks),
            reported_calls(&reported, &asks),
        );
        assert!(many >= 300 && few < 50, "told={few} reported={many}");
    }

    /// Cargo opens the freshness record of a crate once for every crate
    /// that uses it. Jato has to see the first of those opens by a thread
    /// before it is made, and no more than a note of the rest.
    #[test]
    fn a_freshness_record_is_reported_until_its_reader_was_let_through() {
        if !available() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("cache");
        let Some(lib) = fast_library(&cache) else {
            return;
        };
        let work = fs::canonicalize(temp.path()).unwrap().join("work");
        let target = work.join("target");
        let records = target.join("debug/.fingerprint/x-0123456789abcdef");
        fs::create_dir_all(&records).unwrap();
        fs::write(records.join("dep-lib-x"), [1, 0, 0, 0, 0xff, 0, 0, 0, 0]).unwrap();
        let script = r#"
import os, sys, threading
records = sys.argv[1]
def read():
    for again in range(100):
        with open(records + "/dep-lib-x", "rb") as record:
            assert record.read(1) == b"\x01"
read()
# Another thread is another reader: its first open is reported too.
other = threading.Thread(target=read)
other.start()
other.join()
# A name that does not say everything is reported each time.
os.chdir(records)
for again in range(20):
    os.close(os.open("dep-lib-x", os.O_RDONLY))
# And a record that is not there is never taken for one that was let through.
for again in range(10):
    try:
        os.open(records + "/dep-lib-y", os.O_RDONLY)
        raise SystemExit("opened a record that is not there")
    except FileNotFoundError:
        pass
"#;
        let run = |fast: Option<PathBuf>, programs_in: Option<PathBuf>| {
            watched_python(script, &[&records], &cache, fast, programs_in)
        };
        // Where Jato decides nothing about such records every open of one is
        // noted. Where it may, all but those 2 + 20 + 10 are.
        let free = run(Some(lib.clone()), None);
        let decided = run(Some(lib), Some(target.clone()));
        let reported = run(None, Some(target));
        let opens = [libc::SYS_openat];
        let (free_opens, decided_opens) = (
            reported_calls(&free, &opens),
            reported_calls(&decided, &opens),
        );
        assert_eq!(
            decided_opens,
            free_opens + 32,
            "free={free_opens} decided={decided_opens}"
        );
        assert_eq!(decided.noted + 32, free.noted);
        assert!(reported_calls(&reported, &opens) >= decided_opens + 198);
        assert_eq!(
            recorded_below(&decided, &work),
            recorded_below(&reported, &work)
        );
        for report in [&free, &decided, &reported] {
            assert!(
                report
                    .paths
                    .get(&records.join("dep-lib-x"))
                    .is_some_and(|a| a.read)
            );
        }
    }
}
