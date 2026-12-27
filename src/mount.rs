//! Optional unprivileged Linux mount namespace for canonical target paths.
//!
//! `rustc` hashes the canonical path of `--out-dir` and every `--extern` `.rlib`
//! into its incremental dependency graph (`used_crate_source` / `CompileCodegenUnit`).
//! Across different git worktrees or scratch `CARGO_TARGET_DIR`s, differing real
//! paths invalidate codegen units for binaries and prevent handing saved state to
//! out-of-tree binary builds.
//!
//! When unprivileged user+mount namespaces are permitted by the kernel (and
//! `JATO_MOUNT != 0`), Jato bind-mounts the build's real target directory onto a
//! stable canonical mountpoint inside the cache directory before executing `rustc`,
//! rewriting target-directory compiler flags (`--out-dir`, `--extern`, `-L`) to
//! that canonical path while keeping `WORK` and `CARGO_MANIFEST_DIR` real.
//! Systems and containers that restrict unprivileged user namespaces fall back
//! automatically to the existing `/proc/self/cwd` and descriptor-alias paths.

use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use std::collections::HashMap;
    use std::ffi::CString;
    use std::fs;
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::DirBuilderExt;
    use std::os::unix::process::CommandExt;
    use std::process::Command;
    use std::sync::{Mutex, OnceLock};

    /// Pre-allocated C strings and ID maps so `enter()` is async-signal-safe
    /// inside `CommandExt::pre_exec` (zero heap allocations after `fork`).
    pub struct Plan {
        bindings: Vec<(CString, CString)>,
        /// The directory to go to once everything is bound.
        cwd: Option<CString>,
        root: CString,
        setgroups: CString,
        uid_map_path: CString,
        gid_map_path: CString,
        uid_map: [u8; 64],
        uid_len: usize,
        gid_map: [u8; 64],
        gid_len: usize,
    }

    fn format_id_map(id: u32) -> ([u8; 64], usize) {
        let s = format!("{id} {id} 1\n");
        let bytes = s.as_bytes();
        let mut buf = [0u8; 64];
        let len = bytes.len().min(buf.len());
        buf[..len].copy_from_slice(&bytes[..len]);
        (buf, len)
    }

    unsafe fn write_proc_file(path: *const libc::c_char, data: &[u8]) -> io::Result<()> {
        let fd = unsafe { libc::open(path, libc::O_WRONLY | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let n = unsafe { libc::write(fd, data.as_ptr().cast(), data.len()) };
        let err = io::Error::last_os_error();
        unsafe { libc::close(fd) };
        if n != data.len() as isize {
            return Err(err);
        }
        Ok(())
    }

    impl Plan {
        pub fn new(real_target: &Path, mountpoint: &Path) -> io::Result<Self> {
            fs::create_dir_all(real_target)?;
            if let Some(parent) = mountpoint.parent() {
                fs::create_dir_all(parent)?;
            }
            if !mountpoint.exists() {
                let mut b = fs::DirBuilder::new();
                b.recursive(true).mode(0o700);
                let _ = b.create(mountpoint);
            }
            Self::bindings([(real_target, mountpoint)])
        }

        /// As [`Plan::new`], with a workspace bound beside the target
        /// directory and the compiler started inside it: in the directory
        /// that is to the mountpoint what `shown.cwd` is to the workspace.
        pub fn shown(real_target: &Path, mountpoint: &Path, shown: Shown<'_>) -> io::Result<Self> {
            let mut plan = Self::new(real_target, mountpoint)?;
            let mut b = fs::DirBuilder::new();
            b.recursive(true).mode(0o700);
            let _ = b.create(shown.mp);
            let rest = shown.cwd.strip_prefix(shown.real).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "outside the workspace")
            })?;
            let cstr = |p: &Path| {
                CString::new(p.as_os_str().as_bytes())
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))
            };
            plan.bindings.push((cstr(shown.real)?, cstr(shown.mp)?));
            plan.cwd = Some(cstr(&within(shown.mp, rest))?);
            Ok(plan)
        }

        fn bindings<'a>(pairs: impl IntoIterator<Item = (&'a Path, &'a Path)>) -> io::Result<Self> {
            let uid = unsafe { libc::geteuid() };
            let gid = unsafe { libc::getegid() };
            let (uid_map, uid_len) = format_id_map(uid);
            let (gid_map, gid_len) = format_id_map(gid);
            let cstr = |p: &Path| {
                CString::new(p.as_os_str().as_bytes())
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))
            };
            Ok(Self {
                bindings: pairs
                    .into_iter()
                    .map(|(from, to)| Ok((cstr(from)?, cstr(to)?)))
                    .collect::<io::Result<_>>()?,
                cwd: None,
                root: CString::new("/").unwrap(),
                setgroups: CString::new("/proc/self/setgroups").unwrap(),
                uid_map_path: CString::new("/proc/self/uid_map").unwrap(),
                gid_map_path: CString::new("/proc/self/gid_map").unwrap(),
                uid_map,
                uid_len,
                gid_map,
                gid_len,
            })
        }

        /// Finish configuring user/mount mappings and the target bind-mount
        /// immediately after `unshare(CLONE_NEWUSER | CLONE_NEWNS)`.
        /// Async-signal-safe.
        unsafe fn finish_after_unshare(&self) -> io::Result<()> {
            // Writing "deny" to setgroups is required before unprivileged gid_map.
            let _ = unsafe { write_proc_file(self.setgroups.as_ptr(), b"deny\n") };
            unsafe {
                write_proc_file(self.uid_map_path.as_ptr(), &self.uid_map[..self.uid_len])?;
                write_proc_file(self.gid_map_path.as_ptr(), &self.gid_map[..self.gid_len])?;
            }
            if unsafe {
                libc::mount(
                    std::ptr::null(),
                    self.root.as_ptr(),
                    std::ptr::null(),
                    libc::MS_REC | libc::MS_PRIVATE,
                    std::ptr::null(),
                )
            } != 0
            {
                return Err(io::Error::last_os_error());
            }
            for (source, dest) in &self.bindings {
                if unsafe {
                    libc::mount(
                        source.as_ptr(),
                        dest.as_ptr(),
                        std::ptr::null(),
                        libc::MS_BIND | libc::MS_REC,
                        std::ptr::null(),
                    )
                } != 0
                {
                    return Err(io::Error::last_os_error());
                }
            }
            if let Some(cwd) = &self.cwd
                && unsafe { libc::chdir(cwd.as_ptr()) } != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        /// Enter a private unprivileged user+mount namespace and bind-mount
        /// `real_target` onto `mountpoint`. Async-signal-safe.
        pub unsafe fn enter(&self) -> io::Result<()> {
            if unsafe { libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS) } != 0 {
                return Err(io::Error::last_os_error());
            }
            unsafe { self.finish_after_unshare() }
        }
    }

    pub fn attach(cmd: &mut Command, real_target: &Path, mountpoint: &Path) -> io::Result<()> {
        let plan = Plan::new(real_target, mountpoint)?;
        unsafe {
            cmd.pre_exec(move || plan.enter());
        }
        Ok(())
    }

    /// As [`attach`], for a compiler that is shown its workspace at a place
    /// of its own as well and is started there.
    pub fn attach_shown(
        cmd: &mut Command,
        real_target: &Path,
        mountpoint: &Path,
        shown: Option<Shown<'_>>,
    ) -> io::Result<()> {
        let plan = match shown {
            Some(shown) => Plan::shown(real_target, mountpoint, shown)?,
            None => Plan::new(real_target, mountpoint)?,
        };
        unsafe {
            cmd.pre_exec(move || plan.enter());
        }
        Ok(())
    }

    /// Enter a private unprivileged user+mount namespace in the current process
    /// right before `exec()` (when no `fork()` precedes `unshare()`).
    ///
    /// On Linux, `pthread_join()` (used by `std::thread::scope` in
    /// `give_saved_state` / `place_saved`) wakes on `CLONE_CHILD_CLEARTID`
    /// microseconds before the exiting thread finishes kernel `do_exit()`.
    /// Calling `unshare(CLONE_NEWUSER)` in that window fails with `EINVAL`
    /// without altering process state; retrying briefly closes the race.
    pub fn enter_for_exec(real_target: &Path, mountpoint: &Path) -> io::Result<()> {
        let plan = Plan::new(real_target, mountpoint)?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(100);
        let mut spins = 0u32;
        loop {
            if unsafe { libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS) } == 0 {
                break;
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EINVAL) || std::time::Instant::now() >= deadline {
                return Err(err);
            }
            spins += 1;
            if spins <= 16 {
                std::thread::yield_now();
            } else {
                std::thread::sleep(std::time::Duration::from_micros(200));
            }
        }
        unsafe { plan.finish_after_unshare() }
    }

    /// Canonical mountpoint for target directories under `cache`, if
    /// unprivileged user+mount namespaces are permitted on this kernel and
    /// `JATO_MOUNT != 0`. Probed once per cache directory.
    pub fn available(cache: &Path) -> Option<PathBuf> {
        if std::env::var_os("JATO_MOUNT").is_some_and(|v| v == "0") {
            return None;
        }
        // The first wave of Cargo compilers can arrive together. Probe
        // once without holding the table across fork or waitpid.
        type Probe = std::sync::Arc<OnceLock<Option<PathBuf>>>;
        static PROBED: OnceLock<Mutex<HashMap<PathBuf, Probe>>> = OnceLock::new();
        let result = {
            let mut table = PROBED
                .get_or_init(Mutex::default)
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = table.get(cache) {
                if let Some(value) = existing.get() {
                    return value.clone();
                }
                existing.clone()
            } else {
                table.entry(cache.to_owned()).or_default().clone()
            }
        };
        result.get_or_init(|| probe(cache)).clone()
    }

    /// Whether a directory can be bound over another here. The mountpoint is
    /// bound over itself: a directory made for this and taken away again by
    /// every process has all of them, in every build of the host, wait for
    /// the one lock on `mnt`.
    pub(super) fn probe(cache: &Path) -> Option<PathBuf> {
        let mp = cache.join("mnt").join("target");
        let plan = Plan::new(&mp, &mp).ok()?;
        can_enter(&plan).then_some(mp)
    }

    /// Probe in a disposable child. A failed mount can leave a process
    /// partway through changing its namespace.
    pub(crate) fn can_enter(plan: &Plan) -> bool {
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            return false;
        }
        if pid == 0 {
            let ok = unsafe { plan.enter() }.is_ok();
            unsafe { libc::_exit(if ok { 0 } else { 1 }) };
        }
        let mut status: libc::c_int = 0;
        loop {
            let r = unsafe { libc::waitpid(pid, &raw mut status, 0) };
            if r < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break r == pid && libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0;
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use super::*;
    use std::io;
    use std::process::Command;

    pub struct Plan;
    impl Plan {
        pub fn new(_: &Path, _: &Path) -> io::Result<Self> {
            Err(io::Error::from(io::ErrorKind::Unsupported))
        }
        pub fn shown(_: &Path, _: &Path, _: Shown<'_>) -> io::Result<Self> {
            Err(io::Error::from(io::ErrorKind::Unsupported))
        }
        pub unsafe fn enter(&self) -> io::Result<()> {
            Err(io::Error::from(io::ErrorKind::Unsupported))
        }
    }
    pub fn attach(_: &mut Command, _: &Path, _: &Path) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
    pub fn attach_shown(
        _: &mut Command,
        _: &Path,
        _: &Path,
        _: Option<Shown<'_>>,
    ) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
    pub fn enter_for_exec(_: &Path, _: &Path) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
    pub fn available(_: &Path) -> Option<PathBuf> {
        None
    }
    pub(crate) fn can_enter(_: &Plan) -> bool {
        false
    }
}

pub(crate) use imp::can_enter;
pub use imp::{Plan, attach, attach_shown, available, enter_for_exec};

/// A workspace, the place it is bound at for a compiler that is not to
/// learn where it is, and the directory Cargo starts that compiler in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shown<'a> {
    pub real: &'a Path,
    pub mp: &'a Path,
    pub cwd: &'a Path,
}

/// Where a workspace is bound for a compiler whose target directory is
/// bound at `mountpoint`: beside it.
pub fn work_mountpoint(mountpoint: &Path) -> PathBuf {
    mountpoint.with_file_name("work")
}

/// `rest` below `root`, spelled as it is, and `root` itself for nothing.
pub fn within(root: &Path, rest: &Path) -> PathBuf {
    if rest.as_os_str().is_empty() {
        root.to_owned()
    } else {
        root.join(rest)
    }
}

/// The name under `real` of what a program named under `mountpoint`, with
/// every `..` as the program wrote it: a record then names what was
/// examined as it does for a program that was never shown the mountpoint.
/// Whether the name leads where it would have from `real` is for
/// [`leaves`] to say.
pub fn unmount_keeping(path: &Path, mountpoint: &Path, real: &Path) -> Option<PathBuf> {
    Some(within(real, path.strip_prefix(mountpoint).ok()?))
}

/// Whether following `rest` from the directory `root` goes above `root`
/// on the way: by a `..`, or by a link whose text goes up. Above a
/// mountpoint is not what is above the directory bound there, so a
/// program that went that way saw other files than it would have. A link
/// that names its end from the top of the filesystem leads to the same
/// file from both.
pub fn leaves(root: &Path, rest: &Path) -> bool {
    climbs_out(root, rest, false, true)
}

/// Stricter form of [`leaves`] for paths below the target bind mount:
/// rejects any `..` that climbs above `root` as well as any symlink
/// (relative or absolute) along a path that uses `..`.
pub fn leaves_target(root: &Path, rest: &Path) -> bool {
    climbs_out(root, rest, true, true)
}

/// Whether a directory's name can stand in text a program parses without
/// being quoted there: a Make rule, a line of dep-info, a list of paths.
pub fn plain(path: &Path) -> bool {
    let bytes = path.as_os_str().as_bytes();
    bytes.first() == Some(&b'/')
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-+@~".contains(b))
}

fn name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"._-+@~".contains(&byte)
}

/// Replace the directory `from` by `to` wherever `text` names it or
/// something inside it: not where it is the end of a longer name or the
/// start of a sibling's. None if nothing was replaced.
pub fn replace_root(text: &[u8], from: &[u8], to: &[u8]) -> Option<Vec<u8>> {
    let from = from.strip_suffix(b"/").unwrap_or(from);
    if from.is_empty() {
        return None;
    }
    let finder = memchr::memmem::Finder::new(from);
    let mut out = Vec::new();
    let (mut copied, mut search) = (0, 0);
    while let Some(at) = finder.find(&text[search..]) {
        let start = search + at;
        let end = start + from.len();
        let inside = start
            .checked_sub(1)
            .is_some_and(|before| name_byte(text[before]) || text[before] == b'/');
        if inside || text.get(end).copied().is_some_and(name_byte) {
            search = start + 1;
            continue;
        }
        out.extend_from_slice(&text[copied..start]);
        out.extend_from_slice(to);
        copied = end;
        search = end;
    }
    if copied == 0 && out.is_empty() {
        return None;
    }
    out.extend_from_slice(&text[copied..]);
    Some(out)
}

/// Whether `text` names the directory `root` or something inside it,
/// whatever stands before the name: only the start of a sibling's name
/// is none.
pub fn names_root(text: &[u8], root: &[u8]) -> bool {
    let root = root.strip_suffix(b"/").unwrap_or(root);
    if root.is_empty() {
        return false;
    }
    memchr::memmem::find_iter(text, root)
        .any(|at| !text.get(at + root.len()).copied().is_some_and(name_byte))
}

/// What is looked for to tell that bytes name the mountpoint: the end of
/// the name of the directory it is in, so that the way there from another
/// directory is found as well as the name itself, and the name of the
/// directory above as well as the mountpoint's.
pub fn trace(mountpoint: &Path) -> Vec<u8> {
    let mut parts: Vec<&OsStr> = mountpoint
        .parent()
        .unwrap_or(mountpoint)
        .components()
        .rev()
        .take(3)
        .filter_map(|c| match c {
            std::path::Component::Normal(name) => Some(name),
            _ => None,
        })
        .collect();
    parts.reverse();
    parts.join(OsStr::new("/")).into_vec()
}

/// Whether `bytes` hold the name of the mountpoint.
pub fn names_mount(bytes: &[u8], mountpoint: &Path) -> bool {
    memchr::memmem::find(bytes, &trace(mountpoint)).is_some()
}

/// Whether the file at `path` holds the name of the mountpoint anywhere in
/// its bytes, read once from end to end.
pub fn file_names_mount(path: &Path, mountpoint: &Path) -> io::Result<bool> {
    file_holds_any(path, &[trace(mountpoint)])
}

/// Whether the file at `path` holds any of `names` anywhere in its bytes,
/// read once from end to end. A name that is empty is held by no file.
pub fn file_holds_any(path: &Path, names: &[Vec<u8>]) -> io::Result<bool> {
    use std::io::Read;
    let finders: Vec<_> = names
        .iter()
        .filter(|name| !name.is_empty())
        .map(memchr::memmem::Finder::new)
        .collect();
    let mut file = fs::File::open(path)?;
    if finders.is_empty() {
        return Ok(false);
    }
    let keep = names
        .iter()
        .map(Vec::len)
        .max()
        .unwrap_or(0)
        .saturating_sub(1);
    let mut buffer = vec![0u8; (1 << 20) + keep];
    let mut have = 0;
    loop {
        let n = match file.read(&mut buffer[have..]) {
            Ok(0) => return Ok(false),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        have += n;
        if finders
            .iter()
            .any(|finder| finder.find(&buffer[..have]).is_some())
        {
            return Ok(true);
        }
        // A name can lie across two reads.
        let tail = have.min(keep);
        buffer.copy_within(have - tail..have, 0);
        have = tail;
    }
}

/// Why nobody can say what code a process runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Untold {
    /// It had ended before anybody looked.
    Gone,
    /// It is not a compiler laid out as known: a script that starts one.
    Strange,
}

/// The code the compiler running as `pid` has loaded that is not its own:
/// a procedural macro, or anything else that is neither beside the
/// compiler nor one of the system's libraries nor the library Jato watches
/// it with.
pub fn loaded_plugin(pid: u32, ours: impl Fn(&Path) -> bool) -> Result<Option<PathBuf>, Untold> {
    let maps = format!("/proc/{pid}/maps");
    plugin_in(|| fs::read(&maps).unwrap_or_default(), ours)
}

/// What `loaded_plugin` makes of the list of a process's memory.
fn plugin_in(
    list: impl Fn() -> Vec<u8>,
    ours: impl Fn(&Path) -> bool,
) -> Result<Option<PathBuf>, Untold> {
    // A process that has ended and that nobody has asked about yet has no
    // memory left to list. The list is read in pieces, so that of one that
    // ends meanwhile stops short: it is whole where there is one still.
    let maps = list();
    if maps.is_empty() || list().is_empty() {
        return Err(Untold::Gone);
    }
    let mut files: Vec<&Path> = maps
        .split(|b| *b == b'\n')
        .filter_map(|line| {
            let at = memchr::memchr(b'/', line)?;
            // glibc can keep its library index mapped. Its name contains
            // ".so.", so exclude just the loader's read-only mapping.
            if &line[at..] == b"/etc/ld.so.cache"
                && memchr::memmem::find(&line[..at], b" r--p ").is_some()
            {
                return None;
            }
            Some(Path::new(OsStr::from_bytes(&line[at..])))
        })
        .collect();
    files.sort_unstable();
    files.dedup();
    let named = |path: &Path, start: &[u8]| {
        path.file_name()
            .is_some_and(|name| name.as_bytes().starts_with(start))
    };
    let driver = files
        .iter()
        .find(|file| named(file, b"librustc_driver"))
        .ok_or(Untold::Strange)?;
    let sysroot = driver
        .parent()
        .and_then(Path::parent)
        .ok_or(Untold::Strange)?;
    Ok(files
        .iter()
        .find(|path| {
            let library = path.file_name().is_some_and(|name| {
                let name = name.as_bytes();
                let name = name.strip_suffix(b" (deleted)").unwrap_or(name);
                name.ends_with(b".so") || memchr::memmem::find(name, b".so.").is_some()
            });
            library
                && !path.starts_with(sysroot)
                && !["/usr", "/lib", "/lib64", "/nix/store"]
                    .iter()
                    .any(|system| path.starts_with(system))
                && !ours(path)
        })
        .map(|path| path.to_path_buf()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ArgKind {
    SearchDir,
    OutputOrInc,
    Extern,
}

/// The path at the end of an argument that can be redirected to a target
/// alias. Keep this grammar identical for preflight and actual rewriting.
fn arg_path_kind<'a>(prev: Option<&OsStr>, arg: &'a OsStr) -> Option<(ArgKind, &'a [u8])> {
    let bytes = arg.as_bytes();
    let prev = prev.map(OsStr::as_bytes);
    if let Some(path) = bytes
        .strip_prefix(b"--out-dir=")
        .or_else(|| bytes.strip_prefix(b"-Cincremental="))
        .or_else(|| bytes.strip_prefix(b"--codegen=incremental="))
    {
        return Some((ArgKind::OutputOrInc, path));
    }
    if prev == Some(b"--out-dir") {
        return Some((ArgKind::OutputOrInc, bytes));
    }
    if matches!(prev, Some(b"-C" | b"--codegen")) {
        return bytes
            .strip_prefix(b"incremental=")
            .map(|path| (ArgKind::OutputOrInc, path));
    }
    if let Some(value) = bytes
        .strip_prefix(b"--extern=")
        .or_else(|| (prev == Some(b"--extern")).then_some(bytes))
    {
        return Some((ArgKind::Extern, &value[memchr::memchr(b'=', value)? + 1..]));
    }
    let search = bytes
        .strip_prefix(b"-L")
        .or_else(|| (prev == Some(b"-L")).then_some(bytes))?;
    for kind in [
        &b"dependency="[..],
        b"crate=",
        b"native=",
        b"framework=",
        b"all=",
    ] {
        if let Some(path) = search.strip_prefix(kind) {
            return Some((ArgKind::SearchDir, path));
        }
    }
    Some((ArgKind::SearchDir, search))
}

fn arg_path<'a>(prev: Option<&OsStr>, arg: &'a OsStr) -> Option<&'a [u8]> {
    arg_path_kind(prev, arg).map(|(_, path)| path)
}

pub(crate) fn has_parent(path: &Path) -> bool {
    path.components().any(|c| c == Component::ParentDir)
}

/// Resolve `rest` below `real_target` component-by-component without folding
/// symlinks. Returns true if any parent step or relative symlink chain can
/// step above `real_target` (where a bind mount has the cache's `mnt/`
/// directory as its parent instead of the target's real parent), if symlink
/// resolution hits a loop or error, or if `forbid_abs_link` is set and an
/// absolute symlink leaves the mount.
fn suffix_escapes_target(real_target: &Path, rest: &Path, forbid_abs_link: bool) -> bool {
    climbs_out(real_target, rest, forbid_abs_link, false)
}

/// As [`suffix_escapes_target`]. With `parents`, a `..` in `rest` itself
/// is followed like one in a link's text: it is no way out as long as
/// there is a directory below the root to go up from.
fn climbs_out(real_target: &Path, rest: &Path, forbid_abs_link: bool, parents: bool) -> bool {
    const MAX_SYMLINKS: usize = 40;
    enum Step {
        Normal(OsString),
        Parent,
    }
    if !parents && has_parent(rest) {
        return true;
    }
    let mut pending = VecDeque::new();
    for component in rest.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(name) => pending.push_back(Step::Normal(name.to_os_string())),
            Component::ParentDir => pending.push_back(Step::Parent),
            Component::RootDir | Component::Prefix(_) => return true,
        }
    }
    let mut stack: Vec<OsString> = Vec::new();
    let mut hops = 0usize;
    let mut missing = false;
    while let Some(step) = pending.pop_front() {
        match step {
            Step::Parent => {
                if stack.pop().is_none() {
                    return true;
                }
            }
            Step::Normal(name) => {
                stack.push(name);
                if missing {
                    continue;
                }
                let mut cur = real_target.to_path_buf();
                for part in &stack {
                    cur.push(part);
                }
                match fs::symlink_metadata(&cur) {
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {
                        missing = true;
                    }
                    Err(_) => return true,
                    Ok(meta) if !meta.file_type().is_symlink() => {}
                    Ok(_) => {
                        hops += 1;
                        if hops > MAX_SYMLINKS {
                            return true;
                        }
                        stack.pop();
                        let Ok(target) = fs::read_link(&cur) else {
                            return true;
                        };
                        if target.is_absolute() {
                            return forbid_abs_link;
                        }
                        let mut parts = Vec::new();
                        for component in target.components() {
                            match component {
                                Component::CurDir => {}
                                Component::ParentDir => parts.push(Step::Parent),
                                Component::Normal(part) => {
                                    parts.push(Step::Normal(part.to_os_string()));
                                }
                                Component::RootDir | Component::Prefix(_) => return true,
                            }
                        }
                        for step in parts.into_iter().rev() {
                            pending.push_front(step);
                        }
                    }
                }
            }
        }
    }
    false
}

/// Inspect immediate children of a directory below `real_target` using
/// `DirEntry::file_type()` (zero extra stat syscalls for regular files and
/// directories on Linux) to catch symlinked libraries or outputs that walk
/// above the bind mount root.
fn dir_children_escape_target(real_target: &Path, dir_rest: &Path, forbid_abs_link: bool) -> bool {
    let dir = real_target.join(dir_rest);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return false;
        }
        Err(_) => return true,
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return true;
        };
        let Ok(ft) = entry.file_type() else {
            return true;
        };
        if ft.is_symlink()
            && suffix_escapes_target(
                real_target,
                &dir_rest.join(entry.file_name()),
                forbid_abs_link,
            )
        {
            return true;
        }
    }
    false
}

/// Only the suffix moves to the alias. A configured target may itself
/// contain a parent component or symlink.
///
/// The parent of the bind mount is in the cache. Keep the entire invocation
/// on its original paths if any redirected argument, symlink chain, or
/// immediate entry in a redirected search or output directory can walk above
/// the target root (or leave the mount for output/incremental directories).
///
/// This is asked of a whole compilation: its arguments, and the output
/// directory a relative `--out-dir` names once it is joined to the working
/// directory. It runs for every compilation before its recipe is chosen,
/// so each directory is listed once however many arguments name it. A
/// directory that is written as well as searched is held to the rule for
/// outputs, which refuses everything the rule for searches does.
pub fn target_unit_escapes_target(
    args: &[OsString],
    out_dir: Option<&Path>,
    real_target: &Path,
) -> bool {
    let mut dirs: Vec<(PathBuf, bool)> = Vec::new();
    let mut listed = |rest: &Path, forbid_abs: bool| match dirs.iter_mut().find(|(d, _)| d == rest)
    {
        Some((_, strict)) => *strict |= forbid_abs,
        None => dirs.push((rest.to_path_buf(), forbid_abs)),
    };
    for (i, arg) in args.iter().enumerate() {
        let prev = i.checked_sub(1).map(|p| args[p].as_os_str());
        let Some((kind, raw)) = arg_path_kind(prev, arg) else {
            continue;
        };
        let path = Path::new(OsStr::from_bytes(raw));
        let Ok(rest) = path.strip_prefix(real_target) else {
            continue;
        };
        let forbid_abs = kind == ArgKind::OutputOrInc;
        if suffix_escapes_target(real_target, rest, forbid_abs) {
            return true;
        }
        if matches!(kind, ArgKind::SearchDir | ArgKind::OutputOrInc) {
            listed(rest, forbid_abs);
        }
    }
    if let Some(rest) = out_dir.and_then(|out| out.strip_prefix(real_target).ok()) {
        if suffix_escapes_target(real_target, rest, true) {
            return true;
        }
        listed(rest, true);
    }
    dirs.iter()
        .any(|(rest, forbid_abs)| dir_children_escape_target(real_target, rest, *forbid_abs))
}

/// Translate only paths that cannot walk out through the mount's parent.
pub fn unmount_path(path: &Path, mountpoint: &Path, real_target: &Path) -> Option<PathBuf> {
    let rest = path.strip_prefix(mountpoint).ok()?;
    (!has_parent(rest)).then(|| real_target.join(rest))
}

/// Replace a leading target at a component boundary, retaining the exact
/// spelling of the suffix and the option preceding it.
pub fn rewrite_arg(
    prev: Option<&OsStr>,
    arg: &OsStr,
    real_target: &Path,
    mountpoint: &Path,
) -> Option<OsString> {
    let path = arg_path(prev, arg)?;
    rewrite_target_bytes(arg, path, real_target, mountpoint)
}

fn rewrite_target_bytes(
    arg: &OsStr,
    path: &[u8],
    real_target: &Path,
    mountpoint: &Path,
) -> Option<OsString> {
    let real = real_target.as_os_str().as_bytes();
    let real = real.strip_suffix(b"/").unwrap_or(real);
    let rest = path.strip_prefix(real)?;
    if real.is_empty()
        || (!rest.is_empty() && rest[0] != b'/')
        || has_parent(Path::new(OsStr::from_bytes(rest)))
    {
        return None;
    }
    let mp = mountpoint.as_os_str().as_bytes();
    let mp = mp.strip_suffix(b"/").unwrap_or(mp);
    let prefix = &arg.as_bytes()[..arg.len() - path.len()];
    Some(OsString::from_vec([prefix, mp, rest].concat()))
}

fn tool_disallows_mount(arg: &OsStr, remaps_paths: bool) -> bool {
    let b = arg.as_bytes();
    if matches!(
        b,
        b"-" | b"/dev/stdin"
            | b"-E"
            | b"-M"
            | b"-MM"
            | b"-MD"
            | b"-MMD"
            | b"-MG"
            | b"-MP"
            | b"-MV"
            | b"-MF"
            | b"-MT"
            | b"-MQ"
            | b"-save-temps"
            | b"--save-temps"
            | b"-ftest-coverage"
            | b"-fprofile-arcs"
            | b"--coverage"
            | b"-fprofile-generate"
            | b"-fprofile-use"
            | b"-gsplit-dwarf"
            | b"-fembed-bitcode"
    ) {
        return true;
    }
    if [
        b"/dev/fd/".as_slice(),
        b"/proc/self/fd/",
        b"-MF",
        b"-MT",
        b"-MQ",
        b"-save-temps=",
        b"--save-temps=",
        b"-fprofile-dir=",
        b"-fprofile-generate=",
        b"-fprofile-use=",
        b"-Wp,-M",
    ]
    .iter()
    .any(|prefix| b.starts_with(prefix))
    {
        return true;
    }
    if !remaps_paths && (b.starts_with(b"-g") || b.starts_with(b"-F")) {
        return true;
    }
    false
}

fn under_target(path: &[u8], real_target: &Path) -> bool {
    let real = real_target.as_os_str().as_bytes();
    let real = real.strip_suffix(b"/").unwrap_or(real);
    if real.is_empty() {
        return false;
    }
    let Some(rest) = path.strip_prefix(real) else {
        return false;
    };
    rest.is_empty() || rest[0] == b'/'
}

/// Path arguments of a C/C++ compiler or assembler (`cc`, `c++`, `nasm`,
/// `yasm`) that can be redirected to the target bind mount. Keep this grammar
/// identical for preflight (`tool_mount_safe`) and argument rewriting.
fn tool_arg_path_kind<'a>(
    prev: Option<&OsStr>,
    arg: &'a OsStr,
    real_target: &Path,
    remaps_paths: bool,
) -> Option<(ArgKind, &'a [u8])> {
    let bytes = arg.as_bytes();
    let prev = prev.map(OsStr::as_bytes);
    if prev == Some(b"-o") {
        return Some((ArgKind::OutputOrInc, bytes));
    }
    if let Some(path) = bytes.strip_prefix(b"-o").filter(|p| !p.is_empty()) {
        return Some((ArgKind::OutputOrInc, path));
    }
    if matches!(
        prev,
        Some(b"-I" | b"-isystem" | b"-iquote" | b"-idirafter" | b"-L")
    ) {
        return Some((ArgKind::SearchDir, bytes));
    }
    for prefix in [
        b"-isystem".as_slice(),
        b"-iquote",
        b"-idirafter",
        b"-I",
        b"-L",
    ] {
        if let Some(path) = bytes.strip_prefix(prefix).filter(|p| !p.is_empty()) {
            return Some((ArgKind::SearchDir, path));
        }
    }
    if prev == Some(b"-include") {
        return Some((ArgKind::Extern, bytes));
    }
    if let Some(path) = bytes.strip_prefix(b"-include").filter(|p| !p.is_empty()) {
        return Some((ArgKind::Extern, path));
    }
    if !remaps_paths {
        if matches!(prev, Some(b"-p" | b"-P")) {
            return Some((ArgKind::Extern, bytes));
        }
        for prefix in [b"-p".as_slice(), b"-P"] {
            if let Some(path) = bytes.strip_prefix(prefix).filter(|p| !p.is_empty()) {
                return Some((ArgKind::Extern, path));
            }
        }
    }
    if !bytes.starts_with(b"-")
        && !matches!(
            prev,
            Some(
                b"-D"
                    | b"-U"
                    | b"-x"
                    | b"-MT"
                    | b"-MQ"
                    | b"-MF"
                    | b"-Xclang"
                    | b"-Xpreprocessor"
                    | b"-Xassembler"
                    | b"-Xlinker"
                    | b"-param"
                    | b"--param"
                    | b"-dumpbase"
                    | b"-dumpdir"
                    | b"-aux-info"
                    | b"-B"
            )
        )
        && under_target(bytes, real_target)
    {
        return Some((ArgKind::Extern, bytes));
    }
    None
}

/// Whether a native tool (`cc`, `c++`, `nasm`, `yasm`) can safely run with the
/// target directory bind-mounted at a canonical path: no stdin input, no flags
/// that write raw un-remapped paths, at least one target path argument to
/// rewrite, and no redirected target path or immediate directory entry that can
/// escape `real_target`.
pub fn tool_mount_safe(args: &[OsString], real_target: &Path, remaps_paths: bool) -> bool {
    let mut dirs: Vec<(PathBuf, bool)> = Vec::new();
    let mut listed = |rest: &Path, forbid_abs: bool| match dirs.iter_mut().find(|(d, _)| d == rest)
    {
        Some((_, strict)) => *strict |= forbid_abs,
        None => dirs.push((rest.to_path_buf(), forbid_abs)),
    };
    let mut rewritable = 0usize;
    for (i, arg) in args.iter().enumerate() {
        if tool_disallows_mount(arg, remaps_paths) {
            return false;
        }
        let prev = i.checked_sub(1).map(|p| args[p].as_os_str());
        let Some((kind, raw)) = tool_arg_path_kind(prev, arg, real_target, remaps_paths) else {
            continue;
        };
        let path = Path::new(OsStr::from_bytes(raw));
        let Ok(rest) = path.strip_prefix(real_target) else {
            continue;
        };
        let forbid_abs = kind == ArgKind::OutputOrInc;
        if suffix_escapes_target(real_target, rest, forbid_abs) {
            return false;
        }
        rewritable += 1;
        if matches!(kind, ArgKind::SearchDir | ArgKind::OutputOrInc) {
            let dir = if kind == ArgKind::OutputOrInc {
                rest.parent().unwrap_or(Path::new(""))
            } else {
                rest
            };
            listed(dir, forbid_abs);
        }
    }
    rewritable > 0
        && !dirs
            .iter()
            .any(|(rest, forbid_abs)| dir_children_escape_target(real_target, rest, *forbid_abs))
}

pub fn rewrite_tool_arg(
    prev: Option<&OsStr>,
    arg: &OsStr,
    real_target: &Path,
    mountpoint: &Path,
    remaps_paths: bool,
) -> Option<OsString> {
    let (_, path) = tool_arg_path_kind(prev, arg, real_target, remaps_paths)?;
    rewrite_target_bytes(arg, path, real_target, mountpoint)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target_arg_escapes_target(args: &[OsString], real_target: &Path) -> bool {
        target_unit_escapes_target(args, None, real_target)
    }

    fn target_output_escapes_target(path: &Path, real_target: &Path) -> bool {
        target_unit_escapes_target(&[], Some(path), real_target)
    }

    #[test]
    fn parent_in_any_target_argument_disables_aliasing_for_the_unit() {
        let real = Path::new("/work/base/../target");
        let mp = Path::new("/cache/mnt/target");
        let mut flags = vec![
            "--out-dir=".to_string(),
            "--out-dir ".to_string(),
            "--extern=foo=".to_string(),
            "--extern foo=".to_string(),
            "-Cincremental=".to_string(),
            "-C incremental=".to_string(),
            "--codegen=incremental=".to_string(),
            "--codegen incremental=".to_string(),
        ];
        for kind in ["", "native=", "crate=", "dependency=", "framework=", "all="] {
            flags.push(format!("-L{kind}"));
            flags.push(format!("-L {kind}"));
        }
        for flag in flags {
            for (suffix, parent, alias) in [
                ("/debug/lib..rlib", false, true),
                ("/../native", true, false),
                ("/sub//../file", true, false),
                ("/dir/..", true, false),
                ("2/../other", false, false),
            ] {
                let original = format!("{flag}{}{suffix}", real.display());
                let args: Vec<OsString> = original.split(' ').map(Into::into).collect();
                assert_eq!(target_arg_escapes_target(&args, real), parent, "{original}");
                let prev = (args.len() == 2).then(|| args[0].as_os_str());
                let got = rewrite_arg(prev, args.last().unwrap(), real, mp);
                assert_eq!(got.is_some(), alias, "{original}");
            }
        }
        assert!(!target_arg_escapes_target(
            &["/work/base/../target/../src.rs".into()],
            real
        ));
    }

    #[test]
    fn target_symlinks_escaping_the_mount_disable_aliasing_while_safe_links_remain_mountable() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let target = root.join("target");
        let native = root.join("native");
        let nested_out = target.join("aaa/bbb/out");
        let safe_out = target.join("safe/out");
        let abs_dir = root.join("abs-native");
        fs::create_dir_all(&nested_out).unwrap();
        fs::create_dir_all(&safe_out).unwrap();
        fs::create_dir_all(&native).unwrap();
        fs::create_dir_all(&abs_dir).unwrap();
        fs::write(native.join("libpick.a"), b"real").unwrap();
        fs::write(safe_out.join("libfoo.so.1"), b"real").unwrap();
        fs::write(abs_dir.join("libabs.a"), b"real").unwrap();

        // Single-hop, chained, dangling, cyclic, and child escaping relative symlinks.
        symlink("../native", target.join("native-link")).unwrap();
        symlink("native-link", target.join("alias")).unwrap();
        symlink("../missing", target.join("dangling")).unwrap();
        symlink("loop_b", target.join("loop_a")).unwrap();
        symlink("loop_a", target.join("loop_b")).unwrap();
        symlink("../../../../native/libpick.a", nested_out.join("libpick.a")).unwrap();
        // Same-dir safe relative symlink inside target.
        symlink("libfoo.so.1", safe_out.join("libfoo.so")).unwrap();
        // Absolute symlink inside target.
        symlink(&abs_dir, target.join("abs-link")).unwrap();
        // Configured target root itself is a relative symlink.
        let root_link = root.join("linked-target");
        symlink("target", &root_link).unwrap();

        let search_arg = |p: PathBuf| vec![OsString::from(format!("-Lnative={}", p.display()))];
        assert!(target_arg_escapes_target(
            &search_arg(target.join("native-link")),
            &target
        ));
        assert!(target_arg_escapes_target(
            &search_arg(target.join("alias")),
            &target
        ));
        assert!(target_arg_escapes_target(
            &search_arg(target.join("dangling")),
            &target
        ));
        assert!(target_arg_escapes_target(
            &search_arg(target.join("loop_a")),
            &target
        ));
        // Real search directory containing an escaping child symlink.
        assert!(target_arg_escapes_target(&search_arg(nested_out), &target));
        // Chained --extern symlink.
        assert!(target_arg_escapes_target(
            &[
                OsString::from("--extern"),
                OsString::from(format!("dep={}/alias/libdep.rlib", target.display())),
            ],
            &target
        ));
        // Output directory: both escaping relative and absolute symlinks stay literal.
        assert!(target_output_escapes_target(
            &target.join("native-link"),
            &target
        ));
        assert!(target_output_escapes_target(
            &target.join("abs-link"),
            &target
        ));
        // Safe same-dir relative symlink and absolute read-only search dir remain mountable.
        assert!(!target_arg_escapes_target(&search_arg(safe_out), &target));
        assert!(!target_arg_escapes_target(
            &search_arg(target.join("abs-link")),
            &target
        ));
        // A symlink in the configured target root itself does not disable mounting.
        assert!(!target_arg_escapes_target(
            &search_arg(root_link.join("safe/out")),
            &root_link
        ));
        // A directory that is written as well as searched is listed once and
        // held to the rule for outputs, whichever argument comes first.
        let mixed = target.join("mixed");
        fs::create_dir_all(&mixed).unwrap();
        symlink(abs_dir.join("libabs.a"), mixed.join("libabs.a")).unwrap();
        let search = OsString::from(format!("-Ldependency={}", mixed.display()));
        let out = OsString::from(format!("--out-dir={}", mixed.display()));
        assert!(!target_arg_escapes_target(
            std::slice::from_ref(&search),
            &target
        ));
        assert!(target_arg_escapes_target(
            &[search.clone(), out.clone()],
            &target
        ));
        assert!(target_arg_escapes_target(&[out, search.clone()], &target));
        // The output directory of a relative --out-dir counts the same way.
        assert!(target_unit_escapes_target(
            std::slice::from_ref(&search),
            Some(&mixed),
            &target
        ));
        assert!(!target_unit_escapes_target(
            &[search],
            Some(&target.join("safe/out")),
            &target
        ));
    }

    #[test]
    fn mounted_inputs_cannot_walk_back_out_of_the_target() {
        let target = Path::new("/work/base/../target");
        let mp = Path::new("/cache/mnt/target");
        assert_eq!(
            unmount_path(&mp.join("debug/a"), mp, target),
            Some(target.join("debug/a"))
        );
        for path in ["../native", "sub/../native", "../target"] {
            assert_eq!(unmount_path(&mp.join(path), mp, target), None);
        }
        assert_eq!(
            unmount_path(Path::new("/cache/mnt/target2/debug"), mp, target),
            None
        );
    }

    #[test]
    fn rewrites_target_dir_flags_without_touching_unrelated_paths() {
        let real = Path::new("/work/a/target");
        let mp = Path::new("/cache/mnt/target");
        let rw = |prev: Option<&str>, arg: &str| {
            rewrite_arg(prev.map(OsStr::new), OsStr::new(arg), real, mp)
                .map(|s| s.to_string_lossy().into_owned())
        };
        assert_eq!(
            rw(None, "--out-dir=/work/a/target/debug/deps").as_deref(),
            Some("--out-dir=/cache/mnt/target/debug/deps")
        );
        assert_eq!(
            rw(Some("--out-dir"), "/work/a/target/debug/deps").as_deref(),
            Some("/cache/mnt/target/debug/deps")
        );
        assert_eq!(
            rw(
                Some("--extern"),
                "foo=/work/a/target/debug/deps/libfoo-123.rlib"
            )
            .as_deref(),
            Some("foo=/cache/mnt/target/debug/deps/libfoo-123.rlib")
        );
        assert_eq!(
            rw(None, "--extern=foo=/work/a/target/debug/deps/libfoo.rlib").as_deref(),
            Some("--extern=foo=/cache/mnt/target/debug/deps/libfoo.rlib")
        );
        assert_eq!(
            rw(Some("-L"), "dependency=/work/a/target/debug/deps").as_deref(),
            Some("dependency=/cache/mnt/target/debug/deps")
        );
        assert_eq!(
            rw(None, "-Lnative=/work/a/target/debug/build/x/out").as_deref(),
            Some("-Lnative=/cache/mnt/target/debug/build/x/out")
        );
        assert_eq!(
            rw(Some("-C"), "incremental=/work/a/target/debug/incremental").as_deref(),
            Some("incremental=/cache/mnt/target/debug/incremental")
        );
        assert_eq!(
            rw(None, "-Cincremental=/work/a/target/debug/incremental").as_deref(),
            Some("-Cincremental=/cache/mnt/target/debug/incremental")
        );
        assert_eq!(
            rw(
                Some("--codegen"),
                "incremental=/work/a/target/debug/incremental"
            )
            .as_deref(),
            Some("incremental=/cache/mnt/target/debug/incremental")
        );
        assert_eq!(
            rw(
                None,
                "--codegen=incremental=/work/a/target/debug/incremental"
            )
            .as_deref(),
            Some("--codegen=incremental=/cache/mnt/target/debug/incremental")
        );
        // Boundary safety: must not rewrite `/work/a/target2`.
        assert_eq!(rw(Some("--out-dir"), "/work/a/target2/debug/deps"), None);
        // Non-target flags are untouched.
        assert_eq!(rw(Some("--extern"), "std=/usr/lib/libstd.rlib"), None);
        assert_eq!(rw(None, "/work/a/target/debug/build/x/out/gen.rs"), None);
    }

    #[test]
    fn roots_are_replaced_only_where_they_are_named_whole() {
        let rw = |text: &str| {
            replace_root(text.as_bytes(), b"/w/a/target", b"/c/mnt/target")
                .map(|v| String::from_utf8(v).unwrap())
        };
        assert_eq!(
            rw("/w/a/target/debug/build/x/out").as_deref(),
            Some("/c/mnt/target/debug/build/x/out")
        );
        assert_eq!(rw("/w/a/target").as_deref(), Some("/c/mnt/target"));
        assert_eq!(
            rw("/w/a/target/debug/deps:/usr/lib:/w/a/target/debug").as_deref(),
            Some("/c/mnt/target/debug/deps:/usr/lib:/c/mnt/target/debug")
        );
        assert_eq!(
            rw("native=/w/a/target/x,/w/a/target").as_deref(),
            Some("native=/c/mnt/target/x,/c/mnt/target")
        );
        // A sibling, a longer name that ends the same way, and nothing at all.
        assert_eq!(rw("/w/a/target2/debug"), None);
        assert_eq!(rw("/w/a/target-ra"), None);
        assert_eq!(rw("/mnt/w/a/target/debug"), None);
        assert_eq!(rw("x/w/a/target"), None);
        assert_eq!(rw("/w/a"), None);
        assert_eq!(rw(""), None);
        assert!(plain(Path::new("/home/u/.cache/jato/mnt/target")));
        for odd in ["/a b", "/a:b", "/a\\b", "/a$b", "relative", "/a#b", "/a=b"] {
            assert!(!plain(Path::new(odd)), "{odd}");
        }
    }

    #[test]
    fn a_mountpoint_named_across_two_reads_of_a_file_is_found() {
        let dir = tempfile::tempdir().unwrap();
        let mp = Path::new("/home/u/c/mnt/target");
        assert_eq!(trace(mp), b"u/c/mnt");
        assert_eq!(trace(Path::new("/mnt/target")), b"mnt");
        let name = mp.as_os_str().as_bytes();
        for lead in [0, 1, (1 << 20) - 5, (1 << 20) - 1, 1 << 20, (2 << 20) + 3] {
            let mut bytes = vec![b'x'; lead];
            bytes.extend_from_slice(name);
            bytes.extend_from_slice(b"/debug");
            let file = dir.path().join("named");
            fs::write(&file, &bytes).unwrap();
            assert!(file_names_mount(&file, mp).unwrap(), "{lead}");
            bytes[lead + name.len() - 9] = b'X';
            fs::write(&file, &bytes).unwrap();
            assert!(!file_names_mount(&file, mp).unwrap(), "{lead}");
        }
        assert!(file_names_mount(&dir.path().join("missing"), mp).is_err());
        // Any of several names, the longest of them across two reads and
        // a shorter one behind it; an empty name is in no file.
        let names = [
            b"/checkout/of/somebody".to_vec(),
            Vec::new(),
            b"/t".to_vec(),
        ];
        let file = dir.path().join("several");
        for lead in [0, (1 << 20) - 3, 1 << 20, (3 << 20) + 1] {
            let mut bytes = vec![b'x'; lead];
            bytes.extend_from_slice(&names[0]);
            fs::write(&file, &bytes).unwrap();
            assert!(file_holds_any(&file, &names).unwrap(), "{lead}");
            let at = bytes.len() - 1;
            bytes[at] = b'X';
            fs::write(&file, &bytes).unwrap();
            assert!(!file_holds_any(&file, &names).unwrap(), "{lead}");
            bytes.extend_from_slice(b"..../t");
            fs::write(&file, &bytes).unwrap();
            assert!(file_holds_any(&file, &names).unwrap(), "{lead}");
            assert!(!file_holds_any(&file, &[Vec::new()]).unwrap());
        }
        assert!(file_holds_any(&dir.path().join("missing"), &names).is_err());
        assert!(names_mount(b"a /home/u/c/mnt/target/x", mp));
        // The way there from a directory beside the cache names it too,
        // and so does the directory above the mountpoint.
        assert!(names_mount(b"../../u/c/mnt/target/debug", mp));
        assert!(names_mount(b"/home/u/c/mnt", mp));
        assert!(!names_mount(b"/u/c/mn", mp));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_program_that_is_no_compiler_is_not_said_to_have_loaded_nothing() {
        // This test binary has no compiler's library in it.
        assert_eq!(
            loaded_plugin(std::process::id(), |_| false),
            Err(Untold::Strange)
        );
        assert_eq!(loaded_plugin(u32::MAX - 7, |_| false), Err(Untold::Gone));
        // One that has ended keeps its number until somebody asks how.
        let mut ended = std::process::Command::new("true").spawn().unwrap();
        let mut how: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let leave = libc::WEXITED | libc::WNOWAIT;
        let waited = unsafe { libc::waitid(libc::P_PID, ended.id(), &raw mut how, leave) };
        assert_eq!(waited, 0);
        assert_eq!(loaded_plugin(ended.id(), |_| false), Err(Untold::Gone));
        assert!(ended.wait().unwrap().success());
    }

    #[test]
    fn the_loaders_read_only_index_is_not_a_compiler_plugin() {
        let loaded = |rest: &str| {
            let maps = format!(
                "7f01 r-xp 0 00:1 7 /rust/lib/librustc_driver-1.so\n\
                 7f02 r--p 0 00:1 8 /etc/ld.so.cache\n{rest}"
            );
            plugin_in(|| maps.as_bytes().to_vec(), |_| false)
        };
        assert_eq!(loaded(""), Ok(None));
        for path in ["/work/ld.so.cache", "/etc/ld.so.cache", "/work/libmacro.so"] {
            assert_eq!(
                loaded(&format!("7f03 r-xp 0 00:1 9 {path}\n")),
                Ok(Some(path.into()))
            );
        }
    }

    #[test]
    fn a_list_cut_short_by_the_end_of_a_compiler_says_nothing_of_it() {
        let compiler = "7f01 r-xp 0 00:1 7   /rust/lib/librustc_driver-1.so\n";
        let code = "7f02 r-xp 0 00:1 8   /work/target/debug/deps/libmacros.so\n";
        let asked = std::cell::Cell::new(0);
        let look = |whole: &str, after: &str| {
            asked.set(0);
            plugin_in(
                || {
                    asked.set(asked.get() + 1);
                    let said = if asked.get() == 1 { whole } else { after };
                    said.as_bytes().to_vec()
                },
                |_| false,
            )
        };
        let both = format!("{compiler}{code}");
        assert_eq!(
            look(&both, &both),
            Ok(Some("/work/target/debug/deps/libmacros.so".into()))
        );
        assert_eq!(look(compiler, compiler), Ok(None));
        assert_eq!(
            look("7f00 r-xp 0 00:1 6   /bin/sh\n", code),
            Err(Untold::Strange)
        );
        // Neither the macro nor the compiler itself is missing from these.
        assert_eq!(look(compiler, ""), Err(Untold::Gone));
        assert_eq!(
            look("7f00 r-xp 0 00:1 6   /rust/bin/rustc\n", ""),
            Err(Untold::Gone)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn concurrent_probes_agree_and_leave_existing_directories_alone() {
        let dir = tempfile::tempdir().unwrap();
        // Another PID namespace can have this same process ID.
        let sibling = dir
            .path()
            .join("mnt")
            .join(format!("probe-{}", std::process::id()));
        std::fs::create_dir_all(&sibling).unwrap();
        let ready = std::sync::Barrier::new(8);
        std::thread::scope(|s| {
            let probes: Vec<_> = (0..8)
                .map(|_| {
                    s.spawn(|| {
                        ready.wait();
                        available(dir.path())
                    })
                })
                .collect();
            for worker in probes {
                let result = worker.join().unwrap();
                assert_eq!(result, available(dir.path()));
            }
        });
        assert!(sibling.is_dir());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_probe_makes_nothing_where_the_mountpoint_is_there() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let first = imp::probe(dir.path());
        let mnt = dir.path().join("mnt");
        let seen = || {
            let meta = fs::metadata(&mnt).unwrap();
            (
                meta.mtime(),
                meta.mtime_nsec(),
                meta.ctime(),
                meta.ctime_nsec(),
            )
        };
        // Its times would not show a directory made within the same tick.
        std::thread::sleep(std::time::Duration::from_millis(20));
        let before = seen();
        assert_eq!(imp::probe(dir.path()), first);
        assert_eq!(seen(), before);
        assert_eq!(
            fs::read_dir(&mnt)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>(),
            ["target"]
        );
    }

    #[test]
    fn available_probe_never_panics() {
        let dir = tempfile::tempdir().unwrap();
        let _ = available(dir.path());
    }

    #[test]
    fn a_name_leaves_a_workspace_only_by_going_above_it() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("deep/work");
        fs::create_dir_all(root.join("src/a")).unwrap();
        fs::create_dir_all(dir.path().join("deep/beside")).unwrap();
        fs::write(root.join("README.md"), "").unwrap();
        symlink("../README.md", root.join("src/readme")).unwrap();
        symlink("../../beside", root.join("src/out")).unwrap();
        symlink("a", root.join("src/b")).unwrap();
        symlink(dir.path().join("deep/beside"), root.join("src/far")).unwrap();
        symlink("round", root.join("round")).unwrap();
        let leaves = |rest: &str| leaves(&root, Path::new(rest));
        // Up and down inside it, however often.
        assert!(!leaves(""));
        assert!(!leaves("src/lib.rs"));
        assert!(!leaves("src/../README.md"));
        assert!(!leaves("src/a/../../README.md"));
        assert!(!leaves("src/missing/../../README.md"));
        // A link's text is followed as the kernel follows it: the
        // directory above one that is a link is the one above its end.
        assert!(!leaves("src/readme"));
        assert!(!leaves("src/b/../../README.md"));
        assert!(!leaves("src/b/../a/x.rs"));
        // Above it, by the name or by a link.
        assert!(leaves(".."));
        assert!(leaves("../work/src/lib.rs"));
        assert!(leaves("src/../../beside/x"));
        assert!(leaves("src/out"));
        assert!(leaves("src/out/x"));
        // A link that says where its end is from the top leads there
        // from anywhere.
        assert!(!leaves("src/far/x"));
        // One that goes round leads nowhere in either place, and nobody
        // is asked to believe that.
        assert!(leaves("round/x"));
        // The name is spelled as it was written.
        let mp = Path::new("/cache/mnt/work");
        assert_eq!(
            unmount_keeping(Path::new("/cache/mnt/work/src/../README.md"), mp, &root),
            Some(root.join("src/../README.md"))
        );
        assert_eq!(unmount_keeping(mp, mp, &root).as_deref(), Some(&*root));
        assert_eq!(
            unmount_keeping(Path::new("/cache/mnt/target/x"), mp, &root),
            None
        );
        assert_eq!(
            work_mountpoint(Path::new("/cache/mnt/target")),
            Path::new("/cache/mnt/work")
        );
        assert!(names_root(b"-L /a/work/libs", b"/a/work"));
        assert!(names_root(b"x=/a/work", b"/a/work/"));
        assert!(names_root(b"/b//a/work:/c", b"/a/work"));
        assert!(!names_root(b"/a/work-two/libs:/a/works", b"/a/work"));
        assert!(!names_root(b"/a/wor", b"/a/work"));
    }

    #[test]
    fn a_compiler_is_started_inside_the_workspace_it_is_shown() {
        use std::process::Command;
        let dir = tempfile::tempdir().unwrap();
        let Some(mp) = available(dir.path()) else {
            return;
        };
        let work = dir.path().join("one/checkout");
        let target = dir.path().join("built");
        fs::create_dir_all(work.join("crates/a")).unwrap();
        fs::create_dir_all(&target).unwrap();
        fs::write(work.join("crates/a/here"), "found").unwrap();
        let shown = Shown {
            real: &work,
            mp: &work_mountpoint(&mp),
            cwd: &work.join("crates/a"),
        };
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "pwd -P && cat here"]);
        attach_shown(&mut cmd, &target, &mp, Some(shown)).unwrap();
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            format!("{}/crates/a\nfound", shown.mp.display())
        );
    }

    #[test]
    fn tool_mount_rewrites_safe_target_args_and_rejects_raw_path_flags() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("ws/target");
        let out = target.join("debug/build/pkg/out");
        fs::create_dir_all(out.join("sub")).unwrap();
        fs::create_dir_all(dir.path().join("outside")).unwrap();
        let mp = Path::new("/cache/mnt/target");
        let args = |list: &[&str]| list.iter().map(OsString::from).collect::<Vec<_>>();
        let out_s = out.to_string_lossy().into_owned();

        // Standard C compiler invocation with OUT_DIR include/output/bare file.
        let safe = args(&[
            "-Wall",
            "-g",
            "-I",
            &out_s,
            &format!("-isystem{out_s}/sub/"),
            "-include",
            &format!("{out_s}/gen.h"),
            "-c",
            &format!("{out_s}/gen.c"),
            "-o",
            &format!("{out_s}/gen.o"),
        ]);
        assert!(tool_mount_safe(&safe, &target, true));
        assert_eq!(
            rewrite_tool_arg(
                Some(OsStr::new("-I")),
                OsStr::new(&out_s),
                &target,
                mp,
                true
            )
            .unwrap(),
            OsString::from("/cache/mnt/target/debug/build/pkg/out")
        );
        assert_eq!(
            rewrite_tool_arg(
                None,
                OsStr::new(&format!("-isystem{out_s}/sub/")),
                &target,
                mp,
                true
            )
            .unwrap(),
            OsString::from("-isystem/cache/mnt/target/debug/build/pkg/out/sub/")
        );
        assert_eq!(
            rewrite_tool_arg(
                Some(OsStr::new("-c")),
                OsStr::new(&format!("{out_s}/gen.c")),
                &target,
                mp,
                true
            )
            .unwrap(),
            OsString::from("/cache/mnt/target/debug/build/pkg/out/gen.c")
        );
        // -D and unrelated paths are never rewritten.
        assert_eq!(
            rewrite_tool_arg(
                None,
                OsStr::new(&format!("-DDIR=\"{out_s}\"")),
                &target,
                mp,
                true
            ),
            None
        );
        assert_eq!(
            rewrite_tool_arg(
                Some(OsStr::new("-D")),
                OsStr::new(&out_s),
                &target,
                mp,
                true
            ),
            None
        );

        // NASM supports -P/-p pre-include only when !remaps_paths, and skips -g/-F.
        let nasm_ok = args(&[
            "-f",
            "elf64",
            "-P",
            &format!("{out_s}/cfg.inc"),
            "-o",
            &format!("{out_s}/a.o"),
            "a.asm",
        ]);
        assert!(tool_mount_safe(&nasm_ok, &target, false));
        assert_eq!(
            rewrite_tool_arg(
                Some(OsStr::new("-P")),
                OsStr::new(&format!("{out_s}/cfg.inc")),
                &target,
                mp,
                false
            )
            .unwrap(),
            OsString::from("/cache/mnt/target/debug/build/pkg/out/cfg.inc")
        );
        assert_eq!(
            rewrite_tool_arg(
                None,
                OsStr::new(&format!("-p{out_s}/cfg.inc")),
                &target,
                mp,
                false
            )
            .unwrap(),
            OsString::from("-p/cache/mnt/target/debug/build/pkg/out/cfg.inc")
        );
        assert_eq!(
            rewrite_tool_arg(
                None,
                OsStr::new(&format!("-p{out_s}/cfg.inc")),
                &target,
                mp,
                true
            ),
            None
        );
        assert!(!tool_mount_safe(
            &args(&["-f", "elf64", "-g", "-o", &format!("{out_s}/a.o"), "a.asm"]),
            &target,
            false
        ));
        assert!(!tool_mount_safe(
            &args(&[
                "-f",
                "elf64",
                "-Fdwarf",
                "-o",
                &format!("{out_s}/a.o"),
                "a.asm"
            ]),
            &target,
            false
        ));

        // Raw-path-emitting flags and stdin reject mounting.
        for bad in [
            "-",
            "/dev/stdin",
            "/dev/fd/3",
            "-E",
            "-M",
            "-MM",
            "-MD",
            "-MMD",
            "-MF",
            "-MFfoo.d",
            "-MT",
            "-MQ",
            "-save-temps",
            "--coverage",
            "-gsplit-dwarf",
            "-Wp,-MD,foo.d",
        ] {
            let mut v = safe.clone();
            v.push(OsString::from(bad));
            assert!(!tool_mount_safe(&v, &target, true), "must reject {bad}");
        }

        // No target path to rewrite -> no mount needed.
        assert!(!tool_mount_safe(
            &args(&["-c", "foo.c", "-o", "foo.o"]),
            &target,
            true
        ));

        // leaves_target permits real in-target `..`, rejects escapes and symlinks.
        assert!(!leaves_target(
            &target,
            Path::new("debug/build/pkg/out/sub/../gen.h")
        ));
        assert!(leaves_target(&target, Path::new("../outside")));
        symlink(dir.path().join("outside"), out.join("abs_link")).unwrap();
        symlink("../../../../../outside", out.join("rel_link")).unwrap();
        assert!(leaves_target(
            &target,
            Path::new("debug/build/pkg/out/abs_link/../x")
        ));
        assert!(leaves_target(
            &target,
            Path::new("debug/build/pkg/out/rel_link/../x")
        ));
        // Escaping symlink inside output dir also disables tool mount.
        assert!(!tool_mount_safe(&safe, &target, true));
    }
}
