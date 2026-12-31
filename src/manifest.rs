//! What a command's result depended on, and whether that still holds.
//!
//! A manifest lists every path the command examined with what was there:
//! a file's digest, a directory, the names in a directory, or nothing. It
//! also lists the environment variables, program lookups and directories the
//! result is tied to. A result is reused only when all of it holds again.
use crate::cas::{Store, UpdateScope};
use crate::observe::{Kind, ListedEntry, Stamp, kind_of, listing_digest};
use crate::roots::{Roots, Surroundings, WORK};
use crate::scan::Digest;
use crate::wire::{Reader, Writer};
use anyhow::{Context, Result, bail, ensure};
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// A readlink during path resolution still guards this directory
/// against replacement. It did not look up a library in its parent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Directory {
    pub mode: u16,
    link_only: bool,
    /// The listing contained only the build's own outputs. Restoring
    /// those files can supply the directory if it is missing.
    generated: bool,
}

impl Directory {
    fn new(mode: u16) -> Self {
        Self {
            mode,
            link_only: false,
            generated: false,
        }
    }
}

/// What asking about a regular file without opening or executing it
/// observed: length, permission bits, and hard-link count.
/// When every observation was `readlink`, none of those were observed,
/// represented by `State::Probed(None)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProbedFile {
    pub size: u64,
    pub mode: u16,
    pub links: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    Absent,
    /// A stable lookup error other than ENOENT.
    Failed(crate::observe::LookupError),
    /// A script probe, unlink or exclusive create observed a free name.
    /// An identical output would change the answer to that operation.
    RequiresAbsence,
    /// A script made this missing directory. A later compiler listed
    /// exactly its regular outputs. Keeping the applied run in place
    /// also requires the recorded mode and no additional names.
    SuppliedDirectory(u16),
    /// Directory permissions and, when listed, a digest of its entries.
    /// u16::MAX identifies an older record, readable only for eviction.
    Dir(Option<Digest>, Directory),
    /// Digest, permission bits and hard-link count. A count of zero
    /// denotes an old record read only for eviction.
    File(Digest, u16, u64),
    /// A regular file a program only asked about (stat, access, readlink,
    /// or O_PATH) without opening or executing it. `Some` checks kind,
    /// length, permissions, and hard-link count; `None` records a
    /// `readlink`-only check or Cargo's target discovery, which require
    /// only existence as a regular file and whether it is a symlink.
    Probed(Option<ProbedFile>),
    /// An executed file needs its original bytes, even under TARGET.
    /// It must also still be executable by this account.
    Program(Digest, u16, u64),
    /// A tool's update or a nested Cargo rewrite left the file's
    /// bytes intact. Require the raw bytes and write access again.
    Update(Digest, u16, u64),
    /// A build script examined a file before replacing it. A later build
    /// can keep the rest of the record if it makes Cargo run that script.
    Replaced,
    /// A script created this external directory. Only a verified Cargo
    /// run in the original target may leave that creation in place.
    CreatedDirectory(Digest),
}

impl State {
    /// Why a name that is taken now had to be free, for the build trace.
    fn free_name(&self) -> &'static str {
        match self {
            Self::RequiresAbsence => "a build script found the name free and went by that",
            Self::SuppliedDirectory(_) => "a build script made that directory itself",
            _ => "it was not there before",
        }
    }

    // The pin scan and full decode must agree on every condition,
    // including the legacy encodings used when evicting old entries.
    #[inline]
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        Ok(match r.byte()? {
            0 => State::Absent,
            14 => State::Failed(crate::observe::LookupError::decode(r.byte()?)?),
            1 => State::directory(None, u16::MAX),
            2 => State::directory(Some(r.digest()?), u16::MAX),
            16 => {
                let mode = u16::try_from(r.number()?)?;
                ensure!(mode <= 0o7777, "invalid directory permissions");
                State::output_listing(mode)
            }
            tag @ 11..=13 => {
                let mode = u16::try_from(r.number()?)?;
                ensure!(mode <= 0o7777, "invalid directory permissions");
                State::Dir(
                    (tag == 12).then(|| r.digest()).transpose()?,
                    Directory {
                        mode,
                        link_only: tag == 13,
                        generated: false,
                    },
                )
            }
            3 => State::File(r.digest()?, u16::MAX, 0),
            4 => State::Replaced,
            7 => State::RequiresAbsence,
            15 => State::CreatedDirectory(r.digest()?),
            17 => {
                let mode = u16::try_from(r.number()?)?;
                ensure!(mode <= 0o7777, "invalid directory permissions");
                State::SuppliedDirectory(mode)
            }
            18 => {
                let mode = u16::try_from(r.number()?)?;
                ensure!(mode <= 0o7777, "invalid input permissions");
                let links = r.number()?;
                ensure!(links > 0, "invalid link count");
                let size = r.number()?;
                State::Probed(Some(ProbedFile { size, mode, links }))
            }
            19 => State::Probed(None),
            tag @ (5 | 6 | 8 | 9 | 10) => {
                let mode = u16::try_from(r.number()?)?;
                ensure!(mode <= 0o7777, "invalid input permissions");
                let links = if tag >= 8 {
                    let n = r.number()?;
                    ensure!(n > 0, "invalid link count");
                    n
                } else {
                    0
                };
                if tag == 10 {
                    ensure!(links == 1, "invalid update links");
                    State::Update(r.digest()?, mode, links)
                } else if tag == 6 || tag == 9 {
                    State::Program(r.digest()?, mode, links)
                } else {
                    State::File(r.digest()?, mode, links)
                }
            }
            _ => bail!("unknown manifest state"),
        })
    }

    pub fn directory(names: Option<Digest>, mode: u16) -> Self {
        Self::Dir(names, Directory::new(mode))
    }

    pub fn output_listing(mode: u16) -> Self {
        Self::Dir(
            Some(listing_digest(Vec::new())),
            Directory {
                generated: true,
                ..Directory::new(mode)
            },
        )
    }

    pub fn is_output_listing(&self) -> bool {
        matches!(self, Self::Dir(Some(_), dir) if dir.generated)
    }

    /// The names a directory was seen to hold beside a command's own
    /// files, where those names are a condition of their own and not
    /// answered for by the files a build puts back.
    pub fn observed_listing(&self) -> Option<&Digest> {
        match self {
            Self::Dir(Some(names), dir) if !dir.generated => Some(names),
            _ => None,
        }
    }

    pub fn observed_directory(access: &crate::observe::Access) -> Self {
        Self::Dir(
            None,
            Directory {
                mode: access.mode,
                link_only: access.link_only,
                generated: false,
            },
        )
    }

    /// A script can list a directory, remove it with its contents and
    /// put the files back. The listing alone cannot guard the names that
    /// will also be outputs. Verify each of them after merging inputs.
    pub(crate) fn recreated_directory(
        rel: &Path,
        a: &crate::observe::Access,
        now: &fs::Metadata,
    ) -> Option<Self> {
        (a.kind == Kind::Dir
            && a.tried_removal
            && a.created
            && a.written
            && a.first < a.made
            && !a.removed
            && !a.appeared
            && !a.updated
            && !a.executed
            && !a.exclusive_create
            && a.link.is_none()
            && a.origin.is_none()
            && a.listing.as_ref().is_some_and(|v| !v.is_empty())
            && Manifest::is_build_script_out_path(rel)
            && now.is_dir()
            && crate::observe::file_mode(now) == a.mode)
            .then(|| Self::observed_directory(a))
    }

    /// Same single-script `OUT_DIR` directory recreation as
    /// [`State::recreated_directory`], except the recreated directory carries
    /// a different mode than before (for example when umask switched between
    /// `0022` and `0077`). Keep the rest of the build and mark that script to
    /// re-run (`State::Replaced`) instead of dropping the whole build.
    pub(crate) fn recreated_directory_mode_changed(
        rel: &Path,
        a: &crate::observe::Access,
        now: &fs::Metadata,
    ) -> bool {
        a.kind == Kind::Dir
            && a.tried_removal
            && a.created
            && a.written
            && a.first < a.made
            && !a.removed
            && !a.appeared
            && !a.updated
            && !a.executed
            && !a.exclusive_create
            && a.link.is_none()
            && a.origin.is_none()
            && a.listing.is_some()
            && Manifest::is_build_script_out_path(rel)
            && now.is_dir()
            && crate::observe::file_mode(now) != a.mode
    }

    pub fn directory_link(dir: &Path) -> Self {
        match fs::metadata(dir) {
            Ok(meta) if meta.is_dir() => Self::directory(None, crate::observe::file_mode(&meta)),
            _ => Self::Absent,
        }
    }

    pub fn absent(&self) -> bool {
        matches!(
            self,
            Self::Absent | Self::RequiresAbsence | Self::SuppliedDirectory(_)
        )
    }

    /// A script or an assembler can check a file before replacing it
    /// without reading the old bytes. Require a snapshot from this
    /// replacement or a verified digest for its settled stamp.
    pub fn before_replacement(
        store: &mut Store,
        report: &crate::observe::Report,
        root: u8,
        rel: &Path,
        access: &crate::observe::Access,
    ) -> Option<Self> {
        Self::replacement_result(store, report, root, rel, access).ok()
    }

    pub(crate) fn replacement_result(
        store: &mut Store,
        report: &crate::observe::Report,
        root: u8,
        rel: &Path,
        access: &crate::observe::Access,
    ) -> Result<Self, &'static str> {
        if access.link.is_some() {
            return Err("links");
        }
        if access.kind == Kind::Absent {
            return Ok(
                if access.exclusive_create
                    || access.tried_removal
                    || (root == crate::roots::TARGET
                        && Manifest::is_build_script_out_path(rel)
                        // A nested Cargo can find what it wrote last
                        // time even when its target is under OUT_DIR.
                        && !access.nested_cargo
                        && (access.probed_before_creation() || access.removed))
                {
                    Self::RequiresAbsence
                } else {
                    Self::Absent
                },
            );
        }
        let probed = access.probed
            && access.created
            && access.first < access.made
            && !access.exclusive_create
            && !access.appeared
            && access.origin.is_none();
        if (access.tried_removal || probed)
            && access.links == 1
            && !access.read
            && !access.updated
            && !access.executed
            && access.kind == Kind::File
            && root == crate::roots::TARGET
            && Manifest::is_build_script_out_path(rel)
        {
            let digest = if let Some(snapshot) = access.probe_snapshot() {
                snapshot.ok_or("no_predecessor")?
            } else {
                let stamp = access.stamp.ok_or("no_predecessor")?;
                report
                    .predecessors
                    .get(&stamp)
                    .copied()
                    .or_else(|| store.recall(&stamp))
                    .ok_or("no_predecessor")?
            };
            return Ok(Self::File(digest, access.mode, access.links));
        }
        if access.kind == Kind::File && access.links > 1 {
            Err("links")
        } else {
            Err("ownership_or_order")
        }
    }

    pub fn is_file(&self) -> bool {
        matches!(
            self,
            Self::File(..) | Self::Probed(..) | Self::Program(..) | Self::Update(..)
        )
    }

    /// An index opened read-write can remain unchanged on a tool cache
    /// hit. Keep the digest and permission check as inputs of the script.
    pub(crate) fn unchanged_update(
        scope: UpdateScope,
        report: &crate::observe::Report,
        access: &crate::observe::Access,
        root: u8,
        path: &Path,
        now: &io::Result<fs::Metadata>,
        store: &Store,
    ) -> Result<Self, &'static str> {
        let meta = now.as_ref().map_err(|_| "stat")?;
        if !access.updated
            || !access.read
            || access.created
            || access.removed
            || access.appeared
            || access.tried_removal
            || access.exclusive_create
            || access.executed
            || access.own_wrote
            || access.kind != Kind::File
        {
            return Err("ownership_or_order");
        }
        if access.link.is_some() || access.links != 1 {
            return Err("links");
        }
        let stamp = access.stamp.ok_or("no_stamp")?;
        let &before = report.predecessors.get(&stamp).ok_or("no_predecessor")?;
        // A script can empty its list in OUT_DIR and write the same
        // bytes again. Check the same inode and size, and read it under
        // its final stamp even when the times have moved.
        let after = Stamp::of(meta);
        if !meta.is_file()
            || (after != stamp
                && (root != crate::roots::TARGET
                    || (after.dev, after.ino, after.size) != (stamp.dev, stamp.ino, stamp.size)))
        {
            return Err("stamp");
        }
        if crate::observe::file_mode(meta) != access.mode {
            return Err("mode");
        }
        if meta.nlink() != 1 {
            return Err("links");
        }
        if !updatable(path) {
            return Err("access");
        }
        report.update_budget.as_ref().ok_or("no_budget")?.verify(
            scope,
            store.stamps(),
            path,
            after,
            before,
        )?;
        if !fs::symlink_metadata(path).is_ok_and(|m| Stamp::of(&m) == after) {
            return Err("restat");
        }
        Ok(Self::Update(before, access.mode, access.links))
    }

    /// An unreadable program can still run. Without its bytes we cannot
    /// certify what it did. A denied exec can also be a successful probe
    /// for the caller, so decline the record unless execution is allowed.
    pub fn observed_file(
        store: &mut Store,
        path: &Path,
        stamp: Stamp,
        roots: &Roots,
        root: u8,
        access: &crate::observe::Access,
    ) -> io::Result<Self> {
        if access.cargo_target_probe(root, path) {
            Ok(Self::Probed(None))
        } else if access.executed {
            if !executable(path) {
                return Err(io::Error::other("cannot verify execution permission"));
            }
            store
                .digest_known(path, stamp)
                .map(|d| Self::Program(d, access.mode, access.links))
        } else if root == crate::roots::TARGET {
            store
                .digest_placed(path, stamp, roots)
                .map(|d| Self::File(d, access.mode, access.links))
        } else {
            store
                .digest_seen(path, stamp)
                .map(|d| Self::File(d, access.mode, access.links))
        }
    }

    /// A directory traversal and a listing can describe the same input.
    /// Preserve the listing; conflicting observations cannot be replayed.
    pub fn merge(&mut self, next: &Self) -> bool {
        match (&mut *self, next) {
            // The parent may need initial absence even where a child
            // would accept its own, byte-identical output.
            (Self::Absent, Self::RequiresAbsence) | (Self::RequiresAbsence, Self::Absent) => {
                *self = Self::RequiresAbsence;
                true
            }
            (Self::Dir(left, x), Self::Dir(right, y))
                if !x.generated
                    && !y.generated
                    && x.mode == y.mode
                    && (left.is_none() || right.is_none()) =>
            {
                x.link_only &= y.link_only;
                *left = left.or(*right);
                true
            }
            // A `readlink`-only probe on a regular file observed neither
            // bytes nor length/mode/links; any stronger regular-file
            // observation supersedes it.
            (Self::Probed(None), Self::Probed(None)) => true,
            (
                Self::Probed(None),
                Self::Probed(Some(_)) | Self::File(..) | Self::Program(..) | Self::Update(..),
            ) => {
                *self = next.clone();
                true
            }
            (
                Self::Probed(Some(_)) | Self::File(..) | Self::Program(..) | Self::Update(..),
                Self::Probed(None),
            ) => true,
            // A read alone never cancels another part's requirement
            // to execute the file or to open it for writing.
            (Self::File(a, x, l), Self::Program(b, y, r) | Self::Update(b, y, r))
                if a == b && x == y && l == r =>
            {
                *self = next.clone();
                true
            }
            (Self::Program(a, x, l) | Self::Update(a, x, l), Self::File(b, y, r))
                if a == b && x == y && l == r =>
            {
                true
            }
            (left, right) => left == right,
        }
    }

    /// How many names a file has that is only read, run or asked about.
    fn names(&self) -> Option<u64> {
        match self {
            Self::File(_, _, links) | Self::Program(_, _, links) => Some(*links),
            Self::Probed(Some(file)) => Some(file.links),
            _ => None,
        }
    }

    /// How many names a file outside the workspace and the target directory
    /// has is no input of a build: a profiler gives every program it has
    /// seen a second name in a store of its own, and so do the stores of
    /// package managers. Two parts of one build can see that change between
    /// them. The count `earlier` saw stands for both. A file that is opened
    /// to be changed is another matter: it changes under all of its names.
    pub fn take_names_of(&mut self, earlier: &Self, root: u8, path: &Path, roots: &Roots) {
        let (Some(now), Some(before)) = (self.names(), earlier.names()) else {
            return;
        };
        if now == before || !roots.outside(root, path) {
            return;
        }
        match self {
            Self::File(_, _, links) | Self::Program(_, _, links) => *links = before,
            Self::Probed(Some(file)) => file.links = before,
            _ => (),
        }
    }

    /// Upgrade a `stat`/`access`-probed regular file when another observation
    /// of the same path read, executed, or updated it with matching permission
    /// bits and hard-link count. Returns the probed length, which the caller
    /// must verify matches the file's actual length for that digest.
    pub fn merge_probed_file(&mut self, next: &Self) -> Option<u64> {
        match (&*self, next) {
            (
                Self::Probed(Some(probed)),
                Self::File(_, mode, links)
                | Self::Program(_, mode, links)
                | Self::Update(_, mode, links),
            ) if probed.mode == *mode && probed.links == *links => {
                let size = probed.size;
                *self = next.clone();
                Some(size)
            }
            (
                Self::File(_, mode, links)
                | Self::Program(_, mode, links)
                | Self::Update(_, mode, links),
                Self::Probed(Some(probed)),
            ) if probed.mode == *mode && probed.links == *links => Some(probed.size),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Input {
    pub root: u8,
    pub path: PathBuf,
    /// Where the path led, if it was itself a symbolic link.
    pub link: Option<Vec<u8>>,
    pub state: State,
}

impl Input {
    /// What a lookup would compare with the digest recorded here, for the
    /// file at `path` in the state `stamp`.
    pub(crate) fn contents(
        &self,
        path: &Path,
        stamp: Stamp,
        roots: &Roots,
        store: &mut Store,
    ) -> std::io::Result<Digest> {
        match DigestUse::for_input(self) {
            DigestUse::Program => store.digest_known(path, stamp),
            DigestUse::Placed => store.digest_placed(path, stamp, roots),
            DigestUse::Raw => store.digest_seen(path, stamp),
        }
    }
}

/// Output and removal paths still use Reader::path, which rejects
/// ORIGINAL. A second witness cannot be resolved from the caller's cwd.
fn input_path<'a>(r: &mut Reader<'a>) -> Result<(u8, &'a Path)> {
    let root = r.byte()?;
    ensure!(root <= crate::roots::ORIGINAL, "unknown root");
    let path = Path::new(OsStr::from_bytes(r.bytes()?));
    ensure!(
        root != crate::roots::ORIGINAL || path.is_absolute(),
        "relative original path"
    );
    Ok((root, path))
}

impl Input {
    /// Putting generated files back also creates their parents. That
    /// cannot discharge a condition on the parent before a script ran.
    pub fn script_condition(&self) -> bool {
        matches!(
            self.state,
            State::RequiresAbsence | State::SuppliedDirectory(_) | State::CreatedDirectory(_)
        ) || (matches!(self.state, State::Dir(..))
            && self.root == crate::roots::TARGET
            && Manifest::is_build_script_out_path(&self.path))
    }

    /// Canonicalization of a named tool directory also probes each
    /// component along the way. Keep the absolute input in either case.
    pub fn reached_by_name(&self, around: &Surroundings) -> bool {
        around.named(&self.path)
            || (self.link.is_none()
                && matches!(
                    self.state,
                    State::Dir(
                        None,
                        Directory {
                            link_only: true,
                            ..
                        }
                    )
                )
                && around.leads_to_named(&self.path))
    }

    /// Keep the absolute observation and also check its workspace-relative
    /// spelling. A trailing `..` names a directory, even when the absolute
    /// spelling we walked through to get there ends in a symbolic link.
    pub fn workspace_twin(&self, work: &Path, around: &Surroundings) -> Self {
        let (up, rest) = around.above(&self.path);
        let path = Surroundings::from_inside(up, rest);
        let directory_parent = rest.as_os_str().is_empty()
            && self.link.is_some()
            && matches!(self.state, State::Dir(..))
            && fs::canonicalize(work.join(&path))
                .ok()
                .is_some_and(|actual| {
                    fs::canonicalize(&self.path).is_ok_and(|expected| actual == expected)
                });
        Self {
            root: WORK,
            path,
            link: if directory_parent {
                None
            } else {
                self.link.clone()
            },
            state: self.state.clone(),
        }
    }
}

/// A root and a path beneath it.
pub type Place = (u8, PathBuf);

/// The variable that lists the directories the loader looks through for
/// a program's libraries before any others.
pub const LIBRARY_PATH: &[u8] = b"LD_LIBRARY_PATH";

/// Not a variable anybody sets: the name under which a result says where
/// its compiler was shown its target directory, instead of being told
/// where the directory is. Such a result is for a compilation that is
/// shown the directory at the same place, wherever the directory is.
pub const MOUNT_AT: &[u8] = b"JATO_MOUNT_AT";

pub(crate) const TARGET_DIR: &[u8] = b"CARGO_TARGET_DIR";

pub(crate) const PRIMARY_PACKAGE: &[u8] = b"CARGO_PRIMARY_PACKAGE";

/// Among a result's variables: its compiler came out the same whether Cargo
/// set `CARGO_PRIMARY_PACKAGE=1` or left it unset, in both its outputs and its
/// diagnostics. An earlier Jato is given no such variable and misses the
/// result.
pub const PRIMARY_ALIKE: &[u8] = b"JATO_PRIMARY_ALIKE";

/// Stands there where nobody can have asked: see [`Manifest::unasked`]. A
/// Jato up to 0.22.338 looks for `either` and doesn't use such a result.
const UNASKED: &[u8] = b"unasked";
/// The same entry in the record of a whole build.
const UNASKED_PARTS: &[u8] = b"unasked in parts";

/// Whether a `CARGO_PRIMARY_PACKAGE` value is one Cargo itself sets (`"1"` or
/// unset). Any custom value is matched literally.
pub(crate) fn standard_primary(value: Option<&[u8]>) -> bool {
    matches!(value, None | Some(b"1"))
}

/// Among a result's variables: its compiler came out the same as one
/// that was told where its target directory is, in another checkout,
/// where `CARGO_TARGET_DIR` was set for one of the two and not for the
/// other. Neither went by whether the variable is set, and the result is
/// one for every build whose variable says no more than which directory
/// Cargo uses. An earlier Jato is given no such variable and misses the
/// result.
pub const SAID_ALIKE: &[u8] = b"JATO_TARGET_SAID";

/// How a build said where its target directory is, for a line that says
/// why a result was not used: never the value, which is long and tells
/// nobody more.
fn said_how(said: Option<&[u8]>, be: &str, name: &str) -> String {
    match said {
        None => format!("{be} not set"),
        Some(said) if crate::roots::is_root(said, crate::roots::TARGET) => {
            format!("{name} the target directory in full")
        }
        Some(said) if said.first() == Some(&b'/') || said.contains(&0) => {
            format!("{name} another directory")
        }
        Some(_) => format!("{name} a directory from where Cargo was started"),
    }
}
/// The same for its workspace, of a compiler that was shown that at a
/// place of Jato's own too and was started there.
pub const WORK_AT: &[u8] = b"JATO_WORK_AT";
/// Suffix appended to `WORK_AT` for a temporary first-run record kept only
/// until the immediate second run decides whether the compiler goes by where
/// its workspace is.
pub const FIRST_SUFFIX: &[u8] = b"#first";

/// A name the command looked for in the directories above its workspace,
/// one after another: the way Cargo looks for its settings and for a
/// repository, and rustup for the toolchain to use. From another workspace
/// the same search passes through other directories. What it finds has to
/// be the same files.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Walk {
    /// The name, as a path from each of those directories.
    pub name: PathBuf,
    /// The last directory it was looked for in.
    pub top: PathBuf,
    /// Where something of that name was, nearest first, leaving out what
    /// the environment names in full and is reached by that name.
    pub found: Vec<PathBuf>,
}

/// Kinds of command by the targets they ask Cargo for, for
/// `Manifest::tellers`: the libraries and programs of the packages they
/// select, as `check`, `build` and Clippy do, or what Cargo tests of them.
pub(crate) const CHOSEN_BUILT: u8 = 1;
pub(crate) const CHOSEN_TESTED: u8 = 2;

/// What the compiler of a part that saw the package selection was told
/// and asked for. All of it is as it was when the compiler ran, whichever
/// builds have kept its files since.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Told {
    /// The part's position.
    pub part: u32,
    /// The compiler was told that its package is primary.
    pub primary: bool,
    /// Its package is kept outside the workspace the build was made in:
    /// one Cargo fetched, or one a manifest names by a way out. Such a
    /// package is no member, and no command makes it primary without
    /// naming it.
    pub outside: bool,
    /// It was asked for a description of the crate and no code, as
    /// `cargo check` asks and `cargo build` and `cargo test` never do.
    pub described: bool,
    /// A mark of the package the compiler ran for, from where its
    /// manifest is kept, or nought where nothing said.
    pub package: u64,
}

/// One compiler command of a whole build, as the build's record keeps it:
/// which of the build's inputs it examined and which of its outputs it
/// wrote, by their positions in those lists. Only commands Cargo started
/// itself are kept so. Cargo knows what each of them writes, and runs one
/// again when that is gone.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Part {
    /// Cargo can promote a dependency to a primary package or demote
    /// it without changing its fingerprint or compiler arguments.
    pub selection: bool,
    pub inputs: Vec<u32>,
    /// Outputs the compiler depended on. When a directory was supplied
    /// only while its creator ran, a surviving output names that creator.
    pub reads: Vec<u32>,
    pub outputs: Vec<u32>,
}

/// Only the fixed check name belongs in continuation telemetry. The
/// ordinary explanation can contain paths and environment variables.
#[derive(Debug)]
pub(crate) struct CheckFailure<T> {
    pub check: &'static str,
    pub why: T,
}

impl<T> CheckFailure<T> {
    fn new(check: &'static str, why: T) -> Self {
        Self { check, why }
    }
}

/// An input that is not as it was recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Difference {
    /// Its position among the inputs.
    pub input: u32,
    /// Digest in the input's own namespace. The last comparison need
    /// not retain the full table of examined paths to carry this forward.
    pub(crate) contents: Option<Digest>,
    /// It is still a directory, with other entries.
    pub entries: bool,
    // Cargo must still replan a comment-only edit. It need not rerun
    // every script for a change that leaves the parsed manifest intact.
    same_manifest: bool,
}

impl Difference {
    fn new(input: u32, change: Changed) -> Self {
        Self {
            input,
            contents: match change {
                Changed::Contents(digest) => Some(digest),
                _ => None,
            },
            entries: change == Changed::Entries,
            same_manifest: false,
        }
    }
}

/// Only Contents and Entries allow a build to continue as an edit.
/// Keep the other reasons separate for tracing compiler misses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Changed {
    Contents(Digest),
    Entries,
    Size,
    Links,
    Permissions,
    LinkTarget,
    Added,
    Removed,
    Otherwise,
}

/// The path in the usual explanation can contain arbitrary text. A trace
/// collector can retain this line using only a fixed vocabulary instead.
#[derive(Clone, Copy, Debug)]
pub(crate) struct InputMismatch {
    root: u8,
    kind: &'static str,
    change: Changed,
    position: usize,
}

fn rlib_in_target<'a>(input: &'a Input, roots: &Roots) -> Option<&'a Path> {
    if input.link.is_some() {
        return None;
    }
    let rel = if input.root == crate::roots::TARGET {
        input.path.as_path()
    } else if input.root == crate::roots::ORIGINAL {
        roots
            .path(crate::roots::TARGET)
            .and_then(|target| input.path.strip_prefix(target).ok())?
    } else {
        return None;
    };
    (rel.extension() == Some(OsStr::new("rlib"))).then_some(rel)
}

impl InputMismatch {
    pub(crate) fn permission_file(&self, manifest: &Manifest) -> bool {
        self.change == Changed::Permissions
            && self.input(manifest).is_some_and(|file| {
                file.link.is_none()
                    && matches!(file.root, WORK | crate::roots::ORIGINAL)
                    && matches!(file.state, State::File(_, _, 1))
            })
    }

    /// A human-facing path comes from the verified input, never from the
    /// free-form error message (which can include values and private paths).
    pub(crate) fn brief(&self, manifest: &Manifest, here: &Here<'_>) -> Option<String> {
        let roots = here.roots;
        let input = self.input(manifest)?;
        let path = roots.join(input.root, &input.path)?;
        let changed = match self.change {
            Changed::Added => "appeared",
            Changed::Removed => "removed",
            Changed::Permissions => "permissions changed",
            Changed::LinkTarget => "link target changed",
            Changed::Links => "link count changed",
            Changed::Entries => "directory entries changed",
            _ => "changed",
        };
        let external = || {
            let mut reason = format!("external input {changed}");
            if self.change == Changed::Entries {
                reason.push_str(&format!(" ({})", here.directory_label(&path)));
            }
            reason
        };
        if let Some(target) = roots.path(crate::roots::TARGET)
            && let Ok(rel) = path.strip_prefix(target)
            && let Some(name) = rel.file_name()
        {
            return Some(format!("build input {} {changed}", name.to_string_lossy()));
        }
        if let Some(work) = roots.path(WORK)
            && let Ok(rel) = path.strip_prefix(work)
        {
            // An include beside src/ often has a parent component.
            // Never print a lexical guess through a symlink.
            let resolved;
            let rel = if crate::mount::has_parent(rel) {
                resolved = fs::canonicalize(&path)
                    .ok()
                    .filter(|actual| *actual == crate::roots::lexical(&path));
                let Some(rel) = resolved.as_deref().and_then(|p| p.strip_prefix(work).ok()) else {
                    return Some(external());
                };
                rel
            } else {
                rel
            };
            let name = if rel.as_os_str().is_empty() {
                Path::new(".")
            } else {
                rel
            };
            return Some(format!("{} {changed}", name.display()));
        }
        Some(external())
    }

    pub(crate) fn missing_target_rlib<'a>(
        &self,
        manifest: &'a Manifest,
        roots: &Roots,
    ) -> Option<&'a Path> {
        if self.change != Changed::Removed {
            return None;
        }
        let input = manifest.inputs.get(self.position)?;
        rlib_in_target(input, roots)
    }
}

pub(crate) fn path_kind(path: &Path) -> &'static str {
    match path.extension().and_then(OsStr::to_str) {
        Some("rmeta") => "rmeta",
        Some("rlib") => "rlib",
        Some("rs") => "rs",
        Some("so") => "so",
        Some("a") => "a",
        Some("o") => "o",
        Some("d") => "d",
        Some("dwo") => "dwo",
        Some("h") => "h",
        Some("c") => "c",
        Some("toml") => "toml",
        _ => "other",
    }
}

pub(crate) fn root_name(root: u8) -> &'static str {
    match root {
        crate::roots::WORK => "workspace",
        crate::roots::TARGET => "target",
        _ => "absolute",
    }
}

/// Several files can take turns ruling out older builds. Keep only a
/// few in each lookup to bound the work after a large branch switch.
#[derive(Default)]
pub(crate) struct InputEdits(Vec<InputEdit>);

impl InputEdits {
    pub(crate) fn learn(
        &mut self,
        store: &Store,
        key: &Digest,
        manifest: &Manifest,
        change: InputMismatch,
        scope: crate::command::Scope,
    ) {
        // A Cargo build can supply its own target inputs. Only the
        // compiler's direct lookup uses a dependency to rule out a hit.
        if change.root != WORK && scope != crate::command::Scope::Unit {
            return;
        }
        // Even when full, record this requirement for later lookups.
        if let Some(edit) = change.remember_edit(store, key, manifest)
            && self.0.len() < 4
            && !self.0.iter().any(|e| e.path == edit.path)
        {
            self.0.push(edit);
        }
    }

    pub(crate) fn rules_out(&self, store: &Store, key: &Digest) -> bool {
        self.0.iter().any(|edit| edit.rules_out(store, key))
    }
}

/// One file that failed a full check in this lookup. The stamp table
/// only remembers constraints from earlier manifests, never a verdict.
struct InputEdit {
    path: Digest,
    current: Digest,
}

impl InputEdit {
    fn rules_out(&self, store: &Store, key: &Digest) -> bool {
        let stamp = crate::stamps::build_input_key(key, &self.path);
        store
            .stamps()
            .get(&stamp)
            .is_some_and(|d| d != self.current)
    }
}

impl InputMismatch {
    pub(crate) fn workspace_contents(&self) -> Option<Digest> {
        match (self.root, self.change) {
            (WORK, Changed::Contents(digest)) => Some(digest),
            _ => None,
        }
    }

    /// Which of the manifest's inputs it is. The line with the fixed
    /// vocabulary does not say, and a person has to be told.
    pub(crate) fn input<'a>(&self, manifest: &'a Manifest) -> Option<&'a Input> {
        manifest.inputs.get(self.position)
    }

    fn remember_edit(self, store: &Store, key: &Digest, manifest: &Manifest) -> Option<InputEdit> {
        let Changed::Contents(current) = self.change else {
            return None;
        };
        let Input {
            root,
            path,
            link: None,
            state: State::File(recorded, ..),
        } = manifest.inputs.get(self.position)?
        else {
            return None;
        };
        let name = path.as_os_str().as_bytes();
        // A placed dependency can have the same relative name as a
        // workspace file. Its digest may also be session independent.
        let path = match *root {
            WORK => *blake3::hash(name).as_bytes(),
            crate::roots::TARGET if matches!(path_kind(path), "rlib" | "rmeta") => {
                blake3::derive_key("jato compiler dependency edit hint v1", name)
            }
            _ => return None,
        };
        store
            .stamps()
            .put(&crate::stamps::build_input_key(key, &path), *recorded);
        Some(InputEdit { path, current })
    }

    pub(crate) fn script_probe(self, manifest: &Manifest) -> bool {
        // What a script looked at and replaced can be as its run left it.
        if (manifest.inputs.get(self.position)).is_some_and(|i| i.state == State::Replaced) {
            return true;
        }
        if self.root == crate::roots::ABSOLUTE {
            return manifest
                .inputs
                .get(self.position)
                .is_some_and(|i| matches!(i.state, State::CreatedDirectory(_)));
        }
        self.root == crate::roots::TARGET
            && manifest.inputs.get(self.position).is_some_and(|i| {
                (matches!(
                    i.state,
                    State::RequiresAbsence | State::SuppliedDirectory(_) | State::File(_, _, 1)
                ) && Manifest::is_build_script_out_path(&i.path))
                    || (i.state == State::RequiresAbsence
                        && crate::target_lock::profile(&i.path).is_none())
            })
    }

    pub(crate) fn position(&self) -> usize {
        self.position
    }

    fn new(input: &Input, change: Changed, position: usize) -> Self {
        let kind = if matches!(input.state, State::Dir(..)) {
            "directory"
        } else {
            path_kind(&input.path)
        };
        Self {
            root: input.root,
            kind,
            change,
            position,
        }
    }
}

impl std::fmt::Display for InputMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let root = root_name(self.root);
        let change = match self.change {
            Changed::Contents(_) => "contents",
            Changed::Entries => "entries",
            Changed::Size => "size",
            Changed::Links => "hard_links",
            Changed::Permissions => "permissions",
            Changed::LinkTarget => "symlink",
            Changed::Added => "added",
            Changed::Removed => "removed",
            Changed::Otherwise => "other",
        };
        write!(
            f,
            "input mismatch root={root} kind={} change={change}",
            self.kind
        )
    }
}

type HoldResult<T = ()> = Result<T, (String, Option<InputMismatch>)>;

/// A program the build ran from its target directory, a build script,
/// with what it and everything it started examined of the build's own
/// inputs and wrote of its outputs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Script {
    /// The program's file, by its position among the outputs.
    pub program: u32,
    pub inputs: Vec<u32>,
    pub outputs: Vec<u32>,
    /// The files of the build that it or what it started ran as
    /// programs, by their positions among the outputs: a program its own
    /// Cargo built, a build script of that Cargo's.
    pub started: Vec<u32>,
}

/// Why an otherwise retained compiler product needs to be made again.
#[derive(Clone, Copy)]
pub(crate) enum CompilerChange {
    Missing,
    Replaced,
    /// Missing from a different command whose unused units are
    /// already being left out of the next record.
    MissingBorrowed,
}

/// What a build that starts from another has to do about the inputs that
/// differ.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stale {
    /// Which of the earlier build's parts have to be made again.
    pub again: Vec<bool>,
    /// Which of its build scripts have to run again: those that examined
    /// something that differs. Cargo runs a build script whose program
    /// has been made again, so the compiler that made it is among the
    /// parts above.
    pub scripts: Vec<bool>,
    /// Which of those run again for nothing but compilations of a Cargo
    /// of their own that are to be made again, in the target the build
    /// was made in: nothing their own programs examined differs. By
    /// their positions among the scripts, in order. Such a script's Cargo
    /// keeps what it holds there of everything else.
    pub light: Vec<u32>,
    /// The inputs among those that differ which are Cargo's own to make
    /// something of: manifests, lock files and the directories it finds
    /// packages and targets in. Cargo reads them again whenever it runs
    /// and decides again what to build.
    pub replanned: Vec<u32>,
    pub causes: RebuildCauses,
}

/// Why the chosen starting build leaves compilations for Cargo. Charge
/// each compilation once, to the first rule that excluded it. The counts
/// describe selection, not the number of times Cargo will call rustc.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RebuildCauses {
    selection: usize,
    /// Compilers that saw the package selection and are kept, because
    /// this command is known to select as the one that ran them did.
    pub(crate) told: usize,
    inputs: usize,
    programs: usize,
    missing: usize,
    replaced: usize,
    pinned: usize,
    scripts: usize,
    widest: Option<(u32, usize)>,
    /// Record the first script input at the decision. A later scan of
    /// the output graph could select an unrelated compiler difference.
    pub(crate) first_script_input: Option<u32>,
}

impl RebuildCauses {
    pub fn explain(&self, manifest: &Manifest, count: usize) -> Option<String> {
        if count == 0 || (count == 1 && self.inputs == 1 && self.scripts == 0) {
            return None;
        }
        let consumers = count
            - self.inputs
            - self.programs
            - self.pinned
            - self.missing
            - self.replaced
            - self.selection;
        let mut line = format!(
            "compilations left out inputs={} script_programs={} location={} consumers={consumers} scripts_with_changed_inputs={}",
            self.inputs, self.programs, self.pinned, self.scripts,
        );
        if self.selection != 0 {
            line.push_str(&format!(" package_selection={}", self.selection));
        }
        if self.told != 0 {
            line.push_str(&format!(" package_selection_kept={}", self.told));
        }
        if self.missing != 0 {
            line.push_str(&format!(" missing_producers={}", self.missing));
        }
        if self.replaced != 0 {
            line.push_str(&format!(" replaced_producers={}", self.replaced));
        }
        if let Some((at, breadth)) = self.widest {
            let input = &manifest.inputs[at as usize];
            let label = InputMismatch::new(input, Changed::Otherwise, at as usize);
            line.push_str(&format!(
                " widest_readers={breadth} widest_root={} widest_kind={}",
                root_name(label.root),
                label.kind
            ));
        }
        Some(line)
    }
}

/// This entry predates the required root checks. Keep it available
/// to older readers and to ordinary capacity eviction.
#[derive(Debug)]
pub(crate) struct OldRootLookups;

impl std::fmt::Display for OldRootLookups {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("its record predates required location checks")
    }
}

// Old mounted compilers could read the cache mount's parent via `..` or via
// a relative symlink below TARGET (including chained links where only the
// first hop is recorded), then record that path under TARGET. A whole-build
// hit never sees the compiler argv. Separate only those results without
// changing ordinary, absolute-link, configured-root, or parent-only keys.
fn target_parent(root: u8, path: &Path) -> bool {
    root == crate::roots::TARGET
        && memchr::memmem::find(path.as_os_str().as_bytes(), b"..").is_some()
        && path
            .components()
            .any(|c| c == std::path::Component::ParentDir)
}

fn target_relative_link(root: u8, path: &Path, link: Option<&[u8]>) -> bool {
    root == crate::roots::TARGET
        && !path.as_os_str().is_empty()
        && link.is_some_and(|target| target.first().is_some_and(|&b| b != b'/' && b != 0))
}

#[derive(Clone, Copy)]
struct ResultKeyDomain {
    parent: bool,
    relative_link: bool,
}

fn result_hasher(domain: ResultKeyDomain) -> blake3::Hasher {
    blake3::Hasher::new_derive_key(match (domain.parent, domain.relative_link) {
        (false, false) => "jato command result v1",
        (true, false) => "jato command result with literal target parents v1",
        (false, true) => "jato command result with literal target links v1",
        (true, true) => "jato command result with literal target parents and links v1",
    })
}

fn check_root_epoch(tagged: bool, has_root: bool) -> Result<()> {
    ensure!(tagged || !has_root, OldRootLookups);
    ensure!(!tagged || has_root, "unexpected root lookup tag");
    Ok(())
}

/// See [`Manifest::unasked`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unasked {
    /// The result is one compiler's, which was told this about its package:
    /// that it is primary, or nothing.
    Told(Option<Vec<u8>>),
    /// The record is of a whole build with such a compiler's result in it.
    InParts,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Manifest {
    pub inputs: Vec<Input>,
    /// The exact target in which a part supplied an original file or
    /// probed an unlisted directory. The latter still needs a producer
    /// in this record before the directory can be restored from nothing.
    pub origin_targets: HashMap<PathBuf, PathBuf>,
    pub walks: Vec<Walk>,
    /// Environment variables the result depends on, with roots marked.
    pub env: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    /// What its compiler was told of the package selection is no condition
    /// here, because nobody can have asked. The record says so for whoever
    /// has other rules: an earlier Jato passes it over, and one that is
    /// stepped back to makes its own.
    pub unasked: Option<Unasked>,
    /// The loader may find the same libraries on a different search
    /// path. A program that also examined the string cannot use that rule.
    pub loader_only: bool,
    /// Program names looked up on PATH, and where each was found.
    pub which: Vec<(Vec<u8>, Option<Place>)>,
    /// Roots whose location the outputs contain.
    pub pins: Vec<(u8, PathBuf)>,
    /// The terminal width, if the diagnostics were laid out for one.
    pub width: Option<Option<u16>>,
    /// Whether the diagnostics were coloured, if any were rendered.
    pub ansi: Option<bool>,
    /// Files the command wrote. They do not count as entries of the
    /// directories it listed.
    pub outputs: Vec<Output>,
    /// Files from before the command that it removed.
    pub removed: Vec<Place>,
    /// Digest of what the command printed and its exit status.
    pub detail: Digest,
    /// What the compiler saved for compiling this crate again after a
    /// change. It is no part of the result: a later compilation that finds
    /// no such state of its own is given this to start from.
    pub saved: Vec<Output>,
    /// Identifies the workspace and target directory the state was saved
    /// in, where the compiler accepts it as it is.
    pub saved_in: Digest,
    /// Identifies the output directory as the compiler was given it. With
    /// any other, the compiler takes its analysis from the state and
    /// generates all code again.
    pub saved_for: Digest,
    /// When the state was saved, in seconds since 1970. Newer state takes
    /// the place of older.
    pub saved_at: u64,
    /// The record of a whole build also says who examined what, so that a
    /// build of sources that differ a little can start from this one.
    /// These are the positions of the inputs whose change leaves nothing
    /// to start from: what Cargo read or listed, and what any program
    /// examined that Cargo did not start itself as a compiler.
    pub own: Vec<u32>,
    /// The positions of files Cargo itself asked about without opening
    /// them. It takes from that whether they are there and when they last
    /// changed, and looks again every time it runs.
    pub asked: Vec<u32>,
    /// The compiler commands Cargo started. An input in none of the three
    /// lists counts with the first.
    pub parts: Vec<Part>,
    /// The positions of the parts that another command's build made, on
    /// which this one rests: a check's, in the record of a build made
    /// where the check had been. This command does not make all of them
    /// again when their inputs change.
    pub theirs: Vec<u32>,
    /// The positions of the parts whose output names where it was made,
    /// when every such name in the build's output is theirs. A build
    /// somewhere else starts from this one with those to make again.
    pub pinned: Vec<u32>,
    /// The positions, among `own`, of the inputs that only the command's
    /// own program examined: Cargo, and nothing it started.
    pub cargos: Vec<u32>,
    /// How many times, one build starting from another, this build's
    /// line has been made with manifests that had changed. What Cargo
    /// keeps of a compilation that is no longer part of the build stays
    /// behind each time.
    pub replans: u32,
    /// The build scripts the build ran.
    pub scripts: Vec<Script>,
    /// The positions, among `own`, of the inputs the command's own
    /// program read or listed, whoever else examined them.
    pub read: Vec<u32>,
    /// The positions, among `own`, of the inputs examined by a program
    /// that was neither the command's own nor part of what a build script
    /// did, or by a build script that cannot be had to run again.
    pub strays: Vec<u32>,
    /// The positions of the outputs the command's own program wrote:
    /// what Cargo keeps for itself in a target directory.
    pub ours: Vec<u32>,
    /// What command lines said of the packages Cargo makes primary, where
    /// Jato could tell that they said all of it: the kind of command, and
    /// the workspace, the working directory and the arguments Cargo plans
    /// with. Commands of one kind that say the same make the same
    /// packages primary for as long as Cargo plans with the same files.
    pub tellers: Vec<(u8, Digest)>,
    /// What each part with `selection` was told, by rising position.
    pub told: Vec<Told>,
    /// What a command of `tellers`, by its position there, told the
    /// compilers of a package, by the package's mark: that it is primary
    /// or that it is not. Cargo tells every compiler of a package the
    /// same in one build. A build that Cargo planned again keeps none.
    pub packages: Vec<(u64, u32, bool)>,
    /// True when `decode_for_reuse` left a non-zero build tail unparsed so
    /// `is_build_manifest()` still recognizes whole-build manifests during
    /// `holds()` before `decode_tail()` runs.
    pub(crate) unparsed_build_tail: bool,
    /// Original recipe and conditions, authenticated on load. Launch
    /// records are bound to these, even for byte-identical executables.
    /// This is never an input to serialization or a substitute for holds.
    pub(crate) verified_key: Option<Digest>,
}

/// How an output's stored bytes relate to what is written on restore.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Encoding {
    /// Verbatim bytes.
    #[default]
    Raw = 0,
    /// Text in which marks stand for the roots.
    Text = 1,
    /// Cargo's binary `dep-*` file in which length-prefixed root paths are
    /// replaced by marks.
    CargoDep = 2,
}

impl Encoding {
    pub fn is_marked(self) -> bool {
        self != Self::Raw
    }

    fn from_byte(byte: u8) -> Result<Self> {
        match byte {
            0 => Ok(Self::Raw),
            1 => Ok(Self::Text),
            2 => Ok(Self::CargoDep),
            _ => bail!("unknown output encoding {byte}"),
        }
    }
}

/// A file a command wrote, and the object that holds its bytes.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Output {
    pub root: u8,
    pub path: PathBuf,
    pub digest: Digest,
    pub size: u64,
    /// Permission bits and the restoration flag below. Only the low
    /// permission bits are ever applied to a filesystem object.
    pub mode: u32,
    /// Whether and how marks stand for the roots in the stored bytes.
    pub encoding: Encoding,
}

impl Output {
    // A build script can produce two independent, byte-identical files.
    // Preserve that distinction even on hits that skip the build tail.
    // This bit does not participate in the shared object digest.
    const SINGLE_LINK: u32 = 1 << 31;
    // A second name in private incremental state is visible to later
    // processes through metadata().nlink() on the public file.
    const STATE_LINK: u32 = 1 << 30;
    // A compiler that called chmod may choose the same permissions
    // regardless of the caller's mask.
    const KEEP_UMASK: u32 = 1 << 29;

    pub(crate) fn keep_umask(&mut self) {
        self.mode |= Self::KEEP_UMASK;
    }

    pub(crate) fn mark_state_link(&mut self) {
        self.mode |= Self::STATE_LINK;
    }

    pub(crate) fn has_state_link(&self) -> bool {
        self.mode & Self::STATE_LINK != 0 && !self.needs_single_link()
    }

    pub(crate) fn metadata_profile(&self) -> Option<&Path> {
        if self.root != crate::roots::TARGET || self.path.extension()? != "rmeta" {
            return None;
        }
        let dir = self.path.parent()?;
        if dir.file_name()? == "deps" {
            return dir.parent();
        }
        if dir.file_name()? != "out" {
            return None;
        }
        let build = dir.parent()?.parent()?.parent()?;
        (build.file_name()? == "build").then(|| build.parent())?
    }

    pub(crate) fn require_single_link(&mut self) {
        self.mode |= Self::SINGLE_LINK;
    }

    /// Only large identical raw outputs in a restored target may share
    /// an inode. A private metadata link has its own separate name.
    pub(crate) fn can_share_inode(&self) -> bool {
        self.root == crate::roots::TARGET
            && !self.needs_single_link()
            && !self.has_state_link()
            && self.encoding == Encoding::Raw
            && self.size >= 64 * 1024
    }

    pub(crate) fn needs_single_link(&self) -> bool {
        self.mode & Self::SINGLE_LINK != 0
    }

    /// Whether a compiler leaves such a file under `mask`. rustc and the
    /// linkers keep the mode a file was made with, so it says which mask
    /// that was. Masks that differ only in who may run a file show in
    /// programs alone. Of any other mode, as a linker of somebody's own may
    /// give its programs, nobody knows whether it goes by the mask: such a
    /// build is put back compilation by compilation.
    pub(crate) fn fits_umask(&self, mask: u32) -> bool {
        Self::mode_fits_umask(self.mode, mask)
    }

    pub(crate) fn mode_fits_umask(mode: u32, mask: u32) -> bool {
        let mode = mode & 0o7777;
        mode == 0o666 & !mask || mode == 0o777 & !mask
    }

    /// Translate an output's recorded permission bits from `from_mask` to
    /// `to_mask` when the compiler asked for ordinary creation modes (`0666`
    /// or `0777` less the process mask) and no special bits. Preserves
    /// Jato's high flag bits (`SINGLE_LINK`, `STATE_LINK`). Returns `None`
    /// for explicit permissions, special bits, or any mask that clears owner
    /// bits.
    pub(crate) fn remap_mode_for_umask(mode: u32, from_mask: u32, to_mask: u32) -> Option<u32> {
        if from_mask == to_mask {
            return Some(mode);
        }
        if mode & Self::KEEP_UMASK != 0 || (from_mask & !0o077) != 0 || (to_mask & !0o077) != 0 {
            return None;
        }
        let perm = mode & 0o7777;
        let flags = mode & !0o7777;
        if perm == (0o666 & !from_mask) {
            Some(flags | (0o666 & !to_mask))
        } else if perm == (0o777 & !from_mask) {
            Some(flags | (0o777 & !to_mask))
        } else {
            None
        }
    }
}

const MAX_MANIFEST: usize = 64 << 20;

impl Manifest {
    /// Put the lists in the one order that identifies their contents.
    pub fn normalize(&mut self) {
        self.inputs
            .sort_by(|a, b| (a.root, &a.path).cmp(&(b.root, &b.path)));
        self.inputs
            .dedup_by(|a, b| (a.root, &a.path) == (b.root, &b.path));
        self.env.sort();
        self.env.dedup_by(|a, b| a.0 == b.0);
        self.which.sort();
        self.which.dedup_by(|a, b| a.0 == b.0);
        self.pins.sort();
        self.walks.sort();
        self.walks.dedup();
        self.outputs.sort();
        self.outputs.dedup();
        self.removed.sort();
        self.removed.dedup();
    }

    // Older readers interpreted these literally or skipped the .d file.
    // Keep all ordinary manifests, including entries without any env reads.
    fn needs_dep_info_epoch(&self) -> bool {
        self.env
            .iter()
            .any(|(name, _)| memchr::memchr3(b'\\', b'\n', b'\r', name).is_some())
            || self
                .outputs
                .iter()
                .any(|out| out.size > 8 << 20 && out.path.extension() == Some(OsStr::new("d")))
    }

    // A compiler can load a procedural macro through a re-export.
    // Do not use an older record of that read, even if no argument
    // or compiler dependency file named the shared library.
    fn needs_macro_epoch(&self) -> bool {
        self.inputs.iter().any(|input| {
            input.root != crate::roots::ABSOLUTE
                && matches!(
                    input.state,
                    State::File(..) | State::Program(..) | State::Update(..)
                )
                && crate::command::shared_library(&input.path)
        })
    }

    fn conditions(&self) -> Vec<u8> {
        let mut w = Writer(Vec::with_capacity(self.inputs.len() * 96));
        if self.needs_macro_epoch() {
            w.0.extend_from_slice(crate::command::MACRO_LOCATION_EPOCH);
        }
        if self.needs_dep_info_epoch() {
            w.0.extend_from_slice(crate::command::DEP_INFO_ENV_EPOCH);
        }
        if self
            .inputs
            .iter()
            .any(|input| input.root != crate::roots::ABSOLUTE)
        {
            w.0.extend_from_slice(crate::command::ROOT_LOOKUP_EPOCH);
        }
        w.number(self.inputs.len() as u64);
        for input in &self.inputs {
            w.path(input.root, &input.path);
            if input.root == crate::roots::ORIGINAL {
                w.optional(
                    self.origin_targets
                        .get(&input.path)
                        .map(|p| p.as_os_str().as_bytes()),
                );
            }
            w.optional(input.link.as_deref());
            match &input.state {
                State::Absent => w.0.push(0),
                State::Failed(cause) => w.0.extend_from_slice(&[14, *cause as u8]),
                State::Dir(_, dir) if dir.generated => {
                    w.0.push(16);
                    w.number(u64::from(dir.mode));
                }
                State::Dir(names, dir) => {
                    if dir.mode == u16::MAX {
                        w.0.push(if names.is_some() { 2 } else { 1 });
                    } else {
                        w.0.push(if names.is_some() {
                            12
                        } else if dir.link_only {
                            13
                        } else {
                            11
                        });
                        w.number(u64::from(dir.mode));
                    }
                    if let Some(names) = names {
                        w.0.extend_from_slice(names);
                    }
                }
                // Keep the original encoding of older records so they
                // can still be decoded and evicted under their own key.
                State::File(digest, u16::MAX, 0) => {
                    w.0.push(3);
                    w.0.extend_from_slice(digest);
                }
                State::Replaced => w.0.push(4),
                State::RequiresAbsence => w.0.push(7),
                State::SuppliedDirectory(mode) => {
                    w.0.push(17);
                    w.number(u64::from(*mode));
                }
                State::CreatedDirectory(witness) => {
                    w.0.push(15);
                    w.0.extend_from_slice(witness);
                }
                State::Probed(Some(file)) => {
                    w.0.push(18);
                    w.number(u64::from(file.mode));
                    w.number(file.links);
                    w.number(file.size);
                }
                State::Probed(None) => w.0.push(19),
                State::File(digest, mode, links)
                | State::Program(digest, mode, links)
                | State::Update(digest, mode, links) => {
                    let tag = match input.state {
                        State::Update(..) => 10,
                        State::Program(..) if *links == 0 => 6,
                        State::Program(..) => 9,
                        _ if *links == 0 => 5,
                        _ => 8,
                    };
                    w.0.push(tag);
                    w.number(u64::from(*mode));
                    if *links != 0 {
                        w.number(*links);
                    }
                    w.0.extend_from_slice(digest);
                }
            }
        }
        let mut env: Vec<(&[u8], Option<&[u8]>)> = (self.env.iter())
            .map(|(name, value)| (name.as_slice(), value.as_deref()))
            .collect();
        match &self.unasked {
            None => {}
            Some(Unasked::Told(told)) => {
                env.push((PRIMARY_PACKAGE, told.as_deref()));
                env.push((PRIMARY_ALIKE, Some(UNASKED)));
                env.sort();
            }
            Some(Unasked::InParts) => {
                env.push((PRIMARY_ALIKE, Some(UNASKED_PARTS)));
                env.sort();
            }
        }
        w.number(env.len() as u64);
        for (name, value) in env {
            w.bytes(name);
            // Older readers reject this non-optional tag. Old entries
            // retain their exact comparison on an explicitly read value.
            if self.loader_only && name == LIBRARY_PATH {
                w.0.push(2);
            }
            w.optional(value);
        }
        w.number(self.which.len() as u64);
        for (name, found) in &self.which {
            w.bytes(name);
            match found {
                Some((root, path)) => {
                    w.0.push(1);
                    w.path(*root, path)
                }
                None => w.0.push(0),
            }
        }
        w.number(self.pins.len() as u64);
        for (root, path) in &self.pins {
            w.path(*root, path);
        }
        match self.width {
            None => w.0.push(0),
            Some(None) => w.0.push(1),
            Some(Some(width)) => {
                w.0.push(2);
                w.number(width.into())
            }
        }
        w.0.push(match self.ansi {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        });
        w.number(self.walks.len() as u64);
        for walk in &self.walks {
            w.bytes(walk.name.as_os_str().as_bytes());
            w.bytes(walk.top.as_os_str().as_bytes());
            w.number(walk.found.len() as u64);
            for found in &walk.found {
                w.bytes(found.as_os_str().as_bytes());
            }
        }
        w.0
    }

    fn key_from_conditions(&self, recipe: &Digest, conditions: &[u8]) -> Digest {
        let mut hash = result_hasher(ResultKeyDomain {
            parent: self.inputs.iter().any(|i| target_parent(i.root, &i.path)),
            relative_link: self
                .inputs
                .iter()
                .any(|i| target_relative_link(i.root, &i.path, i.link.as_deref())),
        });
        hash.update(recipe);
        hash.update(conditions);
        // Saved sessions with the same observations can be taken at different times.
        if !self.saved.is_empty() {
            hash.update(&self.saved_at.to_le_bytes());
        }
        *hash.finalize().as_bytes()
    }

    /// Identifies a command together with everything its result depends on.
    pub fn key(&self, recipe: &Digest) -> Digest {
        self.key_from_conditions(recipe, &self.conditions())
    }

    /// Encode this manifest and compute its key from a single serialization
    /// of its conditions.
    pub fn encode_with_key(&self, recipe: &Digest) -> Result<(Digest, Vec<u8>)> {
        let cond = self.conditions();
        let key = self.key_from_conditions(recipe, &cond);
        let encoded = self.encode_from(cond)?;
        Ok((key, encoded))
    }

    /// The stored form. It carries a checksum, and everything needed to
    /// restore the result, so a damaged index can hide a result but cannot
    /// make one stand in for another.
    #[cfg(test)]
    pub fn encode(&self) -> Result<Vec<u8>> {
        self.encode_from(self.conditions())
    }

    fn encode_from(&self, cond: Vec<u8>) -> Result<Vec<u8>> {
        let mut w = Writer(cond);
        w.number(self.outputs.len() as u64);
        for output in &self.outputs {
            w.path(output.root, &output.path);
            w.0.extend_from_slice(&output.digest);
            w.number(output.size);
            w.number(output.mode.into());
            w.0.push(output.encoding as u8);
        }
        w.number(self.removed.len() as u64);
        for (root, path) in &self.removed {
            w.path(*root, path);
        }
        w.0.extend_from_slice(&self.detail);
        w.number(self.saved.len() as u64);
        for file in &self.saved {
            w.path(file.root, &file.path);
            w.0.extend_from_slice(&file.digest);
            w.number(file.size);
        }
        w.0.extend_from_slice(&self.saved_in);
        w.0.extend_from_slice(&self.saved_for);
        if !self.saved.is_empty() {
            w.number(self.saved_at);
        }
        positions(&mut w, &self.own);
        positions(&mut w, &self.asked);
        w.number(self.parts.len() as u64);
        for part in &self.parts {
            positions(&mut w, &part.inputs);
            positions(&mut w, &part.outputs);
        }
        positions(&mut w, &self.theirs);
        positions(&mut w, &self.pinned);
        positions(&mut w, &self.cargos);
        w.number(self.replans.into());
        w.number(self.scripts.len() as u64);
        for script in &self.scripts {
            w.number(script.program.into());
            positions(&mut w, &script.inputs);
            positions(&mut w, &script.outputs);
        }
        positions(&mut w, &self.read);
        positions(&mut w, &self.strays);
        positions(&mut w, &self.ours);
        let selection: Vec<u32> = self
            .parts
            .iter()
            .enumerate()
            .filter(|(_, part)| part.selection)
            .map(|(i, _)| i as u32)
            .collect();
        let started = self.scripts.iter().any(|script| !script.started.is_empty());
        // What the parts that saw the selection were told. Each list
        // that follows another is written with it.
        let told = !self.told.is_empty();
        let started = started || told;
        if started || !selection.is_empty() || self.parts.iter().any(|part| !part.reads.is_empty())
        {
            for part in &self.parts {
                positions(&mut w, &part.reads);
            }
        }
        if started || !selection.is_empty() {
            positions(&mut w, &selection);
        }
        if started {
            for script in &self.scripts {
                positions(&mut w, &script.started);
            }
        }
        if told {
            w.number(self.tellers.len() as u64);
            for (kind, said) in &self.tellers {
                w.0.push(*kind);
                w.0.extend_from_slice(said);
            }
            let parts: Vec<u32> = self.told.iter().map(|told| told.part).collect();
            positions(&mut w, &parts);
            for told in &self.told {
                w.0.push(
                    u8::from(told.primary)
                        | u8::from(told.outside) << 1
                        | u8::from(told.described) << 2,
                );
                w.0.extend_from_slice(&told.package.to_le_bytes());
            }
            w.number(self.packages.len() as u64);
            for (package, teller, primary) in &self.packages {
                w.0.extend_from_slice(&package.to_le_bytes());
                w.number((*teller).into());
                w.0.push(u8::from(*primary));
            }
        }
        ensure!(w.0.len() <= MAX_MANIFEST, "too many inputs to record");
        let mut packer = zstd::bulk::Compressor::new(1)?;
        packer.include_checksum(true)?;
        Ok(packer.compress(&w.0)?)
    }

    #[cfg(test)]
    pub fn decode(stored: &[u8]) -> Result<Self> {
        let raw = crate::wire::decompress_record(stored, MAX_MANIFEST)?;
        Self::decode_from_raw(&raw)
    }

    /// Decode a full manifest from already-decompressed raw bytes.
    pub fn decode_from_raw(raw: &[u8]) -> Result<Self> {
        let (mut m, _, out_end) = Self::decode_core_from_raw(raw)?;
        m.decode_tail(&raw[out_end..])?;
        Ok(m)
    }

    /// Decode a stored manifest and verify that its key matches `expected`
    /// for `recipe`, hashing the raw condition prefix directly without
    /// re-serializing all inputs.
    pub fn decode_verified(stored: &[u8], recipe: &Digest, expected: &Digest) -> Result<Self> {
        let raw = crate::wire::decompress_record(stored, MAX_MANIFEST)?;
        let (mut m, cond_end, out_end) = Self::decode_core_from_raw(&raw)?;
        let key = m.key_from_conditions(recipe, &raw[..cond_end]);
        ensure!(key == *expected, "manifest key mismatch");
        m.verified_key = Some(key);
        m.decode_tail(&raw[out_end..])?;
        Ok(m)
    }

    /// Skip earlier script records whose absolute names are unknown
    /// without treating them as corrupt or taking the index writer.
    pub fn decode_candidate(
        stored: &[u8],
        recipe: &Digest,
        expected: &Digest,
    ) -> Result<Option<Self>> {
        match Self::decode_verified(stored, recipe, expected) {
            Ok(manifest) => Ok(Some(manifest)),
            Err(e) if e.is::<OldRootLookups>() => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Fast decode for `reuse` lookups:
    /// - For large manifests when `roots` is given, scans `inputs..pins`
    ///   without allocating and verifies the manifest key; if any pin names
    ///   another location, rejects immediately without allocating tens of
    ///   thousands of `Input`/`Output`/`Part` entries and returns the
    ///   decompressed raw bytes for `start_from` / `mostly_built`.
    /// - Otherwise decodes only the core (`inputs..saved_at`) and verifies the
    ///   key, returning the unparsed `parts`/`scripts` tail bytes lazily.
    pub fn decode_for_reuse(
        stored: &[u8],
        recipe: &Digest,
        expected: &Digest,
        roots: Option<&Roots>,
    ) -> Result<ReuseDecode> {
        let raw = crate::wire::decompress_record(stored, MAX_MANIFEST)?;
        if let Some(roots) = roots
            && raw.len() >= 16_384
            && !raw.starts_with(crate::command::DEP_INFO_ENV_EPOCH)
            && !raw.starts_with(crate::command::MACRO_LOCATION_EPOCH)
            && let Some(why) = Self::check_pins_zero_alloc(&raw, recipe, expected, roots)?
        {
            return Ok(ReuseDecode::PinnedOut(why, raw));
        }
        let (mut m, cond_end, out_end) = Self::decode_core_from_raw(&raw)?;
        let key = m.key_from_conditions(recipe, &raw[..cond_end]);
        ensure!(key == *expected, "manifest key mismatch");
        m.verified_key = Some(key);
        let tail = raw[out_end..].to_vec();
        m.unparsed_build_tail = tail.iter().any(|&b| b != 0);
        Ok(ReuseDecode::Core(Box::new(m), tail))
    }

    fn read_env<'a>(r: &mut Reader<'a>, name: &[u8]) -> Result<(Option<&'a [u8]>, bool)> {
        let loader_only = r.0.first() == Some(&2);
        if loader_only {
            ensure!(name == LIBRARY_PATH, "invalid loader search path");
            r.byte()?;
        }
        Ok((r.optional()?, loader_only))
    }

    /// Zero-allocation scan of a decompressed manifest to verify its key and
    /// check whether any `pins` reject `roots`. Returns `Ok(Some(reason))` if
    /// rejected on `pins`, `Ok(None)` if pins hold, or `Err` on corruption or
    /// key mismatch.
    fn check_pins_zero_alloc(
        raw: &[u8],
        recipe: &Digest,
        expected: &Digest,
        roots: &Roots,
    ) -> Result<Option<String>> {
        let work = raw.strip_prefix(crate::command::ROOT_LOOKUP_EPOCH);
        let mut r = Reader(work.unwrap_or(raw));
        let n_inputs = r.count()?;
        let mut root_input = false;
        let mut parent = false;
        let mut relative_link = false;
        for _ in 0..n_inputs {
            let (root, path) = input_path(&mut r)?;
            parent |= target_parent(root, path);
            if root == crate::roots::ORIGINAL {
                let _ = r.optional()?;
            }
            root_input |= root != crate::roots::ABSOLUTE;
            let link = r.optional()?;
            relative_link |= target_relative_link(root, path, link);
            let _ = State::decode(&mut r)?;
        }
        check_root_epoch(work.is_some(), root_input)?;
        for _ in 0..r.count()? {
            let name = r.bytes()?;
            let _ = Self::read_env(&mut r, name)?;
        }
        for _ in 0..r.count()? {
            let _ = r.bytes()?;
            if r.byte()? != 0 {
                let root = r.byte()?;
                ensure!(root <= crate::roots::TARGET, "unknown root");
                let _ = r.bytes()?;
            }
        }
        let mut mismatch: Option<String> = None;
        for _ in 0..r.count()? {
            let root = r.byte()?;
            ensure!(root <= crate::roots::TARGET, "unknown root");
            let recorded = Path::new(OsStr::from_bytes(r.bytes()?));
            if mismatch.is_none() && roots.path(root) != Some(recorded) {
                mismatch = Some(format!(
                    "it is tied to {}, which is not where this build is (its output names that place, or its compiler ran code that could read where it was)",
                    recorded.display()
                ));
            }
        }
        let Some(why) = mismatch else {
            return Ok(None);
        };
        // Finish scanning conditions (`width`, `ansi`, `walks`) to get `cond_end`.
        match r.byte()? {
            0 | 1 => (),
            _ => {
                let _ = u16::try_from(r.number()?)?;
            }
        }
        let _ = r.byte()?;
        for _ in 0..r.count()? {
            let _ = r.bytes()?;
            let _ = r.bytes()?;
            for _ in 0..r.count()? {
                let _ = r.bytes()?;
            }
        }
        let cond_end = raw.len() - r.0.len();
        // Skip `outputs`, `removed`, `detail`, `saved`, `saved_in`, `saved_for`
        // to read `saved_at` when `saved` is non-empty for exact key check.
        for _ in 0..r.count()? {
            let root = r.byte()?;
            ensure!(root <= crate::roots::TARGET, "unknown root");
            let _ = r.bytes()?;
            let _ = r.digest()?;
            let _ = r.number()?;
            let _ = u32::try_from(r.number()?)?;
            let _ = Encoding::from_byte(r.byte()?)?;
        }
        for _ in 0..r.count()? {
            let root = r.byte()?;
            ensure!(root <= crate::roots::TARGET, "unknown root");
            let _ = r.bytes()?;
        }
        let _ = r.digest()?;
        let n_saved = r.count()?;
        for _ in 0..n_saved {
            let root = r.byte()?;
            ensure!(root <= crate::roots::TARGET, "unknown root");
            let _ = r.bytes()?;
            let _ = r.digest()?;
            let _ = r.number()?;
        }
        let _ = r.digest()?;
        let _ = r.digest()?;
        let saved_at = if n_saved > 0 { r.number()? } else { 0 };
        let mut hash = result_hasher(ResultKeyDomain {
            parent,
            relative_link,
        });
        hash.update(recipe);
        hash.update(&raw[..cond_end]);
        if n_saved > 0 {
            hash.update(&saved_at.to_le_bytes());
        }
        ensure!(
            *hash.finalize().as_bytes() == *expected,
            "manifest key mismatch"
        );
        Ok(Some(why))
    }

    fn decode_core_from_raw(raw: &[u8]) -> Result<(Self, usize, usize)> {
        let libraries = raw.strip_prefix(crate::command::MACRO_LOCATION_EPOCH);
        let after_libraries = libraries.unwrap_or(raw);
        let tagged = after_libraries.strip_prefix(crate::command::DEP_INFO_ENV_EPOCH);
        let rest = tagged.unwrap_or(after_libraries);
        let work = rest.strip_prefix(crate::command::ROOT_LOOKUP_EPOCH);
        let mut r = Reader(work.unwrap_or(rest));
        let mut m = Manifest::default();
        let n_inputs = r.count()?;
        let mut root_input = false;
        m.inputs.reserve(n_inputs.min(200_000));
        for _ in 0..n_inputs {
            let (root, path) = input_path(&mut r)?;
            if root == crate::roots::ORIGINAL
                && let Some(value) = r.optional()?
            {
                let target = Path::new(OsStr::from_bytes(value));
                ensure!(
                    target.is_absolute()
                        && path.strip_prefix(target).is_ok_and(|rel| !rel
                            .components()
                            .any(|c| c == std::path::Component::ParentDir)),
                    "bad supplied path"
                );
                m.origin_targets.insert(path.to_owned(), target.to_owned());
            }
            let path = path.to_owned();
            let link = r.optional()?.map(<[u8]>::to_vec);
            let state = State::decode(&mut r)?;
            ensure!(
                !state.is_output_listing() || (root == crate::roots::TARGET && link.is_none()),
                "invalid output listing"
            );
            root_input |= root != crate::roots::ABSOLUTE;
            m.inputs.push(Input {
                root,
                path,
                link,
                state,
            });
        }
        for _ in 0..r.count()? {
            let name = r.bytes()?.to_vec();
            let (value, loader_only) = Self::read_env(&mut r, &name)?;
            if name == LIBRARY_PATH {
                ensure!(
                    !m.env.iter().any(|(n, _)| n == LIBRARY_PATH),
                    "duplicate loader search path"
                );
                m.loader_only = loader_only;
            }
            m.env.push((name, value.map(<[u8]>::to_vec)));
        }
        m.take_unasked()?;
        for _ in 0..r.count()? {
            let name = r.bytes()?.to_vec();
            let found = match r.byte()? {
                0 => None,
                _ => Some(r.path()?),
            };
            m.which.push((name, found));
        }
        for _ in 0..r.count()? {
            m.pins.push(r.path()?);
        }
        m.width = match r.byte()? {
            0 => None,
            1 => Some(None),
            _ => Some(Some(u16::try_from(r.number()?)?)),
        };
        m.ansi = match r.byte()? {
            0 => None,
            1 => Some(false),
            _ => Some(true),
        };
        for _ in 0..r.count()? {
            let path = |bytes: &[u8]| PathBuf::from(OsStr::from_bytes(bytes));
            let mut walk = Walk {
                name: path(r.bytes()?),
                top: path(r.bytes()?),
                found: Vec::new(),
            };
            for _ in 0..r.count()? {
                walk.found.push(path(r.bytes()?));
            }
            m.walks.push(walk);
        }
        let cond_end = raw.len() - r.0.len();
        let n_outputs = r.count()?;
        m.outputs.reserve(n_outputs.min(100_000));
        for _ in 0..n_outputs {
            let (root, path) = r.path()?;
            m.outputs.push(Output {
                root,
                path,
                digest: r.digest()?,
                size: r.number()?,
                mode: u32::try_from(r.number()?)?,
                encoding: Encoding::from_byte(r.byte()?)?,
            });
        }
        check_root_epoch(work.is_some(), root_input)?;
        ensure!(libraries.is_some() == m.needs_macro_epoch(), OldRootLookups);
        ensure!(
            tagged.is_some() == m.needs_dep_info_epoch(),
            "unverified dep-info environment"
        );
        for _ in 0..r.count()? {
            m.removed.push(r.path()?);
        }
        m.detail = r.digest()?;
        for _ in 0..r.count()? {
            let (root, path) = r.path()?;
            m.saved.push(Output {
                root,
                path,
                digest: r.digest()?,
                size: r.number()?,
                mode: 0o644,
                encoding: Encoding::Raw,
            });
        }
        m.saved_in = r.digest()?;
        m.saved_for = r.digest()?;
        if !m.saved.is_empty() {
            m.saved_at = r.number()?;
        }
        let out_end = raw.len() - r.0.len();
        Ok((m, cond_end, out_end))
    }

    /// Finish decoding the whole-build tail (`own`, `asked`, `parts`,
    /// `scripts`, etc.) after `decode_for_reuse`.
    pub fn decode_tail(&mut self, tail: &[u8]) -> Result<()> {
        let mut r = Reader(tail);
        self.own = read_positions(&mut r, self.inputs.len())?;
        self.asked = read_positions(&mut r, self.inputs.len())?;
        let n_parts = r.count()?;
        self.parts.reserve(n_parts.min(32_000));
        for _ in 0..n_parts {
            self.parts.push(Part {
                selection: false,
                inputs: read_positions(&mut r, self.inputs.len())?,
                reads: Vec::new(),
                outputs: read_positions(&mut r, self.outputs.len())?,
            });
        }
        self.theirs = read_positions(&mut r, self.parts.len())?;
        self.pinned = read_positions(&mut r, self.parts.len())?;
        self.cargos = read_positions(&mut r, self.inputs.len())?;
        self.replans = u32::try_from(r.number()?)?;
        for _ in 0..r.count()? {
            let program = u32::try_from(r.number()?)?;
            ensure!(
                (program as usize) < self.outputs.len(),
                "a script without a program"
            );
            self.scripts.push(Script {
                program,
                inputs: read_positions(&mut r, self.inputs.len())?,
                outputs: read_positions(&mut r, self.outputs.len())?,
                started: Vec::new(),
            });
        }
        self.read = read_positions(&mut r, self.inputs.len())?;
        self.strays = read_positions(&mut r, self.inputs.len())?;
        self.ours = read_positions(&mut r, self.outputs.len())?;
        if !r.0.is_empty() {
            for part in &mut self.parts {
                part.reads = read_positions(&mut r, self.outputs.len())?;
            }
        }
        if !r.0.is_empty() {
            let selected = read_positions(&mut r, self.parts.len())?;
            // Only what the scripts started may follow a list of none.
            ensure!(
                !selected.is_empty() || !r.0.is_empty(),
                "empty package selection list"
            );
            for position in selected {
                self.parts[position as usize].selection = true;
            }
        }
        if !r.0.is_empty() {
            let mut any = false;
            for script in &mut self.scripts {
                script.started = read_positions(&mut r, self.outputs.len())?;
                any |= !script.started.is_empty();
            }
            // Only what the selection parts were told may follow lists
            // of none.
            ensure!(any || !r.0.is_empty(), "empty list of started programs");
        }
        if !r.0.is_empty() {
            for _ in 0..r.count()? {
                let kind = r.byte()?;
                ensure!(
                    matches!(kind, CHOSEN_BUILT | CHOSEN_TESTED),
                    "a package selection of no kind"
                );
                self.tellers.push((kind, r.digest()?));
            }
            let parts = read_positions(&mut r, self.parts.len())?;
            ensure!(!parts.is_empty(), "empty account of the package selection");
            for part in parts {
                ensure!(
                    self.parts[part as usize].selection
                        && self.told.last().is_none_or(|last| last.part < part),
                    "a part that never saw the package selection"
                );
                let flags = r.byte()?;
                ensure!(flags < 8, "unknown account of a package selection");
                let mut package = [0; 8];
                for byte in &mut package {
                    *byte = r.byte()?;
                }
                self.told.push(Told {
                    part,
                    primary: flags & 1 != 0,
                    outside: flags & 2 != 0,
                    described: flags & 4 != 0,
                    package: u64::from_le_bytes(package),
                });
            }
            for _ in 0..r.count()? {
                let mut package = [0; 8];
                for byte in &mut package {
                    *byte = r.byte()?;
                }
                let teller = u32::try_from(r.number()?)?;
                let primary = r.byte()?;
                ensure!(
                    (teller as usize) < self.tellers.len() && primary < 2,
                    "an unknown command"
                );
                self.packages
                    .push((u64::from_le_bytes(package), teller, primary != 0));
            }
        }
        ensure!(r.0.is_empty(), "trailing manifest bytes");
        self.unparsed_build_tail = false;
        Ok(())
    }
}

/// Result of `Manifest::decode_for_reuse`.
pub enum ReuseDecode {
    /// Key verified, but `pins` do not match the current build roots; holds
    /// the rejection reason and the already-decompressed raw manifest bytes.
    PinnedOut(String, Vec<u8>),
    /// Key verified and core (`inputs..saved_at`) decoded; holds the unparsed
    /// `own..ours` tail bytes for lazy decoding if `start_from`/`mostly_built`
    /// later needs them.
    Core(Box<Manifest>, Vec<u8>),
}

/// Write positions that rise, each as its distance from the one before.
fn positions(w: &mut Writer, list: &[u32]) {
    w.number(list.len() as u64);
    let mut last = 0;
    for &position in list {
        w.number(u64::from(position - last));
        last = position;
    }
}

/// Read positions written by `positions`, all of them below `end`.
fn read_positions(r: &mut Reader, end: usize) -> Result<Vec<u32>> {
    let count = r.count()?;
    let mut list = Vec::with_capacity(count.min(end));
    let mut last = 0u64;
    for _ in 0..count {
        last = last.checked_add(r.number()?).context("position overflow")?;
        ensure!(last < end as u64, "a position past the end of its list");
        list.push(last as u32);
    }
    Ok(list)
}

/// The kernel checks effective credentials and mount flags at exec.
pub(crate) fn executable(path: &Path) -> bool {
    permitted(path, libc::X_OK)
}

pub(crate) fn updatable(path: &Path) -> bool {
    permitted(path, libc::R_OK | libc::W_OK)
}

fn permitted(path: &Path, mode: libc::c_int) -> bool {
    std::ffi::CString::new(path.as_os_str().as_bytes()).is_ok_and(|c| unsafe {
        libc::faccessat(libc::AT_FDCWD, c.as_ptr(), mode, libc::AT_EACCESS) == 0
    })
}

/// The first program called `name` that the directories of PATH offer.
pub fn which(name: &OsStr, dirs: &[PathBuf]) -> Option<PathBuf> {
    dirs.iter()
        .map(|dir| dir.join(name))
        .find(|path| path.is_file() && executable(path))
}

impl Manifest {
    /// A program earlier on a different PATH can shadow a recorded tool
    /// even if every file and failed probe from the first launch still
    /// matches. Keep failed searches as well as successful ones.
    pub(crate) fn record_searches(
        &mut self,
        roots: &Roots,
        dirs: &[PathBuf],
        report: &crate::observe::Report,
        children: impl IntoIterator<Item = Vec<u8>>,
    ) {
        let path_set: HashSet<&Path> = dirs.iter().map(PathBuf::as_path).collect();
        let mut names = std::collections::BTreeSet::new();
        for path in report.paths.keys() {
            if let (Some(dir), Some(name)) = (path.parent(), path.file_name())
                && path_set.contains(dir)
            {
                names.insert(name.as_bytes().to_vec());
            }
        }
        names.extend(children);
        for name in names {
            let found = which(OsStr::from_bytes(&name), dirs).map(|path| {
                let (root, rel) = roots.split(&path);
                (root, rel.to_owned())
            });
            self.which.push((name, found));
        }
    }
}

/// A command's environment.
pub type Env = std::collections::BTreeMap<std::ffi::OsString, std::ffi::OsString>;

/// The directories a command with this environment finds programs in.
/// The one in which compilers' names lead back to Jato is left out: what
/// is found there is whatever the rest of PATH finds.
pub fn path_dirs(cwd: &Path, env: &Env) -> Vec<PathBuf> {
    let stand_ins = env.get(OsStr::new(crate::tools::DIRECTORY));
    env.get(OsStr::new("PATH"))
        .map(|path| {
            std::env::split_paths(path)
                .filter(|dir| Some(dir.as_os_str()) != stand_ins.map(|own| own.as_os_str()))
                .map(|dir| cwd.join(dir))
                .collect()
        })
        .unwrap_or_default()
}

/// Cached path observations that can be reused across `reuse` -> `start_from`
/// within the same lookup so unchanged files are never stat'd twice.
#[derive(Default)]
pub struct SeenCache(HashMap<PathBuf, Seen>);

/// The situation a manifest is checked against.
pub struct Here<'a> {
    pub roots: &'a Roots,
    pub env: &'a Env,
    pub path: &'a [PathBuf],
    pub width: Option<u16>,
    pub ansi: bool,
    /// Earlier compiler records always pinned paths read by env!, but
    /// omitted pins for the loader's own search list.
    pub compiler: bool,
    /// Whether this plain rustc compilation may share results across standard
    /// `CARGO_PRIMARY_PACKAGE` values (`"1"` vs unset) when proved identical.
    pub primary_alike: bool,
    /// The result is looked at as one made somewhere else, to measure
    /// another by: a variable that names where it was made is not held
    /// to that place, nor a file to the number of names it had.
    elsewhere: bool,
    /// The result is looked at as one made with the opposite standard
    /// `CARGO_PRIMARY_PACKAGE`, to measure this compilation by.
    primary_elsewhere: bool,
    /// The result's compiler was told the other thing about its package.
    /// Whoever set this looks for the variable's name in what it read before
    /// the result is used.
    pub(crate) primary_unasked: bool,
    /// The result is looked at as a hidden (`MOUNT_AT`) result made with the
    /// opposite `CARGO_TARGET_DIR` presence (set vs unset), to prove
    /// `SAID_ALIKE` invariance.
    said_elsewhere: bool,
    /// The `CARGO_TARGET_DIR` the build was started with, as a record
    /// keeps one, where the compiler here is given the variable naming
    /// the place its target directory is shown at instead
    /// (`Job::target_dir_said`), which is what `env` then says. For a whole
    /// build (`Job::build_target_dir_said`), holds the marked `CARGO_TARGET_DIR`
    /// when it says no more than which directory Cargo uses.
    pub target_dir_said: Option<Option<Vec<u8>>>,
    /// True for a whole build whose `CARGO_TARGET_DIR` is a relative spelling
    /// (`names_from`), so whole builds whose `CARGO_HOME` crates watched
    /// `CARGO_TARGET_DIR` (`SAID_ALIKE = "full"`) stay separate from relative
    /// spellings.
    pub target_dir_relative: bool,
    /// What each path was found to be, kept across the candidates of one
    /// lookup so no file is examined twice.
    seen: HashMap<PathBuf, Seen>,
}

#[derive(Clone)]
struct Seen {
    link: Option<Vec<u8>>,
    kind: Kind,
    stamp: Option<Stamp>,
    mode: u16,
    /// Whether the file is the caller's own.
    owned: bool,
    links: u64,
    digest: Option<(DigestUse, Digest)>,
}

/// What its owner may do with a file, and what running it or making
/// files below it does on top of that.
const OWNER: u16 = 0o7700;

/// Which root of this build an input lies under. An `ORIGINAL` input names
/// a file by the full path the compiler opened it under: when that path lies
/// inside this build's workspace or target directory (without `..`), it is
/// the same file recorded by its place and belongs to that root here. Outside
/// this build's roots, `ORIGINAL` stays `ORIGINAL`.
fn effective_root(input: &Input, roots: &Roots) -> u8 {
    if input.root == crate::roots::ORIGINAL {
        let (root, rest) = roots.split(&input.path);
        if matches!(root, WORK | crate::roots::TARGET)
            && !rest
                .components()
                .any(|c| c == std::path::Component::ParentDir)
        {
            return root;
        }
    }
    input.root
}

/// Whether `input` is a regular `.rmeta` file inside this build's target
/// directory (by its target-relative place or by an `ORIGINAL` full path
/// pointing into this build's target directory).
fn is_target_metadata(input: &Input, roots: &Roots) -> bool {
    effective_root(input, roots) == crate::roots::TARGET
        && input.link.is_none()
        && matches!(input.state, State::File(_, _, _) | State::Probed(Some(_)))
        && input.path.extension() == Some(OsStr::new("rmeta"))
}

/// Whether a file's hard-link count is to whoever asks now what a record
/// says it was. Cargo and rustc give a library's metadata additional names
/// in the target directory (in incremental state and while assembling an
/// archive), and a dependent compiler starts at either moment and reads
/// only the file's bytes. Outside the workspace and the target directory
/// the count says what others keep (`State::take_names_of`). Any other
/// file, and everything a build script or recorded build examined
/// there, is still compared by exact link count.
fn same_links(recorded: u64, seen: &Seen, input: &Input, roots: &Roots, compiler: bool) -> bool {
    recorded == seen.links
        || (compiler && seen.owned && is_target_metadata(input, roots))
        || (!matches!(input.state, State::Update(..)) && roots.outside(input.root, &input.path))
}

/// Whether a file is to whoever asks now what a record's mode says it
/// was. What a mode lets others do is the mask of whoever made the file.
/// A compiler acts on a file as its owner and passes no mode on, so a
/// checkout or a target directory made under another mask is the same to
/// it: inside the workspace and the target directory, which the one who
/// builds there made, for a file that is the caller's own. A build
/// script can read a mode and copy it, and anything recorded for
/// one is compared bit for bit. Managed commands require all the
/// bits for compilers too, including code a macro runs inside rustc.
fn same_mode(recorded: u16, seen: &Seen, root: u8, compiler: bool) -> bool {
    recorded == seen.mode
        || (compiler
            && seen.owned
            && matches!(root, WORK | crate::roots::TARGET)
            && recorded & OWNER == seen.mode & OWNER
            && !crate::admission::exact_only())
}

/// Whether a directory is to whoever asks now what a record's says it
/// was. One in the target directory that held nothing but the build's own
/// files when a compiler listed it is made anew wherever the build is put
/// back, under the mask of whoever puts it back, and nothing is recorded
/// of it but that its files were there. What its mode lets others do is
/// the mask it was made under, in the target the record was made in as
/// in this one: an earlier command of another mask may have made it.
fn same_directory_mode(dir: &Directory, seen: &Seen, root: u8, compiler: bool) -> bool {
    same_mode(dir.mode, seen, root, compiler || dir.generated)
}

/// Whether a directory's mode is one that making it gives its owner
/// under any mask that leaves the owner everything: nothing set that a
/// mask does not decide.
pub fn as_its_owner_made_it(mode: u16) -> bool {
    mode & OWNER == 0o700
}

// A placed target input and its original name can resolve to the
// same path. One check normalizes roots and incremental archive names,
// the other checks the raw bytes. Neither proves executability.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DigestUse {
    Placed,
    Raw,
    Program,
}

impl DigestUse {
    fn for_input(input: &Input) -> Self {
        if matches!(input.state, State::Program(..)) {
            Self::Program
        } else if input.root == crate::roots::TARGET && !matches!(input.state, State::Update(..)) {
            Self::Placed
        } else {
            Self::Raw
        }
    }
}

impl Seen {
    /// Replacing a path by rename cannot reproduce the effects of a
    /// script that truncates a file through one of several names.
    fn shared_script_file(&self, input: &Input, manifest: &Manifest) -> bool {
        self.links > 1
            && self.kind == Kind::File
            && input.root == crate::roots::TARGET
            // New Cargo versions put compiler metadata below build/…/out
            // too. Check who wrote the output.
            && manifest.output_at(input.root, &input.path).is_some_and(Output::needs_single_link)
    }
}

impl<'a> Here<'a> {
    // A diagnostic can name a public location, never an arbitrary component
    // of the observed path. Match the command's own search paths in memory.
    // These labels say where a listing changed, not what was searched for.
    fn directory_label(&self, path: &Path) -> String {
        if !path.is_absolute() || crate::mount::has_parent(path) {
            return "unresolved path".into();
        }
        const PUBLIC: &[&str] = &[
            "/",
            "/bin",
            "/sbin",
            "/lib",
            "/lib64",
            "/usr",
            "/usr/bin",
            "/usr/sbin",
            "/usr/lib",
            "/usr/lib64",
            "/usr/lib/x86_64-linux-gnu",
            "/usr/lib/aarch64-linux-gnu",
            "/usr/include",
            "/usr/share",
            "/usr/local",
            "/usr/local/bin",
            "/usr/local/sbin",
            "/usr/local/lib",
            "/usr/local/lib64",
            "/usr/local/include",
            "/opt",
            "/etc",
            "/etc/ld.so.conf.d",
            "/tmp",
            "/var",
            "/var/tmp",
            "/run",
            "/proc",
            "/sys",
            "/dev",
        ];
        if let Some(public) = PUBLIC.iter().find(|p| path == Path::new(p)) {
            return (*public).into();
        }
        let absolute = |key: &str| {
            self.env
                .get(OsStr::new(key))
                .map(Path::new)
                .filter(|p| p.is_absolute())
        };
        for key in ["LIBCLANG_PATH", "CLANG_PATH", "LLVM_CONFIG_PATH"] {
            if let Some(value) = absolute(key) {
                if value == path {
                    return key.into();
                }
                if value.parent() == Some(path) {
                    return format!("parent of {key}");
                }
            }
        }
        if let Some(at) = self.path.iter().position(|dir| dir == path) {
            return format!("PATH entry {}", at + 1);
        }
        for key in [
            "LD_LIBRARY_PATH",
            "LIBRARY_PATH",
            "CPATH",
            "C_INCLUDE_PATH",
            "CPLUS_INCLUDE_PATH",
            "PKG_CONFIG_PATH",
            "PKG_CONFIG_LIBDIR",
        ] {
            if let Some(value) = self.env.get(OsStr::new(key))
                && let Some(at) = std::env::split_paths(value).position(|dir| dir == path)
            {
                return format!("{key} entry {}", at + 1);
            }
        }
        if self
            .roots
            .path(WORK)
            .is_some_and(|work| work.starts_with(path))
        {
            return "workspace ancestor".into();
        }
        for key in [
            "CARGO_HOME",
            "RUSTUP_HOME",
            "JATO_CACHE_DIR",
            "XDG_CACHE_HOME",
            "TMPDIR",
            "TEMP",
            "TMP",
            "HOME",
        ] {
            if let Some(dir) = absolute(key).filter(|p| path.starts_with(p)) {
                return if path == dir {
                    key.into()
                } else {
                    format!("under {key}")
                };
            }
        }
        if let Some(parent) = PUBLIC
            .iter()
            .filter(|p| **p != "/" && path.starts_with(p))
            .max_by_key(|p| p.len())
        {
            return format!("under {parent}");
        }
        "outside known search paths".into()
    }

    pub fn new(
        roots: &'a Roots,
        env: &'a Env,
        path: &'a [PathBuf],
        width: Option<u16>,
        ansi: bool,
    ) -> Self {
        Self {
            roots,
            env,
            path,
            width,
            ansi,
            compiler: false,
            primary_alike: false,
            elsewhere: false,
            primary_elsewhere: false,
            primary_unasked: false,
            said_elsewhere: false,
            target_dir_said: None,
            target_dir_relative: false,
            seen: HashMap::new(),
        }
    }

    pub fn with_seen(
        roots: &'a Roots,
        env: &'a Env,
        path: &'a [PathBuf],
        width: Option<u16>,
        ansi: bool,
        seen: SeenCache,
    ) -> Self {
        Self {
            roots,
            env,
            path,
            width,
            ansi,
            compiler: false,
            primary_alike: false,
            elsewhere: false,
            primary_elsewhere: false,
            primary_unasked: false,
            said_elsewhere: false,
            target_dir_said: None,
            target_dir_relative: false,
            seen: seen.0,
        }
    }

    pub fn into_seen(self) -> SeenCache {
        SeenCache(self.seen)
    }

    fn examine(&mut self, path: &Path) -> io::Result<Seen> {
        if let Some(seen) = self.seen.get(path) {
            return Ok(seen.clone());
        }
        let seen = inspect(path, self.roots)?;
        self.seen.insert(path.to_owned(), seen.clone());
        Ok(seen)
    }
}

/// The names in a directory that say nothing about what a command found
/// there: those its own outputs are beneath, and the one that leads to the
/// target directory, which is there or not depending on what was built
/// before. `dir` is the directory as a root and a path beneath it, `path`
/// the same directory in full.
pub fn own_names<'a>(
    dir: (u8, &Path),
    path: &Path,
    outputs: impl Iterator<Item = (u8, &'a Path)>,
    roots: &Roots,
) -> Vec<OsString> {
    let first = |rest: &Path| rest.components().next().map(|c| c.as_os_str().to_owned());
    let mut own: Vec<OsString> = outputs
        .filter(|(root, _)| *root == dir.0)
        .filter_map(|(_, output)| first(output.strip_prefix(dir.1).ok()?))
        .collect();
    let target = roots.path(crate::roots::TARGET);
    own.extend(target.and_then(|target| first(target.strip_prefix(path).ok()?)));
    own.sort();
    own.dedup();
    own
}

pub(crate) type OutputNames<'a> = HashMap<(u8, &'a Path), HashSet<&'a OsStr>>;

/// The names in a directory, without the sorted names in `own`.
pub fn list(dir: &Path, own: &[OsString]) -> io::Result<Digest> {
    list_excluding(dir, |name| {
        own.binary_search_by(|n| n.as_os_str().cmp(name)).is_ok()
    })
}

/// The names in a directory that holds nothing of the command's own, known
/// by its stamp as a file's bytes are: whatever comes, goes or gets another
/// name in it changes the stamp. On Btrfs whoever opens or reads a directory
/// has it to himself, and every result of a compiler was made after a look
/// at the one with its toolchain's libraries. 75 threads of one lookup were
/// seen waiting for that one directory.
fn list_known(
    dir: &Path,
    stamp: Option<Stamp>,
    stamps: &crate::stamps::StampCache,
    shared: Option<&crate::cas::SharedStamps>,
) -> io::Result<Digest> {
    // One that may still change without a new stamp is read every time.
    let key = stamp
        .filter(|stamp| crate::stamps::stamp_at_rest(*stamp))
        .map(crate::stamps::listing_key);
    if let Some(known) = key.and_then(|key| {
        shared
            .and_then(|shared| shared.get(&key))
            .or_else(|| stamps.get(&key))
    }) {
        return Ok(known);
    }
    let names = list(dir, &[])?;
    // As it was before it was read, or the names are nobody's.
    if let (Some(key), Some(before)) = (key, stamp)
        && fs::metadata(dir).is_ok_and(|now| Stamp::of(&now) == before)
    {
        if let Some(shared) = shared {
            shared.put(key, names);
        }
        stamps.put(&key, names);
    }
    Ok(names)
}

fn list_excluding(dir: &Path, own: impl Fn(&OsStr) -> bool) -> io::Result<Digest> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if !own(&name) {
            names.push(ListedEntry::read(&entry, name)?);
        }
    }
    Ok(listing_digest(names))
}

fn inspect(path: &Path, roots: &Roots) -> io::Result<Seen> {
    let (meta, link) = match fs::symlink_metadata(path) {
        Ok(m) if m.is_symlink() => {
            let target = fs::read_link(path)?;
            let link = roots.mark_os(target.as_os_str()).into_owned();
            (crate::observe::led_to(path), Some(link))
        }
        other => (other, None),
    };
    Ok(match meta {
        Ok(meta) => Seen {
            link,
            kind: kind_of(&meta),
            stamp: Some(Stamp::of(&meta)),
            mode: crate::observe::file_mode(&meta),
            owned: meta.uid() == unsafe { libc::geteuid() },
            links: meta.nlink(),
            digest: None,
        },
        Err(e) => Seen {
            link,
            kind: Kind::lookup_error(&e).ok_or(e)?,
            stamp: None,
            mode: 0,
            owned: false,
            links: 0,
            digest: None,
        },
    })
}

fn examine_readonly(path: &Path, roots: &Roots) -> Result<Seen, String> {
    inspect(path, roots).map_err(|e| format!("{} cannot be examined: {e}", path.display()))
}

/// Count the caller as one reader. On medium builds four readers
/// already keep up with much larger groups. Reserve the full pool
/// for the many thousands of inputs in a large workspace.
fn input_threads(inputs: usize, available: usize) -> usize {
    let limit = if inputs < 2_048 { 4 } else { 24 };
    inputs.div_ceil(256).min(available).clamp(1, limit)
}

impl Manifest {
    /// Whether the compilers of this build made their files under `mask`.
    pub(crate) fn made_under(&self, mask: u32) -> bool {
        let mut wrote = self.parts.iter().flat_map(|part| &part.outputs);
        wrote.all(|&at| self.outputs[at as usize].fits_umask(mask))
    }

    /// Translate every output's recorded permission bits from `from_mask` to
    /// `to_mask`. Returns `false` (leaving `self.outputs` unchanged) if any
    /// output has custom permissions, special bits, or either mask clears
    /// owner bits.
    pub fn remap_outputs_for_umask(&mut self, from_mask: u32, to_mask: u32) -> bool {
        if from_mask == to_mask {
            return true;
        }
        if !self
            .outputs
            .iter()
            .all(|out| Output::remap_mode_for_umask(out.mode, from_mask, to_mask).is_some())
        {
            return false;
        }
        for out in &mut self.outputs {
            out.mode =
                Output::remap_mode_for_umask(out.mode, from_mask, to_mask).expect("checked above");
        }
        true
    }

    /// This record with the modes and target `.rmeta` hard-link counts that
    /// are here, where it answers for a compiler although they are others
    /// than it says (`same_mode`, `same_links`): a directory of a target
    /// that was made under another mask, a library another checkout's
    /// compiler wrote, or metadata whose link count changed while Cargo
    /// finished its producer. `None` where it already says what is here.
    /// Whoever takes a compiler's record in as part of its own, a build or
    /// a build script, compares what the parts say with one another and is
    /// itself compared bit for bit and by exact link count afterwards:
    /// there the part has to say what was found, and not what whoever made
    /// it found elsewhere. Nothing is restated that a lookup would not let
    /// pass.
    pub fn with_the_modes_here(&self, roots: &Roots) -> Option<Self> {
        let mut restated: Option<Self> = None;
        let mut path = PathBuf::new();
        for (index, input) in self.inputs.iter().enumerate() {
            let (recorded_mode, recorded_links, kind) = match &input.state {
                State::Dir(_, dir) => (dir.mode, None, Kind::Dir),
                State::File(_, mode, links) => (*mode, Some(*links), Kind::File),
                State::Probed(Some(file)) => (file.mode, Some(file.links), Kind::File),
                State::Program(_, mode, _) | State::Update(_, mode, _) => (*mode, None, Kind::File),
                _ => continue,
            };
            let root = effective_root(input, roots);
            if !matches!(root, WORK | crate::roots::TARGET)
                || !roots.join_into(input.root, &input.path, &mut path)
            {
                continue;
            }
            let Ok(seen) = inspect(&path, roots) else {
                continue;
            };
            if seen.kind != kind || seen.link != input.link {
                continue;
            }
            let restate_mode =
                seen.mode != recorded_mode && same_mode(recorded_mode, &seen, root, true);
            let restate_links = recorded_links.is_some_and(|recorded| {
                seen.links != recorded && same_links(recorded, &seen, input, roots, true)
            });
            if !restate_mode && !restate_links {
                continue;
            }
            let state = &mut restated.get_or_insert_with(|| self.clone()).inputs[index].state;
            match state {
                State::Dir(_, dir) if restate_mode => dir.mode = seen.mode,
                State::File(_, mode, links) => {
                    if restate_mode {
                        *mode = seen.mode;
                    }
                    if restate_links {
                        *links = seen.links;
                    }
                }
                State::Probed(Some(file)) => {
                    if restate_mode {
                        file.mode = seen.mode;
                    }
                    if restate_links {
                        file.links = seen.links;
                    }
                }
                State::Program(_, mode, _) | State::Update(_, mode, _) if restate_mode => {
                    *mode = seen.mode;
                }
                _ => {}
            }
        }
        restated
    }

    /// A build script may write outside its OUT_DIR. Do not force a
    /// rerun or restore files after a link redirected any saved output.
    pub(crate) fn target_outputs_avoid_symlinks(&self, target: &Path) -> bool {
        let files = || {
            self.outputs
                .iter()
                .filter(|out| out.root == crate::roots::TARGET)
                .map(|out| out.path.as_path())
        };
        crate::target_cleanup::check_parents(Some(target), files()).is_ok()
            && !files().any(|rel| target.join(rel).is_symlink())
    }

    /// A previous deletion never authorizes removing a new file. Only
    /// replay it when the name is still absent, including dangling links.
    pub fn removals_hold(&self, roots: &Roots) -> bool {
        self.removals_hold_beside(roots, &HashMap::new())
    }

    /// The last successful compilation may also have removed the
    /// diagnostics that a failed compilation since then wrote again.
    pub(crate) fn removals_hold_beside(
        &self,
        roots: &Roots,
        diagnostics: &HashMap<u32, usize>,
    ) -> bool {
        self.removed.iter().all(|(root, rel)| {
            if *root == crate::roots::TARGET
                && diagnostics.keys().any(|&at| self.inputs[at as usize].path == *rel)
            {
                return true;
            }
            roots.join(*root, rel).is_some_and(|path| {
                matches!(std::fs::symlink_metadata(path), Err(e) if e.kind() == io::ErrorKind::NotFound)
            })
        })
    }

    /// Whether a search upward from `work` finds what each recorded one
    /// found. `named` says what has a name of its own in this environment.
    fn walks_hold(&self, work: &Path, named: impl Fn(&Path) -> bool) -> Result<(), String> {
        for walk in &self.walks {
            let mut found = Vec::new();
            let mut reached = false;
            for dir in work.ancestors().skip(1) {
                let here = dir.join(&walk.name);
                if !named(&here) && fs::symlink_metadata(&here).is_ok() {
                    found.push(here);
                }
                if dir == walk.top {
                    reached = true;
                    break;
                }
            }
            if !reached {
                return Err(format!(
                    "this workspace is not below {}, as far up as {} was looked for",
                    walk.top.display(),
                    walk.name.display()
                ));
            }
            if let Some(extra) = found.iter().find(|here| !walk.found.contains(here)) {
                return Err(format!("{} is above this workspace", extra.display()));
            }
            if let Some(missing) = walk.found.iter().find(|there| !found.contains(there)) {
                return Err(format!("{} is not above this workspace", missing.display()));
            }
        }
        Ok(())
    }

    /// Whether everything this manifest records holds here. An error says
    /// what does not.
    pub fn holds(&self, here: &mut Here<'_>, store: &mut Store) -> Result<(), String> {
        self.holds_detailed(here, store).map_err(|(why, _)| why)
    }

    fn ordered_inputs(&self) -> impl Iterator<Item = (usize, &Input)> {
        // What is in the workspace changes most often, and what is outside
        // both roots least. Looking in that order finds a change soonest.
        let by_root = |root: u8| {
            self.inputs
                .iter()
                .enumerate()
                .filter(move |(_, input)| input.root == root)
        };
        by_root(crate::roots::WORK)
            .chain(by_root(crate::roots::TARGET))
            .chain(by_root(crate::roots::ABSOLUTE))
            .chain(by_root(crate::roots::ORIGINAL))
    }

    pub(crate) fn holds_detailed(&self, here: &mut Here<'_>, store: &mut Store) -> HoldResult {
        self.settled(here).map_err(|why| (why, None))?;
        // On whole builds the read-only check avoids keeping a path and
        // observation for each input of a hit. Leave small compiler and
        // script lookups on the serial path, which saves those observations
        // for subsequent candidates.
        if self.inputs.len() >= 2_048 || (self.inputs.len() >= 512 && self.is_build_manifest()) {
            return self.holds_parallel(here, store);
        }
        for (position, input) in self.ordered_inputs() {
            self.as_recorded(input, here, store)
                .map_err(|(why, change)| {
                    (why, Some(InputMismatch::new(input, change, position)))
                })?;
        }
        Ok(())
    }

    /// A compiler saw a missing archive with an active writer. Find any
    /// others to wait for, or return the first independent mismatch that
    /// makes waiting pointless. Always recheck after waiting, even if the
    /// first archive appeared between the parallel and serial checks.
    pub(crate) fn missing_in_flight_rlibs(
        &self,
        here: &mut Here<'_>,
        store: &mut Store,
        first: &Path,
        pending: impl Fn(&Path) -> bool,
    ) -> HoldResult<Vec<PathBuf>> {
        self.settled(here).map_err(|why| (why, None))?;
        let mut waiting = vec![first.to_path_buf()];
        for (position, input) in self.ordered_inputs() {
            let Err((why, change)) = self.as_recorded(input, here, store) else {
                continue;
            };
            if change == Changed::Removed
                && let Some(rel) = rlib_in_target(input, here.roots)
                && pending(rel)
            {
                if !waiting.iter().any(|p| p == rel) {
                    waiting.push(rel.to_path_buf());
                }
                continue;
            }
            return Err((why, Some(InputMismatch::new(input, change, position))));
        }
        Ok(waiting)
    }

    /// A plain Cargo may have acquired the target while a candidate was
    /// being selected. Recheck its external target inputs under Cargo's lock
    /// using fresh filesystem observations. A partial restore can leave a
    /// build script and its replaced input for Cargo to handle together.
    /// A new file at a previously empty path is stricter. Leave it for
    /// a rerun only in place, after verifying every retained output.
    pub(crate) fn check_target(
        &self,
        roots: &Roots,
        store: &mut Store,
        leave: Option<&[bool]>,
        in_place: bool,
    ) -> Result<(), InputMismatch> {
        self.check_target_beside(roots, store, leave, in_place, &HashMap::new())
    }

    /// The caller checks that each unit with new diagnostics is made
    /// again. Check the new file itself here under the profile locks.
    pub(crate) fn check_target_beside(
        &self,
        roots: &Roots,
        store: &mut Store,
        leave: Option<&[bool]>,
        in_place: bool,
        diagnostics: &HashMap<u32, usize>,
    ) -> Result<(), InputMismatch> {
        let env = Env::new();
        let mut here = Here::new(roots, &env, &[], None, false);
        let mut replaced = None;
        self.inputs
            .iter()
            .enumerate()
            .filter(|(_, input)| input.root == crate::roots::TARGET)
            .try_for_each(|(position, input)| {
                let Err((_, change)) = self.as_recorded(input, &mut here, store) else {
                    return Ok(());
                };
                let index = position as u32;
                let mismatch = || InputMismatch::new(input, change, position);
                if in_place
                    && change == Changed::Added
                    && diagnostics.contains_key(&index)
                    && roots.join(input.root, &input.path).is_some_and(|path| {
                        crate::target_cleanup::link_free_metadata(&path)
                            .is_some_and(|m| m.is_file() && m.nlink() == 1)
                    })
                {
                    return Ok(());
                }
                let Some(leave) = leave else {
                    return Err(mismatch());
                };
                if input.state != State::Replaced {
                    if self.read.binary_search(&index).is_ok()
                        || self.strays.binary_search(&index).is_ok()
                    {
                        return Err(mismatch());
                    }
                    // A script can inspect yesterday's archive before
                    // assembling a new one. Keep the live input in place
                    // only if we omit both its writer and that exact output.
                    let rerun = match (&input.state, change) {
                        (State::Program(..), _) => true,
                        (State::File(_, _, 1), Changed::Contents(_))
                        | (State::Absent | State::RequiresAbsence, Changed::Added)
                            if (in_place || change != Changed::Added)
                                && input.link.is_none()
                                && Self::is_build_script_out_path(&input.path) =>
                        {
                            replaced
                                .get_or_insert_with(|| {
                                    self.script_rerun_inputs(leave)
                                        .into_iter()
                                        .map(|i| self.outputs[i].path.as_path())
                                        .collect::<HashSet<_>>()
                                })
                                .contains(input.path.as_path())
                                && roots.join(input.root, &input.path).is_some_and(|path| {
                                    crate::target_cleanup::link_free_metadata(&path)
                                        .is_some_and(|m| m.is_file() && m.nlink() == 1)
                                })
                        }
                        _ => false,
                    };
                    if !rerun {
                        return Err(mismatch());
                    }
                }
                // Nothing retained may have examined the old input.
                let mut scripts = self.scripts.iter().filter(|s| s.inputs.contains(&index));
                if scripts.next().is_some_and(|s| leave[s.program as usize])
                    && scripts.all(|s| leave[s.program as usize])
                    && !self
                        .parts
                        .iter()
                        .filter(|p| p.inputs.contains(&index))
                        .any(|p| p.outputs.iter().any(|&o| !leave[o as usize]))
                {
                    return Ok(());
                }
                Err(mismatch())
            })
    }

    /// What an input was found to be, in words, and which it is.
    pub(crate) fn names_mismatch(&self, mismatch: &InputMismatch) -> (String, PathBuf) {
        let input = &self.inputs[mismatch.position];
        (mismatch.to_string(), input.path.clone())
    }

    /// Only directories the command listed need exclusions. A large build
    /// often lists workspace sources but writes thousands of target files.
    /// Borrow names from the manifest and avoid a linear scan per sibling.
    pub(crate) fn index_dir_own(&self) -> OutputNames<'_> {
        let mut by_dir = OutputNames::new();
        let mut listed = [false; 256];
        for input in &self.inputs {
            if matches!(
                input.state,
                State::Dir(Some(_), _) | State::SuppliedDirectory(_)
            ) {
                listed[usize::from(input.root)] = true;
                by_dir
                    .entry((input.root, input.path.as_path()))
                    .or_default();
            }
        }
        if !by_dir.is_empty() {
            for out in &self.outputs {
                if !listed[usize::from(out.root)] {
                    continue;
                }
                let mut cur = out.path.as_path();
                while let Some(parent) = cur.parent() {
                    if let Some(names) = by_dir.get_mut(&(out.root, parent))
                        && let Some(name) = cur.file_name()
                        && !names.insert(name)
                    {
                        // The earlier descendant covered the same ancestors.
                        break;
                    }
                    cur = parent;
                }
            }
        }
        by_dir
    }

    /// Parallel input check for large manifests. Checks `WORK` inputs first so
    /// workspace edits fail fast without touching `TARGET` or `ABSOLUTE`,
    /// probing the lock-free mmap `StampCache` directly from every worker.
    fn holds_parallel(&self, here: &mut Here<'_>, store: &mut Store) -> HoldResult {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let dir_own = self.index_dir_own();
        let mut work_wave: Vec<usize> = Vec::new();
        let mut rest_wave: Vec<usize> = Vec::new();
        for (i, input) in self.inputs.iter().enumerate() {
            if input.root == crate::roots::WORK {
                work_wave.push(i);
            }
        }
        for root in [
            crate::roots::TARGET,
            crate::roots::ABSOLUTE,
            crate::roots::ORIGINAL,
        ] {
            for (i, input) in self.inputs.iter().enumerate() {
                if input.root == root {
                    rest_wave.push(i);
                }
            }
        }
        let threads = input_threads(
            self.inputs.len(),
            std::thread::available_parallelism().map_or(4, |n| n.get()),
        );
        let dir_own_ref = &dir_own;
        for wave in [&work_wave, &rest_wave] {
            if wave.is_empty() {
                continue;
            }
            let roots = here.roots;
            let compiler = here.compiler;
            let prior_seen = &here.seen;
            let stamps = store.stamps();
            let shared = store.shared_stamps().map(|s| s.as_ref());
            let next = AtomicUsize::new(0);
            let failed = AtomicBool::new(false);
            let chunk = 64usize;
            type Lane = (Option<(usize, String, Changed)>, u64);
            let lanes: Vec<Lane> =
                crate::parallel::share(threads.min(wave.len().div_ceil(chunk)), || {
                    let mut err = None;
                    let mut hashed = 0u64;
                    let mut path_buf = PathBuf::with_capacity(256);
                    loop {
                        if failed.load(Ordering::Relaxed) {
                            break;
                        }
                        let start = next.fetch_add(chunk, Ordering::Relaxed);
                        if start >= wave.len() {
                            break;
                        }
                        let end = (start + chunk).min(wave.len());
                        for (pos, &idx) in wave.iter().enumerate().take(end).skip(start) {
                            if failed.load(Ordering::Relaxed) {
                                break;
                            }
                            let input = &self.inputs[idx];
                            match self.check_readonly(
                                input,
                                roots,
                                prior_seen,
                                stamps,
                                shared,
                                dir_own_ref,
                                &mut path_buf,
                                None,
                                &mut hashed,
                                compiler,
                            ) {
                                Ok(()) => (),
                                Err((why, change)) => {
                                    failed.store(true, Ordering::Relaxed);
                                    err = Some((pos, why, change));
                                    break;
                                }
                            }
                        }
                    }
                    (err, hashed)
                })
                .ok_or_else(|| ("an input verification worker failed".to_owned(), None))?;
            let mut first_err: Option<(usize, String, Changed)> = None;
            let mut hashed_bytes = 0u64;
            for (err, hashed) in lanes {
                hashed_bytes += hashed;
                if let Some((pos, why, change)) = err
                    && first_err.as_ref().is_none_or(|(p, ..)| pos < *p)
                {
                    first_err = Some((pos, why, change));
                }
            }
            if hashed_bytes > 0 {
                store.count("hashed_bytes", hashed_bytes);
            }
            if let Some((pos, why, change)) = first_err {
                return Err((
                    why,
                    Some(InputMismatch::new(
                        &self.inputs[wave[pos]],
                        change,
                        wave[pos],
                    )),
                ));
            }
        }
        Ok(())
    }

    // A script can depend on Cargo-generated package settings without
    // opening Cargo.toml. Remember only a digest of the parsed file, bound
    // to the bytes observed by Cargo. A missing note leaves scripts to run.
    fn parsed_manifest(
        roots: &Roots,
        input: &Input,
        expected: &Digest,
        old: &Digest,
    ) -> Option<Digest> {
        let path = roots.join(input.root, &input.path)?;
        let bytes = crate::command::read_limited(&path, 1 << 20).ok()?;
        if blake3::hash(&bytes).as_bytes() != expected {
            return None;
        }
        let table = std::str::from_utf8(&bytes)
            .ok()?
            .parse::<toml::Table>()
            .ok()?;
        Some(*blake3::keyed_hash(old, table.to_string().as_bytes()).as_bytes())
    }

    pub(crate) fn remember_manifests(&self, roots: &Roots, store: &Store) {
        for input in self
            .inputs
            .iter()
            .filter(|input| input.root == WORK && input.path.ends_with("Cargo.toml"))
            .take(128)
        {
            if let State::File(digest, _, _) = &input.state {
                let key = blake3::derive_key("jato parsed Cargo manifest v1", digest);
                let kind = crate::index::AUX_KIND_PROBE;
                if store.get_aux(kind, &key).is_none()
                    && let Some(note) = Self::parsed_manifest(roots, input, digest, digest)
                {
                    store.put_aux(kind, &key, &note);
                }
            }
        }
    }

    /// Every input that is not as it was recorded, where everything else
    /// the manifest records holds, but for where it was made. An error
    /// says what else does not, or that more than `most` inputs differ.
    /// The `save_seen` flag controls whether observed path
    /// metadata/digests are merged back into `here.seen` for subsequent
    /// candidates. Set `save_seen = false` on the last candidate to avoid
    /// allocating and inserting tens of thousands of `PathBuf` entries.
    pub fn differences_with_seen(
        &self,
        here: &mut Here<'_>,
        store: &mut Store,
        most: usize,
        save_seen: bool,
    ) -> Result<Vec<Difference>, CheckFailure<String>> {
        self.settled_anywhere(here)?;
        let mut found = if self.inputs.len() >= 512 {
            self.differences_parallel(here, store, most, save_seen)?
        } else {
            let mut found = Vec::new();
            for (at, input) in self.inputs.iter().enumerate() {
                if let Err((why, changed)) = self.as_recorded(input, here, store) {
                    if found.len() == most {
                        return Err(CheckFailure::new(
                            "difference_limit",
                            format!("{why}, and more than {most} other files"),
                        ));
                    }
                    found.push(Difference::new(at as u32, changed));
                }
            }
            found
        };
        if !self.scripts.is_empty() {
            for change in &mut found {
                let input = &self.inputs[change.input as usize];
                if input.root == WORK
                    && input.path.ends_with("Cargo.toml")
                    && let (State::File(old, _, _), Some(new)) = (&input.state, &change.contents)
                {
                    let key = blake3::derive_key("jato parsed Cargo manifest v1", old);
                    change.same_manifest = store
                        .get_aux(crate::index::AUX_KIND_PROBE, &key)
                        .is_some_and(|(_, prior)| {
                            Self::parsed_manifest(here.roots, input, new, old)
                                .is_some_and(|current| current.as_slice() == prior)
                        });
                }
            }
        }
        Ok(found)
    }

    fn differences_parallel(
        &self,
        here: &mut Here<'_>,
        store: &mut Store,
        most: usize,
        save_seen: bool,
    ) -> Result<Vec<Difference>, CheckFailure<String>> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir_own = self.index_dir_own();
        let mut work_wave: Vec<usize> = Vec::new();
        let mut rest_wave: Vec<usize> = Vec::new();
        for (i, input) in self.inputs.iter().enumerate() {
            if input.root == crate::roots::WORK {
                work_wave.push(i);
            } else {
                rest_wave.push(i);
            }
        }
        let threads = input_threads(
            self.inputs.len(),
            std::thread::available_parallelism().map_or(4, |n| n.get()),
        );
        let dir_own_ref = &dir_own;
        let mut all_diffs: Vec<(Difference, String)> = Vec::new();
        for wave in [&work_wave, &rest_wave] {
            if wave.is_empty() || all_diffs.len() > most {
                continue;
            }
            let roots = here.roots;
            let compiler = here.compiler;
            let prior_seen = &here.seen;
            let stamps = store.stamps();
            let shared = store.shared_stamps().map(|s| s.as_ref());
            let next = AtomicUsize::new(0);
            let diff_count = AtomicUsize::new(all_diffs.len());
            let chunk = 64usize;
            type Lane = (Vec<(Difference, String)>, Vec<(PathBuf, Seen)>, u64);
            let lanes: Vec<Lane> =
                crate::parallel::share(threads.min(wave.len().div_ceil(chunk)), || {
                    let mut diffs: Vec<(Difference, String)> = Vec::new();
                    let mut seen_local: Vec<(PathBuf, Seen)> = Vec::new();
                    let mut hashed = 0u64;
                    let mut path_buf = PathBuf::with_capacity(256);
                    loop {
                        if diff_count.load(Ordering::Relaxed) > most {
                            break;
                        }
                        let start = next.fetch_add(chunk, Ordering::Relaxed);
                        if start >= wave.len() {
                            break;
                        }
                        let end = (start + chunk).min(wave.len());
                        for &at in &wave[start..end] {
                            if diff_count.load(Ordering::Relaxed) > most {
                                break;
                            }
                            let input = &self.inputs[at];
                            let sink = save_seen.then_some(&mut seen_local);
                            if let Err((why, changed)) = self.check_readonly(
                                input,
                                roots,
                                prior_seen,
                                stamps,
                                shared,
                                dir_own_ref,
                                &mut path_buf,
                                sink,
                                &mut hashed,
                                compiler,
                            ) {
                                diff_count.fetch_add(1, Ordering::Relaxed);
                                diffs.push((Difference::new(at as u32, changed), why));
                            }
                        }
                    }
                    (diffs, seen_local, hashed)
                })
                .ok_or_else(|| {
                    CheckFailure::new("worker", "an input comparison worker failed".into())
                })?;
            let mut hashed_bytes = 0u64;
            for (diffs, seen_local, hashed) in lanes {
                all_diffs.extend(diffs);
                if save_seen {
                    for (path, seen) in seen_local {
                        here.seen.insert(path, seen);
                    }
                }
                hashed_bytes += hashed;
            }
            if hashed_bytes > 0 {
                store.count("hashed_bytes", hashed_bytes);
            }
        }
        all_diffs.sort_by_key(|(d, _)| d.input);
        if all_diffs.len() > most {
            let why = &all_diffs[most].1;
            return Err(CheckFailure::new(
                "difference_limit",
                format!("{why}, and more than {most} other files"),
            ));
        }
        Ok(all_diffs.into_iter().map(|(d, _)| d).collect())
    }

    /// Existing executables that Cargo published from another selection's
    /// compiler outputs. Cargo can use these programs while an unrelated
    /// package builds or tests. Invalidate rustc's own output to make Cargo
    /// relink if selected; its separate public copy can stay in place.
    pub fn existing_borrowed_programs(&self, roots: &Roots, other: bool) -> HashSet<usize> {
        if self.ours.is_empty() || (!other && self.theirs.is_empty()) {
            return HashSet::new();
        }
        let mut written = HashSet::new();
        let mut borrowed = HashSet::new();
        for (index, part) in self.parts.iter().enumerate() {
            let earlier = other || self.theirs.binary_search(&(index as u32)).is_ok();
            for &at in &part.outputs {
                let output = &self.outputs[at as usize];
                if output.root == crate::roots::TARGET
                    && output.mode & 0o111 != 0
                    && output.size > 0
                {
                    written.insert(at);
                    if earlier {
                        borrowed.insert(output.digest);
                    }
                }
            }
        }
        // Older Cargo also gives a build script a second executable
        // name. That copy is what Cargo runs. Leaving it behind when
        // the script's input changes would defeat the required rerun.
        let scripts: HashSet<_> = self.scripts.iter().map(|s| s.program).collect();
        self.ours
            .iter()
            .copied()
            .filter(|at| {
                let output = &self.outputs[*at as usize];
                output.root == crate::roots::TARGET
                    && output.mode & 0o111 != 0
                    && !written.contains(at)
                    && !scripts.contains(at)
                    && borrowed.contains(&output.digest)
                    && roots
                        .join(output.root, &output.path)
                        .is_some_and(|path| path.symlink_metadata().is_ok())
            })
            .map(|at| at as usize)
            .collect()
    }

    pub(crate) fn is_build_manifest(&self) -> bool {
        self.unparsed_build_tail
            || !self.own.is_empty()
            || !self.parts.is_empty()
            || !self.asked.is_empty()
            || !self.scripts.is_empty()
    }

    /// Keep a script's target-directory probes separate from the
    /// outputs of its parent. A standalone script hit must check the
    /// original directory, even if a later whole build can make it.
    pub fn supplied_in_target(&mut self, roots: &Roots, made: &HashSet<Place>) {
        let Some(target) = roots.path(crate::roots::TARGET) else {
            return;
        };
        for input in &self.inputs {
            if input.root == crate::roots::ORIGINAL
                && let Ok(rel) = input.path.strip_prefix(target)
                && !rel
                    .components()
                    .any(|c| c == std::path::Component::ParentDir)
                && (matches!(input.state, State::Dir(None, _))
                    || matches!(input.state, State::File(..) | State::Probed(..))
                        && made.contains(&(crate::roots::TARGET, rel.to_owned())))
            {
                self.origin_targets
                    .entry(input.path.clone())
                    .or_insert_with(|| target.to_owned());
            }
        }
    }

    fn supplied_here(&self, input: &Input, roots: &Roots) -> bool {
        if input.root != crate::roots::ORIGINAL || input.link.is_some() {
            return false;
        }
        let Some(target) = self.origin_targets.get(&input.path) else {
            return false;
        };
        if Some(target.as_path()) != roots.path(crate::roots::TARGET) {
            return false;
        }
        match &input.state {
            State::File(..) | State::Probed(..) => true,
            State::Dir(None, _) => {
                let Ok(rel) = input.path.strip_prefix(target) else {
                    return false;
                };
                // Outputs are sorted by root and path. A directory
                // probe is covered only by a file below that directory.
                let at = self
                    .outputs
                    .partition_point(|o| (o.root, o.path.as_path()) <= (crate::roots::TARGET, rel));
                self.outputs
                    .get(at)
                    .is_some_and(|o| o.root == crate::roots::TARGET && o.path.starts_with(rel))
            }
            _ => false,
        }
    }

    fn is_legacy_own_jato_input(&self, input: &Input, joined: &Path) -> bool {
        self.is_build_manifest()
            && (input.root == crate::roots::ABSOLUTE
                || (input.root == crate::roots::WORK && input.path.starts_with("..")))
            && crate::roots::is_own_jato_path(joined)
    }

    /// The marks of directories below the top of the target directory
    /// that a Cargo made for itself, each with its directory. Cargo
    /// writes one only into a directory it makes, so it goes where the
    /// directory goes: it is never taken out of a directory that stays,
    /// and is put back wherever anything else below it is. A file of
    /// that name which a compiler or a build script of the build wrote
    /// is that one's like any other.
    pub(crate) fn inner_marks(&self) -> Vec<(usize, &Path)> {
        let named = |output: &&Output| {
            output.root == crate::roots::TARGET
                && output.path.file_name() == Some(OsStr::new("CACHEDIR.TAG"))
        };
        if !self.outputs.iter().any(|output| named(&output)) {
            return Vec::new();
        }
        let theirs: HashSet<u32> = self
            .parts
            .iter()
            .flat_map(|part| &part.outputs)
            .chain(self.scripts.iter().flat_map(|script| &script.outputs))
            .copied()
            .collect();
        self.outputs
            .iter()
            .enumerate()
            .filter(|(at, output)| named(output) && !theirs.contains(&(*at as u32)))
            .filter_map(|(at, output)| Some((at, output.path.parent()?)))
            .filter(|(_, dir)| !dir.as_os_str().is_empty())
            .collect()
    }

    /// What goes before a build script runs again of the files its last
    /// run had looked at and then replaced.
    ///
    /// Such a file is no output of the record: nothing says what the bytes
    /// were read for that were there first, and it stayed where it was.
    /// What a Cargo of the script's keeps for itself is what that run left
    /// all the same, and goes with everything else the run wrote. Found
    /// there once more it would be read and written anew, and the next
    /// record would say the same of it, for as long as what that Cargo
    /// writes there is another thing each time: what a build script of its
    /// own printed names what its compilers said in the order they
    /// finished. That holds for every such file the run is known to
    /// have left. Without that evidence, keep everything in OUT_DIR:
    /// even a path shaped like a transcript can be the script's own.
    /// Outside OUT_DIR only a nested Cargo can have a replaced input
    /// in the target. Its transcripts go with their units as before.
    ///
    /// The Cargo of a script in `light` finds what it holds in its place,
    /// these files too where they are known. What it keeps of a unit that
    /// is among the parts made `again` goes. A file of the script's own,
    /// an archive it reads before it writes it anew, stays in its output
    /// directory, as it does where the record says what was there first.
    pub(crate) fn replaced_and_gone(
        &self,
        runs: impl Fn(&Script) -> bool,
        left: &[crate::command::LeftFile],
        light: &[u32],
        again: &[bool],
    ) -> Vec<&Path> {
        let mut units: Option<HashSet<(&Path, &[u8])>> = None;
        let mut gone = Vec::new();
        for (at, script) in self.scripts.iter().enumerate() {
            if !runs(script) {
                continue;
            }
            let light = light.binary_search(&(at as u32)).is_ok();
            for &index in &script.inputs {
                let input = &self.inputs[index as usize];
                if input.root != crate::roots::TARGET
                    || input.state != State::Replaced
                    || input.link.is_some()
                {
                    continue;
                }
                let printed = crate::command::script_transcript(&input.path).is_some();
                // The sealed files are in input order. Only their
                // observed writer distinguishes a nested Cargo's files
                // from a script's own under the same names.
                let cargo = match left.binary_search_by_key(&index, |file| file.at) {
                    Ok(i) => left[i].nested_cargo,
                    Err(_) => printed && !Self::is_build_script_out_path(&input.path),
                };
                if !cargo || (!printed && !crate::command::is_nested_cargo_metadata(&input.path)) {
                    continue;
                }
                let goes = if light {
                    let units = units.get_or_insert_with(|| self.units_of(again));
                    let mut made_again = false;
                    crate::command::units_at_any_depth(&input.path, |profile, hash| {
                        made_again |= units.contains(&(profile, hash));
                    });
                    made_again
                } else {
                    true
                };
                if goes {
                    gone.push(input.path.as_path());
                }
            }
        }
        gone
    }

    /// The units these parts wrote for, by the profile directory and the
    /// unit's hash, at whatever depth below the target.
    fn units_of(&self, parts: &[bool]) -> HashSet<(&Path, &[u8])> {
        let mut units = HashSet::new();
        for (part, _) in self.parts.iter().zip(parts).filter(|(_, wanted)| **wanted) {
            for &at in &part.outputs {
                let out = &self.outputs[at as usize];
                if out.root == crate::roots::TARGET {
                    crate::command::units_at_any_depth(&out.path, |profile, hash| {
                        units.insert((profile, hash));
                    });
                }
            }
        }
        units
    }

    /// A build script may inspect a file it then replaces. If the
    /// script must run again, leave that live input where it was.
    /// Its new result cannot inherit the omitted output.
    pub(crate) fn script_rerun_inputs(&self, leave: &[bool]) -> HashSet<usize> {
        let mut keep = HashSet::new();
        for script in &self.scripts {
            if !leave[script.program as usize] {
                continue;
            }
            let read: HashSet<&Path> = script
                .inputs
                .iter()
                .filter_map(|&index| {
                    let input = &self.inputs[index as usize];
                    (input.root == crate::roots::TARGET
                        && Self::is_build_script_out_path(&input.path))
                    .then_some(input.path.as_path())
                })
                .collect();
            if !read.is_empty() {
                for &i in &script.outputs {
                    let i = i as usize;
                    let o = &self.outputs[i];
                    if leave[i] && o.root == crate::roots::TARGET && read.contains(o.path.as_path())
                    {
                        keep.insert(i);
                    }
                }
            }
        }
        keep
    }

    pub(crate) fn output_at(&self, root: u8, path: &Path) -> Option<&Output> {
        if let Ok(idx) = self
            .outputs
            .binary_search_by(|o| (o.root, o.path.as_path()).cmp(&(root, path)))
        {
            return Some(&self.outputs[idx]);
        }
        self.outputs
            .iter()
            .find(|o| o.root == root && o.path == path)
    }

    /// The compiler must still own exactly the bytes read by an
    /// archiver or other child after the old object was removed.
    pub(crate) fn check_repopulated_files(
        &self,
        roots: &Roots,
        report: &crate::observe::Report,
        files: &HashMap<Place, &Output>,
    ) -> Result<(), String> {
        for ((root, rel), old) in files {
            let path = roots.join(*root, rel).ok_or("missing output root")?;
            let matches = self.output_at(*root, rel).is_some_and(|out| {
                out.digest == old.digest
                    && out.encoding == old.encoding
                    && out.mode & 0o7777 == old.mode & 0o7777
            });
            if !matches
                || !fs::symlink_metadata(&path).is_ok_and(|meta| {
                    meta.is_file()
                        && meta.nlink() == 1
                        && report.paths.get(&path).is_some_and(|a| {
                            !a.appeared
                                || a.reappearance().is_some_and(|(_, stamp)| {
                                    stamp == crate::observe::Stamp::of(&meta)
                                })
                        })
                })
            {
                return Err(format!(
                    "an object changed after its compiler returned at {}",
                    path.display()
                ));
            }
        }
        Ok(())
    }

    /// A prior listing excludes output names on lookup. Before excluding
    /// any recreated files, require one guard per original entry and
    /// refuse additional outputs. Other names must still match the listing.
    pub(crate) fn check_recreated_directories(
        &self,
        roots: &Roots,
        report: &crate::observe::Report,
        dirs: &[PathBuf],
        repopulated: &HashMap<Place, &Output>,
        generated: &OutputNames<'_>,
    ) -> Result<(), String> {
        use crate::roots::TARGET;
        if !repopulated.is_empty() {
            let listed: HashSet<_> = dirs.iter().map(PathBuf::as_path).collect();
            for (root, rel) in repopulated.keys() {
                if *root != TARGET || rel.parent().is_none_or(|p| !listed.contains(p)) {
                    return Err(format!(
                        "a compiler replaced {} without a checked parent directory",
                        rel.display()
                    ));
                }
            }
        }
        if dirs.is_empty() {
            return Ok(());
        }
        let guarded: HashSet<_> = self
            .inputs
            .iter()
            .filter(|i| {
                i.root == TARGET && i.link.is_none() && matches!(i.state, State::File(_, _, 1))
            })
            .map(|i| i.path.as_path())
            .collect();
        for dir in dirs {
            let path = roots.join(TARGET, dir).ok_or("missing target directory")?;
            let valid = report.paths.get(&path).is_some_and(|parent| {
                let Some(old) = &parent.listing else {
                    return false;
                };
                let Some(names) = generated.get(&(TARGET, dir.as_path())) else {
                    return false;
                };
                names.len() == old.len()
                    && old.iter().all(|entry| {
                        entry.kind == libc::DT_REG
                            && names.contains(entry.name.as_os_str())
                            && guarded.contains(dir.join(&entry.name).as_path())
                            && report.paths.get(&path.join(&entry.name)).is_some_and(|a| {
                                a.kind == Kind::File
                                    && a.tried_removal
                                    && ((a.written
                                        && a.created
                                        && !a.removed
                                        && !a.appeared
                                        && a.wrote == parent.wrote)
                                        || repopulated
                                            .contains_key(&(TARGET, dir.join(&entry.name))))
                                    && !a.read
                                    && !a.executed
                                    && a.origin.is_none()
                                    && a.link.is_none()
                                    && a.by == parent.by
                            })
                    })
            });
            if !valid {
                let writer = report
                    .paths
                    .get(&path)
                    .and_then(|a| a.writer.as_deref())
                    .unwrap_or("a script");
                return Err(format!(
                    "{writer} replaced {} without checking each original entry",
                    path.display()
                ));
            }
        }
        Ok(())
    }

    /// Whether a `TARGET`-relative path sits strictly inside a Cargo build
    /// script's `OUT_DIR` (`<profile>/build/<pkg>[-|/]<hash>/out/...`).
    pub fn is_build_script_out_path(rel: &Path) -> bool {
        let mut saw_build = false;
        let mut saw_out = false;
        let mut has_child_after_out = false;
        for comp in rel.components() {
            let std::path::Component::Normal(name) = comp else {
                return false;
            };
            if saw_out {
                has_child_after_out = true;
                break;
            }
            if saw_build && name == OsStr::new("out") {
                saw_out = true;
            } else if name == OsStr::new("build") {
                saw_build = true;
            }
        }
        saw_build && saw_out && has_child_after_out
    }

    /// The output of this manifest's own that stands where `input` was
    /// recorded as missing: a file in the target directory that a part of
    /// the build looked for, did not find, and then wrote.
    ///
    /// A script's conditional probe in OUT_DIR must still find the name
    /// free. A Cargo that a build script starts, with a target directory
    /// of its own inside this one, also looks for files it
    /// keeps there before it writes it (`.rustc_info.json`, a unit's
    /// fingerprint, the program it links into place). A build from nothing
    /// records each as missing and as an output. In a target directory that
    /// holds such a file exactly as this record would put it back (bytes and
    /// mode, text compared with marks for the roots), putting the record
    /// back leaves what a build from nothing leaves. Any other file there
    /// still misses.
    /// Whether `input` says of a file this result wrote that its name was
    /// free, and the file is one rustc keeps the debugging information of
    /// a codegen unit in. rustc takes such a name away before it puts the
    /// unit's file there and goes by nothing of what it found: in an empty
    /// target directory the name was free, and where the crate was
    /// compiled before it holds what that compilation left, for a unit
    /// that was made again since with other bytes. A compiler makes the
    /// same of the same sources over either, and the result puts its own
    /// file there as the compiler would. Any other name that had to be
    /// free still has to be, and so has this one for whoever is no
    /// compiler: a build script can go by what it finds.
    fn takes_the_place_of_a_unit_file(&self, input: &Input) -> bool {
        input.root == crate::roots::TARGET
            && input.link.is_none()
            && crate::split_debug::unit_name(&input.path).is_some()
            && self
                .outputs
                .iter()
                .any(|out| out.root == crate::roots::TARGET && out.path == input.path)
    }

    fn own_output_found_absent(&self, input: &Input) -> Option<&Output> {
        if input.root != crate::roots::TARGET
            || input.state != State::Absent
            || input.link.is_some()
        {
            return None;
        }
        self.output_at(crate::roots::TARGET, &input.path)
    }

    #[allow(clippy::too_many_arguments)]
    fn check_readonly(
        &self,
        input: &Input,
        roots: &Roots,
        prior_seen: &HashMap<PathBuf, Seen>,
        stamps: &crate::stamps::StampCache,
        shared: Option<&crate::cas::SharedStamps>,
        dir_own: &OutputNames<'_>,
        path_buf: &mut PathBuf,
        mut seen_local: Option<&mut Vec<(PathBuf, Seen)>>,
        hashed: &mut u64,
        compiler: bool,
    ) -> Result<(), (String, Changed)> {
        let other = |why: String| Err((why, Changed::Otherwise));
        if !roots.join_into(input.root, &input.path, path_buf) {
            return other("it was recorded with a target directory this command lacks".into());
        }
        let path: &Path = path_buf.as_path();
        if self.supplied_here(input, roots) || self.is_legacy_own_jato_input(input, path) {
            return Ok(());
        }
        let from_prior = prior_seen.contains_key(path);
        let mut seen = if let Some(s) = prior_seen.get(path) {
            s.clone()
        } else {
            match examine_readonly(path, roots) {
                Ok(s) => s,
                Err(why) => return other(why),
            }
        };
        let mut push_seen = |s: Seen| {
            if let Some(sink) = seen_local.as_deref_mut()
                && (!from_prior || s.digest.is_some())
            {
                sink.push((path.to_owned(), s));
            }
        };
        if seen.link != input.link {
            push_seen(seen);
            return Err((
                format!("{} is a different link", path.display()),
                Changed::LinkTarget,
            ));
        }
        if seen.shared_script_file(input, self) {
            return Err((
                format!("{} has multiple hard links", path.display()),
                Changed::Links,
            ));
        }
        let changed = || format!("{} changed", path.display());
        match (&input.state, seen.kind) {
            (State::Replaced | State::CreatedDirectory(_), _) => {
                push_seen(seen);
                other(format!(
                    "{} needs its build script to run again",
                    path.display()
                ))
            }
            (State::Failed(a), Kind::Failed(b)) if *a == b => {
                push_seen(seen);
                Ok(())
            }
            (State::Failed(_), _) | (_, Kind::Failed(_)) => {
                push_seen(seen);
                other(format!("{} lookup result changed", path.display()))
            }
            (
                State::Absent | State::RequiresAbsence | State::SuppliedDirectory(_),
                Kind::Absent,
            ) => {
                push_seen(seen);
                Ok(())
            }
            (state, Kind::Absent) if state.is_output_listing() => {
                push_seen(seen);
                Ok(())
            }
            (State::Absent | State::RequiresAbsence, Kind::File)
                if compiler && self.takes_the_place_of_a_unit_file(input) =>
            {
                push_seen(seen);
                Ok(())
            }
            (State::Absent, Kind::File) => {
                let mut why = "the record wrote no file there";
                if let Some(out) = self.own_output_found_absent(input) {
                    let (result, bytes) =
                        crate::cas::holds_readonly(out, path, None, roots, stamps, shared);
                    *hashed += bytes;
                    match result {
                        Ok(()) => {
                            push_seen(seen);
                            return Ok(());
                        }
                        Err(reason) => why = reason,
                    }
                }
                push_seen(seen);
                Err((
                    format!("{} now exists ({why})", path.display()),
                    Changed::Added,
                ))
            }
            (State::Absent | State::RequiresAbsence | State::SuppliedDirectory(_), _) => {
                push_seen(seen);
                Err((
                    format!(
                        "{} now exists ({})",
                        path.display(),
                        input.state.free_name()
                    ),
                    Changed::Added,
                ))
            }
            (_, Kind::Absent) => {
                push_seen(seen);
                Err((format!("{} is gone", path.display()), Changed::Removed))
            }
            (State::Dir(_, dir), Kind::Dir)
                if !same_directory_mode(dir, &seen, effective_root(input, roots), compiler) =>
            {
                push_seen(seen);
                Err((
                    format!("{} changed permissions", path.display()),
                    Changed::Permissions,
                ))
            }
            (State::Dir(None, _), Kind::Dir) => {
                push_seen(seen);
                Ok(())
            }
            (State::Dir(Some(recorded), _), Kind::Dir) => {
                let stamp = seen.stamp;
                push_seen(seen);
                let own = dir_own.get(&(input.root, input.path.as_path()));
                let target_child = roots
                    .path(crate::roots::TARGET)
                    .and_then(|t| t.strip_prefix(path).ok())
                    .and_then(|rest| rest.components().next())
                    .map(|c| c.as_os_str());
                let names = if target_child.is_none() && own.is_none_or(HashSet::is_empty) {
                    list_known(path, stamp, stamps, shared)
                } else {
                    list_excluding(path, |name| {
                        Some(name) == target_child || own.is_some_and(|set| set.contains(name))
                    })
                };
                match names {
                    Ok(names) if names == *recorded => Ok(()),
                    Ok(_) => Err((
                        format!("the entries of {} changed", path.display()),
                        Changed::Entries,
                    )),
                    Err(e) => other(format!("{}: {e}", path.display())),
                }
            }
            (State::Probed(None), Kind::File) => {
                push_seen(seen);
                Ok(())
            }
            (State::Probed(Some(file)), Kind::File) => {
                if !same_links(file.links, &seen, input, roots, compiler) {
                    return Err((
                        format!("the hard-link count of {} changed", path.display()),
                        Changed::Links,
                    ));
                }
                if !same_mode(file.mode, &seen, effective_root(input, roots), compiler) {
                    return Err((
                        format!("the permissions of {} changed", path.display()),
                        Changed::Permissions,
                    ));
                }
                let matched = seen.stamp.is_some_and(|s| s.size == file.size);
                push_seen(seen);
                if matched {
                    Ok(())
                } else {
                    Err((
                        format!("the length of {} changed", path.display()),
                        Changed::Size,
                    ))
                }
            }
            (
                State::File(recorded, mode, links)
                | State::Program(recorded, mode, links)
                | State::Update(recorded, mode, links),
                Kind::File,
            ) => {
                if !same_links(*links, &seen, input, roots, compiler) {
                    return Err((
                        format!("the hard-link count of {} changed", path.display()),
                        Changed::Links,
                    ));
                }
                if !same_mode(*mode, &seen, effective_root(input, roots), compiler) {
                    return Err((
                        format!("the permissions of {} changed", path.display()),
                        Changed::Permissions,
                    ));
                }
                if matches!(input.state, State::Update(..)) && !updatable(path) {
                    return other(format!(
                        "{} can no longer be opened for update",
                        path.display()
                    ));
                }
                let usage = DigestUse::for_input(input);
                let program = usage == DigestUse::Program;
                let digest = match seen.digest {
                    Some((kind, digest)) if kind == usage => digest,
                    _ => {
                        if program && !executable(path) {
                            return other(format!("{} is not executable", path.display()));
                        }
                        let stamp = seen.stamp.unwrap();
                        let res = crate::cas::digest_for_check(
                            path,
                            stamp,
                            usage == DigestUse::Placed,
                            roots,
                            stamps,
                            shared,
                        );
                        let (digest, _learned, bytes) = match res {
                            Ok(v) => v,
                            Err(e) => {
                                push_seen(seen);
                                return other(format!("{}: {e}", path.display()));
                            }
                        };
                        *hashed += bytes;
                        seen.digest = Some((usage, digest));
                        digest
                    }
                };
                push_seen(seen);
                if digest == *recorded {
                    Ok(())
                } else {
                    Err((changed(), Changed::Contents(digest)))
                }
            }
            _ => {
                push_seen(seen);
                other(changed())
            }
        }
    }

    /// Which parts a build that starts from this one has to make again,
    /// given the inputs that differ, and which of those inputs are left
    /// to Cargo. An error is the position of an input whose change leaves
    /// nothing to start from, and why.
    #[cfg(test)]
    pub fn stale_parts(
        &self,
        differences: &[Difference],
        elsewhere: bool,
    ) -> Result<Stale, (u32, &'static str)> {
        self.stale_for_selection(differences, elsewhere, false)
            .map_err(|(at, e)| (at, e.why))
    }

    /// What the part at `part` was told of the package selection.
    pub(crate) fn told_of(&self, part: usize) -> Option<Told> {
        let at = self
            .told
            .binary_search_by_key(&(part as u32), |told| told.part)
            .ok()?;
        Some(self.told[at])
    }

    pub(crate) fn stale_for_selection(
        &self,
        differences: &[Difference],
        elsewhere: bool,
        other: bool,
    ) -> Result<Stale, (u32, CheckFailure<&'static str>)> {
        self.stale_where(differences, elsewhere, other, false)
    }

    /// As above. `live` says that the build goes on in the target it was
    /// made in, where a build script's own Cargo can keep what it made.
    pub(crate) fn stale_where(
        &self,
        differences: &[Difference],
        elsewhere: bool,
        other: bool,
        live: bool,
    ) -> Result<Stale, (u32, CheckFailure<&'static str>)> {
        self.stale_told(differences, elsewhere, other, live, &[])
    }

    /// As above. `told` says of each part whether the command at hand is
    /// known to tell its compiler the same of the package selection as
    /// the one that made the build did. It counts for another command's
    /// build and only while Cargo plans with the files it planned with.
    pub(crate) fn stale_told(
        &self,
        differences: &[Difference],
        elsewhere: bool,
        other: bool,
        live: bool,
        told: &[bool],
    ) -> Result<Stale, (u32, CheckFailure<&'static str>)> {
        let mut stale = Stale {
            again: vec![false; self.parts.len()],
            scripts: vec![false; self.scripts.len()],
            light: Vec::new(),
            replanned: Vec::new(),
            causes: RebuildCauses::default(),
        };
        for difference in differences {
            let at = difference.input;
            let mut readers = 0;
            for (part, again) in self.parts.iter().zip(&mut stale.again) {
                if part.inputs.binary_search(&at).is_ok() {
                    stale.causes.inputs += usize::from(!*again);
                    *again = true;
                    readers += 1;
                }
            }
            let own = self.own.binary_search(&at).is_ok();
            if own {
                // A program nobody can have run again examined it.
                if self.strays.binary_search(&at).is_ok() {
                    return Err((
                        at,
                        CheckFailure::new(
                            "stray",
                            "which a program examined that cannot be had to run again",
                        ),
                    ));
                }
                // The build scripts that examined it run again, and see
                // for themselves.
                let mut scripted = false;
                for (script, again) in self.scripts.iter().zip(&mut stale.scripts) {
                    if script.inputs.binary_search(&at).is_ok() {
                        stale.causes.scripts += usize::from(!*again);
                        stale.causes.first_script_input.get_or_insert(at);
                        *again = true;
                        scripted = true;
                        readers += 1;
                    }
                }
                // What Cargo itself made of it, it has to be able to make
                // again: all there is to it where no script looked.
                let cargo_s = self.read.binary_search(&at).is_ok() || !scripted;
                if cargo_s {
                    self.cargo_s_to_plan_with(difference, scripted)
                        .map_err(|check| {
                            (
                                at,
                                CheckFailure::new(check, "which the build itself examined"),
                            )
                        })?;
                    stale.replanned.push(at);
                }
            }
            if readers > 0 && stale.causes.widest.is_none_or(|(_, n)| readers > n) {
                stale.causes.widest = Some((at, readers));
            }
            if own {
                continue;
            }
            // Cargo goes by whether a file it asks about is there. What
            // the file holds is the business of whoever reads it.
            let asked = self.asked.binary_search(&at).is_ok();
            // What it finds there this time is for Cargo to plan with.
            if asked && difference.contents.is_none() {
                self.cargo_s_to_plan_with(difference, false)
                    .map_err(|check| {
                        (at, CheckFailure::new(check, "which Cargo had found there"))
                    })?;
                stale.replanned.push(at);
            }
            if !asked && readers == 0 {
                return Err((
                    at,
                    CheckFailure::new("no_reader", "which the build itself examined"),
                ));
            }
        }
        // Cargo gives build scripts package metadata through CARGO_PKG_*
        // even when none opened the manifest. A workspace can supply it
        // to any member, and Cargo's freshness check can miss the edit.
        if !self.scripts.is_empty()
            && let Some(change) = differences.iter().find(|change| {
                !change.same_manifest
                    && self.inputs[change.input as usize]
                        .path
                        .ends_with("Cargo.toml")
                    && stale.replanned.contains(&change.input)
            })
        {
            stale.causes.first_script_input.get_or_insert(change.input);
            for again in &mut stale.scripts {
                stale.causes.scripts += usize::from(!*again);
                *again = true;
            }
        }
        // A build script runs again when Cargo finds its program made
        // again: by the compiler that wrote it, or wrote a file of the
        // same bytes that Cargo then copied to where it runs it.
        for (script, again) in self.scripts.iter().zip(&stale.scripts) {
            if !*again {
                continue;
            }
            let program = &self.outputs[script.program as usize];
            let makes = |part: &&Part| {
                part.outputs
                    .iter()
                    .any(|at| self.outputs[*at as usize].digest == program.digest)
            };
            match self.parts.iter().position(|part| makes(&part)) {
                Some(part) if program.size > 0 => {
                    stale.causes.programs += usize::from(!stale.again[part]);
                    stale.again[part] = true;
                }
                _ => {
                    let at = differences
                        .iter()
                        .map(|difference| difference.input)
                        .find(|at| script.inputs.binary_search(at).is_ok());
                    return Err((
                        at.unwrap_or(0),
                        CheckFailure::new(
                            "script_program",
                            "and no compiler of the build made the build script that read it",
                        ),
                    ));
                }
            }
        }
        // Only Cargo knows which packages this selection makes primary.
        // Ask it for each affected compiler again. A matching unit can
        // still hit once its actual environment is known.
        if other || !stale.replanned.is_empty() {
            let planned = stale.replanned.is_empty();
            for (at, (part, again)) in self.parts.iter().zip(&mut stale.again).enumerate() {
                if part.selection && !*again {
                    // Cargo plans as it planned and the command says
                    // what makes this package primary or not as the
                    // other did: the compiler is told what it was told.
                    if planned && told.get(at).is_some_and(|told| *told) {
                        stale.causes.told += 1;
                        continue;
                    }
                    stale.causes.selection += 1;
                    *again = true;
                }
            }
        }
        if elsewhere {
            for &part in &self.pinned {
                stale.causes.pinned += usize::from(!stale.again[part as usize]);
                stale.again[part as usize] = true;
            }
        }
        self.invalidate_consumers(&mut stale);
        let first = differences.first().map_or(0, |difference| difference.input);
        self.scripts_of_stale_units(&mut stale, live && !elsewhere && !other, first)?;
        Ok(stale)
    }

    /// The units whose freshness records a build script's own Cargo
    /// wrote, each with the scripts that did: by the profile directory
    /// and the unit's hash, at whatever depth below the target.
    pub(crate) fn script_units(&self) -> HashMap<(&Path, &[u8]), Vec<usize>> {
        let mut units: HashMap<(&Path, &[u8]), Vec<usize>> = HashMap::new();
        for (i, script) in self.scripts.iter().enumerate() {
            for &at in &script.outputs {
                let out = &self.outputs[at as usize];
                if out.root == crate::roots::TARGET
                    && let Some(unit) = crate::command::cargo_dep_unit(&out.path)
                {
                    let scripts = units.entry(unit).or_default();
                    if !scripts.contains(&i) {
                        scripts.push(i);
                    }
                }
            }
        }
        units
    }

    /// What a build script's own Cargo holds in the profiles it compiled
    /// in, of all the script's doing wrote: what that Cargo keeps of its
    /// units, what the build scripts it ran wrote, and its copies. By
    /// their positions among the outputs.
    pub(crate) fn kept_with_cargo(&self, script: usize) -> HashSet<u32> {
        let script = &self.scripts[script];
        let mut profiles: Vec<&Path> = Vec::new();
        for &at in &script.outputs {
            let out = &self.outputs[at as usize];
            if out.root == crate::roots::TARGET
                && let Some((profile, _)) = crate::command::cargo_dep_unit(&out.path)
                && !profiles.contains(&profile)
            {
                profiles.push(profile);
            }
        }
        script
            .outputs
            .iter()
            .copied()
            .filter(|&at| {
                let out = &self.outputs[at as usize];
                out.root == crate::roots::TARGET
                    && profiles.iter().any(|profile| out.path.starts_with(profile))
            })
            .collect()
    }

    /// Of what a light script's Cargo holds in its profiles, the files
    /// that stay as they are while these compilers are made again: those
    /// of a unit none of them wrote for, other than copies of what one of
    /// them wrote.
    fn unchanged_with_cargo(&self, script: usize, again: &[bool]) -> HashSet<u32> {
        let units = self.units_of(again);
        let mut bytes: HashSet<Digest> = HashSet::new();
        for (part, _) in self.parts.iter().zip(again).filter(|(_, again)| **again) {
            let written = part.outputs.iter().map(|&at| &self.outputs[at as usize]);
            bytes.extend(written.map(|out| out.digest));
        }
        let mut kept = self.kept_with_cargo(script);
        kept.retain(|&at| {
            let out = &self.outputs[at as usize];
            let mut named = false;
            let mut made_again = false;
            crate::command::units_at_any_depth(&out.path, |profile, hash| {
                named = true;
                made_again |= units.contains(&(profile, hash));
            });
            named && !made_again && !bytes.contains(&out.digest)
        });
        kept
    }

    /// The compilers a build script's own Cargo started are made again
    /// by nobody but that Cargo. A script runs again when one of them is
    /// to be made again: Cargo runs it because its program is made again,
    /// as for a changed input of the script.
    ///
    /// Where that is all there is to it, nothing the script's own
    /// programs examined differs, and the build goes on in the target it
    /// was made in, the script is light: its Cargo keeps what it holds
    /// there of everything else. Not so where a program has to be made
    /// again that the script or that Cargo ran, a build script of that
    /// Cargo's own or what it built for the script to start: it would
    /// run where the one before it had.
    fn scripts_of_stale_units(
        &self,
        stale: &mut Stale,
        live: bool,
        first: u32,
    ) -> Result<(), (u32, CheckFailure<&'static str>)> {
        if self.scripts.is_empty() || !stale.again.contains(&true) {
            return Ok(());
        }
        let units = self.script_units();
        if units.is_empty() {
            return Ok(());
        }
        // What a script or its Cargo ran as a program, under whatever
        // name: Cargo gives a program a second one.
        let started: HashSet<Digest> = self
            .scripts
            .iter()
            .flat_map(|script| &script.started)
            .map(|&at| self.outputs[at as usize].digest)
            .collect();
        loop {
            // Each script with a compilation of its Cargo's to make
            // again, and whether all of them are plain compilations.
            let mut theirs: std::collections::BTreeMap<usize, bool> =
                std::collections::BTreeMap::new();
            for (part, _) in self
                .parts
                .iter()
                .zip(&stale.again)
                .filter(|(_, again)| **again)
            {
                let mut of: Vec<usize> = Vec::new();
                let mut program = false;
                for &at in &part.outputs {
                    let out = &self.outputs[at as usize];
                    if out.root != crate::roots::TARGET {
                        continue;
                    }
                    program |= started.contains(&out.digest)
                        || out.path.file_name().is_some_and(|name| {
                            let name = name.as_encoded_bytes();
                            name.starts_with(b"build_script_") || name.starts_with(b"build-script-")
                        });
                    crate::command::units_at_any_depth(&out.path, |profile, hash| {
                        if let Some(scripts) = units.get(&(profile, hash)) {
                            for script in scripts {
                                if !of.contains(script) {
                                    of.push(*script);
                                }
                            }
                        }
                    });
                }
                let alone = of.len() == 1;
                for script in of {
                    *theirs.entry(script).or_insert(true) &= alone && !program;
                }
            }
            let mut changed = false;
            for (script, plain) in theirs {
                let at = script as u32;
                if stale.scripts[script] {
                    if !plain && let Ok(light) = stale.light.binary_search(&at) {
                        stale.light.remove(light);
                        changed = true;
                    }
                    continue;
                }
                stale.scripts[script] = true;
                stale.causes.scripts += 1;
                let program = &self.outputs[self.scripts[script].program as usize];
                let maker = self.parts.iter().position(|part| {
                    part.outputs
                        .iter()
                        .any(|at| self.outputs[*at as usize].digest == program.digest)
                });
                match maker {
                    Some(part) if program.size > 0 => {
                        stale.causes.programs += usize::from(!stale.again[part]);
                        stale.again[part] = true;
                    }
                    _ => {
                        return Err((
                            first,
                            CheckFailure::new(
                                "script_program",
                                "and no compiler of the build made the build script whose Cargo compiled what read it",
                            ),
                        ));
                    }
                }
                if live && plain && stale.replanned.is_empty() {
                    let slot = stale.light.binary_search(&at).unwrap_or_else(|slot| slot);
                    stale.light.insert(slot, at);
                }
                changed = true;
            }
            // Whoever read what such a script wrote, or what its Cargo
            // keeps of a unit that is now to be made again, is made
            // again too, and may be a compiler of that Cargo in turn.
            let before = stale.again.iter().filter(|again| **again).count();
            if changed || !stale.light.is_empty() {
                self.invalidate_consumers(stale);
            }
            if !changed && stale.again.iter().filter(|again| **again).count() == before {
                return Ok(());
            }
        }
    }

    /// Cargo may decide to rerun any script after a partial restore,
    /// including a seed from another selection. Putting its old outputs
    /// back first could change the answer to a probe on an empty target.
    /// Omit those scripts and their readers just as for a changed input.
    /// Whole hits and verified in-place continuations do not prefill it.
    pub(crate) fn restore_parts(
        &self,
        differences: &[Difference],
        elsewhere: bool,
        seed: bool,
    ) -> Result<Stale, (u32, &'static str)> {
        let current = self
            .stale_for_selection(differences, elsewhere, seed)
            .map_err(|(at, e)| (at, e.why))?;
        // A different selection may never revalidate a compiler that
        // received a changed script directive through Cargo.
        if seed && current.scripts.iter().any(|dirty| *dirty) {
            return Err((0, "a build script changed"));
        }
        let mut guarded = Vec::new();
        // What a compiler wrote below a place a script found missing.
        let mut below: Vec<(u32, u32)> = Vec::new();
        for (i, input) in self.inputs.iter().enumerate() {
            if input.root != crate::roots::TARGET
                || !(matches!(
                    input.state,
                    State::RequiresAbsence | State::SuppliedDirectory(_)
                ) || (matches!(input.state, State::File(..) | State::Dir(Some(_), _))
                    && !input.state.is_output_listing()
                    && Self::is_build_script_out_path(&input.path)))
            {
                continue;
            }
            let at = i as u32;
            let start = self
                .outputs
                .partition_point(|o| (o.root, &o.path) < (input.root, &input.path));
            let mut covered = false;
            for (n, out) in self.outputs.iter().enumerate().skip(start) {
                if out.root != input.root || !out.path.starts_with(&input.path) {
                    break;
                }
                if input.link.is_none()
                    && input.path == out.path
                    && out.needs_single_link()
                    && out.encoding == Encoding::Raw
                    && matches!(input.state, State::File(digest, mode, 1)
                        if digest == out.digest && u32::from(mode) == out.mode & 0o7777)
                {
                    continue;
                }
                let refused = Err((at, "a restored output would change a script input"));
                if self.own.binary_search(&at).is_err() {
                    return refused;
                }
                let n = n as u32;
                let (mut examined, mut wrote) = (false, false);
                for script in &self.scripts {
                    if script.inputs.binary_search(&at).is_ok() {
                        examined = true;
                        wrote |= script.outputs.binary_search(&n).is_ok();
                    }
                }
                if !examined {
                    return refused;
                }
                if !wrote {
                    below.push((at, n));
                }
                covered = true;
            }
            if covered && !differences.iter().any(|d| d.input == at) {
                guarded.push(Difference {
                    input: at,
                    contents: None,
                    entries: false,
                    same_manifest: false,
                });
            }
        }
        if guarded.is_empty() && below.is_empty() {
            return Ok(current);
        }
        let mut stale = if guarded.is_empty() {
            current
        } else {
            guarded.extend_from_slice(differences);
            self.stale_for_selection(&guarded, elsewhere, seed)
                .map_err(|(at, e)| (at, e.why))?
        };
        // A compiler the script started, or its own Cargo, wrote there:
        // the directory is the script's to make before any of it. Such a
        // compilation is left out with what the script wrote and made
        // again when the script runs. Anything else there stays refused.
        if !below.is_empty() {
            let mut maker = vec![u32::MAX; self.outputs.len()];
            for (part, made) in self.parts.iter().enumerate() {
                for &out in &made.outputs {
                    maker[out as usize] = part as u32;
                }
            }
            let mut more = false;
            for &(at, out) in &below {
                let part = maker[out as usize];
                if part == u32::MAX {
                    return Err((at, "a restored output would change a script input"));
                }
                if !stale.again[part as usize] {
                    stale.again[part as usize] = true;
                    more = true;
                }
            }
            if more {
                self.invalidate_consumers(&mut stale);
            }
        }
        Ok(stale)
    }

    /// Cargo can regenerate the compiler file and all its consumers
    /// whether the file disappeared or now holds different bytes.
    /// Never infer ownership from a filename.
    /// Require an observed chain into this selection before asking Cargo
    /// to make another command's output again. When dropping a missing
    /// borrowed unit instead, require the entire chain to belong to the
    /// other command. A script must keep the answers it observed in its
    /// current output directory.
    pub(crate) fn without_compiler_file(
        &self,
        stale: &Stale,
        file: usize,
        change: CompilerChange,
    ) -> Option<Stale> {
        let output = self.outputs.get(file)?;
        let index = u32::try_from(file).ok()?;
        if output.root != crate::roots::TARGET
            || self
                .scripts
                .iter()
                .any(|s| s.program == index || s.outputs.contains(&index))
        {
            return None;
        }
        let mut writers = self
            .parts
            .iter()
            .enumerate()
            .filter(|(_, p)| p.outputs.contains(&index));
        let (writer, _) = writers.next()?;
        if writers.next().is_some() || self.ours.contains(&index) {
            return None;
        }
        // Another file may already have selected this producer. When
        // forgetting it, still check that no selected unit depends on it.
        let needs_consumer = !matches!(change, CompilerChange::MissingBorrowed);
        if needs_consumer && stale.again[writer] {
            return Some(stale.clone());
        }
        // Compute this closure separately. A compiler already due to a
        // source edit is evidence only if it also consumed this result.
        let mut next = stale.clone();
        next.again.fill(false);
        next.again[writer] = true;
        self.invalidate_consumers(&mut next);
        // A compiler of a script's own Cargo can run only if the
        // script does. Check those units as for a change to their inputs.
        self.scripts_of_stale_units(&mut next, false, 0).ok()?;
        let reaches_selection = next
            .again
            .iter()
            .enumerate()
            .any(|(i, &dirty)| dirty && self.theirs.binary_search(&(i as u32)).is_err());
        if next.scripts.contains(&true) || reaches_selection != needs_consumer {
            return None;
        }
        if stale.again[writer] {
            return Some(stale.clone());
        }
        for (needed, prior) in next.again.iter_mut().zip(&stale.again) {
            *needed |= *prior;
        }
        match change {
            CompilerChange::Missing | CompilerChange::MissingBorrowed => next.causes.missing += 1,
            CompilerChange::Replaced => next.causes.replaced += 1,
        }
        Some(next)
    }

    /// Cargo may accept a compilation without opening every file its
    /// compiler used. Only narrow a fresh selection when every retained
    /// compilation still has its producers, including through Cargo copies.
    pub(crate) fn keeps_producers(&self, dropped: &[bool], scripts: &[bool]) -> bool {
        if !dropped.contains(&true) {
            return !scripts.contains(&true);
        }
        if !dropped.contains(&false) {
            return false;
        }
        let mut stale = Stale {
            again: dropped.to_vec(),
            scripts: scripts.to_vec(),
            ..Stale::default()
        };
        self.invalidate_consumers(&mut stale);
        stale.again == dropped && stale.scripts == scripts
    }

    /// Earlier readers of a file replaced by this selection, including
    /// readers reached through another compiler. Test each output once
    /// even when every compiler read the same dependency.
    pub(crate) fn displaced_readers(&self, replaced: impl Fn(usize) -> bool) -> Vec<bool> {
        let mut changed = vec![None; self.outputs.len()];
        let mut stale = Stale {
            again: self
                .parts
                .iter()
                .map(|part| {
                    part.reads.iter().any(|&at| {
                        let at = at as usize;
                        *changed[at].get_or_insert_with(|| replaced(at))
                    })
                })
                .collect(),
            scripts: vec![false; self.scripts.len()],
            ..Stale::default()
        };
        self.invalidate_consumers(&mut stale);
        stale.again
    }

    /// A compiler that read a stale library cannot supply a finished binary,
    /// even when this Cargo selection never asks for that binary. Cargo may
    /// have copied an output to another path before a consumer opened it:
    /// a file that no compiler or script of the build wrote is known by
    /// its bytes, and whoever read it read every file with those bytes.
    ///
    /// A file that one of them wrote is that one's. It stays as it is for
    /// as long as its writer is not made again, whoever else writes the
    /// same bytes somewhere else. Every script that asks a C compiler
    /// which flags it takes writes the same few lines to try them on:
    /// known by their bytes, one such script that ran again had every
    /// other one run again with it, and everything made from theirs.
    fn invalidate_consumers(&self, stale: &mut Stale) {
        if !stale.again.iter().chain(&stale.scripts).any(|v| *v)
            || (self.theirs.is_empty() && self.parts.iter().all(|part| part.reads.is_empty()))
        {
            return;
        }
        let n = self.parts.len();
        let mut written = vec![false; self.outputs.len()];
        let writers = self.parts.iter().map(|part| &part.outputs);
        for &at in writers
            .chain(self.scripts.iter().map(|script| &script.outputs))
            .flatten()
        {
            written[at as usize] = true;
        }
        // Readers of a file someone wrote, by the file, and of any other,
        // by what it holds.
        let mut readers: HashMap<u32, Vec<usize>> = HashMap::new();
        let mut copies: HashMap<Digest, Vec<usize>> = HashMap::new();
        let mut reads = |at: u32, who: usize| {
            if written[at as usize] {
                readers.entry(at).or_default().push(who);
            } else {
                copies
                    .entry(self.outputs[at as usize].digest)
                    .or_default()
                    .push(who);
            }
        };
        for (i, part) in self.parts.iter().enumerate() {
            for &at in &part.reads {
                reads(at, i);
            }
        }
        for (i, script) in self.scripts.iter().enumerate() {
            reads(script.program, n + i);
        }
        let mut pending: Vec<_> = stale
            .again
            .iter()
            .chain(&stale.scripts)
            .enumerate()
            .filter_map(|(i, dirty)| dirty.then_some(i))
            .collect();
        // Cargo passes what a build script printed to compilers in their
        // environment and arguments: one can depend on a script without
        // ever opening a file the script wrote. Cargo knows which, and
        // makes each of them again once the script has run, because the
        // script's program is left out. That holds for another command's
        // compilations as for this one's where Cargo asks about them.
        // The ones it never asks about are no part of the build that is
        // recorded afterwards (`Start::dropped`): nothing is left out
        // for them here, where nobody can say yet which they are.
        while let Some(i) = pending.pop() {
            let outputs = if i < n {
                &self.parts[i].outputs
            } else {
                &self.scripts[i - n].outputs
            };
            // What a light script's Cargo keeps of a unit is as it was
            // unless the unit's compiler is made again. A copy of what
            // such a compiler wrote changes with it, and so may anything
            // kept beside the units.
            let kept = (i >= n && stale.light.binary_search(&((i - n) as u32)).is_ok())
                .then(|| self.unchanged_with_cargo(i - n, &stale.again));
            for &out in outputs {
                if kept.as_ref().is_some_and(|kept| kept.contains(&out)) {
                    continue;
                }
                let of_file = readers.remove(&out);
                let of_bytes = copies.remove(&self.outputs[out as usize].digest);
                for j in of_file.into_iter().chain(of_bytes).flatten() {
                    let dirty = if j < n {
                        &mut stale.again[j]
                    } else {
                        &mut stale.scripts[j - n]
                    };
                    if !*dirty {
                        *dirty = true;
                        pending.push(j);
                    }
                }
            }
        }
    }

    /// Whether an input that differs, and that Cargo's own program
    /// examined, is Cargo's to make something of again. Cargo reads its
    /// manifests and lock files, lists the directories it finds packages
    /// and targets in and asks which files are there every time it runs,
    /// and what follows from them for a compilation is in what Cargo
    /// remembers of it: it runs the compilations for which that has
    /// changed, and those that are new.
    ///
    /// So anything that only Cargo examined may differ, with two
    /// exceptions. Its settings reach compilers in ways it does not
    /// remember. And what it found in the target directory was the state
    /// it built on. Where build scripts examined the input as well, and
    /// run again for it, `scripted` says so: then what Cargo read has to
    /// be a manifest, a lock file or a directory.
    fn cargo_s_to_plan_with(
        &self,
        difference: &Difference,
        scripted: bool,
    ) -> Result<(), &'static str> {
        let input = &self.inputs[difference.input as usize];
        let settings = input
            .path
            .components()
            .any(|part| part.as_os_str() == ".cargo")
            || input
                .path
                .file_name()
                .is_some_and(|name| name == "rust-toolchain" || name == "rust-toolchain.toml")
            // Settings can take in a file from anywhere, and Cargo's home can
            // have any name. A file that was looked for counts as one that was
            // read: it is there now. Of all that Cargo reads, a manifest alone
            // has this ending as well.
            || (matches!(input.state, State::File(..) | State::Absent)
                && (input.path.extension().is_some_and(|kind| kind == "toml")
                    || input.path.file_name().is_some_and(|name| name == "config"))
                && input.path.file_name().is_some_and(|name| name != "Cargo.toml")
                && self.cargos.binary_search(&difference.input).is_ok());
        if settings {
            return Err("settings");
        }
        if input.root == crate::roots::TARGET {
            return Err("target");
        }
        if !scripted {
            let only = |list: &[u32]| list.binary_search(&difference.input).is_ok();
            return (only(&self.cargos) || only(&self.asked))
                .then_some(())
                .ok_or("shared_read");
        }
        let name = input.path.file_name();
        (name.is_some_and(|name| name == "Cargo.toml" || name == "Cargo.lock")
            || difference.entries
            || matches!(input.state, State::Dir(..)))
        .then_some(())
        .ok_or("script_read")
    }

    /// What `position` among the inputs is called here.
    pub fn named(&self, position: u32, roots: &Roots) -> String {
        let input = &self.inputs[position as usize];
        roots
            .join(input.root, &input.path)
            .unwrap_or_else(|| input.path.clone())
            .display()
            .to_string()
    }

    /// Whether what the result is tied to apart from its inputs is as it
    /// was: where it is, the environment, the terminal, and what PATH and
    /// a search above the workspace find.
    fn settled(&self, here: &mut Here<'_>) -> Result<(), String> {
        self.placed(here.roots)?;
        self.settled_anywhere(here).map_err(|e| e.why)
    }

    /// Only disclose a checked name from the manifest, never free-form
    /// error text or the variable's old or current value.
    pub(crate) fn environment_change(&self, reason: &str) -> Option<String> {
        // The detailed reason includes both absolute paths. Show only
        // a simple command name that came from the checked record.
        if let Some(rest) = reason.strip_prefix("PATH now finds a different ") {
            if let Some((name, _)) = rest.split_once(": at ")
                && (1..=64).contains(&name.len())
                && name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_.+-".contains(&c))
                && self.which.iter().any(|(n, _)| n == name.as_bytes())
            {
                return Some(format!("PATH lookup changed ({name})"));
            }
            return Some("PATH lookup changed".into());
        }
        let name = reason
            .strip_prefix("the environment variable ")?
            .strip_suffix(" changed")?;
        if name.is_empty()
            || name.len() > 128
            || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
            || !self.env.iter().any(|(key, _)| key == name.as_bytes())
        {
            return None;
        }
        #[cfg(target_os = "linux")]
        crate::misses::observed(name);
        Some(format!("environment changed ({name})"))
    }

    /// A script can turn a watched path into a number or a hash. Preserve
    /// its literal location even if no output contains the path as text.
    pub fn pin_watched_env(&mut self, roots: &Roots) -> bool {
        self.pin_build_env(roots, false, false)
    }

    pub fn pin_build_env(&mut self, roots: &Roots, placed_targets: bool, said_alike: bool) -> bool {
        let mut any = false;
        for (name, value) in &self.env {
            if said_alike && name == TARGET_DIR {
                continue;
            }
            if self.loader_only && name == LIBRARY_PATH {
                continue;
            }
            let Some(value) = value else { continue };
            // The parts that are tied to a place answer for the name of the
            // target directory. Where Cargo was given another one, the
            // variable names some other place in the checkout, and nobody
            // answers for that.
            if placed_targets
                && matches!(
                    name.as_slice(),
                    b"CARGO_TARGET_DIR" | b"CARGO_BUILD_TARGET_DIR"
                )
                && !crate::roots::marks_root(value, WORK)
            {
                continue;
            }
            for id in [WORK, crate::roots::TARGET] {
                if crate::roots::marks_root(value, id)
                    && let Some(path) = roots.path(id)
                {
                    any = true;
                    if !self.pins.iter().any(|(known, _)| *known == id) {
                        self.pins.push((id, path.to_owned()));
                    }
                }
            }
        }
        any
    }

    /// Whether this is where the result's output says it was made.
    pub fn placed(&self, roots: &Roots) -> Result<(), String> {
        for (root, recorded) in &self.pins {
            if roots.path(*root) != Some(recorded.as_path()) {
                return Err(format!(
                    "it is tied to {}, which is not where this build is (its output names that place, or its compiler ran code that could read where it was)",
                    recorded.display()
                ));
            }
        }
        Ok(())
    }

    /// Whether `recorded`, the `CARGO_TARGET_DIR` of a compiler that was
    /// told where its target directory is, said no more than which
    /// directory that is: not set, the directory's name, or the end of it.
    fn said_no_more(&self, recorded: Option<&[u8]>) -> bool {
        let Some(said) = recorded else {
            return true;
        };
        crate::roots::is_root(said, crate::roots::TARGET)
            || self.pins.iter().any(|(root, dir)| {
                *root == crate::roots::TARGET && crate::roots::ends_as(dir, said)
            })
    }

    /// Whether this manifest is a temporary first-run record (`#first`) kept
    /// only until the immediate second run checks whether the compiler goes by
    /// its workspace. It answers nobody and is never pushed to a remote cache.
    pub fn is_first_look(&self) -> bool {
        self.env.iter().any(|(name, value)| {
            name == WORK_AT && value.as_deref().is_some_and(|v| v.ends_with(FIRST_SUFFIX))
        })
    }

    /// Whether this result would be found here but for where it was made:
    /// one a compiler made that was told where its workspace and its
    /// target directory are, somewhere else, of sources that are the same
    /// here. What such a compiler made is what a compiler here is
    /// measured by, when it is shown its workspace at a place of Jato's
    /// own: only where both make the same is the result one of any place.
    pub(crate) fn holds_but_for_its_place(
        &self,
        here: &mut Here<'_>,
        store: &mut Store,
    ) -> Option<Result<(), String>> {
        if self
            .env
            .iter()
            .any(|(name, _)| name == MOUNT_AT || name == WORK_AT)
        {
            return None;
        }
        if self.placed(here.roots).is_ok() {
            // In the same checkout, a result a compiler made where it was told
            // still serves as a measure when only how the build named its target
            // directory differs, and both ways say no more than which directory
            // Cargo uses.
            let Some(said) = &here.target_dir_said else {
                return None;
            };
            let recorded = self
                .env
                .iter()
                .find(|(name, _)| name == TARGET_DIR)
                .map(|(_, value)| value.as_deref())?;
            if recorded == said.as_deref() || !self.said_no_more(recorded) {
                return None;
            }
        }
        here.elsewhere = true;
        let held = self
            .settled_anywhere(here)
            .map_err(|e| e.why)
            .and_then(|()| {
                let restated = self.restated_where_made();
                self.inputs
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| !restated.contains(index))
                    .try_for_each(|(_, input)| {
                        self.as_recorded(input, here, store).map_err(|(why, _)| why)
                    })
            });
        here.elsewhere = false;
        Some(held)
    }

    /// Whether what this result's compiler was told about its package, that
    /// it is primary or not, is among its conditions.
    pub(crate) fn told_primary(&self) -> bool {
        self.env.iter().any(|(name, _)| name == PRIMARY_PACKAGE)
    }

    /// Whether its compiler was told the other one of the two things Cargo
    /// says about a package, and nothing in the result says that it came out
    /// the same either way.
    pub(crate) fn told_otherwise(&self, env: &Env) -> bool {
        let here = env
            .get(OsStr::from_bytes(PRIMARY_PACKAGE))
            .map(|value| value.as_bytes());
        self.env
            .iter()
            .find(|(name, _)| name == PRIMARY_PACKAGE)
            .is_some_and(|(_, told)| standard_primary(told.as_deref()) && told.as_deref() != here)
            && !self.env.iter().any(|(name, _)| name == PRIMARY_ALIKE)
    }

    /// What its compiler was told about its package is no condition: see
    /// [`Manifest::unasked`].
    pub(crate) fn forget_primary(&mut self) {
        if let Some((_, told)) = self.env.iter().find(|(name, _)| name == PRIMARY_PACKAGE) {
            self.unasked = Some(Unasked::Told(told.clone()));
        }
        self.env
            .retain(|(name, _)| name != PRIMARY_PACKAGE && name != PRIMARY_ALIKE);
    }

    /// The entries that a record holds for [`Manifest::unasked`].
    fn take_unasked(&mut self) -> Result<()> {
        let says = |(name, value): &(Vec<u8>, Option<Vec<u8>>)| {
            name == PRIMARY_ALIKE
                && matches!(value.as_deref(), Some(said) if said == UNASKED || said == UNASKED_PARTS)
        };
        let Some(at) = self.env.iter().position(says) else {
            return Ok(());
        };
        if self.env.remove(at).1.as_deref() == Some(UNASKED_PARTS) {
            self.unasked = Some(Unasked::InParts);
            return Ok(());
        }
        let told = (self.env.iter())
            .position(|(name, _)| name == PRIMARY_PACKAGE)
            .context("a result that does not say what its compiler was told")?;
        self.unasked = Some(Unasked::Told(self.env.remove(told).1));
        Ok(())
    }

    /// Whether this result would hold here except for having the opposite
    /// standard `CARGO_PRIMARY_PACKAGE` (`"1"` vs unset). Used to prove that
    /// a compiler with proc macros produces identical outputs and diagnostics
    /// regardless of whether Cargo marked its package primary.
    pub(crate) fn holds_but_for_primary(
        &self,
        here: &mut Here<'_>,
        store: &mut Store,
    ) -> Option<Result<(), String>> {
        if !here.primary_alike
            || self.placed(here.roots).is_err()
            || self.env.iter().any(|(name, _)| name == PRIMARY_ALIKE)
        {
            return None;
        }
        let recorded = self
            .env
            .iter()
            .find(|(name, _)| name == PRIMARY_PACKAGE)
            .map(|(_, value)| value.as_deref())?;
        let current = here
            .env
            .get(OsStr::from_bytes(PRIMARY_PACKAGE))
            .map(|v| v.as_bytes());
        if !standard_primary(recorded) || !standard_primary(current) || recorded == current {
            return None;
        }
        here.primary_elsewhere = true;
        let held = self
            .settled_anywhere(here)
            .map_err(|e| e.why)
            .and_then(|()| {
                self.inputs.iter().try_for_each(|input| {
                    self.as_recorded(input, here, store).map_err(|(why, _)| why)
                })
            });
        here.primary_elsewhere = false;
        Some(held)
    }

    /// Whether this hidden result (`MOUNT_AT`) would hold here except for
    /// `CARGO_TARGET_DIR` being set vs unset (where both say no more than
    /// which directory Cargo uses). Used to prove `SAID_ALIKE` for
    /// `TargetOnly` hidden crates and already-portable `WORK_AT` /
    /// `ProveTarget` crates when another build names the target directory
    /// the other way.
    pub(crate) fn holds_but_for_target_dir_said(
        &self,
        here: &mut Here<'_>,
        store: &mut Store,
    ) -> Option<Result<(), String>> {
        let said = here.target_dir_said.as_ref()?;
        if self.placed(here.roots).is_err()
            || !self.env.iter().any(|(name, _)| name == MOUNT_AT)
            || self.env.iter().any(|(name, _)| name == SAID_ALIKE)
            || self.is_first_look()
            || self.env.iter().any(|(name, value)| {
                name == WORK_AT && value.as_deref().is_some_and(|v| v.ends_with(b"#unproven"))
            })
        {
            return None;
        }
        let recorded = self
            .env
            .iter()
            .find(|(name, _)| name == TARGET_DIR)
            .map(|(_, value)| value.as_deref())?;
        if recorded == said.as_deref() || !self.said_no_more(recorded) {
            return None;
        }
        here.said_elsewhere = true;
        let held = self
            .settled_anywhere(here)
            .map_err(|e| e.why)
            .and_then(|()| {
                self.inputs.iter().try_for_each(|input| {
                    self.as_recorded(input, here, store).map_err(|(why, _)| why)
                })
            });
        here.said_elsewhere = false;
        Some(held)
    }

    /// The inputs of this result that say a second time, by the name it
    /// had where the result was made, what another input says of the same
    /// file by its place in the workspace or the target directory: the
    /// source a compiler asked the full name of, a library it was given
    /// by one. That name is a file of the checkout the result is tied to.
    /// Whether the sources here are the ones that compiler saw goes by
    /// the files here, each at its place. What has become of the other
    /// checkout since, a library made again there, a source edited, the
    /// whole of it deleted, is nothing to a compiler here, which is
    /// measured by what that one made.
    fn restated_where_made(&self) -> HashSet<usize> {
        let made_in = |root: u8| {
            self.pins
                .iter()
                .find(|(pin, _)| *pin == root)
                .map(|(_, dir)| dir.as_path())
        };
        let roots = [
            (crate::roots::TARGET, made_in(crate::roots::TARGET)),
            (WORK, made_in(WORK)),
        ];
        let mut placed: Option<HashSet<(u8, &Path)>> = None;
        let mut restated = HashSet::new();
        for (index, input) in self.inputs.iter().enumerate() {
            if input.root != crate::roots::ORIGINAL {
                continue;
            }
            // The longer name owns the path, as where it was recorded.
            let Some((root, rest)) = roots
                .iter()
                .filter_map(|(root, dir)| Some((*root, input.path.strip_prefix((*dir)?).ok()?)))
                .min_by_key(|(_, rest)| rest.as_os_str().len())
            else {
                continue;
            };
            let placed = placed.get_or_insert_with(|| {
                self.inputs
                    .iter()
                    .filter(|other| matches!(other.root, WORK | crate::roots::TARGET))
                    .map(|other| (other.root, other.path.as_path()))
                    .collect()
            });
            if placed.contains(&(root, rest)) {
                restated.insert(index);
            }
        }
        restated
    }

    /// The files of this result that a compiler makes the same of the
    /// same sources every time, by their place in the target directory,
    /// length and digest: the metadata of a crate, which holds a hash of
    /// all its source once every macro has run, a program, and a shared
    /// library (proc-macro or dylib). An archive names the objects in it
    /// otherwise each time, and goes by the metadata beside it.
    pub(crate) fn made_alike(&self) -> Vec<(PathBuf, u64, Digest)> {
        self.outputs
            .iter()
            .filter(|out| {
                let extension = out.path.extension();
                out.root == crate::roots::TARGET
                    && out.encoding == Encoding::Raw
                    && (extension == Some(OsStr::new("rmeta"))
                        || extension == Some(OsStr::new("so"))
                        || (out.mode & 0o111 != 0 && extension.is_none()))
            })
            .map(|out| (out.path.clone(), out.size, out.digest))
            .collect()
    }

    /// Whether an output of this result is named for one run of the
    /// compiler: the debugging information of an object, kept in a file of
    /// its own.
    pub(crate) fn names_a_run(&self) -> bool {
        self.outputs.iter().any(|out| {
            out.root == crate::roots::TARGET && crate::split_debug::unit_name(&out.path).is_some()
        })
    }

    /// The files of this result that go by one run of the compiler: the
    /// one archive, whose objects are named for the run, and the files
    /// those objects keep their debugging information in, where they
    /// have any. By their place in the target directory, length, digest
    /// and mode. None where the result holds anything else that a
    /// compiler does not make the same every time, or anything outside
    /// the target directory: then nothing says what belongs together.
    pub(crate) fn made_per_run(&self) -> Vec<(PathBuf, u64, Digest, u32)> {
        let alike: Vec<PathBuf> = self
            .made_alike()
            .into_iter()
            .map(|(path, ..)| path)
            .collect();
        let mut archives = 0;
        let mut per_run = Vec::new();
        for out in &self.outputs {
            if out.root != crate::roots::TARGET {
                return Vec::new();
            }
            if alike.contains(&out.path) || out.path.extension() == Some(OsStr::new("d")) {
                continue;
            }
            let named = crate::split_debug::unit_name(&out.path).is_some();
            let archive = out.path.extension() == Some(OsStr::new("rlib"));
            if out.encoding != Encoding::Raw || !(named || archive) {
                return Vec::new();
            }
            archives += usize::from(archive);
            per_run.push((out.path.clone(), out.size, out.digest, out.mode));
        }
        if archives == 1 { per_run } else { Vec::new() }
    }

    /// The same as `settled`, wherever the result was made.
    fn settled_anywhere(&self, here: &mut Here<'_>) -> Result<(), CheckFailure<String>> {
        if let Some(work) = here.roots.path(WORK)
            && !self.walks.is_empty()
        {
            let around = Surroundings::of(work, here.env);
            self.walks_hold(work, |path| around.named(path))
                .map_err(|why| CheckFailure::new("ancestor", why))?;
        }
        if let Some(width) = self.width
            && width != here.width
        {
            return Err(CheckFailure::new(
                "width",
                "its diagnostics were laid out for another terminal width".into(),
            ));
        }
        if let Some(ansi) = self.ansi
            && ansi != here.ansi
        {
            return Err(CheckFailure::new(
                "colour",
                "its diagnostics were rendered with different colour settings".into(),
            ));
        }
        let build_said_mode = self
            .is_build_manifest()
            .then(|| {
                self.env
                    .iter()
                    .find(|(entry, _)| entry == SAID_ALIKE)
                    .and_then(|(_, v)| v.as_deref())
            })
            .flatten();
        for (name, recorded) in &self.env {
            let variable = OsStr::from_bytes(name);
            if name == PRIMARY_ALIKE && !here.primary_alike {
                return Err(CheckFailure::new(
                    "env",
                    format!(
                        "the environment variable {} changed",
                        variable.to_string_lossy()
                    ),
                ));
            }
            // Pre-0.22.316 whole builds could inherit `(SAID_ALIKE, None)` from
            // `Parts::absorb`, and pinned builds may carry an advisory
            // `"pinned:*"` tag describing their unpinned parts for later
            // cross-checkout continuations (never enabling cross-spelling on
            // the pinned build itself). Match explicit portable build modes
            // (`"either"`, `"full"`, `"set"`) against the caller's spelling.
            if name == SAID_ALIKE && self.is_build_manifest() {
                let ok = match recorded.as_deref() {
                    None | Some(b"pinned:either" | b"pinned:full" | b"pinned:set") => true,
                    Some(b"either") => here.target_dir_said.is_some(),
                    Some(b"full") => here.target_dir_said.is_some() && !here.target_dir_relative,
                    Some(b"set") => matches!(here.target_dir_said, Some(Some(_))),
                    _ => false,
                };
                if ok {
                    continue;
                }
            }
            let mut current = here.env.get(variable).map(|v| here.roots.mark_os(v));
            if name == PRIMARY_PACKAGE
                && standard_primary(recorded.as_deref())
                && standard_primary(current.as_deref())
                && (here.primary_unasked
                    || (here.primary_alike
                        && (here.elsewhere
                            || here.primary_elsewhere
                            || self.env.iter().any(|(entry, _)| entry == PRIMARY_ALIKE))))
            {
                current = recorded.as_deref().map(std::borrow::Cow::Borrowed);
            }
            // The compiler here is kept from its target directory, in a
            // build whose `CARGO_TARGET_DIR` says no more than which
            // directory Cargo uses: not set, the directory's name, or
            // the end of it. The last two say the same to such a
            // compiler, which is given the place the directory is shown
            // at for either, and `env` says the name. For a whole build,
            // `SAID_ALIKE` records whether every target-watching part proved
            // invariance across all three (`"either"`), unset/full (`"full"`),
            // or full/relative (`"set"`).
            let mut build_said_target = false;
            if name == TARGET_DIR
                && let Some(said) = &here.target_dir_said
            {
                if self.is_build_manifest() {
                    let alike = match build_said_mode {
                        Some(b"either") => true,
                        Some(b"full") => !here.target_dir_relative,
                        Some(b"set") => said.is_some(),
                        _ => false,
                    };
                    if alike && self.said_no_more(recorded.as_deref()) {
                        current = recorded.as_deref().map(std::borrow::Cow::Borrowed);
                        build_said_target = true;
                    }
                } else {
                    let has = |entry: &[u8]| self.env.iter().any(|(name, _)| name == entry);
                    let kept = has(MOUNT_AT);
                    let taken = if !kept {
                        // A compiler that was told where its directory is saw
                        // the variable as its build had it. Somewhere else,
                        // with a variable that said no more, it is one to
                        // measure this compiler by: only where both make the
                        // same is anything kept, and what is kept says
                        // whether the two differed in having the variable.
                        here.elsewhere && self.said_no_more(recorded.as_deref())
                    } else {
                        // One that was kept from it and given what its build
                        // said, by a Jato that left the variable alone,
                        // answers a build that says the same, as it did. One
                        // that came out the same whether the variable was
                        // set or not says so.
                        said.as_deref() == recorded.as_deref()
                            || ((has(SAID_ALIKE) || here.said_elsewhere)
                                && self.said_no_more(recorded.as_deref()))
                    };
                    if taken {
                        current = recorded.as_deref().map(std::borrow::Cow::Borrowed);
                    } else if !kept {
                        // Here it answers a build that says the same.
                        current = said.as_deref().map(std::borrow::Cow::Borrowed);
                    }
                }
            }
            // Pre-0.22.308 whole builds recorded `(WORK_AT, None)` whenever a
            // part had been shown its workspace elsewhere; accept those in their
            // own checkout while requiring an exact match when a portable build
            // records `(WORK_AT, Some(at))`.
            if name == WORK_AT && recorded.is_none() && self.is_build_manifest() {
                continue;
            }
            if current.as_deref() == recorded.as_deref() {
                // Legacy script and whole-build records marked watched
                // paths without pinning them. This check also applies
                // when selecting the portable parts of an earlier build.
                // A compiler-only target variable is covered by the
                // parts we will leave out on a move. A script or an
                // unassigned pin would have cleared the whole part map.
                // A record of today says so by a pinned part that saw
                // the selection, or by one nobody can have asked for it.
                let assigned_target = build_said_target
                    || (matches!(
                        name.as_slice(),
                        b"CARGO_TARGET_DIR" | b"CARGO_BUILD_TARGET_DIR"
                    ) && self.scripts.is_empty()
                        && (self
                            .pinned
                            .iter()
                            .any(|&part| self.parts[part as usize].selection)
                            || (self.unasked == Some(Unasked::InParts)
                                && !self.pinned.is_empty())
                            || (self.is_build_manifest()
                                && self.env.iter().any(|(entry, at)| {
                                    entry == WORK_AT
                                        && at.as_ref().is_some_and(|at| {
                                            !crate::roots::marks_root(at, crate::roots::TARGET)
                                                && !crate::roots::marks_root(at, WORK)
                                        })
                                }))));
                // A compiler that was shown its target directory at a
                // place of Jato's own never saw where the directory is:
                // the variable said that place to it. The result names
                // the variable as Cargo set it, and holds wherever a
                // compiler is shown the directory at the same place,
                // which the entry saying so has to match like any other.
                // Only one compiler's result frees its watched variables
                // from a location pin: a whole build's own variables stay
                // tied as before. So is a result whose compiler was shown
                // the directory at a place inside it.
                //
                // The same holds for the workspace of a compiler that was
                // shown its workspace at such a place, by the entry that
                // says where.
                let shown = |id| {
                    if self.is_build_manifest() {
                        return false;
                    }
                    let entry = if id == crate::roots::TARGET {
                        MOUNT_AT
                    } else {
                        WORK_AT
                    };
                    self.env.iter().any(|(name, at)| {
                        name == entry
                            && at.as_ref().is_some_and(|at| {
                                !crate::roots::marks_root(at, crate::roots::TARGET)
                                    && (id == crate::roots::TARGET
                                        || !crate::roots::marks_root(at, WORK))
                            })
                    })
                };
                // The parts of a build answer for the target directory alone.
                // A variable that names another place in the checkout, as it
                // does beside `--target-dir`, told every compiler that place.
                if !here.elsewhere
                    && !(name == LIBRARY_PATH && (self.loader_only || here.compiler))
                    && let Some(value) = recorded
                    && [WORK, crate::roots::TARGET].into_iter().any(|id| {
                        crate::roots::marks_root(value, id)
                            && !(assigned_target && id == crate::roots::TARGET)
                            && !shown(id)
                            && !self.pins.iter().any(|(known, path)| {
                                *known == id && Some(path.as_path()) == here.roots.path(id)
                            })
                    })
                {
                    return Err(CheckFailure::new(
                        "env_location",
                        format!(
                            "the environment variable {} needs its original location",
                            variable.to_string_lossy()
                        ),
                    ));
                }
                continue;
            }
            if name == LIBRARY_PATH && self.loader_only {
                self.libraries_found_alike(recorded.as_deref(), here)
                    .map_err(|why| CheckFailure::new("loader", why))?;
                continue;
            }
            if name == TARGET_DIR {
                let own = here.env.get(variable).map(|v| here.roots.mark_os(v));
                let said = here
                    .target_dir_said
                    .as_ref()
                    .map_or(own.as_deref(), |said| said.as_deref());
                return Err(CheckFailure::new(
                    "env",
                    format!(
                        "the environment variable CARGO_TARGET_DIR changed: it {} then and {} now",
                        said_how(recorded.as_deref(), "was", "named"),
                        said_how(said, "is", "names"),
                    ),
                ));
            }
            return Err(CheckFailure::new(
                "env",
                format!(
                    "the environment variable {} changed",
                    variable.to_string_lossy()
                ),
            ));
        }
        for (name, recorded) in &self.which {
            let name = OsStr::from_bytes(name);
            let found = which(name, here.path);
            let found = found.as_deref().map(|p| here.roots.split(p));
            let recorded = recorded
                .as_ref()
                .map(|(root, path)| (*root, path.as_path()));
            if found != recorded {
                let at = |place: Option<(u8, &Path)>| match place {
                    Some((root, path)) => here
                        .roots
                        .join(root, path)
                        .unwrap_or_else(|| path.to_owned())
                        .display()
                        .to_string(),
                    None => "nowhere".to_owned(),
                };
                return Err(CheckFailure::new(
                    "path",
                    format!(
                        "PATH now finds a different {}: at {}, where it was at {}",
                        name.to_string_lossy(),
                        at(found),
                        at(recorded)
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Whether the loader, going through the directories its variable
    /// names now, finds every library where it found it when the command
    /// was recorded with another list.
    ///
    /// Cargo puts a directory more in the list for what a build script
    /// starts in a build than in a check, and the compilers a build
    /// script starts are the same commands in both. The loader takes the
    /// first directory that has the name it wants. So the directories in
    /// both lists have to follow one another as they did, nothing may
    /// have been found in a directory no longer listed, and a directory
    /// listed only now may hold none of the names: those of the shared
    /// objects among the inputs, wherever each was found, and of anything
    /// examined in a directory of the recorded list.
    fn libraries_found_alike(
        &self,
        recorded: Option<&[u8]>,
        here: &Here<'_>,
    ) -> Result<(), String> {
        let changed = |how: String| format!("the libraries' search path changed: {how}");
        // An entry that is no full path is a place that moves with
        // whatever looks there.
        let dirs = |list: &[u8]| -> Option<Vec<PathBuf>> {
            let mut out = Vec::new();
            for dir in list.split(|byte| *byte == b':') {
                if !dir.starts_with(b"/") {
                    return None;
                }
                let p = PathBuf::from(OsStr::from_bytes(dir));
                // Repeating a directory later in LD_LIBRARY_PATH cannot change
                // what the loader finds on the first pass.
                if !out.contains(&p) {
                    out.push(p);
                }
            }
            Some(out)
        };
        let was = match recorded {
            None => Some(Vec::new()),
            Some(list) => here.roots.unmark(list).and_then(|list| dirs(&list)),
        };
        let now = match here.env.get(OsStr::from_bytes(LIBRARY_PATH)) {
            None => Some(Vec::new()),
            Some(list) => dirs(list.as_bytes()),
        };
        let (Some(was), Some(now)) = (was, now) else {
            return Err(changed("it names a place that is not a full path".into()));
        };
        let kept = |from: &[PathBuf], other: &[PathBuf]| -> Vec<PathBuf> {
            from.iter()
                .filter(|dir| other.contains(dir))
                .cloned()
                .collect()
        };
        if kept(&was, &now) != kept(&now, &was) {
            return Err(changed("its directories are in another order".into()));
        }
        let added: Vec<&PathBuf> = now.iter().filter(|dir| !was.contains(dir)).collect();
        let mut names: Vec<&OsStr> = Vec::new();
        for input in &self.inputs {
            let (Some(parent), Some(name)) = (input.path.parent(), input.path.file_name()) else {
                continue;
            };
            let Some(parent) = here.roots.join(input.root, parent) else {
                continue;
            };
            // Resolving the output path may pass through a directory
            // directly under a loader search directory. Keep validating
            // that path, but readlink alone is no library lookup.
            if matches!(
                input.state,
                State::Dir(
                    None,
                    Directory {
                        link_only: true,
                        ..
                    }
                )
            ) {
                continue;
            }
            let listed = was.contains(&parent);
            if listed && !input.state.absent() && !now.contains(&parent) {
                return Err(changed(format!(
                    "{} was found in a directory that is no longer in it",
                    parent.join(name).display()
                )));
            }
            if listed || memchr::memmem::find(name.as_bytes(), b".so").is_some() {
                names.push(name);
            }
        }
        for dir in added {
            // The loader also looks in directories of this name for
            // libraries made for the processor at hand.
            let found = std::iter::once(OsStr::new("glibc-hwcaps"))
                .chain(names.iter().copied())
                .find(|name| fs::symlink_metadata(dir.join(name)).is_ok());
            if let Some(name) = found {
                return Err(changed(format!(
                    "{} would be found first now",
                    dir.join(name).display()
                )));
            }
        }
        Ok(())
    }

    /// Whether one input is as it was recorded. An error says how it
    /// differs, and whether it is only that a file holds something else.
    fn as_recorded(
        &self,
        input: &Input,
        here: &mut Here<'_>,
        store: &mut Store,
    ) -> Result<(), (String, Changed)> {
        let other = |why: String| Err((why, Changed::Otherwise));
        let Some(path) = here.roots.join(input.root, &input.path) else {
            return other("it was recorded with a target directory this command lacks".into());
        };
        if self.supplied_here(input, here.roots) || self.is_legacy_own_jato_input(input, &path) {
            return Ok(());
        }
        let seen = match here.examine(&path) {
            Ok(seen) => seen,
            Err(e) => return other(format!("{} cannot be examined: {e}", path.display())),
        };
        if seen.link != input.link {
            return Err((
                format!("{} is a different link", path.display()),
                Changed::LinkTarget,
            ));
        }
        if seen.shared_script_file(input, self) {
            return Err((
                format!("{} has multiple hard links", path.display()),
                Changed::Links,
            ));
        }
        let changed = || format!("{} changed", path.display());
        match (&input.state, seen.kind) {
            (State::Replaced | State::CreatedDirectory(_), _) => other(format!(
                "{} needs its build script to run again",
                path.display()
            )),
            (State::Failed(a), Kind::Failed(b)) if *a == b => Ok(()),
            (State::Failed(_), _) | (_, Kind::Failed(_)) => {
                other(format!("{} lookup result changed", path.display()))
            }
            (
                State::Absent | State::RequiresAbsence | State::SuppliedDirectory(_),
                Kind::Absent,
            ) => Ok(()),
            (state, Kind::Absent) if state.is_output_listing() => Ok(()),
            (State::Absent | State::RequiresAbsence, Kind::File)
                if here.compiler && self.takes_the_place_of_a_unit_file(input) =>
            {
                Ok(())
            }
            (State::Absent, Kind::File) => {
                let mut why = "the record wrote no file there";
                if let Some(out) = self.own_output_found_absent(input) {
                    if store.holds(out, &path, here.roots) {
                        return Ok(());
                    }
                    why = crate::cas::holds_readonly(
                        out,
                        &path,
                        None,
                        here.roots,
                        store.stamps(),
                        None,
                    )
                    .0
                    .err()
                    .unwrap_or("it changed meanwhile");
                }
                Err((
                    format!("{} now exists ({why})", path.display()),
                    Changed::Added,
                ))
            }
            (State::Absent | State::RequiresAbsence | State::SuppliedDirectory(_), _) => Err((
                format!(
                    "{} now exists ({})",
                    path.display(),
                    input.state.free_name()
                ),
                Changed::Added,
            )),
            (_, Kind::Absent) => Err((format!("{} is gone", path.display()), Changed::Removed)),
            (State::Dir(_, dir), Kind::Dir)
                if !same_directory_mode(
                    dir,
                    &seen,
                    effective_root(input, here.roots),
                    here.compiler,
                ) =>
            {
                Err((
                    format!("{} changed permissions", path.display()),
                    Changed::Permissions,
                ))
            }
            (State::Dir(None, _), Kind::Dir) => Ok(()),
            (State::Dir(Some(recorded), _), Kind::Dir) => {
                let outputs = self
                    .outputs
                    .iter()
                    .map(|out| (out.root, out.path.as_path()));
                let own = own_names((input.root, &input.path), &path, outputs, here.roots);
                let names = if own.is_empty() {
                    let shared = store.shared_stamps().map(|shared| &**shared);
                    list_known(&path, seen.stamp, store.stamps(), shared)
                } else {
                    list(&path, &own)
                };
                match names {
                    Ok(names) if names == *recorded => Ok(()),
                    Ok(_) => Err((
                        format!("the entries of {} changed", path.display()),
                        Changed::Entries,
                    )),
                    Err(e) => other(format!("{}: {e}", path.display())),
                }
            }
            (State::Probed(None), Kind::File) => Ok(()),
            (State::Probed(Some(file)), Kind::File) => {
                if !here.elsewhere
                    && !same_links(file.links, &seen, input, here.roots, here.compiler)
                {
                    return Err((
                        format!("the hard-link count of {} changed", path.display()),
                        Changed::Links,
                    ));
                }
                if !same_mode(
                    file.mode,
                    &seen,
                    effective_root(input, here.roots),
                    here.compiler,
                ) {
                    return Err((
                        format!("the permissions of {} changed", path.display()),
                        Changed::Permissions,
                    ));
                }
                if seen.stamp.is_some_and(|s| s.size == file.size) {
                    Ok(())
                } else {
                    Err((
                        format!("the length of {} changed", path.display()),
                        Changed::Size,
                    ))
                }
            }
            (
                State::File(recorded, mode, links)
                | State::Program(recorded, mode, links)
                | State::Update(recorded, mode, links),
                Kind::File,
            ) => {
                // How many names a library's metadata has in the target
                // directory is no part of what a compiler made of it: Cargo
                // and rustc give it other names while and after it is written.
                if !here.elsewhere && !same_links(*links, &seen, input, here.roots, here.compiler) {
                    return Err((
                        format!("the hard-link count of {} changed", path.display()),
                        Changed::Links,
                    ));
                }
                if !same_mode(
                    *mode,
                    &seen,
                    effective_root(input, here.roots),
                    here.compiler,
                ) {
                    return Err((
                        format!("the permissions of {} changed", path.display()),
                        Changed::Permissions,
                    ));
                }
                if matches!(input.state, State::Update(..)) && !updatable(&path) {
                    return other(format!(
                        "{} can no longer be opened for update",
                        path.display()
                    ));
                }
                let usage = DigestUse::for_input(input);
                let program = usage == DigestUse::Program;
                let digest = match seen.digest {
                    Some((kind, digest)) if kind == usage => digest,
                    _ => {
                        if program && !executable(&path) {
                            return other(format!("{} is not executable", path.display()));
                        }
                        let stamp = seen.stamp.unwrap();
                        let digest = if program {
                            store.digest_known(&path, stamp)
                        } else if usage == DigestUse::Placed {
                            store.digest_placed(&path, stamp, here.roots)
                        } else {
                            store.digest_seen(&path, stamp)
                        };
                        let digest = match digest {
                            Ok(digest) => digest,
                            Err(e) => return other(format!("{}: {e}", path.display())),
                        };
                        if let Some(seen) = here.seen.get_mut(&path) {
                            seen.digest = Some((usage, digest));
                        }
                        digest
                    }
                };
                if digest == *recorded {
                    Ok(())
                } else {
                    Err((changed(), Changed::Contents(digest)))
                }
            }
            _ => other(changed()),
        }
    }

    /// For files Cargo only probed, retain the digest found during
    /// selection. Both comparisons check links and mode before contents.
    /// Do not take a second reading after the target has been changed.
    pub fn current_probes(&self, differences: &[Difference]) -> HashMap<u32, State> {
        differences
            .iter()
            .filter_map(|d| {
                let digest = d.contents?;
                self.asked.binary_search(&d.input).ok()?;
                let state = match self.inputs[d.input as usize].state {
                    State::Program(_, mode, links) => State::Program(digest, mode, links),
                    State::File(_, mode, links) => State::File(digest, mode, links),
                    _ => return None,
                };
                Some((d.input, state))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_directory_misses_name_only_public_paths_and_search_locations() {
        let roots = Roots {
            work: Some(crate::roots::Root::at("/projects/private".into())),
            target: None,
        };
        let env = Env::from([
            ("HOME".into(), "/private/home".into()),
            ("LIBCLANG_PATH".into(), "/private/sdk/lib".into()),
            ("RUSTUP_HOME".into(), "/private/home/toolchains".into()),
            (
                "LD_LIBRARY_PATH".into(),
                "/private/lib:/private/other".into(),
            ),
            ("PATH".into(), "/usr/bin:/private/tools".into()),
        ]);
        let path = path_dirs(Path::new("/"), &env);
        let here = Here::new(&roots, &env, &path, None, false);
        for (name, label) in [
            ("/usr/lib64", "/usr/lib64"),
            ("/usr/bin", "/usr/bin"),
            ("/usr/local/lib/private", "under /usr/local/lib"),
            ("/usr/lib64/../private", "unresolved path"),
            ("/private/tools", "PATH entry 2"),
            ("/private/other", "LD_LIBRARY_PATH entry 2"),
            ("/private/sdk/lib", "LIBCLANG_PATH"),
            ("/private/sdk", "parent of LIBCLANG_PATH"),
            ("/private/home/toolchains/private", "under RUSTUP_HOME"),
            ("/private/home/private", "under HOME"),
            ("/projects", "workspace ancestor"),
            ("/var/tmp/secret\nmessage", "under /var/tmp"),
            ("/private/unknown", "outside known search paths"),
        ] {
            let input = Input {
                root: crate::roots::ABSOLUTE,
                path: name.into(),
                state: State::directory(Some([1; 32]), 0o755),
                link: None,
            };
            let mismatch = InputMismatch::new(&input, Changed::Entries, 0);
            let manifest = Manifest {
                inputs: vec![input],
                ..Default::default()
            };
            assert_eq!(
                mismatch.brief(&manifest, &here).unwrap(),
                format!("external input directory entries changed ({label})")
            );
        }
    }

    #[test]
    fn the_names_in_a_directory_are_known_by_its_stamp() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("libraries");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("libone.rlib"), b"1").unwrap();
        let mut store = Store::at(temp.path().join("cache")).unwrap();
        let (roots, env) = (Roots::default(), Env::new());
        let key = |dir: &Path| {
            crate::stamps::wait_for_stable_stamp(dir);
            crate::stamps::listing_key(Stamp::of(&fs::metadata(dir).unwrap()))
        };
        let changes: [&dyn Fn(); 5] = [
            &|| (),
            &|| fs::write(dir.join("libtwo.rlib"), b"2").unwrap(),
            &|| fs::rename(dir.join("libtwo.rlib"), dir.join("libsix.rlib")).unwrap(),
            &|| {
                fs::remove_file(dir.join("libone.rlib")).unwrap();
                fs::create_dir(dir.join("libone.rlib")).unwrap();
            },
            &|| fs::remove_dir(dir.join("libone.rlib")).unwrap(),
        ];
        let mut before = None;
        for change in changes {
            change();
            let names = list(&dir, &[]).unwrap();
            assert_ne!(before.replace(names), Some(names));
            let mut manifest = Manifest::default();
            manifest.inputs.push(Input {
                root: crate::roots::ABSOLUTE,
                path: dir.clone(),
                link: None,
                state: State::directory(
                    Some(names),
                    crate::observe::file_mode(&fs::metadata(&dir).unwrap()),
                ),
            });
            let holds = |store: &mut Store, parallel: bool| {
                let mut here = Here::new(&roots, &env, &[], None, false);
                if parallel {
                    manifest.holds_parallel(&mut here, store).is_ok()
                } else {
                    manifest.holds_detailed(&mut here, store).is_ok()
                }
            };
            // Straight after the change, whatever was known before it, and
            // once more when the directory has been left alone for a while.
            for _ in 0..2 {
                assert!(holds(&mut store, false) && holds(&mut store, true));
                let _ = key(&dir);
            }
            assert_eq!(store.stamps().get(&key(&dir)), Some(names));
            // From then on nobody reads it.
            store.stamps().put(&key(&dir), [7; 32]);
            assert!(!holds(&mut store, false) && !holds(&mut store, true));
        }
    }

    #[test]
    fn what_goes_by_one_run_is_the_one_archive_and_its_debug_files() {
        let output = |path: &str, mode: u32, encoding| Output {
            root: crate::roots::TARGET,
            path: path.into(),
            digest: [7; 32],
            size: 3,
            mode,
            encoding,
        };
        let library = |more: &[Output]| {
            let mut outputs = vec![
                output(
                    "debug/deps/liba-0123456789abcdef.rmeta",
                    0o644,
                    Encoding::Raw,
                ),
                output(
                    "debug/deps/liba-0123456789abcdef.rlib",
                    0o644,
                    Encoding::Raw,
                ),
                output("debug/deps/a-0123456789abcdef.d", 0o644, Encoding::Text),
            ];
            outputs.extend(more.iter().cloned());
            Manifest {
                outputs,
                ..Manifest::default()
            }
        };
        let paths = |manifest: &Manifest| -> Vec<PathBuf> {
            manifest
                .made_per_run()
                .into_iter()
                .map(|(path, ..)| path)
                .collect()
        };
        let archive = PathBuf::from("debug/deps/liba-0123456789abcdef.rlib");
        let debug = "debug/deps/a-0123456789abcdef.13134vcxtfm7xl2g1li90xadv.0h41cp7.rcgu.dwo";

        // The archive alone, and with the files its objects name.
        let plain = library(&[]);
        assert!(!plain.names_a_run());
        assert_eq!(paths(&plain), std::slice::from_ref(&archive));
        let split = library(&[output(debug, 0o644, Encoding::Raw)]);
        assert!(split.names_a_run());
        assert_eq!(paths(&split), [archive.clone(), PathBuf::from(debug)]);
        // What is made the same every time is compared, never taken.
        assert_eq!(split.made_alike().len(), 1);

        // Anything else leaves nothing to take: a second archive, an
        // object of its own, a debug file under a name that is no run's,
        // a file outside the target directory.
        for other in [
            output(
                "debug/deps/libb-0123456789abcdef.rlib",
                0o644,
                Encoding::Raw,
            ),
            output("debug/deps/a-0123456789abcdef.o", 0o644, Encoding::Raw),
            output(
                "debug/deps/a-0123456789abcdef.cgu.00.rcgu.dwo",
                0o644,
                Encoding::Raw,
            ),
            Output {
                root: crate::roots::WORK,
                ..output("generated.rs", 0o644, Encoding::Raw)
            },
        ] {
            let manifest = library(&[output(debug, 0o644, Encoding::Raw), other.clone()]);
            assert!(paths(&manifest).is_empty(), "{:?}", other.path);
        }
        // Metadata alone: nothing goes by a run.
        let mut check = library(&[]);
        check.outputs.remove(1);
        assert!(paths(&check).is_empty());
        // A program is compared by its bytes, and its debug files make it
        // one that no two runs link the same.
        let program = Manifest {
            outputs: vec![
                output("debug/deps/app-0123456789abcdef", 0o755, Encoding::Raw),
                output(
                    "debug/deps/app-0123456789abcdef.13134vcxtfm7xl2g1li90xadv.0h41cp7.rcgu.dwo",
                    0o644,
                    Encoding::Raw,
                ),
            ],
            ..Manifest::default()
        };
        assert!(program.names_a_run());
        assert_eq!(program.made_alike().len(), 1);
        assert!(paths(&program).is_empty());

        let proc_macro = Manifest {
            outputs: vec![
                output(
                    "debug/deps/libouter-0123456789abcdef.so",
                    0o755,
                    Encoding::Raw,
                ),
                output(
                    "debug/deps/libouter-0123456789abcdef.d",
                    0o644,
                    Encoding::Raw,
                ),
                output("debug/deps/libmarked.so", 0o755, Encoding::Text),
            ],
            ..Manifest::default()
        };
        assert!(!proc_macro.names_a_run());
        assert_eq!(proc_macro.made_alike().len(), 1);
        assert_eq!(
            proc_macro.made_alike()[0].0,
            PathBuf::from("debug/deps/libouter-0123456789abcdef.so")
        );
        assert!(paths(&proc_macro).is_empty());
    }

    #[test]
    fn displaced_readers_follow_cargo_copies_and_check_shared_paths_once() {
        let build = Manifest {
            outputs: [0, 1, 2, 3, 4, 1]
                .into_iter()
                .enumerate()
                .map(|(i, digest)| Output {
                    root: crate::roots::TARGET,
                    path: format!("debug/{i}").into(),
                    digest: [digest; 32],
                    size: 1,
                    mode: 0o644,
                    encoding: Encoding::Raw,
                })
                .collect(),
            parts: (0..5)
                .map(|i| Part {
                    reads: match i {
                        1 | 2 => vec![0],
                        3 => vec![5], // Cargo's copy of the first reader.
                        _ => vec![],
                    },
                    outputs: vec![i],
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let calls = std::cell::Cell::new(0);
        let stale = build.displaced_readers(|at| {
            calls.set(calls.get() + 1);
            build.outputs[at].digest == [0; 32]
        });
        assert_eq!(calls.get(), 2);
        assert_eq!(stale, [false, true, true, true, false]);
        assert!(build.keeps_producers(&stale, &[]));
        assert!(build.keeps_producers(&[false, false, false, false, true], &[]));
        assert!(!build.keeps_producers(&[true, false, false, false, false], &[]));
        assert!(!build.keeps_producers(&[false, true, false, false, false], &[]));
        assert!(!build.keeps_producers(&[true; 5], &[]));
        assert_eq!(build.displaced_readers(|_| false), [false; 5]);
    }

    /// Two build scripts write a file with the same bytes, as every
    /// script does that asks a C compiler which flags it takes, and a
    /// compiler reads each. When the first script runs again, the reader
    /// of its file is made again, and whoever read Cargo's copy of what
    /// that reader wrote. The second script's reader read another file.
    #[test]
    fn a_file_someone_wrote_has_no_readers_among_those_of_the_same_bytes_elsewhere() {
        // 0 and 1 are the scripts' programs, 2 and 3 their files, 4 and 5
        // what the two readers wrote, and 6 is Cargo's copy of 4.
        let build = Manifest {
            outputs: [10, 11, 7, 7, 20, 21, 20]
                .into_iter()
                .enumerate()
                .map(|(i, digest)| Output {
                    root: crate::roots::TARGET,
                    path: format!("debug/{i}").into(),
                    digest: [digest; 32],
                    size: 1,
                    mode: 0o644,
                    encoding: Encoding::Raw,
                })
                .collect(),
            parts: [
                (vec![], vec![0]),
                (vec![], vec![1]),
                (vec![2], vec![4]),
                (vec![3], vec![5]),
                (vec![6], vec![]),
            ]
            .into_iter()
            .map(|(reads, outputs)| Part {
                reads,
                outputs,
                ..Default::default()
            })
            .collect(),
            scripts: [(0, 2), (1, 3)]
                .into_iter()
                .map(|(program, output)| Script {
                    program,
                    inputs: Vec::new(),
                    outputs: vec![output],
                    started: Vec::new(),
                })
                .collect(),
            ..Default::default()
        };
        // The second script's program, run and reader can go together.
        // Never keep the reader alone or leave the script without its program.
        assert!(build.keeps_producers(&[false, true, false, true, false], &[false, true]));
        assert!(!build.keeps_producers(&[false, true, false, false, false], &[false, true]));
        assert!(!build.keeps_producers(&[false, true, false, true, false], &[false, false]));
        let consumers = |scripts: [bool; 2]| {
            let mut stale = Stale {
                again: vec![false; 5],
                scripts: scripts.to_vec(),
                ..Stale::default()
            };
            build.invalidate_consumers(&mut stale);
            (stale.again, stale.scripts)
        };
        assert_eq!(
            consumers([true, false]),
            (vec![false, false, true, false, true], vec![true, false])
        );
        assert_eq!(
            consumers([false, true]),
            (vec![false, false, false, true, false], vec![false, true])
        );
        // The compiler that makes a script's program is made again: the
        // script runs again, and its reader with it.
        let mut stale = Stale {
            again: vec![false, true, false, false, false],
            scripts: vec![false; 2],
            ..Stale::default()
        };
        build.invalidate_consumers(&mut stale);
        assert_eq!(stale.again, [false, true, false, true, false]);
        assert_eq!(stale.scripts, [false, true]);
    }

    /// A script that has to run again takes with it whoever read what it
    /// wrote, and nothing else of another command's: Cargo makes again
    /// what the script has a say in where it asks about it.
    #[test]
    fn a_script_to_run_again_leaves_another_commands_compilations_in() {
        let build = Manifest {
            outputs: (0u8..4)
                .map(|n| Output {
                    root: crate::roots::TARGET,
                    path: format!("debug/{n}").into(),
                    digest: [n; 32],
                    size: 1,
                    mode: 0o644,
                    encoding: Encoding::Raw,
                })
                .collect(),
            // The script's program, what it wrote, a reader of that and
            // a compilation that read nothing of it.
            parts: [(vec![], vec![0]), (vec![1], vec![2]), (vec![], vec![3])]
                .into_iter()
                .map(|(reads, outputs)| Part {
                    reads,
                    outputs,
                    ..Default::default()
                })
                .collect(),
            theirs: vec![0, 1, 2],
            scripts: vec![Script {
                program: 0,
                inputs: Vec::new(),
                outputs: vec![1],
                started: Vec::new(),
            }],
            ..Default::default()
        };
        let mut stale = Stale {
            again: vec![false; 3],
            scripts: vec![true],
            ..Stale::default()
        };
        build.invalidate_consumers(&mut stale);
        assert_eq!(stale.again, [false, true, false]);
        assert_eq!(stale.scripts, [true]);
    }

    #[test]
    fn a_replaced_compiler_file_has_its_compiler_and_its_readers_made_again() {
        let mut build = Manifest {
            outputs: (0u8..5)
                .map(|n| Output {
                    root: crate::roots::TARGET,
                    path: format!("debug/{n}").into(),
                    digest: [n; 32],
                    size: 1,
                    mode: 0o644,
                    encoding: Encoding::Raw,
                })
                .collect(),
            // A library, the library made from it, a test made from that,
            // one nobody of them read, and a build script's program.
            parts: (0u32..5)
                .map(|id| Part {
                    reads: match id {
                        1 => vec![0],
                        2 => vec![1],
                        _ => vec![],
                    },
                    outputs: vec![id],
                    ..Default::default()
                })
                .collect(),
            scripts: vec![Script {
                program: 4,
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut stale = build.stale_parts(&[], false).unwrap();
        stale.again[2] = true;
        stale.causes.inputs = 1;
        let retry = build
            .without_compiler_file(&stale, 0, CompilerChange::Replaced)
            .unwrap();
        assert_eq!(retry.again, [true, true, true, false, false]);
        assert_eq!(retry.scripts, [false]);
        assert_eq!((retry.causes.replaced, retry.causes.missing), (1, 0));
        let line = retry.causes.explain(&build, 3).unwrap();
        assert!(
            line.contains("inputs=1") && line.contains("consumers=1"),
            "{line}"
        );
        assert!(line.ends_with(" replaced_producers=1"), "{line}");
        // Selected already for another replaced file, it is counted once.
        let both = build
            .without_compiler_file(&retry, 1, CompilerChange::Replaced)
            .unwrap();
        assert_eq!(both.again, retry.again);
        assert_eq!(both.causes.replaced, 1);
        // A build script's program is no compiler's file to make again
        // without the script, and what is not in the record is nobody's.
        assert!(
            build
                .without_compiler_file(&stale, 4, CompilerChange::Replaced)
                .is_none()
        );
        assert!(
            build
                .without_compiler_file(&stale, 5, CompilerChange::Replaced)
                .is_none()
        );
        // A Cargo started by the script owns this compiler. Even if
        // the outer command used its result, only the script could
        // have that Cargo make it again.
        build.outputs[0].path = "inner/debug/deps/libleaf-1234567890abcdef.rlib".into();
        build.outputs.push(Output {
            path: "inner/debug/.fingerprint/leaf-1234567890abcdef/dep-lib-leaf".into(),
            digest: [5; 32],
            ..build.outputs[0].clone()
        });
        build.scripts[0].outputs.push(5);
        for change in [CompilerChange::Missing, CompilerChange::Replaced] {
            assert!(build.without_compiler_file(&stale, 0, change).is_none());
        }
    }

    #[test]
    fn missing_compiler_files_need_an_observed_consumer_in_the_selection() {
        let mut build = Manifest {
            outputs: (0u8..4)
                .map(|n| Output {
                    root: crate::roots::TARGET,
                    path: format!("debug/{n}").into(),
                    digest: [n; 32],
                    size: 1,
                    mode: 0o644,
                    encoding: Encoding::Raw,
                })
                .collect(),
            parts: (0u32..4)
                .map(|id| Part {
                    reads: match id {
                        1 => vec![0],
                        2 => vec![1],
                        _ => vec![],
                    },
                    outputs: vec![id],
                    ..Default::default()
                })
                .collect(),
            theirs: vec![0, 1, 3],
            ..Default::default()
        };
        let mut stale = build.stale_parts(&[], false).unwrap();
        stale.again[2] = true;
        stale.causes.inputs = 1;
        let retry = build
            .without_compiler_file(&stale, 0, CompilerChange::Missing)
            .unwrap();
        assert_eq!(retry.again, [true, true, true, false]);
        assert_eq!(retry.causes.missing, 1);
        // Neither the current selection nor the inputs that reach it
        // can be discarded, even when it already needs rebuilding.
        for file in 0..3 {
            assert!(
                build
                    .without_compiler_file(&stale, file, CompilerChange::MissingBorrowed)
                    .is_none()
            );
        }
        let omitted = build
            .without_compiler_file(&stale, 3, CompilerChange::MissingBorrowed)
            .unwrap();
        assert_eq!(omitted.again, [false, false, true, true]);
        assert_eq!(omitted.causes.missing, 1);
        let repeated = build
            .without_compiler_file(&omitted, 3, CompilerChange::MissingBorrowed)
            .unwrap();
        assert_eq!(repeated.causes.missing, 1);
        assert!(
            build
                .without_compiler_file(&stale, 3, CompilerChange::Missing)
                .is_none()
        );
        assert!(
            build
                .without_compiler_file(&stale, 4, CompilerChange::Missing)
                .is_none()
        );
        build.ours.push(0);
        assert!(
            build
                .without_compiler_file(&stale, 0, CompilerChange::Missing)
                .is_none()
        );
        build.ours.clear();
        build.outputs[0].root = crate::roots::WORK;
        assert!(
            build
                .without_compiler_file(&stale, 0, CompilerChange::Missing)
                .is_none()
        );
        build.outputs[0].root = crate::roots::TARGET;
        build.parts[1].outputs.push(0);
        assert!(
            build
                .without_compiler_file(&stale, 0, CompilerChange::Missing)
                .is_none()
        );
        build.parts[1].outputs.pop();
        build.scripts.push(Script {
            program: 1,
            ..Default::default()
        });
        let stale = build.stale_parts(&[], false).unwrap();
        assert!(
            build
                .without_compiler_file(&stale, 0, CompilerChange::Missing)
                .is_none()
        );
        build.scripts[0].program = 3;
        build.scripts[0].outputs.push(0);
        for file in [0, 3] {
            assert!(
                build
                    .without_compiler_file(&stale, file, CompilerChange::MissingBorrowed)
                    .is_none()
            );
        }
        assert!(
            build
                .without_compiler_file(&stale, 0, CompilerChange::Missing)
                .is_none()
        );
    }

    #[test]
    fn workspace_edit_hints_compare_the_same_file_in_one_build() {
        use crate::roots::Root;
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("lib.rs");
        fs::write(&source, "original").unwrap();
        let meta = fs::metadata(&source).unwrap();
        let old = crate::scan::digest_file(&source, &[]).unwrap().0;
        let mut m = Manifest::default();
        m.inputs.push(Input {
            root: WORK,
            path: "lib.rs".into(),
            link: None,
            state: State::File(old, crate::observe::file_mode(&meta), meta.nlink()),
        });
        let roots = Roots {
            work: Some(Root::at(temp.path().to_owned())),
            target: None,
        };
        let env = Env::new();
        let mut store = Store::at(temp.path().join("cache")).unwrap();
        fs::write(&source, "changed").unwrap();
        let new = crate::scan::digest_file(&source, &[]).unwrap().0;
        for parallel in [false, true] {
            let mut here = Here::new(&roots, &env, &[], None, false);
            let held = if parallel {
                m.holds_parallel(&mut here, &mut store)
            } else {
                m.holds_detailed(&mut here, &mut store)
            };
            let mismatch = held.unwrap_err().1.unwrap();
            let key = [parallel as u8; 32];
            let edit = mismatch.remember_edit(&store, &key, &m).unwrap();
            assert_eq!(edit.current, new);
            assert!(edit.rules_out(&store, &key));
            assert!(!edit.rules_out(&store, &[7; 32]));
            let another = InputEdit {
                path: [5; 32],
                current: new,
            };
            assert!(!another.rules_out(&store, &key));
            let reverted = InputEdit {
                path: edit.path,
                current: old,
            };
            assert!(!reverted.rules_out(&store, &key));
            for suffix in ["rmeta", "rlib"] {
                let mut input = m.clone();
                input.inputs[0].path = format!("libdep.{suffix}").into();
                let local = mismatch.remember_edit(&store, &key, &input).unwrap();
                input.inputs[0].root = crate::roots::TARGET;
                let delta = InputMismatch::new(&input.inputs[0], Changed::Contents(new), 0);
                let mut build = InputEdits::default();
                build.learn(&store, &key, &input, delta, crate::command::Scope::Build);
                assert!(!build.rules_out(&store, &key));
                let placed = delta.remember_edit(&store, &key, &input).unwrap();
                assert_ne!(local.path, placed.path);
                assert!(placed.rules_out(&store, &key));
            }
            let mut linked = m.clone();
            linked.inputs[0].link = Some(b"other".to_vec());
            assert!(mismatch.remember_edit(&store, &key, &linked).is_none());
        }
    }

    #[test]
    fn a_compiler_puts_a_unit_file_over_whatever_holds_its_name() {
        use crate::roots::{Root, TARGET};
        let temp = tempfile::tempdir().unwrap();
        let work = temp.path().join("work");
        let target = temp.path().join("out");
        fs::create_dir(&target).unwrap();
        fs::create_dir(&work).unwrap();
        // The debugging information of one codegen unit, a file a build
        // script could have made, and a unit's file this result did not
        // write.
        let unit = "lib-0123456789abcdef.7iih1z29r6cw4kd07rg36oghl.05mqp3y.rcgu.dwo";
        let other = "lib-0123456789abcdef.0abc.05mqp3y.rcgu.dwo";
        assert!(crate::split_debug::unit_name(Path::new(unit)).is_some());
        let free = |name: &str, state: State| Input {
            root: TARGET,
            path: PathBuf::from(name),
            link: None,
            state,
        };
        let wrote = |name: &str| Output {
            root: TARGET,
            path: PathBuf::from(name),
            digest: [9; 32],
            size: 4,
            mode: 0o644,
            encoding: Encoding::Raw,
        };
        let roots = Roots {
            work: Some(Root::at(work)),
            target: Some(Root::at(target.clone())),
        };
        let env = Env::new();
        let mut store = Store::at(temp.path().join("cache")).unwrap();
        let mut holds = |manifest: &Manifest, compiler: bool| {
            let mut both = Vec::new();
            for parallel in [false, true] {
                let mut here = Here::new(&roots, &env, &[], None, false);
                here.compiler = compiler;
                let held = if parallel {
                    manifest.holds_parallel(&mut here, &mut store)
                } else {
                    manifest.holds_detailed(&mut here, &mut store)
                };
                both.push(held.map_err(|(why, _)| why));
            }
            assert_eq!(both[0].is_ok(), both[1].is_ok(), "{both:?}");
            both.remove(0)
        };
        for state in [State::RequiresAbsence, State::Absent] {
            let manifest = Manifest {
                inputs: vec![free(unit, state.clone())],
                outputs: vec![wrote(unit)],
                ..Manifest::default()
            };
            // The name is free: as it was recorded, for anybody.
            let _ = fs::remove_file(target.join(unit));
            assert!(holds(&manifest, true).is_ok());
            assert!(holds(&manifest, false).is_ok());
            // What an earlier compilation left there is nothing a
            // compiler goes by. Anybody else may have.
            fs::write(target.join(unit), b"what an edit left").unwrap();
            assert!(holds(&manifest, true).is_ok(), "{state:?}");
            let why = holds(&manifest, false).unwrap_err();
            assert!(why.contains("now exists"), "{why}");
            // A file this result did not write was not there for it.
            let read = Manifest {
                inputs: vec![free(other, state.clone())],
                outputs: vec![wrote(unit)],
                ..Manifest::default()
            };
            fs::write(target.join(other), b"somebody else's").unwrap();
            let why = holds(&read, true).unwrap_err();
            assert!(why.contains("now exists"), "{why}");
            fs::remove_file(target.join(other)).unwrap();
            // Nor is any other name that had to be free a compiler's to
            // take: a macro can write a file only where there is none.
            let made = Manifest {
                inputs: vec![free("made.rs", state.clone())],
                outputs: vec![wrote("made.rs")],
                ..Manifest::default()
            };
            fs::write(target.join("made.rs"), b"kept from before").unwrap();
            let why = holds(&made, true).unwrap_err();
            assert!(why.contains("now exists"), "{why}");
            fs::remove_file(target.join("made.rs")).unwrap();
            // A directory or a link of that name is no file to replace.
            fs::remove_file(target.join(unit)).unwrap();
            fs::create_dir(target.join(unit)).unwrap();
            assert!(holds(&manifest, true).is_err(), "{state:?}");
            fs::remove_dir(target.join(unit)).unwrap();
        }
    }

    #[test]
    fn target_metadata_link_count_varies_for_compilers_and_holds_strict_for_builds() {
        use crate::roots::{ORIGINAL, Root, TARGET};
        let temp = tempfile::tempdir().unwrap();
        let work = temp.path().join("work");
        let target = temp.path().join("out");
        let outside = temp.path().join("outside");
        fs::create_dir(&target).unwrap();
        fs::create_dir(&work).unwrap();
        fs::create_dir(&outside).unwrap();
        let source = work.join("lib.rs");
        let file = target.join("libdependency.rmeta");
        let other_target = target.join("generated.txt");
        let outside_rmeta = outside.join("other.rmeta");
        let private = target.join("private");
        let stage = target.join("archive");
        fs::write(&source, b"original").unwrap();
        fs::write(&file, b"metadata").unwrap();
        fs::write(&other_target, b"plain").unwrap();
        fs::write(&outside_rmeta, b"outside").unwrap();
        fs::hard_link(&file, &private).unwrap();
        let input = |root: u8, path: &Path, stored_path: PathBuf| {
            let meta = fs::metadata(path).unwrap();
            Input {
                root,
                path: stored_path,
                link: None,
                state: State::File(
                    crate::scan::digest_file(path, &[]).unwrap().0,
                    crate::observe::file_mode(&meta),
                    meta.nlink(),
                ),
            }
        };
        let mut manifest = Manifest::default();
        manifest
            .inputs
            .push(input(TARGET, &file, file.file_name().unwrap().into()));
        manifest.inputs.push(input(ORIGINAL, &file, file.clone()));
        manifest
            .inputs
            .push(input(WORK, &source, source.file_name().unwrap().into()));
        let roots = Roots {
            work: Some(Root::at(work.clone())),
            target: Some(Root::at(target.clone())),
        };
        let env = Env::new();
        let mut store = Store::at(temp.path().join("cache")).unwrap();
        // Compiler tolerates 2 -> 3 and 2 -> 1 on TARGET .rmeta (including its
        // ORIGINAL full path inside this target) in both serial and parallel checks.
        for parallel in [false, true] {
            for links in [3u64, 1u64] {
                if links == 3 {
                    fs::hard_link(&file, &stage).unwrap();
                } else {
                    fs::remove_file(&private).unwrap();
                }
                assert_eq!(fs::metadata(&file).unwrap().nlink(), links);
                let mut here = Here::new(&roots, &env, &[], None, false);
                here.compiler = true;
                let res = if parallel {
                    manifest.holds_parallel(&mut here, &mut store)
                } else {
                    manifest.holds_detailed(&mut here, &mut store)
                };
                res.unwrap();
                // Whole builds, build scripts and tests still check exact link count.
                let mut build_here = Here::new(&roots, &env, &[], None, false);
                let (_, detail) = if parallel {
                    manifest.holds_parallel(&mut build_here, &mut store)
                } else {
                    manifest.holds_detailed(&mut build_here, &mut store)
                }
                .unwrap_err();
                assert_eq!(
                    detail.unwrap().to_string(),
                    "input mismatch root=target kind=rmeta change=hard_links"
                );
                // Restating for an enclosing build updates both TARGET and ORIGINAL.
                let restated = manifest.with_the_modes_here(&roots).unwrap();
                assert!(matches!(restated.inputs[0].state, State::File(_, _, n) if n == links));
                assert!(matches!(restated.inputs[1].state, State::File(_, _, n) if n == links));
                assert!(restated.with_the_modes_here(&roots).is_none());
                if links == 3 {
                    fs::remove_file(&stage).unwrap();
                } else {
                    fs::hard_link(&file, &private).unwrap();
                }
            }
        }
        // Any other file of the target directory or the workspace still needs
        // its exact link count, for compilers too. What another program calls
        // a file outside both is nothing to anybody.
        for (root, path, rel, exact) in [
            (
                TARGET,
                other_target.as_path(),
                PathBuf::from("generated.txt"),
                true,
            ),
            (WORK, source.as_path(), PathBuf::from("lib.rs"), true),
            (
                ORIGINAL,
                outside_rmeta.as_path(),
                outside_rmeta.clone(),
                false,
            ),
        ] {
            let mut m = Manifest::default();
            m.inputs.push(input(root, path, rel));
            let extra = temp.path().join("extra-link");
            fs::hard_link(path, &extra).unwrap();
            for compiler in [true, false] {
                let mut here = Here::new(&roots, &env, &[], None, false);
                here.compiler = compiler;
                let held = m.holds_detailed(&mut here, &mut store);
                if exact {
                    let err = held.unwrap_err();
                    assert_eq!(err.1.unwrap().change, Changed::Links);
                } else {
                    held.unwrap();
                }
            }
            assert!(m.with_the_modes_here(&roots).is_none());
            fs::remove_file(&extra).unwrap();
        }
    }

    #[test]
    fn output_modes_remap_across_umasks_when_standard() {
        let state_rmeta = Output::STATE_LINK | 0o644;
        let single_out = Output::SINGLE_LINK | 0o644;
        // Standard 0666/0777 modes map cleanly in both directions and preserve flags.
        assert_eq!(
            Output::remap_mode_for_umask(0o644, 0o022, 0o077),
            Some(0o600)
        );
        assert_eq!(
            Output::remap_mode_for_umask(0o755, 0o022, 0o077),
            Some(0o700)
        );
        assert_eq!(
            Output::remap_mode_for_umask(0o600, 0o077, 0o022),
            Some(0o644)
        );
        assert_eq!(
            Output::remap_mode_for_umask(0o700, 0o077, 0o022),
            Some(0o755)
        );
        assert_eq!(
            Output::remap_mode_for_umask(0o660, 0o007, 0o002),
            Some(0o664)
        );
        assert_eq!(
            Output::remap_mode_for_umask(0o770, 0o007, 0o027),
            Some(0o750)
        );
        assert_eq!(
            Output::remap_mode_for_umask(state_rmeta, 0o022, 0o077),
            Some(Output::STATE_LINK | 0o600)
        );
        assert_eq!(
            Output::remap_mode_for_umask(single_out, 0o022, 0o077),
            Some(Output::SINGLE_LINK | 0o600)
        );
        // Custom modes, special bits, and masks that clear owner bits are declined.
        let explicit = Output::KEEP_UMASK | 0o644;
        assert_eq!(Output::remap_mode_for_umask(explicit, 0o022, 0o077), None);
        assert_eq!(
            Output::remap_mode_for_umask(explicit, 0o022, 0o022),
            Some(explicit)
        );
        assert_eq!(Output::remap_mode_for_umask(0o600, 0o022, 0o077), None);
        assert_eq!(Output::remap_mode_for_umask(0o640, 0o022, 0o077), None);
        assert_eq!(Output::remap_mode_for_umask(0o644, 0o077, 0o022), None);
        assert_eq!(Output::remap_mode_for_umask(0o444, 0o022, 0o077), None);
        assert_eq!(Output::remap_mode_for_umask(0o4755, 0o022, 0o077), None);
        assert_eq!(Output::remap_mode_for_umask(0o600, 0o177, 0o022), None);
        assert_eq!(Output::remap_mode_for_umask(0o644, 0o022, 0o177), None);

        // Manifest::remap_outputs_for_umask is all-or-nothing.
        let out = |mode| Output {
            root: crate::roots::TARGET,
            path: "a".into(),
            digest: [1; 32],
            size: 1,
            mode,
            encoding: Encoding::Raw,
        };
        let mut good = Manifest {
            outputs: vec![out(0o644), out(0o755), out(Output::STATE_LINK | 0o644)],
            ..Manifest::default()
        };
        assert!(good.remap_outputs_for_umask(0o022, 0o077));
        assert_eq!(
            good.outputs.iter().map(|o| o.mode).collect::<Vec<_>>(),
            vec![0o600, 0o700, Output::STATE_LINK | 0o600]
        );
        let mut custom = Manifest {
            outputs: vec![out(0o644), out(0o600)],
            ..Manifest::default()
        };
        assert!(!custom.remap_outputs_for_umask(0o022, 0o077));
        assert_eq!(
            custom.outputs.iter().map(|o| o.mode).collect::<Vec<_>>(),
            vec![0o644, 0o600]
        );
    }

    #[test]
    fn a_target_file_and_its_absolute_name_need_different_digests() {
        use crate::roots::{ORIGINAL, Root, TARGET};
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("destination");
        fs::create_dir(&target).unwrap();
        let file = target.join("generated.rs");
        fs::write(&file, format!("// {}", target.display())).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        let roots = Roots {
            work: None,
            target: Some(Root::at(target)),
        };
        let env = Env::new();
        let mut store = Store::at(temp.path().join("cache")).unwrap();
        let stamp = Stamp::of(&fs::metadata(&file).unwrap());
        let raw = store.digest_seen(&file, stamp).unwrap();
        let placed = store.digest_placed(&file, stamp, &roots).unwrap();
        assert_ne!(raw, placed);
        let mut relative = Manifest::default();
        relative.inputs.push(Input {
            root: TARGET,
            path: "generated.rs".into(),
            link: None,
            state: State::File(placed, 0o644, 1),
        });
        let mut absolute = Manifest::default();
        absolute.inputs.push(Input {
            root: ORIGINAL,
            path: file,
            link: None,
            state: State::File(raw, 0o644, 1),
        });
        for check in [Manifest::holds_detailed, Manifest::holds_parallel] {
            for (first, next, wrong) in
                [(&relative, &absolute, placed), (&absolute, &relative, raw)]
            {
                let mut here = Here::new(&roots, &env, &[], None, false);
                assert!(check(first, &mut here, &mut store).is_ok());
                assert!(check(next, &mut here, &mut store).is_ok());
                let mut stale = Manifest::default();
                stale.inputs.push(Input {
                    state: State::File(wrong, 0o644, 1),
                    ..next.inputs[0].clone()
                });
                assert!(check(first, &mut here, &mut store).is_ok());
                assert!(check(&stale, &mut here, &mut store).is_err());
            }
        }
    }

    #[test]
    fn input_mismatch_trace_agrees_across_lookup_paths_and_hides_names() {
        use crate::roots::{Root, TARGET};
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("private");
        fs::create_dir(&target).unwrap();
        let name = "private-name.rmeta";
        let file = target.join(name);
        fs::write(&file, b"observed").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        let roots = Roots {
            work: None,
            target: Some(Root::at(target)),
        };
        let env = Env::new();
        let here = || Here::new(&roots, &env, &[], None, false);
        let mut store = Store::at(temp.path().join("cache")).unwrap();
        let mut manifest = Manifest::default();
        manifest.inputs.push(Input {
            root: TARGET,
            path: name.into(),
            link: None,
            state: State::File([0; 32], 0o644, 1),
        });
        let mut check = |expected: &str| {
            for (_, detail) in [
                manifest
                    .holds_detailed(&mut here(), &mut store)
                    .unwrap_err(),
                manifest
                    .holds_parallel(&mut here(), &mut store)
                    .unwrap_err(),
            ] {
                assert_eq!(
                    detail.unwrap().to_string(),
                    format!("input mismatch root=target kind=rmeta change={expected}")
                );
            }
        };
        check("contents");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o744)).unwrap();
        check("permissions");
        fs::hard_link(&file, temp.path().join("second")).unwrap();
        check("hard_links");
        fs::remove_file(&file).unwrap();
        check("removed");
    }

    #[test]
    fn input_readers_scale_with_both_the_manifest_and_the_host() {
        for (inputs, readers) in [
            (512, 2),
            (620, 3),
            (794, 4),
            (1440, 4),
            (2048, 8),
            (4096, 16),
            (44000, 24),
        ] {
            assert_eq!(input_threads(inputs, 64), readers);
            assert_eq!(input_threads(inputs, 1), 1);
            assert_eq!(input_threads(inputs, 2), 2);
        }
    }

    #[test]
    fn parallel_edits_keep_changed_cargo_probes_without_a_second_candidate() {
        use crate::roots::{Root, TARGET};
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target");
        fs::create_dir(&target).unwrap();
        let file = target.join("generated.rs");
        fs::write(&file, format!("// {}", target.display())).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        let roots = Roots {
            work: None,
            target: Some(Root::at(target)),
        };
        let env = Env::new();
        let mut store = Store::at(temp.path().join("cache")).unwrap();
        let stamp = Stamp::of(&fs::metadata(&file).unwrap());
        let digest = store.digest_placed(&file, stamp, &roots).unwrap();
        assert_ne!(digest, store.digest_seen(&file, stamp).unwrap());

        let mut manifest = Manifest::default();
        manifest.inputs.push(Input {
            root: TARGET,
            path: "generated.rs".into(),
            link: None,
            state: State::File([0; 32], 0o644, 1),
        });
        manifest.asked.push(0);
        for count in [1, 512] {
            while manifest.inputs.len() < count {
                manifest.inputs.push(Input {
                    root: TARGET,
                    path: format!("missing-{}", manifest.inputs.len()).into(),
                    link: None,
                    state: State::Absent,
                });
            }
            for save in [false, true] {
                let mut here = Here::new(&roots, &env, &[], None, false);
                let edits = manifest
                    .differences_with_seen(&mut here, &mut store, 2, save)
                    .unwrap();
                assert_eq!(edits.len(), 1);
                assert_eq!(
                    manifest.current_probes(&edits).remove(&0),
                    Some(State::File(digest, 0o644, 1)),
                    "inputs={count} save={save}"
                );
                if count == 512 && !save {
                    assert!(here.seen.len() <= 1);
                }
                let failure = manifest
                    .differences_with_seen(&mut here, &mut store, 0, save)
                    .unwrap_err();
                assert_eq!(failure.check, "difference_limit");
                assert!(failure.why.contains("more than 0 other files"));
            }
        }
    }

    #[test]
    fn an_output_listing_checks_surviving_names_and_can_restore_a_missing_parent() {
        use crate::roots::{Root, TARGET};
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target");
        let dir = target.join("products");
        let roots = Roots {
            work: None,
            target: Some(Root::at(target)),
        };
        let env = Env::new();
        let here = || Here::new(&roots, &env, &[], None, false);
        let mut store = Store::at(temp.path().join("cache")).unwrap();
        let mut m = Manifest::default();
        m.inputs.push(Input {
            root: TARGET,
            path: "products".into(),
            link: None,
            state: State::output_listing(0o750),
        });
        m.outputs.push(Output {
            root: TARGET,
            path: "products/ours".into(),
            digest: [0; 32],
            size: 0,
            mode: 0o644,
            encoding: Encoding::Raw,
        });
        let saved = Manifest::decode(&m.encode().unwrap()).unwrap();
        assert_eq!(saved, m);
        let mut check = |valid| {
            assert_eq!(
                saved.check_target(&roots, &mut store, None, false).is_ok(),
                valid
            );
            assert_eq!(saved.holds_parallel(&mut here(), &mut store).is_ok(), valid);
        };
        check(true);
        fs::create_dir_all(&dir).unwrap();
        // What others may do there is the mask it was made under, here
        // as where the record was made. What its owner may do is not.
        for made_under in [0o755, 0o700, 0o775] {
            fs::set_permissions(&dir, fs::Permissions::from_mode(made_under)).unwrap();
            check(true);
        }
        for other in [0o550, 0o1750, 0o2750] {
            fs::set_permissions(&dir, fs::Permissions::from_mode(other)).unwrap();
            check(false);
        }
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o750)).unwrap();
        check(true);
        fs::write(dir.join("ours"), "").unwrap();
        check(true);
        fs::write(dir.join("other"), "").unwrap();
        check(false);
        assert!(!m.inputs[0].state.merge(&State::directory(None, 0o750)));
        m.inputs[0].state = State::output_listing(0o10000);
        assert!(Manifest::decode(&m.encode().unwrap()).is_err());
        m.inputs[0].state = State::output_listing(0o750);
        m.inputs[0].root = WORK;
        assert!(Manifest::decode(&m.encode().unwrap()).is_err());
    }

    #[test]
    fn parallel_listings_match_serial_checks_and_notice_new_siblings() {
        use crate::roots::{Root, TARGET};
        use std::os::unix::ffi::OsStringExt;

        let temp = tempfile::tempdir().unwrap();
        let work = temp.path().join("checkout");
        let dir = work.join("listed");
        let target = dir.join("build/target");
        fs::create_dir_all(&target).unwrap();
        fs::create_dir_all(dir.join("generated/nested")).unwrap();
        let odd = OsString::from_vec(vec![b'x', 0xff]);
        fs::write(dir.join(&odd), "").unwrap();
        fs::write(dir.join("source"), "").unwrap();
        let roots = Roots {
            work: Some(Root::at(work)),
            target: Some(Root::at(target)),
        };
        let env = Env::new();
        let here = || Here::new(&roots, &env, &[], None, false);
        let mut store = Store::at(temp.path().join("cache")).unwrap();
        let mut manifest = Manifest::default();
        let output = |root, path| Output {
            root,
            path,
            digest: [0; 32],
            size: 0,
            mode: 0o644,
            encoding: Encoding::Raw,
        };
        manifest
            .outputs
            .push(output(WORK, Path::new("listed").join(&odd)));
        for i in 0..256 {
            manifest
                .outputs
                .push(output(WORK, format!("listed/generated/nested/{i}").into()));
            manifest
                .outputs
                .push(output(TARGET, format!("debug/deps/{i}").into()));
        }
        for (path, names) in [
            (
                "listed",
                vec![ListedEntry {
                    name: "source".into(),
                    kind: libc::DT_REG,
                }],
            ),
            ("listed/generated", vec![]),
        ] {
            manifest.inputs.push(Input {
                root: WORK,
                path: path.into(),
                link: None,
                state: State::directory(Some(listing_digest(names)), 0o755),
            });
        }
        let own = manifest.index_dir_own();
        assert_eq!(own.len(), 2);
        assert_eq!(own[&(WORK, Path::new("listed"))].len(), 2);
        assert!(own[&(WORK, Path::new("listed/generated"))].contains(OsStr::new("nested")));
        for changed in [false, true] {
            if changed {
                fs::write(dir.join("generated/sibling"), "").unwrap();
            }
            let serial = manifest
                .differences_with_seen(&mut here(), &mut store, 2, true)
                .unwrap();
            let parallel = manifest
                .differences_parallel(&mut here(), &mut store, 2, true)
                .unwrap();
            assert_eq!(serial.len(), usize::from(changed));
            assert_eq!(serial, parallel);
            assert_eq!(
                manifest.holds_parallel(&mut here(), &mut store).is_err(),
                changed
            );
            assert_eq!(manifest.holds(&mut here(), &mut store).is_err(), changed);
        }
    }

    #[test]
    fn a_registry_symlink_has_a_directory_as_its_relative_parent() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = tmp.path().join("registry");
        let link = tmp.path().join("link");
        fs::create_dir_all(registry.join("src/crate")).unwrap();
        std::os::unix::fs::symlink(&registry, &link).unwrap();
        let work = link.join("src/crate");
        let around = Surroundings::of(&work, &Env::new());
        let absolute = Input {
            root: crate::roots::ABSOLUTE,
            path: link.clone(),
            link: Some(registry.as_os_str().as_encoded_bytes().to_vec()),
            state: State::directory_link(&link),
        };
        let twin = absolute.workspace_twin(&work, &around);
        assert_eq!(twin.path, Path::new("../.."));
        assert_eq!(twin.link, None);
        assert!(absolute.link.is_some());
        // A nested symlink can send the same sequence of parent steps to a
        // different tree. Keep the conservative condition on those paths.
        let other = tmp.path().join("other");
        fs::create_dir_all(other.join("crate")).unwrap();
        std::os::unix::fs::symlink(&other, registry.join("alias")).unwrap();
        let work = link.join("alias/crate");
        assert_eq!(
            absolute
                .workspace_twin(&work, &Surroundings::of(&work, &Env::new()))
                .link,
            absolute.link
        );
    }

    #[test]
    fn a_name_where_a_result_was_made_restates_an_input_by_its_place() {
        let file = |root: u8, path: &str| Input {
            root,
            path: PathBuf::from(path),
            link: None,
            state: State::File([1; 32], 0o644, 1),
        };
        let original = crate::roots::ORIGINAL;
        let target = crate::roots::TARGET;
        let m = Manifest {
            pins: vec![
                (WORK, PathBuf::from("/a/checkout")),
                (target, PathBuf::from("/a/checkout/target")),
            ],
            inputs: vec![
                file(WORK, "high/src/lib.rs"),
                file(target, "debug/deps/liblow.rmeta"),
                // The source by the name it had there, and the library.
                file(original, "/a/checkout/high/src/lib.rs"),
                file(original, "/a/checkout/target/debug/deps/liblow.rmeta"),
                // A file of the workspace nothing says by its place, one
                // that is in the target directory and not in the
                // workspace under that name, and one of neither.
                file(original, "/a/checkout/high/src/other.rs"),
                file(original, "/a/checkout/target/high/src/lib.rs"),
                file(original, "/usr/include/stdio.h"),
                file(crate::roots::ABSOLUTE, "/a/checkout/high/src/lib.rs"),
            ],
            ..Manifest::default()
        };
        assert_eq!(m.restated_where_made(), HashSet::from([2, 3]));
        // A result that does not say where it was made restates nothing.
        let unplaced = Manifest {
            pins: Vec::new(),
            ..m.clone()
        };
        assert!(unplaced.restated_where_made().is_empty());
        // Tied to its workspace alone, it says nothing of its target.
        let work_only = Manifest {
            pins: vec![(WORK, PathBuf::from("/a/checkout"))],
            ..m
        };
        assert_eq!(work_only.restated_where_made(), HashSet::from([2]));
    }

    #[test]
    fn a_search_above_the_workspace_has_to_find_the_same_from_another() {
        let temp = tempfile::tempdir().unwrap();
        let top = temp.path();
        let settings = Path::new(".cargo/config.toml");
        // As recorded in `first/ws`: Cargo looked for settings in every
        // directory up to `top`, and found those of `top` itself.
        let there = top.join(settings);
        fs::create_dir_all(there.parent().unwrap()).unwrap();
        fs::write(&there, "").unwrap();
        let m = Manifest {
            walks: vec![Walk {
                name: settings.to_owned(),
                top: top.to_owned(),
                found: vec![there.clone()],
            }],
            ..Manifest::default()
        };
        let nothing = |_: &Path| false;
        let work = |name: &str| {
            let dir = top.join(name);
            fs::create_dir_all(&dir).unwrap();
            dir
        };
        // The same from a workspace beside it, and from one further down.
        assert_eq!(m.walks_hold(&work("second/ws"), nothing), Ok(()));
        let deeper = work("third/further/down/ws");
        assert_eq!(m.walks_hold(&deeper, nothing), Ok(()));
        // Settings nearer to that workspace than those recorded.
        let nearer = top.join("third/further").join(settings);
        fs::create_dir_all(nearer.parent().unwrap()).unwrap();
        fs::write(&nearer, "").unwrap();
        let why = m.walks_hold(&deeper, nothing).unwrap_err();
        assert!(why.ends_with("is above this workspace"), "{why}");
        // Unless they have a name of their own, as Cargo's home has.
        assert_eq!(m.walks_hold(&deeper, |path| path == nearer), Ok(()));
        // A workspace that is not below the directory searched up to.
        let elsewhere = tempfile::tempdir().unwrap();
        let why = m.walks_hold(elsewhere.path(), nothing).unwrap_err();
        assert!(why.contains("is not below"), "{why}");
        // What was found is gone.
        fs::remove_file(&there).unwrap();
        let why = m.walks_hold(&work("second/ws"), nothing).unwrap_err();
        assert!(why.ends_with("is not above this workspace"), "{why}");
    }

    #[test]
    fn loader_only_paths_and_watched_strings_have_distinct_keys() {
        use crate::roots::{Root, TARGET};
        let recipe = [41; 32];
        let roots = Roots {
            work: Some(Root::at("/repo".into())),
            target: Some(Root::at("/target".into())),
        };
        let dir = OsStr::new("/target/lib:/repo/native");
        let marked = roots.mark_os(dir).into_owned();
        let name = OsStr::from_bytes(LIBRARY_PATH);
        let env: Env = [(name.to_owned(), dir.to_owned())].into_iter().collect();
        let mut here = Here::new(&roots, &env, &[], None, false);
        let mut m = Manifest {
            env: vec![(LIBRARY_PATH.to_vec(), Some(marked.clone()))],
            ..Manifest::default()
        };
        let (legacy, bytes) = m.encode_with_key(&recipe).unwrap();
        let old = Manifest::decode_verified(&bytes, &recipe, &legacy).unwrap();
        assert!(old.settled(&mut here).is_err());
        // Compiler dep-info has had literal guards since before this
        // format. Its old implicit search list is safe on an exact match.
        here.compiler = true;
        assert!(old.settled(&mut here).is_ok());
        here.compiler = false;
        m.loader_only = true;
        assert!(!m.pin_watched_env(&roots));
        let (key, bytes) = m.encode_with_key(&recipe).unwrap();
        assert_ne!(key, legacy);
        let raw = crate::wire::decompress_record(&bytes, MAX_MANIFEST).unwrap();
        assert!(
            Manifest::check_pins_zero_alloc(&raw, &recipe, &key, &roots)
                .unwrap()
                .is_none()
        );
        let loaded = Manifest::decode_verified(&bytes, &recipe, &key).unwrap();
        assert!(loaded.loader_only);
        assert!(loaded.settled(&mut here).is_ok());
        assert!(Manifest::decode_verified(&bytes, &recipe, &legacy).is_err());
        m.loader_only = false;
        assert!(m.pin_watched_env(&roots));
        assert!(m.settled(&mut here).is_ok());
        let other = Roots {
            work: Some(Root::at("/repo".into())),
            target: Some(Root::at("/other".into())),
        };
        let changed: Env = [(name.to_owned(), "/other/lib:/repo/native".into())]
            .into_iter()
            .collect();
        let mut moved = Here::new(&other, &changed, &[], None, false);
        assert_eq!(
            m.settled_anywhere(&mut moved).unwrap_err().check,
            "env_location"
        );
        assert!(loaded.settled(&mut moved).is_ok());
        m.pins.retain(|(id, _)| *id != TARGET);
        assert_eq!(
            m.settled_anywhere(&mut here).unwrap_err().check,
            "env_location"
        );
        m.env = vec![(b"WATCHED".to_vec(), Some(marked))];
        let literal: Env = [("WATCHED".into(), dir.to_owned())].into_iter().collect();
        here = Here::new(&roots, &literal, &[], None, false);
        assert!(m.settled(&mut here).is_err());
        assert!(m.pin_watched_env(&roots));
        assert!(m.settled(&mut here).is_ok());
        assert!(Manifest::read_env(&mut Reader(&[2, 0]), b"WATCHED").is_err());
        assert!(Manifest::read_env(&mut Reader(&[2, 2]), LIBRARY_PATH).is_err());
    }

    #[test]
    fn a_record_that_answered_says_the_modes_that_are_here() {
        use crate::roots::{Root, TARGET};
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let (work, target, outside) = (
            tmp.path().join("work"),
            tmp.path().join("target"),
            tmp.path().join("outside"),
        );
        for dir in [&work, &target, &outside] {
            fs::create_dir_all(dir.join("dir")).unwrap();
            fs::write(dir.join("file"), "x").unwrap();
        }
        let chmod = |path: PathBuf, mode: u32| {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap()
        };
        chmod(work.join("dir"), 0o700);
        chmod(work.join("file"), 0o600);
        chmod(target.join("dir"), 0o775);
        chmod(target.join("file"), 0o664);
        chmod(outside.join("dir"), 0o700);
        chmod(outside.join("file"), 0o600);
        let roots = Roots {
            work: Some(Root::at(work.clone())),
            target: Some(Root::at(target.clone())),
        };
        let digest = [7; 32];
        let input = |root: u8, path: PathBuf, state: State| Input {
            root,
            path,
            link: None,
            state,
        };
        let recorded = Manifest {
            inputs: vec![
                // Made where others might enter and read.
                input(WORK, "dir".into(), State::directory(None, 0o755)),
                input(WORK, "file".into(), State::File(digest, 0o644, 1)),
                input(TARGET, "dir".into(), State::directory(Some(digest), 0o755)),
                input(TARGET, "file".into(), State::Program(digest, 0o644, 1)),
                // Outside the build nothing is anybody's mask alone.
                input(
                    crate::roots::ABSOLUTE,
                    outside.join("dir"),
                    State::directory(None, 0o755),
                ),
                input(
                    crate::roots::ABSOLUTE,
                    outside.join("file"),
                    State::File(digest, 0o644, 1),
                ),
                // Neither a mode nor anything that is there.
                input(WORK, "none".into(), State::Absent),
                input(TARGET, "gone".into(), State::directory(None, 0o755)),
            ],
            ..Manifest::default()
        };
        let here = recorded.with_the_modes_here(&roots).unwrap();
        let modes = |m: &Manifest| -> Vec<Option<u16>> {
            m.inputs
                .iter()
                .map(|input| match &input.state {
                    State::Dir(_, dir) => Some(dir.mode),
                    State::File(_, mode, _)
                    | State::Program(_, mode, _)
                    | State::Update(_, mode, _) => Some(*mode),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(
            modes(&here),
            [
                Some(0o700),
                Some(0o600),
                Some(0o775),
                Some(0o664),
                Some(0o755),
                Some(0o644),
                None,
                Some(0o755)
            ]
        );
        // Nothing else of the record is another.
        assert!(matches!(here.inputs[2].state, State::Dir(Some(d), _) if d == digest));
        assert!(matches!(here.inputs[3].state, State::Program(d, _, 1) if d == digest));
        // What it says now is what is here.
        assert!(here.with_the_modes_here(&roots).is_none());
        // What the owner may do is no mask's doing: a lookup turns that
        // down, and nothing is restated to let it pass.
        chmod(work.join("file"), 0o700);
        chmod(target.join("dir"), 0o555);
        assert!(here.with_the_modes_here(&roots).is_none());
        chmod(target.join("dir"), 0o775);
    }

    #[test]
    fn a_mode_is_compared_by_what_the_owner_may_do_with_a_file_of_the_build() {
        let seen = |mode: u16, owned: bool| Seen {
            link: None,
            kind: Kind::Dir,
            stamp: None,
            mode,
            owned,
            links: 1,
            digest: None,
        };
        for root in [WORK, crate::roots::TARGET] {
            // Another mask: what others may do there.
            for (recorded, now) in [
                (0o755, 0o700),
                (0o755, 0o775),
                (0o2700, 0o2775),
                (0o644, 0o600),
            ] {
                assert!(
                    same_mode(recorded, &seen(now, true), root, true),
                    "{recorded:o} {now:o}"
                );
                // Somebody else's file is to the caller what its other
                // bits say, and a script can read any of them.
                assert!(
                    !same_mode(recorded, &seen(now, false), root, true),
                    "{recorded:o} {now:o}"
                );
                assert!(
                    !same_mode(recorded, &seen(now, true), root, false),
                    "{recorded:o} {now:o}"
                );
            }
            // What the owner may do.
            for (recorded, now) in [
                (0o755, 0o555),
                (0o644, 0o744),
                (0o755, 0o655),
                (0o600, 0o400),
                (0o755, 0o2775),
                (0o755, 0o4755),
            ] {
                assert!(
                    !same_mode(recorded, &seen(now, true), root, true),
                    "{recorded:o} {now:o}"
                );
            }
        }
        // Outside the workspace and the target directory nothing says
        // who made a file.
        for root in [crate::roots::ABSOLUTE, crate::roots::ORIGINAL] {
            assert!(!same_mode(0o755, &seen(0o700, true), root, true));
            assert!(same_mode(0o755, &seen(0o755, false), root, false));
        }
    }

    #[test]
    fn a_target_directory_said_another_way_is_taken_only_where_that_says_no_more() {
        use crate::roots::Root;
        let at = |work: &str| Roots {
            work: Some(Root::at(work.into())),
            target: Some(Root::at(format!("{work}/target").into())),
        };
        let (here, there) = (at("/repo"), at("/other/checkout"));
        let shown = b"/cache/mnt/target".to_vec();
        // What a compiler that is kept from its target directory is said
        // to have been given: the place the directory is shown at, the
        // variable naming the directory where the build set it, and that
        // a result made either way will do.
        let env = |set: bool| -> Env {
            let mut env: Env = [
                (
                    OsStr::from_bytes(MOUNT_AT).to_owned(),
                    "/cache/mnt/target".into(),
                ),
                (OsStr::from_bytes(SAID_ALIKE).to_owned(), "either".into()),
            ]
            .into_iter()
            .collect();
            if set {
                env.insert("CARGO_TARGET_DIR".into(), "/repo/target".into());
            }
            env
        };
        // The build said nothing, the end of the name, or the name.
        let said = [
            None,
            Some(b"target".to_vec()),
            Some(here.mark(b"/repo/target").into_owned()),
        ];
        let check = |m: &Manifest, set: bool, said: Option<&Option<Vec<u8>>>, elsewhere: bool| {
            let env = env(set);
            let mut at = Here::new(&here, &env, &[], None, false);
            at.target_dir_said = said.cloned();
            at.elsewhere = elsewhere;
            m.settled_anywhere(&mut at).map_err(|e| e.why)
        };
        let hidden = |recorded: Option<&[u8]>, either: bool| {
            let mut env = vec![
                (MOUNT_AT.to_vec(), Some(shown.clone())),
                (TARGET_DIR.to_vec(), recorded.map(<[u8]>::to_vec)),
            ];
            if either {
                env.push((SAID_ALIKE.to_vec(), Some(b"either".to_vec())));
            }
            Manifest {
                env,
                ..Manifest::default()
            }
        };
        let name = here.mark(b"/repo/target").into_owned();
        // A result whose compiler was given the directory's name answers
        // a build that says the name or its end, and not one that says
        // nothing: whether the variable is set is something code goes by.
        let named = hidden(Some(&name), false);
        assert_eq!(check(&named, true, Some(&said[1]), false), Ok(()));
        assert_eq!(check(&named, true, Some(&said[2]), false), Ok(()));
        assert_eq!(
            check(&named, false, Some(&said[0]), false),
            Err("the environment variable CARGO_TARGET_DIR changed: it named the target directory in full then and is not set now".to_owned())
        );
        // And the reverse.
        let unset = hidden(None, false);
        assert_eq!(check(&unset, false, Some(&said[0]), false), Ok(()));
        assert_eq!(
            check(&unset, true, Some(&said[1]), false),
            Err("the environment variable CARGO_TARGET_DIR changed: it was not set then and names a directory from where Cargo was started now".to_owned())
        );
        assert!(check(&unset, true, Some(&said[2]), false).is_err());
        // One that came out the same either way says so, and answers all
        // three.
        for either in [hidden(Some(&name), true), hidden(None, true)] {
            for (set, said) in [(false, &said[0]), (true, &said[1]), (true, &said[2])] {
                assert_eq!(check(&either, set, Some(said), false), Ok(()));
            }
            // Not a build whose variable names another directory, which
            // is not said to take either.
            let mut other = env(true);
            other.remove(OsStr::from_bytes(SAID_ALIKE));
            other.insert("CARGO_TARGET_DIR".into(), "/somewhere/else".into());
            let mut at = Here::new(&here, &other, &[], None, false);
            assert!(either.settled_anywhere(&mut at).is_err());
        }
        // A result an earlier Jato made, for a compiler that was given
        // the end of the name, answers a build that says the same.
        let end = hidden(Some(b"target"), false);
        assert_eq!(check(&end, true, Some(&said[1]), false), Ok(()));
        assert!(check(&end, true, Some(&said[2]), false).is_err());
        assert!(check(&end, false, Some(&said[0]), false).is_err());
        // A compiler that was told where its directory is, in another
        // checkout, is one to measure by whichever of the three ways its
        // build said the directory, and only to measure by.
        let told = |recorded: Option<&[u8]>| Manifest {
            env: vec![(TARGET_DIR.to_vec(), recorded.map(<[u8]>::to_vec))],
            pins: vec![
                (WORK, "/other/checkout".into()),
                (crate::roots::TARGET, "/other/checkout/target".into()),
            ],
            ..Manifest::default()
        };
        let there_name = there.mark(b"/other/checkout/target").into_owned();
        for recorded in [None, Some(&b"target"[..]), Some(&there_name[..])] {
            let m = told(recorded);
            for (set, said) in [(false, &said[0]), (true, &said[1]), (true, &said[2])] {
                let mut wanted = env(set);
                wanted.remove(OsStr::from_bytes(MOUNT_AT));
                let mut at = Here::new(&here, &wanted, &[], None, false);
                at.target_dir_said = Some(said.clone());
                at.elsewhere = true;
                assert_eq!(
                    m.settled_anywhere(&mut at).map_err(|e| e.why),
                    Ok(()),
                    "{recorded:?} {said:?}"
                );
                // Not to use as it is, unless it says what this build
                // says and no place: where it was made is asked first.
                at.elsewhere = false;
                let same =
                    recorded.map(<[u8]>::to_vec) == *said && recorded != Some(&there_name[..]);
                assert_eq!(
                    m.settled_anywhere(&mut at).is_ok(),
                    same,
                    "{recorded:?} {said:?}"
                );
            }
        }
        // One whose variable named another directory, or the end of
        // another name, is none.
        for recorded in [&b"/somewhere/else"[..], b"out", b"../target"] {
            let m = told(Some(recorded));
            let wanted = env(false);
            let mut at = Here::new(&here, &wanted, &[], None, false);
            at.target_dir_said = Some(None);
            at.elsewhere = true;
            assert!(m.settled_anywhere(&mut at).is_err(), "{recorded:?}");
        }
        // And a build that is not said to take any of this is held to
        // what its variable says, as every build was.
        assert!(check(&told(None), true, None, true).is_err());
        // A compiler that was told, here, saw the variable as its build
        // had it, and answers a build that says exactly that.
        let told_here = |recorded: Option<&[u8]>| Manifest {
            env: vec![(TARGET_DIR.to_vec(), recorded.map(<[u8]>::to_vec))],
            pins: vec![
                (WORK, "/repo".into()),
                (crate::roots::TARGET, "/repo/target".into()),
            ],
            ..Manifest::default()
        };
        for (at, recorded) in [None, Some(&b"target"[..]), Some(&name[..])]
            .into_iter()
            .enumerate()
        {
            let m = told_here(recorded);
            for (asked, (set, said)) in [(false, &said[0]), (true, &said[1]), (true, &said[2])]
                .into_iter()
                .enumerate()
            {
                assert_eq!(
                    check(&m, set, Some(said), false).is_ok(),
                    at == asked,
                    "{recorded:?} {said:?}"
                );
            }
        }
    }

    #[test]
    fn a_variable_a_compiler_was_not_told_needs_no_target_location() {
        use crate::roots::Root;
        let at = |target: &str| Roots {
            work: Some(Root::at("/repo".into())),
            target: Some(Root::at(target.into())),
        };
        let (made, other) = (at("/build/one"), at("/build/two"));
        let env = |out: &str, shown: Option<&str>| -> Env {
            let mut env: Env = [("OUT_DIR".into(), out.into())].into_iter().collect();
            if let Some(shown) = shown {
                env.insert(OsStr::from_bytes(MOUNT_AT).to_owned(), shown.into());
            }
            env
        };
        let check = |m: &Manifest, roots: &Roots, env: &Env| {
            let mut here = Here::new(roots, env, &[], None, false);
            m.settled_anywhere(&mut here).map_err(|e| e.check)
        };
        let marked = made.mark_os(OsStr::new("/build/one/debug/build/a/out"));
        let mut m = Manifest {
            env: vec![(b"OUT_DIR".to_vec(), Some(marked.into_owned()))],
            ..Manifest::default()
        };
        // Recorded where the directory is, by a compiler that was told:
        // without the place it is nobody's.
        let told = env("/build/one/debug/build/a/out", None);
        assert_eq!(check(&m, &made, &told), Err("env_location"));
        // Recorded by one that was shown the directory somewhere else.
        m.env
            .push((MOUNT_AT.to_vec(), Some(b"/cache/mnt/target".to_vec())));
        let shown = env("/build/one/debug/build/a/out", Some("/cache/mnt/target"));
        assert_eq!(check(&m, &made, &shown), Ok(()));
        let moved = env("/build/two/debug/build/a/out", Some("/cache/mnt/target"));
        assert_eq!(check(&m, &other, &moved), Ok(()));
        // Not for a compiler that is told, here or anywhere, nor for one
        // that is shown the directory at another place.
        assert_eq!(check(&m, &made, &told), Err("env"));
        let told_there = env("/build/two/debug/build/a/out", None);
        assert_eq!(check(&m, &other, &told_there), Err("env"));
        let another = env("/build/one/debug/build/a/out", Some("/else/mnt/target"));
        assert_eq!(check(&m, &made, &another), Err("env"));
        // The variable still has to say the same place in the directory.
        let changed = env("/build/two/debug/build/b/out", Some("/cache/mnt/target"));
        assert_eq!(check(&m, &other, &changed), Err("env"));
        // Where the checkout is, the compiler knew.
        let source = made.mark_os(OsStr::new("/repo/data")).into_owned();
        m.env.push((b"DATA".to_vec(), Some(source)));
        let mut both = shown.clone();
        both.insert("DATA".into(), "/repo/data".into());
        assert_eq!(check(&m, &made, &both), Err("env_location"));
        m.env.pop();
        // A place inside the directory says where the directory is.
        let inside = made.mark_os(OsStr::new("/build/one/mnt")).into_owned();
        m.env.last_mut().unwrap().1 = Some(inside);
        let within = env("/build/one/debug/build/a/out", Some("/build/one/mnt"));
        assert_eq!(check(&m, &made, &within), Err("env_location"));
        // A whole build has the name without a place, and is tied to its
        // target directory by such a variable as before.
        m.env.last_mut().unwrap().1 = None;
        assert_eq!(check(&m, &made, &told), Err("env_location"));
    }

    #[test]
    fn a_library_path_is_known_by_what_the_loader_finds_along_it() {
        use crate::roots::{ABSOLUTE, Root, TARGET};
        let temp = tempfile::tempdir().unwrap();
        let dir = |name: &str| {
            let dir = temp.path().join(name);
            fs::create_dir_all(&dir).unwrap();
            dir
        };
        let (tools, system, target) = (dir("toolchain/lib"), dir("usr/lib"), dir("ws/target"));
        fs::create_dir_all(target.join("debug")).unwrap();
        for file in [
            tools.join("libdriver.so"),
            tools.join("libstd.rlib"),
            system.join("libc.so.6"),
        ] {
            fs::write(file, "").unwrap();
        }
        let roots = Roots {
            work: Some(Root::at(temp.path().join("ws"))),
            target: Some(Root::at(target.clone())),
        };
        let file = |path: PathBuf, state: State| Input {
            root: ABSOLUTE,
            path,
            link: None,
            state,
        };
        // As recorded by a compiler that a build script started in a
        // check: its own libraries, one of the system's, and a name it
        // looked for among its own in vain.
        let found = State::File([0; 32], 0o755, 1);
        let m = Manifest {
            inputs: vec![
                file(tools.join("libdriver.so"), found.clone()),
                file(tools.join("libstd.rlib"), found.clone()),
                file(tools.join("libextra.so"), State::Absent),
                file(system.join("libc.so.6"), found.clone()),
                file(temp.path().join("ws/src/lib.rs"), found),
            ],
            ..Manifest::default()
        };
        let recorded = tools.as_os_str().as_bytes().to_vec();
        let alike = |now: Option<String>| {
            let mut env = Env::new();
            if let Some(now) = now {
                env.insert(OsStr::from_bytes(LIBRARY_PATH).to_owned(), now.into());
            }
            let here = Here::new(&roots, &env, &[], None, false);
            m.libraries_found_alike(Some(&recorded), &here)
        };
        let (tools_s, debug) = (tools.display(), target.join("debug"));
        // The same list, and the one a build has, with a directory before
        // it that holds none of the names.
        assert_eq!(alike(Some(format!("{tools_s}"))), Ok(()));
        assert_eq!(
            alike(Some(format!("{}:{tools_s}", debug.display()))),
            Ok(())
        );
        assert_eq!(
            alike(Some(format!("{tools_s}:{}", debug.display()))),
            Ok(())
        );
        // A file of another name there changes nothing.
        fs::write(debug.join("app"), "").unwrap();
        fs::write(debug.join("lib.rs"), "").unwrap();
        assert_eq!(
            alike(Some(format!("{}:{tools_s}", debug.display()))),
            Ok(())
        );
        // One of a name that was looked up does: found among the
        // compiler's own, looked for there in vain, or found elsewhere.
        for name in ["libstd.rlib", "libextra.so", "libc.so.6", "glibc-hwcaps"] {
            fs::write(debug.join(name), "").unwrap();
            let why = alike(Some(format!("{}:{tools_s}", debug.display()))).unwrap_err();
            assert!(why.ends_with("would be found first now"), "{name}: {why}");
            fs::remove_file(debug.join(name)).unwrap();
        }
        // The directory things were found in is no longer looked through.
        let why = alike(None).unwrap_err();
        assert!(why.contains("no longer in it"), "{why}");
        let why = alike(Some(format!("{}", system.display()))).unwrap_err();
        assert!(why.contains("no longer in it"), "{why}");
        // A place that moves with whoever looks.
        let why = alike(Some(format!("{tools_s}:"))).unwrap_err();
        assert!(why.contains("not a full path"), "{why}");
        // Two directories the other way round.
        let both = format!("{tools_s}:{}", system.display());
        let m2 = Manifest {
            inputs: m.inputs.clone(),
            ..Manifest::default()
        };
        let here_env: Env = [(
            OsStr::from_bytes(LIBRARY_PATH).to_owned(),
            format!("{}:{tools_s}", system.display()).into(),
        )]
        .into_iter()
        .collect();
        let here = Here::new(&roots, &here_env, &[], None, false);
        let why = m2
            .libraries_found_alike(Some(both.as_bytes()), &here)
            .unwrap_err();
        assert!(why.contains("another order"), "{why}");
        // Repeating a directory later in the recorded list does not change
        // first-pass loader precedence.
        let dup_recorded = format!("{tools_s}:{}:{tools_s}", system.display());
        let dedup_env: Env = [(
            OsStr::from_bytes(LIBRARY_PATH).to_owned(),
            format!("{tools_s}:{}", system.display()).into(),
        )]
        .into_iter()
        .collect();
        let here = Here::new(&roots, &dedup_env, &[], None, false);
        assert_eq!(
            m2.libraries_found_alike(Some(dup_recorded.as_bytes()), &here),
            Ok(())
        );
        // A list recorded with the target directory in it, read where
        // the target directory is another.
        let marked = roots
            .mark(format!("{}:{tools_s}", debug.display()).as_bytes())
            .into_owned();
        assert!(memchr::memchr(0, &marked).is_some());
        let elsewhere = Roots {
            work: roots.work.clone(),
            target: Some(Root::at(dir("other/target"))),
        };
        let env: Env = [(
            OsStr::from_bytes(LIBRARY_PATH).to_owned(),
            format!(
                "{}:{tools_s}",
                elsewhere.path(TARGET).unwrap().join("debug").display()
            )
            .into(),
        )]
        .into_iter()
        .collect();
        let here = Here::new(&elsewhere, &env, &[], None, false);
        assert_eq!(m.libraries_found_alike(Some(&marked), &here), Ok(()));

        // realpath on a compiler output tried readlink on debug/build.
        // An open or lookup in that directory's parent still counts.
        let mut traversal = Manifest {
            inputs: vec![Input {
                root: TARGET,
                path: "debug/build".into(),
                link: None,
                state: State::Dir(
                    None,
                    Directory {
                        mode: 0o755,
                        link_only: true,
                        generated: false,
                    },
                ),
            }],
            ..Manifest::default()
        };
        let env = [(
            OsStr::from_bytes(LIBRARY_PATH).to_owned(),
            tools_s.to_string().into(),
        )]
        .into_iter()
        .collect();
        let here = Here::new(&roots, &env, &[], None, false);
        assert!(
            traversal
                .libraries_found_alike(Some(&marked), &here)
                .is_ok()
        );
        assert!(
            traversal.inputs[0]
                .state
                .merge(&State::directory(None, 0o755))
        );
        assert!(
            traversal
                .libraries_found_alike(Some(&marked), &here)
                .is_err()
        );
    }

    #[test]
    fn reading_and_running_the_same_program_preserves_the_stronger_requirement() {
        let program = State::Program([9; 32], 0o755, 1);
        let mut read = State::File([9; 32], 0o755, 1);
        assert!(read.merge(&program));
        assert_eq!(read, program);
        assert!(read.merge(&State::File([9; 32], 0o755, 1)));
        assert_eq!(read, program);
        assert!(!read.merge(&State::File([8; 32], 0o755, 1)));
        assert!(!read.merge(&State::File([9; 32], 0o755, 2)));
        assert!(!State::File([8; 32], 0o755, 1).merge(&program));
    }

    #[test]
    fn how_many_names_a_file_outside_has_stays_as_first_seen() {
        let work = Path::new("/home/u/checkout");
        let roots = Roots {
            work: crate::roots::Root::new(work),
            target: crate::roots::Root::target(&work.join("target")),
        };
        let names = |state: State, earlier: State, root: u8, path: &str| {
            let mut state = state;
            state.take_names_of(&earlier, root, Path::new(path), &roots);
            state.names()
        };
        let read = |n| State::File([9; 32], 0o755, n);
        let run = |n| State::Program([9; 32], 0o755, n);
        let asked = |links| {
            State::Probed(Some(ProbedFile {
                size: 3,
                mode: 0o755,
                links,
            }))
        };
        let absolute = crate::roots::ABSOLUTE;
        for (now, before) in [
            (read(2), read(1)),
            (run(2), read(1)),
            (read(2), run(1)),
            (asked(2), run(1)),
            (run(2), asked(1)),
        ] {
            let of = |root, path| names(now.clone(), before.clone(), root, path);
            assert_eq!(of(absolute, "/usr/bin/ld"), Some(1));
            assert_eq!(of(crate::roots::ORIGINAL, "/usr/bin/ld"), Some(1));
            assert_eq!(of(WORK, "../beside/number"), Some(1));
            // Both ways into the checkout, and its target directory.
            assert_eq!(of(WORK, "src/lib.rs"), Some(2));
            assert_eq!(of(WORK, "../checkout/src/lib.rs"), Some(2));
            assert_eq!(of(absolute, "/home/u/other/../checkout/x"), Some(2));
            assert_eq!(
                of(crate::roots::ORIGINAL, "/home/u/checkout/src/lib.rs"),
                Some(2)
            );
            assert_eq!(of(crate::roots::TARGET, "debug/x"), Some(2));
        }
        // One that is opened to be changed keeps its own, and what the
        // earlier look says of anything else counts for nothing.
        let mut update = State::Update([9; 32], 0o755, 2);
        update.take_names_of(&read(1), absolute, Path::new("/etc/x"), &roots);
        assert_eq!(update, State::Update([9; 32], 0o755, 2));
        let update = State::Update([9; 32], 0o755, 1);
        assert_eq!(names(read(2), update, absolute, "/etc/x"), Some(2));
        assert_eq!(names(read(2), State::Absent, absolute, "/etc/x"), Some(2));
    }

    #[test]
    fn opening_for_update_is_stronger_than_reading() {
        let update = State::Update([7; 32], 0o644, 1);
        let mut read = State::File([7; 32], 0o644, 1);
        assert!(read.merge(&update));
        assert_eq!(read, update);
        assert!(read.merge(&State::File([7; 32], 0o644, 1)));
        assert_eq!(read, update);
        assert!(!read.merge(&State::File([7; 32], 0o644, 2)));
        assert!(!read.merge(&State::File([7; 32], 0o600, 1)));
        assert!(!read.merge(&State::File([9; 32], 0o644, 1)));
        assert!(!read.merge(&State::Program([7; 32], 0o644, 1)));
    }

    #[test]
    fn a_manifest_survives_storage_and_its_key_ignores_what_it_wrote() {
        let mut m = Manifest {
            origin_targets: HashMap::new(),
            inputs: vec![
                Input {
                    root: 1,
                    path: "src/lib.rs".into(),
                    link: None,
                    state: State::File([7; 32], 0o755, 1),
                },
                Input {
                    root: 0,
                    path: "/usr/lib/x".into(),
                    link: Some(b"y".to_vec()),
                    state: State::directory(Some([9; 32]), 0o750),
                },
                Input {
                    root: 2,
                    path: "debug/build".into(),
                    link: None,
                    state: State::Dir(
                        None,
                        Directory {
                            mode: 0o755,
                            link_only: true,
                            generated: false,
                        },
                    ),
                },
                Input {
                    root: 2,
                    path: "debug/missing".into(),
                    link: None,
                    state: State::Absent,
                },
                Input {
                    root: 0,
                    path: "/private/tool-index".into(),
                    link: None,
                    state: State::Update([2; 32], 0o600, 1),
                },
            ],
            loader_only: false,
            env: vec![(b"B".to_vec(), None), (b"A".to_vec(), Some(b"1".to_vec()))],
            unasked: None,
            which: vec![(b"cc".to_vec(), Some((0, "/usr/bin/cc".into())))],
            pins: vec![(1, "/home/a/ws".into())],
            walks: vec![Walk {
                name: ".cargo/config.toml".into(),
                top: "/".into(),
                found: vec!["/home/.cargo/config.toml".into()],
            }],
            width: Some(Some(120)),
            ansi: Some(true),
            outputs: vec![Output {
                root: 2,
                path: "debug/a.rlib".into(),
                digest: [3; 32],
                size: 1 << 33,
                mode: 0o755,
                encoding: Encoding::Text,
            }],
            removed: vec![(2, "debug/old".into())],
            detail: [5; 32],
            saved: vec![Output {
                root: 2,
                path: "debug/incremental/a-1x/s-1-2-3/dep-graph.bin".into(),
                digest: [4; 32],
                size: 77,
                mode: 0o644,
                encoding: Encoding::Raw,
            }],
            saved_in: [6; 32],
            saved_for: [8; 32],
            saved_at: 1_795_000_000,
            own: vec![0, 2],
            asked: vec![1],
            parts: vec![
                Part {
                    selection: true,
                    inputs: vec![1],
                    reads: vec![0],
                    outputs: vec![0],
                },
                Part::default(),
            ],
            theirs: vec![1],
            pinned: vec![0],
            cargos: vec![2],
            replans: 3,
            scripts: vec![Script {
                program: 0,
                inputs: vec![0, 2],
                outputs: vec![0],
                started: vec![0],
            }],
            read: vec![0],
            strays: vec![2],
            ours: vec![0],
            tellers: vec![(CHOSEN_TESTED, [7; 32])],
            told: vec![Told {
                part: 0,
                primary: true,
                outside: false,
                described: true,
                package: 0x0123_4567_89ab_cdef,
            }],
            packages: vec![(0x0123_4567_89ab_cdef, 0, true)],
            unparsed_build_tail: false,
            verified_key: None,
        };
        m.normalize();
        let decoded = Manifest::decode(&m.encode().unwrap()).unwrap();
        assert_eq!(decoded, m);
        let recipe = [1; 32];
        let (key, encoded) = m.encode_with_key(&recipe).unwrap();
        assert_eq!(key, m.key(&recipe));
        let mut verified = Manifest::decode_verified(&encoded, &recipe, &key).unwrap();
        assert_eq!(verified.verified_key.take(), Some(key));
        assert_eq!(verified, m);
        assert!(Manifest::decode_verified(&encoded, &[2; 32], &key).is_err());
        assert!(Manifest::decode_verified(&encoded, &recipe, &[9; 32]).is_err());
        assert_ne!(key, m.key(&[2; 32]));
        let mut other = m.clone();
        other.outputs.clear();
        other.parts.clear();
        other.own.clear();
        assert_eq!(other.key(&[1; 32]), key);
        // A position that leads nowhere is not believed.
        let mut wrong = m.clone();
        wrong.parts[0].outputs = vec![1];
        assert!(Manifest::decode(&wrong.encode().unwrap()).is_err());
        let mut wrong = m.clone();
        wrong.scripts[0].started = vec![1];
        assert!(Manifest::decode(&wrong.encode().unwrap()).is_err());
        // What a script started is said with or without a selection, and
        // a record of a script that started nothing says nothing of it.
        let mut selected = m.clone();
        selected.parts[0].selection = true;
        assert_eq!(
            Manifest::decode(&selected.encode().unwrap()).unwrap(),
            selected
        );
        let mut quiet = m.clone();
        quiet.scripts[0].started.clear();
        assert_eq!(Manifest::decode(&quiet.encode().unwrap()).unwrap(), quiet);
        // What the compilers were told follows those lists, which are
        // written for it. Without either the record says nothing of them.
        quiet.tellers.clear();
        quiet.told.clear();
        quiet.packages.clear();
        assert_eq!(Manifest::decode(&quiet.encode().unwrap()).unwrap(), quiet);
        assert!(quiet.encode().unwrap().len() < m.encode().unwrap().len());
        // An account that names a command or a compiler the record does
        // not hold is not believed.
        let mut wrong = m.clone();
        wrong.packages[0].1 = 1;
        assert!(Manifest::decode(&wrong.encode().unwrap()).is_err());
        let mut wrong = m.clone();
        wrong.parts[0].selection = false;
        assert!(Manifest::decode(&wrong.encode().unwrap()).is_err());
        other.saved_at += 1;
        assert_ne!(other.key(&[1; 32]), key);
        other.saved.clear();
        other.inputs[0].state = State::Absent;
        assert_ne!(other.key(&[1; 32]), key);
        assert!(Manifest::decode(b"junk").is_err());
    }

    #[test]
    fn what_differs_says_which_compilers_run_again_or_that_nothing_is_left() {
        let input = |path: &str| Input {
            root: 1,
            path: path.into(),
            link: None,
            state: State::File([1; 32], 0o755, 1),
        };
        // Five inputs: the first is the build's own, the second is one
        // Cargo asked about and the first compiler read, the third only
        // the second compiler read, the fourth both read, and the last
        // Cargo asked about and nobody opened.
        let m = Manifest {
            inputs: ["Cargo.toml", "a/lib.rs", "b/lib.rs", "shared.rs", "README"]
                .map(input)
                .to_vec(),
            own: vec![0],
            asked: vec![1, 4],
            parts: vec![
                Part {
                    selection: false,
                    inputs: vec![1, 3],
                    reads: vec![],
                    outputs: vec![0],
                },
                Part {
                    selection: false,
                    inputs: vec![2, 3],
                    reads: vec![],
                    outputs: vec![1],
                },
            ],
            ..Manifest::default()
        };
        let other = |input: u32| Difference {
            input,
            contents: Some([1; 32]),
            entries: false,
            same_manifest: false,
        };
        let gone = |input: u32| Difference {
            input,
            contents: None,
            entries: false,
            same_manifest: false,
        };
        let again = |differences: &[Difference]| {
            m.stale_parts(differences, false)
                .map(|s| s.again)
                .map_err(|(at, _)| at)
        };
        let check = |manifest: &Manifest, index| {
            let (at, failure) = manifest
                .stale_for_selection(&[other(index)], false, false)
                .unwrap_err();
            assert_eq!(at, index);
            failure.check
        };
        assert_eq!(again(&[]), Ok(vec![false, false]));
        assert_eq!(again(&[other(1)]), Ok(vec![true, false]));
        assert_eq!(again(&[other(2)]), Ok(vec![false, true]));
        assert_eq!(again(&[gone(2)]), Ok(vec![false, true]));
        assert_eq!(again(&[other(3)]), Ok(vec![true, true]));
        // A file only Cargo asked about holds something else: nobody
        // read it.
        assert_eq!(again(&[other(4)]), Ok(vec![false, false]));
        // What the build itself read, and a file Cargo asked about that
        // is gone.
        assert_eq!(again(&[other(2), other(0)]), Err(0));
        // A file Cargo asked about that is gone is Cargo's to miss: the
        // compiler that read it is left out, and Cargo plans again.
        assert_eq!(
            m.stale_parts(&[gone(1)], false),
            Ok(Stale {
                causes: RebuildCauses {
                    inputs: 1,
                    scripts: 0,
                    widest: Some((1, 1)),
                    ..Default::default()
                },
                again: vec![true, false],
                scripts: vec![],
                replanned: vec![1],
                light: vec![],
            })
        );
        assert_eq!(
            m.stale_parts(&[gone(4)], false).map(|s| s.replanned),
            Ok(vec![4])
        );
        // An input in no list is the build's own.
        let mut loose = m.clone();
        loose.own.clear();
        assert_eq!(check(&loose, 0), "no_reader");
        assert_eq!(
            loose.stale_parts(&[other(0)], false).map_err(|(at, _)| at),
            Err(0)
        );

        // A manifest that only Cargo examined is Cargo's to plan with
        // again: nothing is made again for it here, and Cargo is left to
        // see what follows. One that is gone, or that something else
        // read as well, leaves nothing to start from.
        let mut planned = m.clone();
        planned.inputs.push(input("crates"));
        planned.inputs.push(input(".cargo/config.toml"));
        planned.own = vec![0, 5, 6];
        planned.cargos = vec![0, 5, 6];
        let entries = |input: u32| Difference {
            input,
            contents: None,
            entries: true,
            same_manifest: false,
        };
        assert_eq!(
            planned.stale_parts(&[other(0), other(2)], false),
            Ok(Stale {
                causes: RebuildCauses {
                    inputs: 1,
                    scripts: 0,
                    widest: Some((2, 1)),
                    ..Default::default()
                },
                again: vec![false, true],
                scripts: vec![],
                replanned: vec![0],
                light: vec![],
            })
        );
        assert_eq!(
            planned
                .stale_parts(&[entries(5)], false)
                .map(|s| s.replanned),
            Ok(vec![5])
        );
        // One that is gone is Cargo's to miss.
        assert_eq!(
            planned.stale_parts(&[gone(0)], false).map(|s| s.replanned),
            Ok(vec![0])
        );
        // Settings are Cargo's own too, and no plan: they reach
        // compilers in ways Cargo does not remember.
        assert_eq!(check(&planned, 6), "settings");
        assert_eq!(
            planned
                .stale_parts(&[other(6)], false)
                .map_err(|(at, _)| at),
            Err(6)
        );
        planned.cargos = vec![5];
        assert_eq!(check(&planned, 0), "shared_read");
        assert_eq!(
            planned
                .stale_parts(&[other(0)], false)
                .map_err(|(at, _)| at),
            Err(0)
        );

        // A build script read the manifest too, and a file of its own.
        // It runs again for either, by having the compiler that made its
        // program run again: the first here, whose output is the program.
        let mut scripted = planned.clone();
        scripted.inputs.push(input("data.txt"));
        scripted.own = vec![0, 5, 6, 7];
        scripted.read = vec![0, 5, 6];
        scripted.outputs = vec![
            Output {
                root: 2,
                path: "debug/build/app/script".into(),
                digest: [7; 32],
                size: 9,
                mode: 0o755,
                encoding: Encoding::Raw,
            },
            Output {
                root: 2,
                path: "debug/deps/libb.rlib".into(),
                digest: [8; 32],
                size: 9,
                mode: 0o644,
                encoding: Encoding::Raw,
            },
        ];
        scripted.scripts = vec![Script {
            program: 0,
            inputs: vec![0, 7],
            outputs: vec![],
            started: Vec::new(),
        }];
        assert_eq!(
            scripted.stale_parts(&[other(7)], false),
            Ok(Stale {
                causes: RebuildCauses {
                    programs: 1,
                    scripts: 1,
                    widest: Some((7, 1)),
                    first_script_input: Some(7),
                    ..Default::default()
                },
                again: vec![true, false],
                scripts: vec![true],
                replanned: vec![],
                light: vec![],
            })
        );
        assert_eq!(
            scripted.stale_parts(&[other(0)], false),
            Ok(Stale {
                causes: RebuildCauses {
                    programs: 1,
                    scripts: 1,
                    widest: Some((0, 1)),
                    first_script_input: Some(0),
                    ..Default::default()
                },
                again: vec![true, false],
                scripts: vec![true],
                replanned: vec![0],
                light: vec![],
            })
        );
        // A file the script read that is gone is the script's to miss.
        assert_eq!(
            scripted.stale_parts(&[gone(7)], false).map(|s| s.scripts),
            Ok(vec![true])
        );
        // Something that cannot be run again read it as well.
        scripted.strays = vec![7];
        assert_eq!(check(&scripted, 7), "stray");
        assert_eq!(
            scripted
                .stale_parts(&[other(7)], false)
                .map_err(|(at, _)| at),
            Err(7)
        );
        // No compiler of the build made the program.
        scripted.strays.clear();
        scripted.read.push(7);
        assert_eq!(check(&scripted, 7), "script_read");
        scripted.read.pop();
        scripted.outputs[0].digest = [9; 32];
        scripted.parts[0].outputs = vec![1];
        scripted.parts[1].outputs = vec![];
        assert_eq!(check(&scripted, 7), "script_program");
        assert_eq!(
            scripted
                .stale_parts(&[other(7)], false)
                .map_err(|(at, _)| at),
            Err(7)
        );
    }

    #[test]
    fn a_script_runs_again_for_what_its_own_cargo_compiled_and_is_light_where_that_is_all() {
        let input = |path: &str| Input {
            root: 1,
            path: path.into(),
            link: None,
            state: State::File([1; 32], 0o644, 1),
        };
        let output = |path: &str, digest: u8| Output {
            root: 2,
            path: path.into(),
            digest: [digest; 32],
            size: 9,
            mode: 0o644,
            encoding: Encoding::Raw,
        };
        // A build script with a Cargo of its own in `inside`, which
        // compiles three crates, one of them with a build script.
        let m = Manifest {
            inputs: [
                "dep/src/lib.rs",
                "inner/src/main.rs",
                "side/src/lib.rs",
                "side/build.rs",
                "build.rs",
                "data.txt",
            ]
            .map(input)
            .to_vec(),
            outputs: vec![
                // 0: the script's program, and 1: what it writes for its crate.
                output(
                    "debug/build/app/1111111111111111/out/build_script_build",
                    10,
                ),
                output("debug/build/app/2222222222222222/out/carried", 11),
                // What its Cargo keeps beside the profile.
                output("inside/.rustc_info.json", 12),
                // 3, 4: a library its Cargo compiles.
                output(
                    "inside/debug/build/dep/aaaaaaaaaaaaaaaa/fingerprint/dep-lib-dep",
                    13,
                ),
                output(
                    "inside/debug/build/dep/aaaaaaaaaaaaaaaa/out/libdep-aaaaaaaaaaaaaaaa.rlib",
                    14,
                ),
                // 5, 6: the program.
                output(
                    "inside/debug/build/inner/bbbbbbbbbbbbbbbb/fingerprint/dep-bin-inner",
                    15,
                ),
                output("inside/debug/build/inner/bbbbbbbbbbbbbbbb/out/inner", 16),
                // 7, 8: a library with a build script, 9, 10: that script's
                // program, and 11: what it wrote when that Cargo ran it.
                output(
                    "inside/debug/build/side/cccccccccccccccc/fingerprint/dep-lib-side",
                    17,
                ),
                output(
                    "inside/debug/build/side/cccccccccccccccc/out/libside-cccccccccccccccc.rlib",
                    18,
                ),
                output(
                    "inside/debug/build/side/dddddddddddddddd/fingerprint/dep-build-script-build-script-build",
                    19,
                ),
                output(
                    "inside/debug/build/side/dddddddddddddddd/out/build_script_build",
                    20,
                ),
                output("inside/debug/build/side/eeeeeeeeeeeeeeee/out/word.rs", 21),
                // 12: the program's second name.
                output("inside/debug/inner", 16),
            ],
            own: vec![5],
            parts: vec![
                Part {
                    selection: false,
                    inputs: vec![4],
                    reads: vec![],
                    outputs: vec![0],
                },
                Part {
                    selection: false,
                    inputs: vec![0],
                    reads: vec![],
                    outputs: vec![4],
                },
                Part {
                    selection: false,
                    inputs: vec![1],
                    reads: vec![4, 8],
                    outputs: vec![6],
                },
                Part {
                    selection: false,
                    inputs: vec![2],
                    reads: vec![11],
                    outputs: vec![8],
                },
                Part {
                    selection: false,
                    inputs: vec![3],
                    reads: vec![],
                    outputs: vec![10],
                },
                // A compiler of the build's own Cargo that takes in what
                // the script wrote for its crate.
                Part {
                    selection: false,
                    inputs: vec![],
                    reads: vec![1],
                    outputs: vec![],
                },
            ],
            scripts: vec![Script {
                program: 0,
                inputs: vec![5],
                outputs: vec![1, 2, 3, 5, 7, 9, 11, 12],
                started: Vec::new(),
            }],
            ..Manifest::default()
        };
        let other = |input: u32| Difference {
            input,
            contents: Some([1; 32]),
            entries: false,
            same_manifest: false,
        };
        let stale = |differences: &[Difference], elsewhere: bool, live: bool| {
            let stale = m
                .stale_where(differences, elsewhere, false, live)
                .map_err(|(at, failure)| (at, failure.check))
                .unwrap();
            (stale.again, stale.scripts, stale.light)
        };
        let kept: Vec<u32> = {
            let mut kept: Vec<u32> = m.kept_with_cargo(0).into_iter().collect();
            kept.sort_unstable();
            kept
        };
        assert_eq!(kept, [3, 5, 7, 9, 11, 12]);

        // A crate only the script's Cargo compiles has changed. Nobody
        // but that Cargo makes its compilers again, so the script runs
        // again, by its program being made again. Anywhere but where the
        // build was made, everything the script wrote goes, and with it
        // whoever read any of it.
        assert_eq!(
            stale(&[other(0)], false, false),
            (
                vec![true, true, true, true, false, true],
                vec![true],
                vec![]
            )
        );
        assert_eq!(stale(&[other(0)], true, true).2, Vec::<u32>::new());
        // Where it was made, the Cargo keeps what it holds of the crates
        // that are as they were: the library that takes in what a script
        // of that Cargo wrote is not made again. The compiler of the
        // build's own that takes in what the script wrote for its crate
        // is.
        assert_eq!(
            stale(&[other(0)], false, true),
            (
                vec![true, true, true, false, false, true],
                vec![true],
                vec![0]
            )
        );
        // Of what that Cargo keeps, what belongs to a unit whose compiler
        // is made again changes with it, and so do the program's second
        // name and whatever names no unit.
        let unchanged = |again: &[bool]| {
            let mut kept: Vec<u32> = m.unchanged_with_cargo(0, again).into_iter().collect();
            kept.sort_unstable();
            kept
        };
        assert_eq!(
            unchanged(&[true, true, true, false, false, true]),
            [7, 9, 11]
        );
        assert_eq!(
            unchanged(&[false, false, false, false, false, false]),
            [3, 5, 7, 9, 11]
        );

        // The library with the build script: its script is not built
        // again, and the other library stays.
        assert_eq!(
            stale(&[other(2)], false, true),
            (
                vec![true, false, true, true, false, true],
                vec![true],
                vec![0]
            )
        );
        // A build script of that Cargo's own has to be built again: it
        // would run where the one before it had, so everything goes.
        assert_eq!(
            stale(&[other(3)], false, true),
            (
                vec![true, false, true, true, true, true],
                vec![true],
                vec![]
            )
        );
        // Something the script's own programs examined differs as well.
        assert_eq!(
            stale(&[other(0), other(5)], false, true),
            (
                vec![true, true, true, true, false, true],
                vec![true],
                vec![]
            )
        );
        // The script itself is built again: it runs where nothing of the
        // earlier one's is left, and whoever read any of that goes too.
        assert_eq!(
            stale(&[other(4)], false, true),
            (
                vec![true, false, true, true, false, true],
                vec![true],
                vec![]
            )
        );

        // No compiler of the build made the script's program: nothing
        // could have it run again.
        let mut unmade = m.clone();
        unmade.parts[0].outputs.clear();
        assert_eq!(
            unmade
                .stale_where(&[other(0)], false, false, true)
                .map_err(|(at, failure)| (at, failure.check)),
            Err((0, "script_program"))
        );
        // The script ran the program its Cargo built, under the second
        // name Cargo gave it. Built again, the program would run where
        // the one before it had: everything the script wrote goes. A
        // crate the program is not made of may still change.
        let mut ran = m.clone();
        ran.scripts[0].started = vec![12];
        let light = |ran: &Manifest, differences: &[Difference]| {
            ran.stale_where(differences, false, false, true)
                .unwrap()
                .light
        };
        assert_eq!(light(&ran, &[other(0)]), Vec::<u32>::new());
        assert_eq!(light(&ran, &[other(1)]), Vec::<u32>::new());
        ran.parts[2].reads = vec![8];
        assert_eq!(light(&ran, &[other(0)]), [0]);

        // Two scripts whose Cargos share a unit: neither keeps anything.
        let mut shared = m.clone();
        shared.scripts.push(Script {
            program: 0,
            inputs: vec![],
            outputs: vec![3],
            started: Vec::new(),
        });
        let both = shared.stale_where(&[other(0)], false, false, true).unwrap();
        assert_eq!(both.scripts, [true, true]);
        assert_eq!(both.light, Vec::<u32>::new());
    }

    #[test]
    fn shared_library_inputs_require_a_location_aware_record() {
        use crate::command::MACRO_LOCATION_EPOCH;
        let recipe = [21; 32];
        let mut m = Manifest::default();
        m.inputs.push(Input {
            root: crate::roots::TARGET,
            path: "debug/deps/libmacros.so".into(),
            link: None,
            state: State::File([42; 32], 0o644, 1),
        });
        let (key, stored) = m.encode_with_key(&recipe).unwrap();
        let raw = crate::wire::decompress_record(&stored, MAX_MANIFEST).unwrap();
        let before = raw.strip_prefix(MACRO_LOCATION_EPOCH).unwrap();
        let earlier = zstd::bulk::compress(before, 1).unwrap();
        let conditions = m.conditions();
        let old_key = m.key_from_conditions(
            &recipe,
            conditions.strip_prefix(MACRO_LOCATION_EPOCH).unwrap(),
        );
        assert_ne!(key, old_key);
        assert!(
            Manifest::decode_candidate(&earlier, &recipe, &old_key)
                .unwrap()
                .is_none()
        );
        assert!(
            Manifest::decode_for_reuse(&earlier, &recipe, &old_key, None)
                .is_err_and(|e| e.is::<OldRootLookups>())
        );
        assert!(Manifest::decode_verified(&stored, &recipe, &key).is_ok());
        m.inputs[0].path.set_extension("rlib");
        assert!(!m.conditions().starts_with(MACRO_LOCATION_EPOCH));
    }

    #[test]
    fn dep_info_epoch_rejects_older_unguarded_records_on_both_paths() {
        let recipe = [19u8; 32];
        for name in [None, Some(b"X\\n".to_vec()), Some(b"X\n".to_vec())] {
            let mut m = Manifest::default();
            if let Some(name) = name {
                m.env.push((name, None));
            } else {
                m.outputs.push(Output {
                    root: 2,
                    path: "file.d".into(),
                    size: (8 << 20) + 1,
                    mode: 0o644,
                    encoding: Encoding::Raw,
                    digest: [4; 32],
                });
            }
            let (key, stored) = m.encode_with_key(&recipe).unwrap();
            let raw = crate::wire::decompress_record(&stored, MAX_MANIFEST).unwrap();
            let before = raw
                .strip_prefix(crate::command::DEP_INFO_ENV_EPOCH)
                .unwrap();
            let cond = m.conditions();
            let old_key = m.key_from_conditions(
                &recipe,
                cond.strip_prefix(crate::command::DEP_INFO_ENV_EPOCH)
                    .unwrap(),
            );
            let older = zstd::bulk::compress(before, 1).unwrap();
            assert!(Manifest::decode_verified(&older, &recipe, &old_key).is_err());
            assert!(Manifest::decode_for_reuse(&older, &recipe, &old_key, None).is_err());
            assert!(Manifest::decode_verified(&stored, &recipe, &key).is_ok());
            assert!(matches!(
                Manifest::decode_for_reuse(&stored, &recipe, &key, None),
                Ok(ReuseDecode::Core(..))
            ));
        }
        let normal = Manifest::default();
        assert!(
            !normal
                .conditions()
                .starts_with(crate::command::DEP_INFO_ENV_EPOCH)
        );
    }

    #[test]
    fn absolute_directory_probes_follow_their_own_target_and_outputs() {
        use crate::roots::{ORIGINAL, Root, TARGET};
        let roots = |target: &str| Roots {
            work: None,
            target: Some(Root::at(PathBuf::from(target))),
        };
        let here = roots("/first/target");
        let there = roots("/second/target");
        let probe = Input {
            root: ORIGINAL,
            path: "/first/target/debug/deps".into(),
            link: None,
            state: State::directory(None, 0o755),
        };
        let mut m = Manifest::default();
        m.inputs.push(probe.clone());
        m.supplied_in_target(&here, &HashSet::new());
        assert!(!m.supplied_here(&probe, &here));
        let file = |name: &str| Output {
            root: TARGET,
            path: name.into(),
            digest: [2; 32],
            size: 8,
            mode: 0o644,
            encoding: Encoding::Raw,
        };
        m.outputs.push(file("debug/deps-other/a.rlib"));
        assert!(!m.supplied_here(&probe, &here));
        m.outputs.push(file("debug/deps/a.rlib"));
        // Exercise the no-allocation scan as well as the full reader.
        for i in 0..800 {
            m.inputs.push(Input {
                root: ORIGINAL,
                path: format!("/first/src/input-{i:04}.rs").into(),
                link: None,
                state: State::Absent,
            });
        }
        m.normalize();
        let recipe = [42; 32];
        let (key, bytes) = m.encode_with_key(&recipe).unwrap();
        let mut loaded = Manifest::decode_verified(&bytes, &recipe, &key).unwrap();
        assert_eq!(loaded.verified_key.take(), Some(key));
        assert_eq!(loaded, m);
        assert!(Manifest::decode_for_reuse(&bytes, &recipe, &key, Some(&here)).is_ok());
        assert!(loaded.supplied_here(&probe, &here));
        assert!(!loaded.supplied_here(&probe, &there));
        let mut listing = probe.clone();
        listing.state = State::directory(Some([5; 32]), 0o755);
        assert!(!loaded.supplied_here(&listing, &here));
        let mut invalid = m;
        invalid
            .origin_targets
            .insert(probe.path, "/other/target".into());
        assert!(Manifest::decode(&invalid.encode().unwrap()).is_err());
    }

    #[test]
    fn root_lookups_retire_only_records_with_relative_inputs() {
        use crate::command::ROOT_LOOKUP_EPOCH;
        let recipe = [71; 32];
        let mut manifest = Manifest::default();
        manifest.inputs.push(Input {
            root: crate::roots::ABSOLUTE,
            path: "/outside/file".into(),
            link: None,
            state: State::Absent,
        });
        let (key, bytes) = manifest.encode_with_key(&recipe).unwrap();
        assert!(!manifest.conditions().starts_with(ROOT_LOOKUP_EPOCH));
        Manifest::decode_verified(&bytes, &recipe, &key).unwrap();

        // Make a valid old key for untagged workspace observations. Both
        // the full decoder and the early location check must reject it.
        let roots = Roots {
            work: None,
            target: None,
        };
        for i in 0..800 {
            manifest.inputs.push(Input {
                root: WORK,
                path: format!("crates/dependency-{i}/src/lib.rs").into(),
                link: None,
                state: State::Absent,
            });
        }
        // The target mount used to walk to the cache parent via `..` or via a
        // relative symlink below TARGET (even a chained hop with no `..`),
        // while the observer translated the lexical path back to the project.
        // Check both readers, including an early pin rejection on a large record.
        manifest.pins.push((WORK, PathBuf::from("/other/checkout")));
        for (root, path, link, legacy_domain, retired) in [
            (
                WORK,
                "../native/libpick.a",
                None,
                "jato command result v1",
                false,
            ),
            (
                WORK,
                "native-link",
                Some(&b"../native"[..]),
                "jato command result v1",
                false,
            ),
            (
                crate::roots::TARGET,
                "lib..rlib",
                None,
                "jato command result v1",
                false,
            ),
            (
                crate::roots::TARGET,
                "",
                Some(&b"../real-target"[..]),
                "jato command result v1",
                false,
            ),
            (
                crate::roots::TARGET,
                "abs-link",
                Some(&b"/abs/native"[..]),
                "jato command result v1",
                false,
            ),
            (
                crate::roots::TARGET,
                "work-link",
                Some(&b"\0jato:work\0/native"[..]),
                "jato command result v1",
                false,
            ),
            (
                crate::roots::TARGET,
                "../native/libpick.a",
                None,
                "jato command result v1",
                true,
            ),
            (
                crate::roots::TARGET,
                "sub/../libpick.a",
                None,
                "jato command result v1",
                true,
            ),
            (
                crate::roots::TARGET,
                "alias",
                Some(&b"native-link"[..]),
                "jato command result v1",
                true,
            ),
            (
                crate::roots::TARGET,
                "aaa/bbb/out/libpick.a",
                Some(&b"../../../../native/libpick.a"[..]),
                "jato command result v1",
                true,
            ),
            (
                crate::roots::TARGET,
                "sub/../alias",
                Some(&b"native-link"[..]),
                "jato command result with literal target parents v1",
                true,
            ),
        ] {
            manifest.inputs[0].root = root;
            manifest.inputs[0].path = path.into();
            manifest.inputs[0].link = link.map(|b| b.to_vec());
            let (key, bytes) = manifest.encode_with_key(&recipe).unwrap();
            let mut legacy = blake3::Hasher::new_derive_key(legacy_domain);
            legacy.update(&recipe).update(&manifest.conditions());
            let before = *legacy.finalize().as_bytes();
            assert_eq!(key != before, retired, "{root} {path} {link:?}");
            assert_eq!(
                Manifest::decode_verified(&bytes, &recipe, &before).is_err(),
                retired,
                "{root} {path} {link:?}"
            );
            assert_eq!(
                Manifest::decode_for_reuse(&bytes, &recipe, &before, Some(&roots)).is_err(),
                retired,
                "{root} {path} {link:?}"
            );
            assert!(matches!(
                Manifest::decode_for_reuse(&bytes, &recipe, &key, Some(&roots)),
                Ok(ReuseDecode::PinnedOut(..))
            ));
        }
        // Parent-only keys keep their 0.22.245 domain unchanged.
        manifest.inputs[0].root = crate::roots::TARGET;
        manifest.inputs[0].path = "../native/libpick.a".into();
        manifest.inputs[0].link = None;
        let (parent_key, parent_bytes) = manifest.encode_with_key(&recipe).unwrap();
        let mut parent_legacy =
            blake3::Hasher::new_derive_key("jato command result with literal target parents v1");
        parent_legacy.update(&recipe).update(&manifest.conditions());
        assert_eq!(parent_key, *parent_legacy.finalize().as_bytes());
        Manifest::decode_verified(&parent_bytes, &recipe, &parent_key).unwrap();
        manifest.pins.clear();
        manifest.inputs.remove(0);
        for escaped in [false, true] {
            if escaped {
                manifest.env.push((b"X\\n".to_vec(), None));
            }
            let (key, bytes) = manifest.encode_with_key(&recipe).unwrap();
            let raw = crate::wire::decompress_record(&bytes, MAX_MANIFEST).unwrap();
            let prior = |mut buf: Vec<u8>| {
                let pos = if escaped {
                    crate::command::DEP_INFO_ENV_EPOCH.len()
                } else {
                    0
                };
                assert!(buf[pos..].starts_with(ROOT_LOOKUP_EPOCH));
                buf.drain(pos..pos + ROOT_LOOKUP_EPOCH.len());
                buf
            };
            let old_key = manifest.key_from_conditions(&recipe, &prior(manifest.conditions()));
            let bytes_before = zstd::bulk::compress(&prior(raw), 1).unwrap();
            let old = Manifest::decode_verified(&bytes_before, &recipe, &old_key);
            assert!(old.is_err_and(|e| e.is::<OldRootLookups>()));
            assert!(
                Manifest::decode_candidate(&bytes_before, &recipe, &old_key)
                    .unwrap()
                    .is_none()
            );
            assert!(
                Manifest::decode_candidate(&bytes, &recipe, &key)
                    .unwrap()
                    .is_some()
            );
            assert!(Manifest::decode_candidate(&bytes, &recipe, &old_key).is_err());
            for placement in [None, Some(&roots)] {
                let old = Manifest::decode_for_reuse(&bytes_before, &recipe, &old_key, placement);
                assert!(old.is_err_and(|e| e.is::<OldRootLookups>()));
                assert!(Manifest::decode_for_reuse(&bytes, &recipe, &key, placement).is_ok());
            }
        }
    }

    #[test]
    fn decode_for_reuse_matches_full_decode_and_rejects_pins() {
        let mut m = Manifest::default();
        // Enough inputs so the decompressed manifest exceeds 16 KiB and exercises
        // the zero-allocation pins fast-rejection path.
        for i in 0..600u32 {
            m.inputs.push(Input {
                root: WORK,
                path: PathBuf::from(format!("crates/pkg{i}/src/lib.rs")),
                link: None,
                // Eviction still needs the exact bytes of pre-count records.
                state: match i {
                    0 => State::File([0; 32], u16::MAX, 0),
                    1 => State::File([1; 32], 0o644, 0),
                    2 => State::Program([2; 32], 0o755, 0),
                    3 => State::Program([3; 32], 0o755, 1),
                    _ => State::File([i as u8; 32], 0o644, u64::from(i)),
                },
            });
        }
        m.pins.push((WORK, PathBuf::from("/checkout/one")));
        m.outputs.push(Output {
            root: crate::roots::TARGET,
            path: PathBuf::from("debug/app"),
            digest: [5; 32],
            size: 123,
            mode: 0o755,
            encoding: Encoding::Raw,
        });
        m.parts.push(Part {
            selection: true,
            inputs: vec![0, 1, 2],
            reads: vec![],
            outputs: vec![0],
        });
        m.own = vec![3, 4];
        m.normalize();
        let recipe = [42u8; 32];
        let (key, stored) = m.encode_with_key(&recipe).unwrap();

        let other_roots = Roots {
            work: Some(crate::roots::Root::at(PathBuf::from("/checkout/two"))),
            target: None,
        };
        match Manifest::decode_for_reuse(&stored, &recipe, &key, Some(&other_roots)).unwrap() {
            ReuseDecode::PinnedOut(why, raw) => {
                assert!(why.contains("/checkout/one"), "{why}");
                // Several cross-checkout candidates survive until the best match is chosen.
                assert_eq!(raw.capacity(), raw.len());
                let full = Manifest::decode_from_raw(&raw).unwrap();
                assert_eq!(full, m);
            }
            ReuseDecode::Core(_, _) => panic!("expected PinnedOut"),
        }

        let same_roots = Roots {
            work: Some(crate::roots::Root::at(PathBuf::from("/checkout/one"))),
            target: None,
        };
        match Manifest::decode_for_reuse(&stored, &recipe, &key, Some(&same_roots)).unwrap() {
            ReuseDecode::Core(mut core, tail) => {
                assert!(core.parts.is_empty());
                assert_eq!(core.inputs.len(), m.inputs.len());
                assert_eq!(core.outputs, m.outputs);
                core.decode_tail(&tail).unwrap();
                assert_eq!(core.verified_key.take(), Some(key));
                assert_eq!(*core, m);
            }
            ReuseDecode::PinnedOut(why, _) => panic!("unexpected PinnedOut: {why}"),
        }

        let wrong_key = [99u8; 32];
        assert!(
            Manifest::decode_for_reuse(&stored, &recipe, &wrong_key, Some(&same_roots)).is_err()
        );
        assert!(
            Manifest::decode_for_reuse(&stored, &recipe, &wrong_key, Some(&other_roots)).is_err()
        );
    }

    #[test]
    fn a_partial_restore_leaves_a_probed_name_for_cargo() {
        use crate::roots::TARGET;
        let path = "debug/build/leaf/bbbb/out/old/libdata.a";
        let output = |path: &str, id| Output {
            root: TARGET,
            path: path.into(),
            size: 5,
            digest: [id; 32],
            mode: 0o644,
            encoding: Encoding::Raw,
        };
        let part = |n, reads| Part {
            selection: false,
            inputs: vec![],
            reads,
            outputs: vec![n],
        };
        let mut m = Manifest {
            inputs: vec![Input {
                root: TARGET,
                path: path.into(),
                link: None,
                state: State::RequiresAbsence,
            }],
            outputs: vec![
                output("debug/build/leaf/aaaa/out/build_script_build", 1),
                output(path, 2),
                output("debug/deps/libleaf.rlib", 3),
                output("debug/deps/libside.rlib", 4),
            ],
            scripts: vec![Script {
                program: 0,
                inputs: vec![0],
                outputs: vec![1],
                started: Vec::new(),
            }],
            parts: vec![part(0, vec![]), part(2, vec![1]), part(3, vec![])],
            own: vec![0],
            ..Manifest::default()
        };
        m.outputs[1].require_single_link();
        let check = |m: &Manifest| {
            assert_eq!(m.stale_parts(&[], false).unwrap().again, [false; 3]);
            for seed in [false, true] {
                let plan = m.restore_parts(&[], false, seed).unwrap();
                assert_eq!(plan.again, [true, true, false]);
                assert_eq!(plan.scripts, [true]);
            }
        };
        check(&m);
        m.inputs[0].state = State::File([2; 32], 0o644, 1);
        assert_eq!(m.restore_parts(&[], false, true).unwrap().again, [false; 3]);
        m.inputs[0].state = State::File([1; 32], 0o644, 1);
        check(&m);
        m.inputs[0].state = State::File([2; 32], 0o600, 1);
        check(&m);
        m.inputs[0].state = State::RequiresAbsence;
        m.inputs[0].path.pop();
        check(&m);
        m.inputs[0].state = State::SuppliedDirectory(0o750);
        let encoded = m.encode().unwrap();
        let decoded = Manifest::decode(&encoded).unwrap();
        assert_eq!(decoded.inputs, m.inputs);
        check(&decoded);
        m.inputs[0].state = State::SuppliedDirectory(0o10000);
        assert!(Manifest::decode(&m.encode().unwrap()).is_err());
        m.inputs[0].state = State::SuppliedDirectory(0o750);
        m.strays.push(0);
        assert!(m.restore_parts(&[], false, true).is_err());
        m.strays.clear();
        m.scripts[0].outputs.clear();
        assert!(m.restore_parts(&[], false, false).is_err());
    }

    #[test]
    fn a_script_replacing_a_target_input_requires_every_reader_to_run() {
        use crate::roots::{Root, TARGET};

        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().canonicalize().unwrap().join("target");
        let path = PathBuf::from("debug/build/native/0123456789abcdef/out/libnative.a");
        let archive = target.join(&path);
        fs::create_dir_all(archive.parent().unwrap()).unwrap();
        fs::write(&archive, b"live").unwrap();
        let roots = Roots {
            work: Some(Root::at(tmp.path().into())),
            target: Some(Root::at(target.clone())),
        };
        let mut store = Store::open_at(tmp.path().join("cache")).unwrap();
        let output = |path: PathBuf| Output {
            root: TARGET,
            path,
            digest: *blake3::hash(b"then").as_bytes(),
            size: 4,
            mode: 0o644,
            encoding: Encoding::Raw,
        };
        let mut build = Manifest {
            inputs: vec![Input {
                root: TARGET,
                path: path.clone(),
                link: None,
                state: State::File(*blake3::hash(b"then").as_bytes(), 0o644, 1),
            }],
            outputs: vec![
                output(path),
                output("debug/build/native/123456789abcdef0/out/build_script_build".into()),
                output("debug/deps/libconsumer.rmeta".into()),
            ],
            parts: vec![Part {
                selection: false,
                inputs: vec![0],
                outputs: vec![2],
                reads: vec![],
            }],
            scripts: vec![Script {
                program: 1,
                inputs: vec![0],
                outputs: vec![0],
                started: Vec::new(),
            }],
            ..Manifest::default()
        };
        let mut accepts = |m: &Manifest, omit: Option<&[bool]>| {
            m.check_target(&roots, &mut store, omit, false).is_ok()
        };
        let all: Option<&[bool]> = Some(&[true, true, true]);
        assert!(accepts(&build, all));
        assert!(!accepts(&build, None));
        for keep in 0..3 {
            let mut omit = [true; 3];
            omit[keep] = false;
            assert!(!accepts(&build, Some(&omit)));
        }
        build.read.push(0);
        assert!(!accepts(&build, all));
        build.read.clear();
        build.strays.push(0);
        assert!(!accepts(&build, all));
        build.strays.clear();
        build.scripts[0].outputs.clear();
        assert!(!accepts(&build, all));
        build.scripts[0].outputs.push(0);
        let original = std::mem::replace(&mut build.inputs[0].state, State::RequiresAbsence);
        assert!(!accepts(&build, all));
        build.inputs[0].state = original;
        let alias = target.join("alias");
        fs::hard_link(&archive, &alias).unwrap();
        assert!(!accepts(&build, all));
        fs::remove_file(&archive).unwrap();
        assert!(!accepts(&build, all));
        std::os::unix::fs::symlink(&alias, &archive).unwrap();
        assert!(!accepts(&build, all));
    }

    #[test]
    fn build_manifest_skips_own_jato_exe_and_matches_its_own_output_found_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("ws");
        let target = work.join("target");
        let cache = tmp.path().join("cache");
        fs::create_dir_all(&work).unwrap();
        let out_rel = PathBuf::from("debug/build/aws-lc-sys/367b534663ec9847/out/flag_check.c");
        let out_abs = target.join(&out_rel);
        fs::create_dir_all(out_abs.parent().unwrap()).unwrap();
        let clean_bytes = b"int main(void) { return 0; }";
        let clean_digest = *blake3::hash(clean_bytes).as_bytes();

        let own_exe = crate::roots::own_jato_paths()[0].clone();
        let mut m = Manifest {
            inputs: vec![
                // Legacy 0.22.11 whole-build manifest recording pre-upgrade jato exe digest.
                Input {
                    root: crate::roots::ABSOLUTE,
                    path: own_exe,
                    link: None,
                    state: State::File([0xaa; 32], 0o755, 1),
                },
                // Clean build-script run probed `!flag_check.c.exists()` before creating it.
                Input {
                    root: crate::roots::TARGET,
                    path: out_rel.clone(),
                    link: None,
                    state: State::Absent,
                },
            ],
            outputs: vec![Output {
                root: crate::roots::TARGET,
                path: out_rel.clone(),
                digest: clean_digest,
                size: clean_bytes.len() as u64,
                mode: 0o644,
                encoding: Encoding::Raw,
            }],
            own: vec![0, 1],
            ..Manifest::default()
        };
        let roots = Roots {
            work: Some(crate::roots::Root::at(work)),
            target: Some(crate::roots::Root::at(target)),
        };
        let env = Env::new();
        let mut store = Store::open_at(cache).unwrap();

        // 1. Empty OUT_DIR + mismatched own_jato digest -> holds (Ask 10),
        //    including through `decode_for_reuse` before `decode_tail` runs!
        let mut here = Here::new(&roots, &env, &[], None, false);
        assert_eq!(m.holds(&mut here, &mut store), Ok(()));
        let recipe = [0x42; 32];
        m.normalize();
        let (key, encoded) = m.encode_with_key(&recipe).unwrap();
        let ReuseDecode::Core(core_m, tail) =
            Manifest::decode_for_reuse(&encoded, &recipe, &key, Some(&roots)).unwrap()
        else {
            panic!("expected ReuseDecode::Core");
        };
        assert!(!tail.is_empty());
        let mut here_core = Here::new(&roots, &env, &[], None, false);
        assert_eq!(core_m.holds(&mut here_core, &mut store), Ok(()));

        // 2. Persistent target already has exact matching `flag_check.c` -> holds (Ask 1a).
        fs::write(&out_abs, clean_bytes).unwrap();
        let mut here2 = Here::new(&roots, &env, &[], None, false);
        assert_eq!(m.holds(&mut here2, &mut store), Ok(()));

        // 3. Persistent target has DIFFERENT bytes in `flag_check.c` -> MUST miss!
        fs::write(&out_abs, b"int main(void) { return 1; }").unwrap();
        let mut here3 = Here::new(&roots, &env, &[], None, false);
        assert!(m.holds(&mut here3, &mut store).is_err());
    }

    /// What a compiler was told although nobody can have asked is written
    /// down, for an earlier Jato to go by, and is no condition here.
    #[test]
    fn what_nobody_asked_for_is_in_the_record_and_is_no_condition() {
        for told in [None, Some(b"1".to_vec())] {
            let mut m = Manifest {
                env: vec![
                    (b"A".to_vec(), Some(b"1".to_vec())),
                    (PRIMARY_PACKAGE.to_vec(), told.clone()),
                    (b"Z".to_vec(), None),
                ],
                ..Manifest::default()
            };
            m.forget_primary();
            m.normalize();
            assert_eq!(m.unasked, Some(Unasked::Told(told.clone())));
            assert!(!m.told_primary());
            let (key, stored) = m.encode_with_key(&[7; 32]).unwrap();
            let read = Manifest::decode_verified(&stored, &[7; 32], &key).unwrap();
            assert_eq!(read.unasked, Some(Unasked::Told(told.clone())));
            assert_eq!(read.env, m.env);
            assert_eq!(read.env.len(), 2);
            // Written again it is the same, also with a mask or a mode that
            // was restated meanwhile.
            assert_eq!(read.encode().unwrap(), m.encode().unwrap());
            // What an earlier Jato makes of the bytes: two variables more, of
            // which one never has this value in its environment.
            let raw = m.conditions();
            let holds = |text: &[u8]| memchr::memmem::find(&raw, text).is_some();
            assert!(holds(PRIMARY_PACKAGE) && holds(PRIMARY_ALIKE) && holds(UNASKED));
        }
        // A build with such a part says no more than that. What it says of
        // a variable by that name is Cargo's own.
        let own = vec![(PRIMARY_PACKAGE.to_vec(), Some(b"1".to_vec()))];
        let mut m = Manifest {
            env: own.clone(),
            unasked: Some(Unasked::InParts),
            ..Manifest::default()
        };
        m.normalize();
        let (key, stored) = m.encode_with_key(&[7; 32]).unwrap();
        let read = Manifest::decode_verified(&stored, &[7; 32], &key).unwrap();
        assert_eq!((read.env, read.unasked), (own, Some(Unasked::InParts)));
        let raw = m.conditions();
        assert!(memchr::memmem::find(&raw, UNASKED_PARTS).is_some());
        // The one without the other is no record.
        let mut m = Manifest {
            env: vec![(PRIMARY_ALIKE.to_vec(), Some(UNASKED.to_vec()))],
            ..Manifest::default()
        };
        m.normalize();
        let (key, stored) = m.encode_with_key(&[7; 32]).unwrap();
        assert!(Manifest::decode_verified(&stored, &[7; 32], &key).is_err());
    }

    #[test]
    fn a_primary_package_result_is_shared_only_when_proved_alike() {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("one");
        let target = work.join("target");
        let other_work = tmp.path().join("two");
        let other_target = other_work.join("target");
        fs::create_dir_all(&target).unwrap();
        fs::create_dir_all(&other_target).unwrap();
        let roots = Roots {
            work: Some(crate::roots::Root::at(work.clone())),
            target: Some(crate::roots::Root::at(target.clone())),
        };
        let mut store = Store::open_at(tmp.path().join("cache")).unwrap();

        let make_env = |primary: Option<&str>, with_marker: bool| -> Env {
            let mut env = Env::new();
            if let Some(v) = primary {
                env.insert(OsStr::from_bytes(PRIMARY_PACKAGE).to_owned(), v.into());
            }
            if with_marker {
                env.insert(OsStr::from_bytes(PRIMARY_ALIKE).to_owned(), "either".into());
            }
            env
        };
        let make_manifest = |primary: Option<&[u8]>, alike: bool, pin_other: bool| -> Manifest {
            let mut env = vec![(PRIMARY_PACKAGE.to_vec(), primary.map(<[u8]>::to_vec))];
            if alike {
                env.push((PRIMARY_ALIKE.to_vec(), Some(b"either".to_vec())));
            }
            let pins = if pin_other {
                vec![
                    (WORK, other_work.clone()),
                    (crate::roots::TARGET, other_target.clone()),
                ]
            } else {
                vec![(WORK, work.clone()), (crate::roots::TARGET, target.clone())]
            };
            Manifest {
                env,
                pins,
                ..Manifest::default()
            }
        };

        // Without PRIMARY_ALIKE, opposite standard primary values stay separate
        // under holds(), but holds_but_for_primary() recognizes the match.
        let unproved = make_manifest(Some(b"1"), false, false);
        let env_none = make_env(None, true);
        let mut here = Here::new(&roots, &env_none, &[], None, false);
        here.compiler = true;
        here.primary_alike = true;
        assert!(unproved.holds(&mut here, &mut store).is_err());
        assert_eq!(
            unproved.holds_but_for_primary(&mut here, &mut store),
            Some(Ok(()))
        );
        // Same primary value does not trigger holds_but_for_primary.
        let env_one = make_env(Some("1"), true);
        let mut here_one = Here::new(&roots, &env_one, &[], None, false);
        here_one.compiler = true;
        here_one.primary_alike = true;
        assert_eq!(unproved.holds(&mut here_one, &mut store), Ok(()));
        assert!(
            unproved
                .holds_but_for_primary(&mut here_one, &mut store)
                .is_none()
        );

        // With PRIMARY_ALIKE, both standard values hold when enabled + marker present.
        let proved = make_manifest(Some(b"1"), true, false);
        assert_eq!(proved.holds(&mut here, &mut store), Ok(()));
        assert_eq!(proved.holds(&mut here_one, &mut store), Ok(()));
        assert!(
            proved
                .holds_but_for_primary(&mut here, &mut store)
                .is_none()
        );

        // Opt-out (primary_alike = false) rejects PRIMARY_ALIKE even if caller
        // injected JATO_PRIMARY_ALIKE=either into the environment.
        let mut opt_out = Here::new(&roots, &env_none, &[], None, false);
        opt_out.compiler = true;
        opt_out.primary_alike = false;
        assert!(proved.holds(&mut opt_out, &mut store).is_err());
        assert!(
            unproved
                .holds_but_for_primary(&mut opt_out, &mut store)
                .is_none()
        );

        // Earlier Jato without JATO_PRIMARY_ALIKE in env rejects PRIMARY_ALIKE.
        let env_old = make_env(None, false);
        let mut old = Here::new(&roots, &env_old, &[], None, false);
        old.compiler = true;
        old.primary_alike = true;
        assert!(proved.holds(&mut old, &mut store).is_err());

        // Non-standard CARGO_PRIMARY_PACKAGE values never share.
        let env_custom = make_env(Some("custom"), true);
        let mut custom = Here::new(&roots, &env_custom, &[], None, false);
        custom.compiler = true;
        custom.primary_alike = true;
        assert!(proved.holds(&mut custom, &mut store).is_err());
        assert!(
            unproved
                .holds_but_for_primary(&mut custom, &mut store)
                .is_none()
        );

        // Cross-checkout told result with opposite standard CARGO_PRIMARY_PACKAGE
        // is accepted by holds_but_for_its_place when primary_alike is enabled,
        // and rejected when disabled.
        let other = make_manifest(Some(b"1"), false, true);
        assert_eq!(
            other.holds_but_for_its_place(&mut here, &mut store),
            Some(Ok(()))
        );
        assert!(
            other
                .holds_but_for_its_place(&mut opt_out, &mut store)
                .is_some_and(|r| r.is_err())
        );
        assert!(other.holds_but_for_primary(&mut here, &mut store).is_none());
    }

    #[test]
    fn holds_but_for_its_place_measures_same_checkout_when_only_target_dir_differs() {
        use crate::roots::Root;
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::open_at(tmp.path().join("cache")).unwrap();
        let here_roots = Roots {
            work: Some(Root::at("/repo".into())),
            target: Some(Root::at("/repo/target".into())),
        };
        let full = here_roots.mark(b"/repo/target").into_owned();
        let told = |recorded: Option<&[u8]>, hidden: bool| {
            let mut env = vec![(TARGET_DIR.to_vec(), recorded.map(<[u8]>::to_vec))];
            if hidden {
                env.push((MOUNT_AT.to_vec(), Some(b"/cache/mnt/target".to_vec())));
            }
            Manifest {
                env,
                pins: vec![
                    (WORK, "/repo".into()),
                    (crate::roots::TARGET, "/repo/target".into()),
                ],
                ..Manifest::default()
            }
        };
        let mut env = Env::new();
        env.insert("CARGO_TARGET_DIR".into(), "/repo/target".into());

        // Same checkout, differing CARGO_TARGET_DIR where both say no more -> proof candidate.
        let unset_told = told(None, false);
        for said in [Some(full.clone()), Some(b"target".to_vec())] {
            let mut here = Here::new(&here_roots, &env, &[], None, false);
            here.compiler = true;
            here.target_dir_said = Some(said);
            assert_eq!(
                unset_told.holds_but_for_its_place(&mut here, &mut store),
                Some(Ok(()))
            );
        }
        // Same checkout, exact same CARGO_TARGET_DIR -> not a proof fallback (it would hit).
        let mut same = Here::new(&here_roots, &env, &[], None, false);
        same.compiler = true;
        same.target_dir_said = Some(None);
        assert!(
            unset_told
                .holds_but_for_its_place(&mut same, &mut store)
                .is_none()
        );
        // Without target_dir_said (e.g. JATO_SAY_TARGET=0 or told build) -> None.
        let mut no_said = Here::new(&here_roots, &env, &[], None, false);
        no_said.compiler = true;
        assert!(
            unset_told
                .holds_but_for_its_place(&mut no_said, &mut store)
                .is_none()
        );
        // Relative told result measures full and unset builds in the same checkout.
        let end_told = told(Some(b"target"), false);
        for said in [None, Some(full.clone())] {
            let mut here = Here::new(&here_roots, &env, &[], None, false);
            here.compiler = true;
            here.target_dir_said = Some(said);
            assert_eq!(
                end_told.holds_but_for_its_place(&mut here, &mut store),
                Some(Ok(()))
            );
        }
        // A variable that says more (another dir or ../) never qualifies.
        for extra in [&b"/somewhere/else"[..], b"../target"] {
            let bad = told(Some(extra), false);
            let mut here = Here::new(&here_roots, &env, &[], None, false);
            here.compiler = true;
            here.target_dir_said = Some(None);
            assert!(bad.holds_but_for_its_place(&mut here, &mut store).is_none());
        }
        // Already-hidden result never serves as a proof measure.
        let hidden = told(None, true);
        let mut here = Here::new(&here_roots, &env, &[], None, false);
        here.compiler = true;
        here.target_dir_said = Some(Some(full));
        assert!(
            hidden
                .holds_but_for_its_place(&mut here, &mut store)
                .is_none()
        );
    }

    #[test]
    fn build_manifest_work_at_matches_only_when_portable_and_ignores_legacy_none() {
        use crate::roots::Root;
        let at = |work: &str| Roots {
            work: Some(Root::at(work.into())),
            target: Some(Root::at(format!("{work}/target").into())),
        };
        let (here_roots, other_roots) = (at("/repo"), at("/other/checkout"));
        let env_with = |work_at: Option<&str>, extra: Option<(&str, &str)>| -> Env {
            let mut env = Env::new();
            if let Some(at) = work_at {
                env.insert(OsStr::from_bytes(WORK_AT).to_owned(), at.into());
            }
            if let Some((k, v)) = extra {
                env.insert(k.into(), v.into());
            }
            env
        };

        // Pre-0.22.308 build manifest carrying `(WORK_AT, None)` holds whether
        // the caller supplies `WORK_AT` or not.
        let legacy = Manifest {
            env: vec![(WORK_AT.to_vec(), None)],
            parts: vec![Part::default()],
            ..Manifest::default()
        };
        for work_at in [None, Some("/cache/mnt/work")] {
            let env = env_with(work_at, None);
            let mut here = Here::new(&here_roots, &env, &[], None, false);
            assert_eq!(
                legacy.settled_anywhere(&mut here).map_err(|e| e.why),
                Ok(())
            );
        }

        // Portable 0.22.308 build manifest carrying `(WORK_AT, Some(at))` holds
        // across checkouts only when `WORK_AT` matches, and rejects told/older
        // callers without `WORK_AT` or with a different mountpoint.
        let portable = Manifest {
            env: vec![(WORK_AT.to_vec(), Some(b"/cache/mnt/work".to_vec()))],
            parts: vec![Part::default()],
            ..Manifest::default()
        };
        let matching = env_with(Some("/cache/mnt/work"), None);
        for roots in [&here_roots, &other_roots] {
            let mut here = Here::new(roots, &matching, &[], None, false);
            assert_eq!(
                portable.settled_anywhere(&mut here).map_err(|e| e.why),
                Ok(())
            );
        }
        for work_at in [None, Some("/other-cache/mnt/work")] {
            let env = env_with(work_at, None);
            let mut here = Here::new(&other_roots, &env, &[], None, false);
            assert_eq!(
                portable.settled_anywhere(&mut here).unwrap_err().check,
                "env"
            );
        }

        // `WORK_AT` on a build manifest must never bypass `env_location` for
        // another watched variable that marks `WORK`.
        let marked_extra = here_roots.mark(b"/repo/cfg").into_owned();
        let with_extra = Manifest {
            env: vec![
                (WORK_AT.to_vec(), Some(b"/cache/mnt/work".to_vec())),
                (b"EXTRA".to_vec(), Some(marked_extra)),
            ],
            parts: vec![Part::default()],
            ..Manifest::default()
        };
        let other_env = env_with(
            Some("/cache/mnt/work"),
            Some(("EXTRA", "/other/checkout/cfg")),
        );
        let mut here = Here::new(&other_roots, &other_env, &[], None, false);
        assert_eq!(
            with_extra.settled_anywhere(&mut here).unwrap_err().check,
            "env_location"
        );
    }

    #[test]
    fn probed_file_round_trip_check_and_merge() {
        use crate::roots::Root;
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        fs::create_dir_all(&work).unwrap();
        let stat_path = work.join("stat.bin");
        let link_path = work.join("link.bin");
        fs::write(&stat_path, b"abcdef").unwrap();
        fs::write(&link_path, b"1234").unwrap();
        fs::set_permissions(&stat_path, fs::Permissions::from_mode(0o640)).unwrap();
        fs::set_permissions(&link_path, fs::Permissions::from_mode(0o644)).unwrap();

        let roots = Roots {
            work: Some(Root::new(&work).unwrap()),
            target: None,
        };
        let mut store = Store::open_at(tmp.path().join("cache")).unwrap();
        let recipe = [0x42; 32];
        let manifest = Manifest {
            inputs: vec![
                Input {
                    root: WORK,
                    path: "stat.bin".into(),
                    link: None,
                    state: State::Probed(Some(ProbedFile {
                        size: 6,
                        mode: 0o640,
                        links: 1,
                    })),
                },
                Input {
                    root: WORK,
                    path: "link.bin".into(),
                    link: None,
                    state: State::Probed(None),
                },
            ],
            ..Manifest::default()
        };

        // Round-trip through full verified decode AND zero-alloc pin scan.
        let key = manifest.key(&recipe);
        let raw = manifest.encode().unwrap();
        let decoded = Manifest::decode_verified(&raw, &recipe, &key).unwrap();
        assert_eq!(decoded.inputs, manifest.inputs);
        let pinned = Manifest {
            pins: vec![(WORK, "/other".into())],
            ..manifest.clone()
        };
        let pinned_key = pinned.key(&recipe);
        let pinned_raw =
            crate::wire::decompress_record(&pinned.encode().unwrap(), MAX_MANIFEST).unwrap();
        assert!(
            Manifest::check_pins_zero_alloc(&pinned_raw, &recipe, &pinned_key, &roots)
                .unwrap()
                .is_some()
        );

        let check = |m: &Manifest, store: &mut Store, compiler: bool| {
            let env = Env::new();
            let mut here = Here::new(&roots, &env, &[], None, false);
            here.compiler = compiler;
            m.holds(&mut here, store)
        };
        let check_parallel = |m: &Manifest, store: &mut Store, compiler: bool| {
            let env = Env::new();
            let mut here = Here::new(&roots, &env, &[], None, false);
            here.compiler = compiler;
            m.holds_parallel(&mut here, store).map_err(|(why, _)| why)
        };

        // Different bytes of the same length/mode/links hold without hashing.
        fs::write(&stat_path, b"ZYXWVU").unwrap();
        // Link-only probe holds across bytes, length, mode, and hard-link changes.
        fs::write(&link_path, b"much longer replacement bytes").unwrap();
        fs::set_permissions(&link_path, fs::Permissions::from_mode(0o600)).unwrap();
        let link_alias = tmp.path().join("link_alias");
        fs::hard_link(&link_path, &link_alias).unwrap();
        assert_eq!(check(&decoded, &mut store, true), Ok(()));
        assert_eq!(check_parallel(&decoded, &mut store, true), Ok(()));
        assert_eq!(store.stats().unwrap().counters["hashed_bytes"], 0);

        // Changing group/other bits only on a WORK file holds for compiler and
        // is restated by `with_the_modes_here`, while changing owner bits fails.
        fs::set_permissions(&stat_path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(check(&decoded, &mut store, true), Ok(()));
        let restated = decoded.with_the_modes_here(&roots).unwrap();
        assert_eq!(
            restated.inputs[0].state,
            State::Probed(Some(ProbedFile {
                size: 6,
                mode: 0o600,
                links: 1,
            }))
        );
        fs::set_permissions(&stat_path, fs::Permissions::from_mode(0o740)).unwrap();
        assert!(
            check(&decoded, &mut store, true)
                .unwrap_err()
                .contains("permissions")
        );
        assert!(
            check_parallel(&decoded, &mut store, true)
                .unwrap_err()
                .contains("permissions")
        );
        fs::set_permissions(&stat_path, fs::Permissions::from_mode(0o640)).unwrap();

        // Changing length fails both serial and parallel checks.
        fs::write(&stat_path, b"seven!!").unwrap();
        assert!(
            check(&decoded, &mut store, true)
                .unwrap_err()
                .contains("the length of")
        );
        assert!(
            check_parallel(&decoded, &mut store, true)
                .unwrap_err()
                .contains("the length of")
        );
        fs::write(&stat_path, b"sixbyt").unwrap();

        // Changing hard-link count fails for `Probed(Some(..))`.
        let stat_alias = tmp.path().join("stat_alias");
        fs::hard_link(&stat_path, &stat_alias).unwrap();
        assert!(
            check(&decoded, &mut store, true)
                .unwrap_err()
                .contains("hard-link count")
        );
        fs::remove_file(&stat_alias).unwrap();

        // Replacing `Probed(None)` with a symlink or removing it fails.
        fs::remove_file(&link_path).unwrap();
        assert!(
            check(&decoded, &mut store, true)
                .unwrap_err()
                .contains("is gone")
        );
        std::os::unix::fs::symlink(&stat_path, &link_path).unwrap();
        assert!(
            check(&decoded, &mut store, true)
                .unwrap_err()
                .contains("different link")
        );

        // Merging rules: `Probed(None)` upgrades cleanly; `Probed(Some)` never
        // merges into `File` in pure `State::merge` without explicit size proof.
        let p_some = State::Probed(Some(ProbedFile {
            size: 6,
            mode: 0o644,
            links: 1,
        }));
        let file = State::File([7; 32], 0o644, 1);
        let mut s = State::Probed(None);
        assert!(s.merge(&p_some));
        assert_eq!(s, p_some);
        assert!(s.merge(&State::Probed(None)));
        assert_eq!(s, p_some);
        assert!(!s.merge(&file));
        assert_eq!(s.merge_probed_file(&file), Some(6));
        assert_eq!(s, file);
        assert_eq!(
            State::Probed(Some(ProbedFile {
                size: 6,
                mode: 0o600,
                links: 1,
            }))
            .merge_probed_file(&file),
            None
        );
        let mut lp = State::Probed(None);
        assert!(lp.merge(&file));
        assert_eq!(lp, file);
    }

    #[test]
    fn holds_but_for_target_dir_said_checks_hidden_records_only() {
        use crate::roots::Root;
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::at(dir.path().join("cache")).unwrap();
        let roots = Roots {
            work: Some(Root::at("/repo/c2".into())),
            target: Some(Root::at("/repo/c2/target".into())),
        };
        let target_mark = roots.mark(b"/repo/c2/target").into_owned();
        let make_env = |with_work_at: bool, said_set: bool| {
            let mut env = Env::new();
            env.insert(OsStr::from_bytes(MOUNT_AT).to_owned(), "/mnt/target".into());
            env.insert(OsStr::from_bytes(SAID_ALIKE).to_owned(), "either".into());
            if with_work_at {
                env.insert(OsStr::from_bytes(WORK_AT).to_owned(), "/mnt/work".into());
            }
            if said_set {
                env.insert(
                    OsStr::from_bytes(TARGET_DIR).to_owned(),
                    "/repo/c2/target".into(),
                );
            }
            env
        };

        // 1. TargetOnly MOUNT_AT record with CARGO_TARGET_DIR=None matches caller with full target dir.
        let hidden_unset = Manifest {
            env: vec![
                (MOUNT_AT.to_vec(), Some(b"/mnt/target".to_vec())),
                (TARGET_DIR.to_vec(), None),
            ],
            ..Manifest::default()
        };
        let env_set = make_env(false, true);
        let mut here = Here::new(&roots, &env_set, &[], None, false);
        here.target_dir_said = Some(Some(target_mark.clone()));
        assert!(hidden_unset.settled_anywhere(&mut here).is_err());
        assert_eq!(
            hidden_unset.holds_but_for_target_dir_said(&mut here, &mut store),
            Some(Ok(()))
        );
        // Same spelling returns None (would have matched directly).
        let env_unset = make_env(false, false);
        let mut here_unset = Here::new(&roots, &env_unset, &[], None, false);
        here_unset.target_dir_said = Some(None);
        assert_eq!(
            hidden_unset.holds_but_for_target_dir_said(&mut here_unset, &mut store),
            None
        );
        // Opt-out (`target_dir_said = None`) returns None.
        let mut here_off = Here::new(&roots, &env_set, &[], None, false);
        assert_eq!(
            hidden_unset.holds_but_for_target_dir_said(&mut here_off, &mut store),
            None
        );

        // 2. Portable WORK_AT record with CARGO_TARGET_DIR=None matches caller with full target dir.
        let work_unset = Manifest {
            env: vec![
                (MOUNT_AT.to_vec(), Some(b"/mnt/target".to_vec())),
                (WORK_AT.to_vec(), Some(b"/mnt/work".to_vec())),
                (TARGET_DIR.to_vec(), None),
            ],
            ..Manifest::default()
        };
        let env_work_set = make_env(true, true);
        let mut here_work = Here::new(&roots, &env_work_set, &[], None, false);
        here_work.target_dir_said = Some(Some(target_mark.clone()));
        assert_eq!(
            work_unset.holds_but_for_target_dir_said(&mut here_work, &mut store),
            Some(Ok(()))
        );

        // 3. Rejects #first, #unproven, told (no MOUNT_AT), already SAID_ALIKE, and non-target path.
        let mut first = work_unset.clone();
        first.env[1].1 = Some(b"/mnt/work#first".to_vec());
        assert_eq!(
            first.holds_but_for_target_dir_said(&mut here_work, &mut store),
            None
        );

        let mut unproven = work_unset.clone();
        unproven.env[1].1 = Some(b"/mnt/work#unproven".to_vec());
        assert_eq!(
            unproven.holds_but_for_target_dir_said(&mut here_work, &mut store),
            None
        );

        let told = Manifest {
            env: vec![(TARGET_DIR.to_vec(), None)],
            ..Manifest::default()
        };
        assert_eq!(
            told.holds_but_for_target_dir_said(&mut here, &mut store),
            None
        );

        let mut already = hidden_unset.clone();
        already
            .env
            .push((SAID_ALIKE.to_vec(), Some(b"either".to_vec())));
        assert_eq!(
            already.holds_but_for_target_dir_said(&mut here, &mut store),
            None
        );

        let other_dir = Manifest {
            env: vec![
                (MOUNT_AT.to_vec(), Some(b"/mnt/target".to_vec())),
                (TARGET_DIR.to_vec(), Some(b"/elsewhere".to_vec())),
            ],
            ..Manifest::default()
        };
        assert_eq!(
            other_dir.holds_but_for_target_dir_said(&mut here, &mut store),
            None
        );
    }

    #[test]
    fn build_manifest_shares_target_dir_by_said_alike_mode() {
        use crate::roots::Root;
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("ws");
        let target = work.join("target");
        fs::create_dir_all(&target).unwrap();
        let roots = Roots {
            work: Some(Root::at(work)),
            target: Some(Root::at(target.clone())),
        };
        let target_mark = roots.mark_os(target.as_os_str()).into_owned();
        let mut store = Store::at(tmp.path().join("cache")).unwrap();

        let make_build = |recorded: Option<Vec<u8>>, mode: Option<Option<&[u8]>>| {
            let mut env = vec![(TARGET_DIR.to_vec(), recorded)];
            if let Some(m) = mode {
                env.push((SAID_ALIKE.to_vec(), m.map(<[u8]>::to_vec)));
            }
            Manifest {
                env,
                parts: vec![Part::default()],
                ..Manifest::default()
            }
        };
        let mut check =
            |m: &Manifest, caller_val: Option<&OsStr>, said: Option<Option<Vec<u8>>>, rel: bool| {
                let mut env = Env::new();
                if let Some(v) = caller_val {
                    env.insert(OsStr::from_bytes(TARGET_DIR).to_owned(), v.to_owned());
                }
                let mut here = Here::new(&roots, &env, &[], None, false);
                here.target_dir_said = said;
                here.target_dir_relative = rel;
                m.holds(&mut here, &mut store).is_ok()
            };

        // 1. "either" matches unset, full, and relative; rejects JATO_SAY_TARGET=0 (said=None).
        let either_full = make_build(Some(target_mark.clone()), Some(Some(b"either")));
        assert!(check(&either_full, None, Some(None), false));
        assert!(check(
            &either_full,
            Some(target.as_os_str()),
            Some(Some(target_mark.clone())),
            false
        ));
        assert!(check(
            &either_full,
            Some(OsStr::new("target")),
            Some(Some(b"target".to_vec())),
            true
        ));
        assert!(!check(&either_full, None, None, false));
        assert!(!check(&either_full, Some(target.as_os_str()), None, false));

        // 2. "full" matches unset and full, but keeps relative separate.
        let full_only = make_build(Some(target_mark.clone()), Some(Some(b"full")));
        assert!(check(&full_only, None, Some(None), false));
        assert!(check(
            &full_only,
            Some(target.as_os_str()),
            Some(Some(target_mark.clone())),
            false
        ));
        assert!(!check(
            &full_only,
            Some(OsStr::new("target")),
            Some(Some(b"target".to_vec())),
            true
        ));

        // 3. "set" matches full and relative, but keeps unset separate.
        let set_only = make_build(Some(target_mark.clone()), Some(Some(b"set")));
        assert!(!check(&set_only, None, Some(None), false));
        assert!(check(
            &set_only,
            Some(target.as_os_str()),
            Some(Some(target_mark.clone())),
            false
        ));
        assert!(check(
            &set_only,
            Some(OsStr::new("target")),
            Some(Some(b"target".to_vec())),
            true
        ));

        // 4. Pre-0.22.316 leaked (SAID_ALIKE, None) and advisory "pinned:*"
        // tags match exact value only (never cross-spelling).
        let legacy_unset = make_build(None, Some(None));
        assert!(check(&legacy_unset, None, Some(None), false));
        assert!(!check(
            &legacy_unset,
            Some(target.as_os_str()),
            Some(Some(target_mark.clone())),
            false
        ));
        assert!(!check(
            &legacy_unset,
            Some(OsStr::new("target")),
            Some(Some(b"target".to_vec())),
            true
        ));
        let mut pinned_advisory =
            make_build(Some(target_mark.clone()), Some(Some(b"pinned:either")));
        pinned_advisory
            .pins
            .push((crate::roots::TARGET, target.clone()));
        assert!(check(
            &pinned_advisory,
            Some(target.as_os_str()),
            Some(Some(target_mark)),
            false
        ));
        assert!(!check(&pinned_advisory, None, Some(None), false));
        assert!(!check(
            &pinned_advisory,
            Some(OsStr::new("target")),
            Some(Some(b"target".to_vec())),
            true
        ));
    }

    #[test]
    fn missing_in_flight_rlibs_waits_only_when_every_other_input_matches() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        let target = dir.path().join("target");
        let cache = dir.path().join("cache");
        fs::create_dir_all(work.join("src")).unwrap();
        fs::create_dir_all(target.join("debug/build/base/1111/out")).unwrap();
        fs::create_dir_all(target.join("debug/build/mid/2222/out")).unwrap();
        let src = work.join("src/lib.rs");
        let mid_rmeta = target.join("debug/build/mid/2222/out/libmid-2222.rmeta");
        fs::write(&src, b"pub fn x() -> u32 { 1 }\n").unwrap();
        fs::write(&mid_rmeta, b"mid-rmeta-bytes").unwrap();

        let src_meta = fs::symlink_metadata(&src).unwrap();
        let mid_meta = fs::symlink_metadata(&mid_rmeta).unwrap();
        let src_digest = *blake3::hash(b"pub fn x() -> u32 { 1 }\n").as_bytes();
        let mid_digest = *blake3::hash(b"mid-rmeta-bytes").as_bytes();
        let rlib_rel = PathBuf::from("debug/build/base/1111/out/libbase-1111.rlib");

        let manifest = Manifest {
            inputs: vec![
                Input {
                    root: crate::roots::WORK,
                    path: PathBuf::from("src/lib.rs"),
                    link: None,
                    state: State::File(
                        src_digest,
                        crate::observe::file_mode(&src_meta),
                        src_meta.nlink(),
                    ),
                },
                Input {
                    root: crate::roots::TARGET,
                    path: rlib_rel.clone(),
                    link: None,
                    state: State::File(
                        *blake3::hash(b"archive").as_bytes(),
                        crate::observe::file_mode(&src_meta),
                        1,
                    ),
                },
                Input {
                    root: crate::roots::TARGET,
                    path: PathBuf::from("debug/build/mid/2222/out/libmid-2222.rmeta"),
                    link: None,
                    state: State::File(
                        mid_digest,
                        crate::observe::file_mode(&mid_meta),
                        mid_meta.nlink(),
                    ),
                },
            ],
            ..Manifest::default()
        };

        let roots = Roots {
            work: Some(crate::roots::Root::at(work)),
            target: Some(crate::roots::Root::at(target)),
        };
        let env = Env::new();
        let mut store = Store::at(cache).unwrap();
        let pending = |rel: &Path| rel == rlib_rel;
        let mut here = Here::new(&roots, &env, &[], None, false);
        assert_eq!(
            manifest
                .missing_in_flight_rlibs(&mut here, &mut store, &rlib_rel, pending)
                .unwrap(),
            vec![rlib_rel.clone()]
        );

        // A missing archive outside the dependency search is a real miss.
        let mut here = Here::new(&roots, &env, &[], None, false);
        let (_, change) = manifest
            .missing_in_flight_rlibs(&mut here, &mut store, &rlib_rel, |_| false)
            .unwrap_err();
        assert_eq!(change.unwrap().position(), 1);

        // The archive is first in the record, but the changed metadata
        // explains why the consumer cannot hit after waiting.
        fs::write(&mid_rmeta, b"changed-mid-rmeta").unwrap();
        let mut here = Here::new(&roots, &env, &[], None, false);
        let (_, change) = manifest
            .missing_in_flight_rlibs(&mut here, &mut store, &rlib_rel, pending)
            .unwrap_err();
        assert_eq!(
            change.unwrap().brief(&manifest, &here).as_deref(),
            Some("build input libmid-2222.rmeta changed")
        );

        fs::write(&mid_rmeta, b"mid-rmeta-bytes").unwrap();
        fs::write(&src, b"pub fn x() -> u32 { 2 }\n").unwrap();
        let mut here = Here::new(&roots, &env, &[], None, false);
        let (_, change) = manifest
            .missing_in_flight_rlibs(&mut here, &mut store, &rlib_rel, pending)
            .unwrap_err();
        assert_eq!(
            change.unwrap().brief(&manifest, &here).as_deref(),
            Some("src/lib.rs changed")
        );

        // A parallel check saw the archive missing. Once the writer has
        // published matching bytes, a fresh lookup is still required.
        fs::write(&src, b"pub fn x() -> u32 { 1 }\n").unwrap();
        let archive = roots.join(crate::roots::TARGET, &rlib_rel).unwrap();
        fs::write(&archive, b"archive").unwrap();
        let mut here = Here::new(&roots, &env, &[], None, false);
        assert_eq!(
            manifest
                .missing_in_flight_rlibs(&mut here, &mut store, &rlib_rel, pending)
                .unwrap(),
            vec![rlib_rel.clone()]
        );
    }
}
