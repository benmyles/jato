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

use std::ffi::{OsStr, OsString};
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

    /// Show the compiler private copies of editor files or generated directories.
    pub fn attach_files(cmd: &mut Command, files: &[(PathBuf, PathBuf)]) -> io::Result<()> {
        let plan = Plan::bindings(files.iter().map(|(a, b)| (a.as_path(), b.as_path())))?;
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

    fn probe(cache: &Path) -> Option<PathBuf> {
        let mnt = cache.join("mnt");
        fs::create_dir_all(&mnt).ok()?;
        let mp = mnt.join("target");
        // Two PID namespaces may see the same process number. Only remove
        // the empty directory we created, even on an unsupported kernel.
        let src = tempfile::Builder::new()
            .prefix("probe-")
            .tempdir_in(&mnt)
            .ok()?
            .keep();
        let plan = match Plan::new(&src, &mp) {
            Ok(plan) => plan,
            Err(_) => {
                let _ = fs::remove_dir(&src);
                return None;
            }
        };
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            let _ = fs::remove_dir(&src);
            return None;
        }
        if pid == 0 {
            let ok = unsafe { plan.enter() }.is_ok();
            unsafe { libc::_exit(if ok { 0 } else { 1 }) };
        }
        let mut status: libc::c_int = 0;
        let ok = loop {
            let r = unsafe { libc::waitpid(pid, &raw mut status, 0) };
            if r < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break r == pid && libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0;
        };
        let _ = fs::remove_dir(&src);
        ok.then_some(mp)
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
        pub unsafe fn enter(&self) -> io::Result<()> {
            Err(io::Error::from(io::ErrorKind::Unsupported))
        }
    }
    pub fn attach(_: &mut Command, _: &Path, _: &Path) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
    pub fn enter_for_exec(_: &Path, _: &Path) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
    pub fn available(_: &Path) -> Option<PathBuf> {
        None
    }
}

#[cfg(target_os = "linux")]
pub use imp::attach_files;
pub use imp::{Plan, attach, available, enter_for_exec};

/// The path at the end of an argument that can be redirected to a target
/// alias. Keep this grammar identical for preflight and actual rewriting.
fn arg_path<'a>(prev: Option<&OsStr>, arg: &'a OsStr) -> Option<&'a [u8]> {
    let bytes = arg.as_bytes();
    let prev = prev.map(OsStr::as_bytes);
    if let Some(path) = bytes
        .strip_prefix(b"--out-dir=")
        .or_else(|| bytes.strip_prefix(b"-Cincremental="))
        .or_else(|| bytes.strip_prefix(b"--codegen=incremental="))
    {
        return Some(path);
    }
    if prev == Some(b"--out-dir") {
        return Some(bytes);
    }
    if matches!(prev, Some(b"-C" | b"--codegen")) {
        return bytes.strip_prefix(b"incremental=");
    }
    if let Some(value) = bytes
        .strip_prefix(b"--extern=")
        .or_else(|| (prev == Some(b"--extern")).then_some(bytes))
    {
        return Some(&value[memchr::memchr(b'=', value)? + 1..]);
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
            return Some(path);
        }
    }
    Some(search)
}

pub(crate) fn has_parent(path: &Path) -> bool {
    path.components().any(|c| c == Component::ParentDir)
}

/// Only the suffix moves to the alias. A configured target may itself
/// contain a parent component.
pub fn target_suffix_has_parent_dir(path: &Path, real_target: &Path) -> bool {
    path.strip_prefix(real_target).is_ok_and(has_parent)
}

/// The parent of the bind mount is in the cache. Keep the entire invocation
/// on its original paths if an argument might walk there. Even "dir/.."
/// cannot be folded away, since dir may be missing or a symlink.
pub fn target_arg_has_parent_dir(args: &[OsString], real_target: &Path) -> bool {
    args.iter().enumerate().any(|(i, arg)| {
        let prev = i.checked_sub(1).map(|p| args[p].as_os_str());
        arg_path(prev, arg).is_some_and(|path| {
            target_suffix_has_parent_dir(Path::new(OsStr::from_bytes(path)), real_target)
        })
    })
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

#[cfg(test)]
mod tests {
    use super::*;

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
                assert_eq!(target_arg_has_parent_dir(&args, real), parent, "{original}");
                let prev = (args.len() == 2).then(|| args[0].as_os_str());
                let got = rewrite_arg(prev, args.last().unwrap(), real, mp);
                assert_eq!(got.is_some(), alias, "{original}");
            }
        }
        assert!(!target_arg_has_parent_dir(
            &["/work/base/../target/../src.rs".into()],
            real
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

    #[test]
    fn available_probe_never_panics() {
        let dir = tempfile::tempdir().unwrap();
        let _ = available(dir.path());
    }
}
